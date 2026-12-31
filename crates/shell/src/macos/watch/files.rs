//! What the tabs of a watched agent session want to save and to read (#533).
//! While the person watches one, the window answers the service as the
//! session's app. A download they said yes to is followed to its end, also
//! after they stopped watching.

use std::time::Duration;

use clast_browser_sdk::{AppAnswer, AppHost, AppWant, Event};
use clast_browser_view::personal::{FileEvent, FileRequest, next_file_request};

use super::*;

/// The wait before the task attaches again after it lost the service, which
/// hangs up on an app that falls behind.
const ATTACH_AGAIN: Duration = Duration::from_secs(1);

/// From the window to the task that answers for a session.
pub(in crate::macos) enum Said {
    /// The person stopped watching the session.
    Stop,
    /// The person wants this download; its place follows.
    Want(u64),
    Answer(u64, AppAnswer),
}

pub(in crate::macos) type ToSession = mpsc::UnboundedSender<Said>;

/// Held while the person watches a session.
pub(in crate::macos) struct WatchedFiles(ToSession);

impl WatchedFiles {
    /// Whether the task still answers.
    pub(super) fn runs(&self) -> bool {
        !self.0.is_closed()
    }
}

impl Drop for WatchedFiles {
    fn drop(&mut self) {
        let _ = self.0.send(Said::Stop);
    }
}

/// Starts the task that answers for a session.
pub(in crate::macos) struct FilesStart {
    session: String,
    /// When the session was made ([`Shell::session_made`]).
    created_ms: Option<u64>,
    task: ToSession,
    said: mpsc::UnboundedReceiver<Said>,
}

impl From<FilesStart> for Command {
    fn from(start: FilesStart) -> Self {
        Self::WatchFiles(start)
    }
}

impl FilesStart {
    pub(super) fn new(session: String, created_ms: Option<u64>) -> (WatchedFiles, Self) {
        let (task, said) = mpsc::unbounded_channel();
        let watched = WatchedFiles(task.clone());
        let start = Self {
            session,
            created_ms,
            task,
            said,
        };
        (watched, start)
    }

    /// Until nobody watches and no download runs, or the service says that it
    /// has nothing to ask: the session ended, or its engine asks no app.
    pub(in crate::macos) async fn run(mut self, endpoint: Endpoint, updates: mpsc::Sender<Update>) {
        let endpoint = LocalEndpoint::from(endpoint).for_session(&self.session, self.created_ms);
        loop {
            let attached = async {
                let owner = endpoint.driver().await?;
                AppHost::attach(owner, Some(&self.session)).await
            };
            match attached.await {
                Ok(app) => {
                    let answering = Answering {
                        app,
                        session: &self.session,
                        task: &self.task,
                        updates: &updates,
                        open: Vec::new(),
                        watched: true,
                        left: false,
                    };
                    if answering.run(&mut self.said).await {
                        return;
                    }
                }
                Err(error) if error.code().is_some() => return,
                Err(_) => {}
            }
            tokio::time::sleep(ATTACH_AGAIN).await;
            while let Ok(said) = self.said.try_recv() {
                if matches!(said, Said::Stop) {
                    return;
                }
            }
        }
    }
}

#[derive(Clone, Copy, PartialEq)]
enum Stage {
    Asked,
    /// The person said yes to the download; its place is not known yet.
    Wanted,
    Saving,
}

struct Asked {
    /// The window's number for it.
    id: u64,
    /// The service's.
    request: u64,
    stage: Stage,
}

struct Answering<'a> {
    app: AppHost,
    session: &'a str,
    task: &'a ToSession,
    updates: &'a mpsc::Sender<Update>,
    open: Vec<Asked>,
    watched: bool,
    /// The service asks this connection nothing more.
    left: bool,
}

