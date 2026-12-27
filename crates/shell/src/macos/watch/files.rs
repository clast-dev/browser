//! What the tabs of a watched agent session want to save and to read (#533).
//! While the person watches one, the window answers the service as the
//! session's app. A download they said yes to is followed to its end, also
//! after they stopped watching.

use clast_browser_sdk::{AppAnswer, AppHost, AppWant, Event};
use clast_browser_view::personal::{FileEvent, FileRequest, next_file_request};

use super::*;

/// From the window to the task that answers for a session.
pub(in crate::macos) enum Said {
    /// Whether the person watches the session.
    Watched(bool),
    /// The person wants this download; its place follows.
    Want(u64),
    Answer(u64, AppAnswer),
}

pub(in crate::macos) type ToSession = mpsc::UnboundedSender<Said>;

/// Held while the person watches a session.
pub(in crate::macos) struct WatchedFiles(ToSession);

impl WatchedFiles {
    /// Watches the session of `task`, if that still runs.
    pub(in crate::macos) fn again(task: &ToSession) -> Option<Self> {
        let sent = task.send(Said::Watched(true));
        sent.is_ok().then(|| Self(task.clone()))
    }
}

impl Drop for WatchedFiles {
    fn drop(&mut self) {
        let _ = self.0.send(Said::Watched(false));
    }
}

/// Starts the task that answers for a session.
pub(in crate::macos) struct FilesStart {
    session: String,
    task: ToSession,
    said: mpsc::UnboundedReceiver<Said>,
}

impl FilesStart {
    pub(in crate::macos) fn new(session: String) -> (WatchedFiles, ToSession, Self) {
        let (task, said) = mpsc::unbounded_channel();
        let start = Self {
            session,
            task: task.clone(),
            said,
        };
        (WatchedFiles(task.clone()), task, start)
    }