impl Answering<'_> {
    /// False if the service hung up while the person watches.
    async fn run(mut self, said: &mut mpsc::UnboundedReceiver<Said>) -> bool {
        while self.watched || !self.open.is_empty() {
            tokio::select! {
                // What the person said before they stopped watching counts.
                biased;
                Some(said) = said.recv() => self.hear(said).await,
                event = self.app.next() => match event {
                    Ok(Some(event)) => self.on_event(event).await,
                    Ok(None) | Err(_) => {
                        for asked in std::mem::take(&mut self.open) {
                            self.over(asked).await;
                        }
                        return !self.watched;
                    }
                },
            }
            self.leave().await;
        }
        true
    }

    /// Leaves new questions to others once nobody watches, but not before a
    /// wanted download has its answer.
    async fn leave(&mut self) {
        let wanted = self.open.iter().any(|asked| asked.stage == Stage::Wanted);
        if !self.watched && !self.left && !wanted && !self.open.is_empty() {
            self.left = true;
            // Without a connection its end follows.
            let _ = self.app.stop_answering().await;
        }
    }

    async fn hear(&mut self, said: Said) {
        match said {
            Said::Stop => {
                self.watched = false;
                let asked = |asked: &mut Asked| asked.stage == Stage::Asked;
                for asked in self.open.extract_if(.., asked).collect::<Vec<_>>() {
                    self.over(asked).await;
                }
            }
            Said::Want(id) => {
                if let Some(asked) = self.open.iter_mut().find(|asked| asked.id == id) {
                    asked.stage = Stage::Wanted;
                }
            }
            Said::Answer(id, answer) => {
                let Some(at) = self.open.iter().position(|asked| asked.id == id) else {
                    return;
                };
                let request = self.open[at].request;
                let saves = matches!(answer, AppAnswer::Save { .. });
                let taken = self.app.answer(request, answer).await.is_ok();
                if taken && saves {
                    self.open[at].stage = Stage::Saving;
                    return;
                }
                self.open.remove(at);
                if !taken {
                    // An answer the service cannot use leaves the page waiting.
                    let _ = self.app.answer(request, AppAnswer::Refuse).await;
                }
                if saves {
                    self.tell(FileEvent::Saved(id, false)).await;
                }
            }
        }
    }

    async fn on_event(&mut self, event: Event) {
        match event {
            Event::AppRequested {
                by_person: None, ..
            } => {
                // This service is too old to say how a download went, so it
                // refuses all, as it does without an app.
                self.watched = false;
            }
            Event::AppRequested {
                request,
                tab,
                origin,
                want,
                by_person: Some(by_person),
                ..
            } => {
                if !self.watched || want == AppWant::Unknown {
                    return;
                }
                let id = next_file_request();
                self.open.push(Asked {
                    id,
                    request,
                    stage: Stage::Asked,
                });
                self.tell(FileEvent::Asked(FileRequest {
                    id,
                    tab: TabId(tab),
                    origin,
                    want,
                    by_agent: !by_person,
                }))
                .await;
            }
            Event::AppRequestEnded { request, .. } => {
                let ended = |asked: &Asked| asked.request == request;
                // The end of a request with a yes is its answer.
                let at = (self.open.iter()).position(|a| ended(a) && a.stage != Stage::Saving);
                if let Some(at) = at {
                    let asked = self.open.remove(at);
                    self.over(asked).await;
                }
            }
            Event::AppDownloadEnded { request, saved } => {
                if let Some(at) = self.open.iter().position(|asked| asked.request == request) {
                    let asked = self.open.remove(at);
                    self.tell(FileEvent::Saved(asked.id, saved)).await;
                }
            }
            _ => {}
        }
    }

    /// It ended without the person's answer reaching the page.
    async fn over(&self, asked: Asked) {
        self.tell(match asked.stage {
            Stage::Asked => FileEvent::Ended(asked.id),
            Stage::Wanted | Stage::Saving => FileEvent::Saved(asked.id, false),
        })
        .await;
    }

    async fn tell(&self, event: FileEvent) {
        let update = Update::AgentFile(self.session.to_owned(), event, self.task.clone());
        let _ = self.updates.send(update).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use clast_browser_sdk::{Client, FileOutcome, Notice, SecretValue};

    const PICKER: &str = "http://fixture.test/file-picker";
    const DOWNLOAD: &str = "http://fixture.test/download";
    /// Runs for half a second after the answer.
    const SLOW: &str = "http://fixture.test/slow-download";
    const WAIT: Duration = Duration::from_secs(5);

    struct Session {
        endpoint: Endpoint,
        id: String,
        agent: Client,
        tab: Tab,
        updates: mpsc::Sender<Update>,
        events: mpsc::Receiver<Update>,
    }

    impl Session {
        /// Watches the session and waits until the window answers for it.
        async fn watch(&mut self) -> (WatchedFiles, tokio::task::JoinHandle<()>) {
            let (watched, start) = FilesStart::new(self.id.clone(), None);
            let runs = tokio::spawn(start.run(self.endpoint.clone(), self.updates.clone()));
            let tab = self.agent.open_tab(None).await.unwrap();
            while let Some(FileOutcome::NoApp) = self.load(&tab, PICKER).await {}
            // Another tab's open question can come first.
            let first = loop {
                match self.event().await {
                    FileEvent::Asked(first) if first.tab.0 == tab.0 => break first,
                    FileEvent::Asked(_) => {}
                    other => panic!("expected a question, got {other:?}"),
                }
            };
            self.agent
                .navigate(&tab, "http://fixture.test/")
                .await
                .unwrap();
            assert_eq!(self.event().await, FileEvent::Ended(first.id));
            (watched, runs)
        }

        /// Loads `page`, and what the agent hears of its question.
        async fn load(&mut self, tab: &Tab, page: &str) -> Option<FileOutcome> {
            self.agent.navigate(tab, page).await.unwrap();
            match self.heard() {
                None => self.notice(tab).await,
                outcome => outcome,
            }
        }

        async fn notice(&mut self, tab: &Tab) -> Option<FileOutcome> {
            self.agent.snapshot(tab).await.unwrap();
            self.heard()
        }

        /// What the agent's last call told it of its files.
        fn heard(&mut self) -> Option<FileOutcome> {
            match self.agent.take_notice() {
                Some(Notice::FileActivity { outcome, .. }) => Some(outcome),
                _ => None,
            }
        }

        async fn event(&mut self) -> FileEvent {
            let update = tokio::time::timeout(WAIT, self.events.recv()).await;
            match update.expect("no event").unwrap() {
                Update::AgentFile(session, event, _) => {
                    assert_eq!(session, self.id);
                    event
                }
                _ => panic!("another update"),
            }
        }

        async fn asks(&mut self, page: &str) -> FileRequest {
            self.agent.navigate(&self.tab, page).await.unwrap();
            match self.event().await {
                FileEvent::Asked(request) => request,
                other => panic!("expected a question, got {other:?}"),
            }
        }
    }

    fn save(name: &str) -> AppAnswer {
        AppAnswer::Save {
            path: SecretValue(name.into()),
            replace: false,
        }
    }

    fn with_session(test: impl AsyncFnOnce(Session)) {
        let dir = tempfile::tempdir().unwrap();
        let (runtime, service, endpoint) = super::super::super::start_test_service(dir.path());
        service.set_end_grace(Duration::ZERO);
        runtime.block_on(async {
            let mut owner = endpoint.for_person().await.unwrap();
            let workspace = owner.create_workspace().await.unwrap();
            let mut agent = Client::connect(&endpoint.socket, &workspace.token)
                .await
                .unwrap();
            let tab = agent.open_tab(None).await.unwrap();
            let (updates, events) = mpsc::channel(16);
            test(Session {
                endpoint,
                id: workspace.workspace,
                agent,
                tab,
                updates,
                events,
            })
            .await;
        });
    }

    #[test]
    fn the_window_answers_for_a_session_until_it_stops_watching() {
        with_session(async |mut session| {
            let (watched, runs) = session.watch().await;
            let task = watched.0.clone();
            let request = session.asks(DOWNLOAD).await;
            assert_eq!(request.tab.0, session.tab.0);
            assert_eq!(request.origin, "http://fixture.test");
            assert!(request.by_agent, "nobody took the tab");
            assert!(matches!(&request.want, AppWant::Download { filename, .. }
                if filename.ends_with("example.txt")));
            let _ = task.send(Said::Answer(request.id, save("/tmp/example.txt")));
            assert_eq!(session.event().await, FileEvent::Saved(request.id, true));
            let tab = session.tab.clone();
            assert_eq!(session.notice(&tab).await, Some(FileOutcome::Finished));

            // A place the service cannot use fails the download at once.
            let request = session.asks(DOWNLOAD).await;
            let _ = task.send(Said::Answer(request.id, save("example.txt")));
            assert_eq!(session.event().await, FileEvent::Saved(request.id, false));
            assert_eq!(session.notice(&tab).await, Some(FileOutcome::Refused));

            // A page that goes ends its question, and so does the person,
            // who leaves the page a no.
            let request = session.asks(PICKER).await;
            let next = "http://fixture.test/next";
            assert_eq!(session.load(&tab, next).await, None);
            assert_eq!(session.event().await, FileEvent::Ended(request.id));
            let request = session.asks(PICKER).await;
            drop(watched);
            assert_eq!(session.event().await, FileEvent::Ended(request.id));
            runs.await.unwrap();
            tokio::time::timeout(WAIT, async {
                while session.notice(&tab).await != Some(FileOutcome::Refused) {}
            })
            .await
            .expect("the page still waits");
        });
    }

    #[test]
    fn a_running_download_does_not_keep_the_window_answering() {
        with_session(async |mut session| {
            let (watched, runs) = session.watch().await;
            let task = watched.0.clone();
            let running = session.asks(SLOW).await;
            session.tab = session.agent.open_tab(None).await.unwrap();
            // Its place is still open when the person stops, and it ends
            // without one: that must not hold up the end of the answers.
            let unplaced = session.asks(DOWNLOAD).await;
            let _ = task.send(Said::Answer(running.id, save("/tmp/slow.txt")));
            let _ = task.send(Said::Want(unplaced.id));
            drop(watched);
            let tab = session.tab.clone();
            session.load(&tab, "http://fixture.test/").await;
            assert_eq!(session.event().await, FileEvent::Saved(unplaced.id, false));

            let started = std::time::Instant::now();
            while session.load(&tab, PICKER).await != Some(FileOutcome::NoApp) {
                assert!(started.elapsed() < WAIT, "the window still answers");
            }
            assert!(!runs.is_finished(), "the download still runs");
            assert_eq!(session.event().await, FileEvent::Saved(running.id, true));
            runs.await.unwrap();
        });
    }

    #[test]
    fn only_a_watched_session_is_answered_again_after_the_connection_broke() {
        for watches in [true, false] {
            with_session(async |mut session| {
                let service = session.endpoint.socket.clone();
                let relay = service.with_extension("relay");
                let listener = tokio::net::UnixListener::bind(&relay).unwrap();
                let (cut, _) = tokio::sync::broadcast::channel::<()>(1);
                let connections = cut.clone();
                let accepted = Arc::new(std::sync::atomic::AtomicUsize::new(0));
                let count = accepted.clone();
                tokio::spawn(async move {
                    while let Ok((mut from, _)) = listener.accept().await {
                        count.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                        let mut to = tokio::net::UnixStream::connect(&service).await.unwrap();
                        let mut cut = connections.subscribe();
                        tokio::spawn(async move {
                            tokio::select! {
                                _ = tokio::io::copy_bidirectional(&mut from, &mut to) => {}
                                _ = cut.recv() => {}
                            }
                        });
                    }
                });
                let direct = std::mem::replace(&mut session.endpoint.socket, relay);
                let (watched, runs) = session.watch().await;
                session.endpoint.socket = direct;
                let task = watched.0.clone();
                let running = session.asks(SLOW).await;
                let _ = task.send(Said::Answer(running.id, save("/tmp/slow.txt")));
                let watched = watches.then_some(watched);
                tokio::time::sleep(Duration::from_millis(100)).await;

                let before = accepted.load(std::sync::atomic::Ordering::SeqCst);
                cut.send(()).unwrap();
                assert_eq!(session.event().await, FileEvent::Saved(running.id, false));
                if watches {
                    session.tab = session.agent.open_tab(None).await.unwrap();
                    let tab = session.tab.clone();
                    let started = std::time::Instant::now();
                    while session.load(&tab, PICKER).await == Some(FileOutcome::NoApp) {
                        assert!(started.elapsed() < WAIT, "it did not attach again");
                    }
                    assert!(matches!(session.event().await, FileEvent::Asked(_)));
                } else {
                    let over = tokio::time::timeout(WAIT, runs).await;
                    over.expect("it attached again").unwrap();
                    let after = accepted.load(std::sync::atomic::Ordering::SeqCst);
                    assert_eq!(after, before, "it attached again");
                }
                drop(watched);
            });
        }
    }

    #[test]
    fn a_wanted_download_goes_on_and_leaves_new_questions_to_the_next_watch() {
        with_session(async |mut session| {
            let (watched, runs) = session.watch().await;
            let task = watched.0.clone();
            let request = session.asks(DOWNLOAD).await;
            let _ = task.send(Said::Want(request.id));
            drop(watched);
            session.tab = session.agent.open_tab(None).await.unwrap();

            // The person comes back before the download has its place. The
            // first task leaves the questions to the one of this watch.
            let (again, _runs) = session.watch().await;
            let _ = task.send(Said::Answer(request.id, save("/tmp/example.txt")));
            // The second task had the question too, and now not any more.
            let ends = [session.event().await, session.event().await];
            assert!(
                ends.contains(&FileEvent::Saved(request.id, true)),
                "{ends:?}"
            );
            assert!(ends.iter().any(|end| matches!(end, FileEvent::Ended(_))));
            runs.await.unwrap();
            let picker = session.asks(PICKER).await;
            let tab = session.tab.clone();
            assert_eq!(session.notice(&tab).await, None, "it still waits");
            let _ = again.0.send(Said::Answer(picker.id, AppAnswer::Refuse));
            tokio::time::timeout(WAIT, async {
                while session.notice(&tab).await != Some(FileOutcome::Refused) {}
            })
            .await
            .expect("the answer did not arrive");
        });
    }
}