    /// Until nobody watches and no download runs, or the session ended. An
    /// engine that asks no app has nothing to answer.
    pub(in crate::macos) async fn run(self, endpoint: Endpoint, updates: mpsc::Sender<Update>) {
        let Ok(owner) = endpoint.for_person().await else {
            return;
        };
        let Ok(app) = AppHost::attach(owner, Some(&self.session)).await else {
            return;
        };
        let answering = Answering {
            app,
            session: self.session,
            task: self.task,
            updates,
            open: Vec::new(),
            watched: true,
        };
        answering.run(self.said).await;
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

struct Answering {
    app: AppHost,
    session: String,
    task: ToSession,
    updates: mpsc::Sender<Update>,
    open: Vec<Asked>,
    watched: bool,
}

impl Answering {
    async fn run(mut self, mut said: mpsc::UnboundedReceiver<Said>) {
        while self.watched || !self.open.is_empty() || !said.is_empty() {
            tokio::select! {
                // What the person said before they stopped watching counts.
                biased;
                Some(said) = said.recv() => self.hear(said).await,
                event = self.app.next() => match event {
                    Ok(Some(event)) => self.on_event(event).await,
                    Ok(None) | Err(_) => break,
                },
            }
        }
        for asked in std::mem::take(&mut self.open) {
            self.over(asked).await;
        }
    }

    async fn hear(&mut self, said: Said) {
        match said {
            Said::Watched(watched) => {
                self.watched = watched;
                if watched {
                    return;
                }
                let asked = |asked: &mut Asked| asked.stage == Stage::Asked;
                for asked in self.open.extract_if(.., asked).collect::<Vec<_>>() {
                    self.refuse(asked.request).await;
                    self.tell(FileEvent::Ended(asked.id)).await;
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
                    self.refuse(request).await;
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
                request,
                tab,
                origin,
                want,
                ..
            } => {
                if !self.watched || want == AppWant::Unknown {
                    self.refuse(request).await;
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
                    // The window knows who has the tab.
                    by_agent: true,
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

    /// One that is over already needs no answer.
    async fn refuse(&mut self, request: u64) {
        let _ = self.app.answer(request, AppAnswer::Refuse).await;
    }

    async fn tell(&self, event: FileEvent) {
        let update = Update::AgentFile(self.session.clone(), event, self.task.clone());
        let _ = self.updates.send(update).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use clast_browser_sdk::{Client, SecretValue};
    use std::time::Duration;

    const PICKER: &str = "http://fixture.test/file-picker";
    const DOWNLOAD: &str = "http://fixture.test/download";

    struct Session {
        endpoint: Endpoint,
        id: String,
        agent: Client,
        tab: Tab,
        updates: mpsc::Sender<Update>,
        events: mpsc::Receiver<Update>,
    }

    impl Session {
        fn watch(&self) -> (WatchedFiles, ToSession, tokio::task::JoinHandle<()>) {
            let (watched, task, start) = FilesStart::new(self.id.clone());
            let runs = tokio::spawn(start.run(self.endpoint.clone(), self.updates.clone()));
            (watched, task, runs)
        }

        async fn event(&mut self) -> FileEvent {
            let update = tokio::time::timeout(Duration::from_secs(5), self.events.recv());
            match update.await.expect("no event").unwrap() {
                Update::AgentFile(session, event, _) => {
                    assert_eq!(session, self.id);
                    event
                }
                _ => panic!("another update"),
            }
        }

        /// Loads `page` until an app is there to be asked.
        async fn asks(&mut self, page: &str) -> FileRequest {
            // An attempt before the task has attached is refused, so a short
            // pause saves the long wait for it.
            tokio::time::sleep(Duration::from_millis(100)).await;
            for _ in 0..5 {
                self.agent.navigate(&self.tab, page).await.unwrap();
                if let Ok(Some(Update::AgentFile(_, FileEvent::Asked(request), _))) =
                    tokio::time::timeout(Duration::from_secs(2), self.events.recv()).await
                {
                    return request;
                }
            }
            panic!("{page} asked nobody");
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
        let (runtime, _service, endpoint) = super::super::super::start_test_service(dir.path());
        runtime.block_on(async {
            let mut owner = endpoint.for_person().await.unwrap();
            let workspace = owner.create_workspace().await.unwrap();
            let mut agent = Client::connect(&endpoint.socket, &workspace.token)
                .await
                .unwrap();
            let tab = agent.open_tab(None).await.unwrap();
            let (updates, events) = mpsc::channel(16);
            let id = workspace.workspace;
            test(Session {
                endpoint,
                id,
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
            let (watched, task, runs) = session.watch();
            let request = session.asks(DOWNLOAD).await;
            assert_eq!(request.tab.0, session.tab.0);
            assert_eq!(request.origin, "http://fixture.test");
            assert!(matches!(&request.want, AppWant::Download { filename, .. }
                if filename.ends_with("example.txt")));
            let _ = task.send(Said::Answer(request.id, save("/tmp/example.txt")));
            assert_eq!(session.event().await, FileEvent::Saved(request.id, true));

            // A place the service cannot use fails the download at once.
            let request = session.asks(DOWNLOAD).await;
            let _ = task.send(Said::Answer(request.id, save("example.txt")));
            assert_eq!(session.event().await, FileEvent::Saved(request.id, false));

            // A page that goes ends its question, and so does the person.
            let request = session.asks(PICKER).await;
            let next = "http://fixture.test/next";
            session.agent.navigate(&session.tab, next).await.unwrap();
            assert_eq!(session.event().await, FileEvent::Ended(request.id));
            let request = session.asks(PICKER).await;
            drop(watched);
            assert_eq!(session.event().await, FileEvent::Ended(request.id));
            runs.await.unwrap();
            assert!(WatchedFiles::again(&task).is_none(), "the task is over");
        });
    }

    #[test]
    fn a_wanted_download_goes_on_after_the_person_stopped_watching() {
        with_session(async |mut session| {
            let (watched, task, runs) = session.watch();
            let request = session.asks(DOWNLOAD).await;
            let _ = task.send(Said::Want(request.id));
            drop(watched);
            // Nobody sees a new question, so it gets a no.
            session.tab = session.agent.open_tab(None).await.unwrap();
            session.agent.navigate(&session.tab, PICKER).await.unwrap();
            let quiet = tokio::time::timeout(Duration::from_millis(200), session.events.recv());
            assert!(quiet.await.is_err(), "nothing ended and nothing asks");

            // The person comes back while it still runs.
            let watched = WatchedFiles::again(&task).expect("the download keeps it");
            let picker = session.asks(PICKER).await;
            let _ = task.send(Said::Answer(picker.id, AppAnswer::Refuse));
            drop(watched);
            let _ = task.send(Said::Answer(request.id, save("/tmp/example.txt")));
            assert_eq!(session.event().await, FileEvent::Saved(request.id, true));
            runs.await.unwrap();
        });
    }
}
