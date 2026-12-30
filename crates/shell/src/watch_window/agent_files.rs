//! What the tabs of a watched agent session want to save and to read. The
//! window answers for the session while the person watches it. A download they
//! said yes to goes on after that, and the next agent's tab they see tells how
//! it went.

use std::collections::HashSet;

use clast_browser_sdk::{AppHost, Endpoint, Error, Tab};
use gpui::{App, Context, Entity, Global, Window, div, prelude::*};
use tokio::sync::mpsc;
use tokio::time::timeout;

use super::WatchWindow;
use super::files::{ATTACH_AGAIN, ATTACHED_WITHIN, Answer, Answered, Files, News, follow};

/// Answers for the pages of `session` for as long as `answers` is open. Then
/// it follows the downloads that still run to their end. `made` is when the
/// session was made, if known.
async fn watch(
    endpoint: Endpoint,
    session: String,
    mut made: Option<u64>,
    mut answers: mpsc::UnboundedReceiver<Answer>,
    tell: impl Fn(News),
) {
    let mut approved = HashSet::new();
    loop {
        match attach(&endpoint, &session, &mut made).await {
            Ok(Some(app)) => {
                if !follow(app, &mut answers, &mut approved, &tell).await {
                    return;
                }
                tell(News::Lost);
            }
            // The session ended, or its engine asks no app.
            Ok(None) => return,
            Err(error) if error.code().is_some() => return,
            Err(_) => {}
        }
        tokio::time::sleep(ATTACH_AGAIN).await;
        // A service that starts again counts its questions anew.
        while answers.try_recv().is_ok() {}
        if answers.is_closed() {
            return;
        }
    }
}

/// `None` if the session is gone. A service that starts again can give its id
/// to another one, which the person does not watch.
async fn attach(
    endpoint: &Endpoint,
    session: &str,
    made: &mut Option<u64>,
) -> Result<Option<AppHost>, Error> {
    let attached = async {
        let mut owner = endpoint.for_person().await?;
        let sessions = owner.browser().list_sessions().await?;
        let Some(found) = sessions.iter().find(|open| open.id == session) else {
            return Ok(None);
        };
        if *made.get_or_insert(found.created_ms) != found.created_ms {
            return Ok(None);
        }
        AppHost::attach(owner, Some(session)).await.map(Some)
    };
    let attached = timeout(ATTACHED_WITHIN, attached).await;
    attached.unwrap_or_else(|_| Err(Error::Protocol("the service does not answer".into())))
}

/// What sessions the person stopped watching still have to tell.
#[derive(Default)]
struct Left(Vec<Entity<Files>>);

impl Global for Left {}

fn left(cx: &mut App) -> Vec<Entity<Files>> {
    let mut left = std::mem::take(&mut cx.default_global::<Left>().0);
    left.retain(|files| !files.read(cx).is_empty());
    cx.set_global(Left(left.clone()));
    left
}

impl WatchWindow {
    /// Answers for the watched session from now on, unless the watch ended.
    pub(super) fn start_files(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.link.own.is_some() {
            return;
        }
        self.files = left(cx);
        let endpoint = self.link.here().filter(|_| self.ended.is_none());
        if let Some(endpoint) = endpoint.cloned() {
            let (answers, answered) = mpsc::unbounded_channel();
            let (tell, mut news) = mpsc::unbounded_channel();
            let (session, made) = (self.link.session.clone(), self.link.created_ms);
            let tell = move |news| drop(tell.send(news));
            (self.link.tasks).spawn(watch(endpoint, session, made, answered, tell));
            let files = cx.new(|cx| {
                cx.spawn(async move |files, cx| {
                    while let Some(news) = news.recv().await {
                        let heard = files.update(cx, |files: &mut Files, cx| files.hear(news, cx));
                        if heard.is_err() {
                            break;
                        }
                    }
                })
                .detach();
                let mut files = Files::new(clast_browser_os::files::downloads_folder(), cx);
                files.answer_to(answers);
                files
            });
            self.files.insert(0, files);
        }
        self.files_events.clear();
        for files in &self.files {
            self.files_events.extend([
                cx.observe(files, |view, _, cx| {
                    view.show_files(cx);
                    cx.notify();
                }),
                cx.subscribe_in(files, window, |view, files, _: &Answered, window, cx| {
                    let given = files.update(cx, |files, cx| files.give_back(window, cx));
                    if !given && !view.notes.has_keys(window, cx) {
                        view.focus.focus(window, cx);
                    }
                }),
            ]);
        }
        self.show_files(cx);
    }

    /// The watched session's, which know the tab on show.
    fn session_files(&self) -> Option<&Entity<Files>> {
        let watches = self.link.here().is_some() && self.ended.is_none();
        self.files.first().filter(|_| watches)
    }

    /// Those with a card to show, the watched session's first.
    fn front_files(&self, cx: &App) -> Option<&Entity<Files>> {
        self.files.iter().find(|files| files.read(cx).has_card())
    }

    /// Tells them what the person sees.
    pub(super) fn show_files(&self, cx: &mut App) {
        let front = self.front_files(cx).cloned();
        for files in &self.files {
            let watched = self.session_files() == Some(files);
            files.update(cx, |files, cx| match watched {
                true => {
                    files.drives(self.control.driving);
                    files.show(Some(self.tab.clone()), cx);
                }
                false if front.as_ref().is_some_and(|front| *front == cx.entity()) => {
                    files.show(None, cx);
                }
                false => files.leave(),
            });
        }
    }

    /// Whether the tab has a question about a file that waits for the person.
    pub(super) fn asks_for_files(&self, tab: &str, cx: &App) -> bool {
        let files = self.session_files();
        files.is_some_and(|files| files.read(cx).asks(&Tab(tab.to_owned())))
    }

    pub(super) fn files_card(&self, cx: &App) -> Option<Entity<Files>> {
        self.front_files(cx).cloned()
    }

    /// The card where the page is too low for its buttons: over the notices
    /// and the page, which stays where it is.
    pub(super) fn low_files_card(&self, window: &Window, cx: &App) -> Option<impl IntoElement> {
        let card = self.files_card(cx).filter(|_| self.is_low(window))?;
        Some(div().absolute().inset_0().child(card))
    }

    /// The person does not watch the session any more.
    pub(super) fn stop_files(&mut self, cx: &mut Context<Self>) {
        let watched = self.session_files().cloned();
        for files in std::mem::take(&mut self.files) {
            files.update(cx, |files, _| files.leave());
        }
        if let Some(files) = watched {
            files.update(cx, Files::stop);
            cx.default_global::<Left>().0.push(files);
        }
    }
}

#[cfg(all(test, unix))]
mod session_tests {
    use std::time::Duration;

    use clast_browser_engine_fake::FakeEngine;
    use clast_browser_sdk::{AppAnswer, AppWant, Client, FileOutcome, Notice, SecretValue, Tab};
    use clast_browser_service::Service;
    use tokio::net::{UnixListener, UnixStream};
    use tokio::sync::{broadcast, mpsc::UnboundedReceiver, mpsc::UnboundedSender};
    use tokio::task::JoinHandle;

    use super::*;

    const PICKER: &str = "http://fixture.test/file-picker";
    const DOWNLOAD: &str = "http://fixture.test/download";
    /// Runs for half a second after the answer.
    const SLOW: &str = "http://fixture.test/slow-download";
    /// Enough for a busy machine.
    const WAIT: Duration = Duration::from_secs(20);

    /// A session with an agent's tab.
    struct Session {
        endpoint: Endpoint,
        id: String,
        agent: Client,
        tab: Tab,
        _dir: tempfile::TempDir,
    }

    /// The window's side of [`watch`].
    struct Watching {
        answers: UnboundedSender<Answer>,
        news: UnboundedReceiver<News>,
        runs: JoinHandle<()>,
    }

    impl Watching {
        async fn news(&mut self) -> News {
            let news = timeout(WAIT, self.news.recv()).await;
            news.expect("no news").expect("it does not answer any more")
        }

        async fn asked(&mut self) -> (u64, AppWant, bool) {
            match self.news().await {
                News::Asked {
                    request,
                    want,
                    by_person,
                    ..
                } => (request, want, by_person),
                other => panic!("expected a question, got {other:?}"),
            }
        }

        async fn done(&mut self) -> (u64, bool) {
            loop {
                match self.news().await {
                    News::Done { request, ok } => return (request, ok),
                    News::Ended { .. } => {}
                    other => panic!("expected an end, got {other:?}"),
                }
            }
        }
    }

    impl Session {
        async fn new() -> Self {
            let dir = tempfile::tempdir().unwrap();
            let endpoint = Endpoint {
                socket: dir.path().join("browser.sock"),
                state_dir: Some(dir.path().to_owned()),
                token: None,
                host_token: None,
            };
            let (service, owner) = Service::new(FakeEngine, dir.path().join("files"));
            std::fs::write(dir.path().join("owner-token"), owner).unwrap();
            tokio::spawn(service.serve(UnixListener::bind(&endpoint.socket).unwrap()));
            let mut owner = endpoint.for_person().await.unwrap();
            let grant = owner.create_workspace().await.unwrap();
            let agent = Client::connect(&endpoint.socket, &grant.token).await;
            let mut agent = agent.unwrap();
            let tab = agent.open_tab(None).await.unwrap();
            Self {
                endpoint,
                id: grant.workspace,
                agent,
                tab,
                _dir: dir,
            }
        }

        fn start(&self, endpoint: &Endpoint, made: Option<u64>) -> Watching {
            let (answers, answered) = mpsc::unbounded_channel();
            let (tell, news) = mpsc::unbounded_channel();
            let tell = move |news| drop(tell.send(news));
            let watched = watch(endpoint.clone(), self.id.clone(), made, answered, tell);
            Watching {
                answers,
                news,
                runs: tokio::spawn(watched),
            }
        }

        /// Watches and waits until the window answers.
        async fn watch(&mut self, endpoint: &Endpoint) -> Watching {
            let mut watching = self.start(endpoint, None);
            let request = self.until_asked(&mut watching).await;
            watching.answers.send((request, AppAnswer::Refuse)).unwrap();
            assert!(matches!(watching.news().await, News::Ended { .. }));
            self.hears(FileOutcome::Refused).await;
            watching
        }

        /// Loads the page that asks until its question comes to `watching`.
        /// With nobody there, or only a window that goes, the agent hears so.
        async fn until_asked(&mut self, watching: &mut Watching) -> u64 {
            let asked = async {
                loop {
                    self.go(PICKER).await;
                    while self.heard().is_none() {
                        if let Ok(News::Asked { request, .. }) = watching.news.try_recv() {
                            return request;
                        }
                        tokio::time::sleep(Duration::from_millis(10)).await;
                        self.agent.tab_info(&self.tab).await.unwrap();
                    }
                }
            };
            timeout(WAIT, asked).await.expect("nobody answers")
        }

        async fn go(&mut self, page: &str) {
            self.agent.navigate(&self.tab, page).await.unwrap();
        }

        fn heard(&mut self) -> Option<FileOutcome> {
            match self.agent.take_notice() {
                Some(Notice::FileActivity { outcome, .. }) => Some(outcome),
                _ => None,
            }
        }

        async fn hears(&mut self, outcome: FileOutcome) {
            timeout(WAIT, async {
                while self.heard() != Some(outcome) {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                    self.agent.tab_info(&self.tab).await.unwrap();
                }
            })
            .await
            .expect("the agent hears nothing");
        }
    }

    fn save(name: &str) -> AppAnswer {
        AppAnswer::Save {
            path: SecretValue(format!("/tmp/{name}")),
            replace: false,
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn the_window_answers_for_a_session_until_it_stops_watching() {
        let mut session = Session::new().await;
        let mut watching = session.watch(&session.endpoint.clone()).await;
        session.go(DOWNLOAD).await;
        let (request, want, by_person) = watching.asked().await;
        assert!(matches!(want, AppWant::Download { .. }));
        assert!(!by_person, "the agent has the tab");
        watching.answers.send((request, save("a.txt"))).unwrap();
        assert_eq!(watching.done().await, (request, true));
        session.hears(FileOutcome::Finished).await;

        session.go(PICKER).await;
        let (_, want, _) = watching.asked().await;
        assert_eq!(want, AppWant::Files { multiple: false });

        // The question is open when they stop.
        drop(watching.answers);
        timeout(WAIT, watching.runs).await.unwrap().unwrap();
        session.hears(FileOutcome::Refused).await;
        session.go(PICKER).await;
        session.hears(FileOutcome::NoApp).await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_download_goes_on_and_new_questions_are_for_the_next_watch() {
        let mut session = Session::new().await;
        let mut watching = session.watch(&session.endpoint.clone()).await;
        session.go(SLOW).await;
        let (request, ..) = watching.asked().await;
        watching.answers.send((request, save("slow.txt"))).unwrap();
        drop(watching.answers);
        // It has its answer: another page in its tab does not end it now.
        let end = timeout(WAIT, watching.news.recv()).await.unwrap();
        assert!(matches!(end, Some(News::Ended { .. })), "{end:?}");
        let mut again = session.watch(&session.endpoint.clone()).await;
        let mut ends = Vec::new();
        while let Some(news) = timeout(WAIT, watching.news.recv()).await.unwrap() {
            match news {
                News::Done { request, ok } => ends.push((request, ok)),
                News::Ended { .. } => {}
                other => panic!("{other:?}"),
            }
        }
        assert_eq!(ends, [(request, true)]);

        // The service tells every app, but the second window saved nothing: the
        // next it hears is a question.
        session.go(PICKER).await;
        again.asked().await;
        assert!(!again.runs.is_finished());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_lost_connection_comes_back_only_to_a_watched_session() {
        for watches in [true, false] {
            let mut session = Session::new().await;
            let service = session.endpoint.socket.clone();
            let mut endpoint = session.endpoint.clone();
            endpoint.socket = service.with_extension("relay");
            let listener = UnixListener::bind(&endpoint.socket).unwrap();
            let (cut, _) = broadcast::channel::<()>(1);
            let connections = cut.clone();
            tokio::spawn(async move {
                while let Ok((mut from, _)) = listener.accept().await {
                    let mut to = UnixStream::connect(&service).await.unwrap();
                    let mut cut = connections.subscribe();
                    tokio::spawn(async move {
                        tokio::select! {
                            _ = tokio::io::copy_bidirectional(&mut from, &mut to) => {}
                            _ = cut.recv() => {}
                        }
                    });
                }
            });
            let mut watching = session.watch(&endpoint).await;
            session.go(SLOW).await;
            let (request, ..) = watching.asked().await;
            watching.answers.send((request, save("slow.txt"))).unwrap();
            assert!(matches!(watching.news().await, News::Ended { .. }));
            if !watches {
                // The person stopped.
                watching.answers = mpsc::unbounded_channel().0;
            }
            cut.send(()).unwrap();
            // On a busy machine the download can end before the cut.
            let lost =
                async { while watching.news.recv().await.is_some_and(|n| n != News::Lost) {} };
            timeout(WAIT, lost).await.expect("it noticed nothing");
            if watches {
                session.until_asked(&mut watching).await;
            } else {
                timeout(WAIT, watching.runs)
                    .await
                    .expect("it came back")
                    .unwrap();
            }
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_new_connection_hears_how_an_earlier_yes_went_after_the_person_stopped() {
        let mut session = Session::new().await;
        let mut watching = session.watch(&session.endpoint.clone()).await;
        session.go(SLOW).await;
        let (request, ..) = watching.asked().await;
        let app = attach(&session.endpoint, &session.id, &mut None).await;
        let app = app.unwrap().unwrap();
        watching.answers.send((request, save("slow.txt"))).unwrap();

        let (_, mut stopped) = mpsc::unbounded_channel();
        let (tell, mut news) = mpsc::unbounded_channel();
        let tell = |news| drop(tell.send(news));
        let mut approved = HashSet::from([request]);
        let followed = follow(app, &mut stopped, &mut approved, &tell);
        assert!(!timeout(WAIT, followed).await.expect("it waits on"));
        let told = std::iter::from_fn(|| news.try_recv().ok());
        assert_eq!(told.last(), Some(News::Done { request, ok: true }));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn another_session_with_the_same_id_gets_no_answers() {
        let mut session = Session::new().await;
        let watching = session.start(&session.endpoint, Some(1));
        timeout(WAIT, watching.runs).await.unwrap().unwrap();
        session.go(PICKER).await;
        session.hears(FileOutcome::NoApp).await;
        drop(watching.answers);
    }
}

#[cfg(test)]
mod window_tests {
    use std::time::Duration;

    use clast_browser_sdk::{AppAnswer, AppWant, Tab};
    use gpui::{Modifiers, TestAppContext, VisualTestContext, px, size};

    use super::super::leave::Target;
    use super::super::session_tabs::SessionTab;
    use super::super::tests::{beside, empty_page, frame, watching};
    use super::super::{Control, Frame, Link};
    use super::*;
    use crate::ui::theme;

    fn asks(request: u64, tab: &str, want: AppWant, by_person: bool) -> News {
        News::Asked {
            request,
            tab: Tab(tab.into()),
            origin: "https://shop.example".into(),
            want,
            by_person,
        }
    }

    fn download(request: u64) -> News {
        let (url, filename) = ("blob:".into(), "report.pdf".into());
        asks(request, "t1", AppWant::Download { url, filename }, false)
    }

    /// The files of the watched session, with its answers going to the test.
    fn session(
        view: &Entity<WatchWindow>,
        cx: &mut VisualTestContext,
    ) -> (Entity<Files>, mpsc::UnboundedReceiver<Answer>) {
        let (answers, answered) = mpsc::unbounded_channel();
        let files = view.read_with(cx, |view, _| view.session_files().unwrap().clone());
        files.update(cx, |files, _| files.answer_to(answers));
        (files, answered)
    }

    fn hear(files: &Entity<Files>, news: News, cx: &mut VisualTestContext) {
        files.update(cx, |files, cx| files.hear(news, cx));
        cx.run_until_parked();
    }

    #[gpui::test]
    fn the_card_asks_over_an_agents_page_and_over_the_notes(cx: &mut TestAppContext) {
        let image = empty_page(cx);
        let (view, cx) = watching(cx);
        view.update(cx, |view, _| {
            view.frame = Some(Frame {
                image,
                css: [1280., 720.],
                revision: 0,
                url: String::new(),
            });
        });
        let (files, mut answered) = session(&view, cx);
        hear(&files, download(1), cx);
        for notes in [false, true] {
            view.update(cx, |view, cx| {
                view.notes.shown = notes;
                cx.notify();
            });
            for percent in crate::INTERFACE_SIZES {
                cx.update(|_, cx| theme::set_interface_size(percent, cx));
                for (width, height) in [(420., 260.), (960., 650.)] {
                    cx.simulate_resize(size(px(width), px(height)));
                    cx.run_until_parked();
                    let card = cx.debug_bounds("file-card").expect("the question");
                    let at = format!("{percent}% {width} notes {notes}: {card:?}");
                    for part in ["file-save", "file-keys"] {
                        let part = cx.debug_bounds(part).unwrap();
                        assert!(card.contains(&part.origin), "{at} {part:?}");
                        assert!(card.contains(&part.bottom_right()), "{at} {part:?}");
                    }
                    // The lowest page has no line for the key alone.
                    let says = cx.debug_bounds("file-text").unwrap();
                    let keys = cx.debug_bounds("file-keys").unwrap();
                    let beside = keys.top() <= says.top();
                    assert_eq!(
                        beside,
                        percent == 150 && width == 420. && !notes,
                        "{at} {keys:?}"
                    );
                    assert!(
                        card.right() <= px(width) && card.bottom() <= px(height),
                        "{at}"
                    );
                }
            }
        }
        view.update(cx, |view, cx| {
            view.notes.shown = false;
            cx.notify();
        });
        cx.run_until_parked();
        cx.executor().advance_clock(Duration::from_secs(1));
        let no = cx.debug_bounds("file-no").unwrap().center();
        cx.simulate_click(no, Modifiers::none());
        assert_eq!(answered.try_recv(), Ok((1, AppAnswer::Refuse)));
        assert!(cx.debug_bounds("file-card").is_none());
        assert!(view.update_in(cx, |view, window, _| view.focus.is_focused(window)));
    }

    #[gpui::test]
    fn no_dialog_opens_for_an_agents_click_or_another_tab(cx: &mut TestAppContext) {
        let (view, cx) = watching(cx);
        let (files, _answered) = session(&view, cx);
        let sessions = serde_json::from_value(serde_json::json!([{
            "id": "w1", "created_ms": 0, "agents": 1, "tabs": 2, "provenance": "explicit",
            "state": "active", "engine": "chromium", "mode": "headless", "open_tabs": ["t1", "t2"],
        }]))
        .unwrap();
        frame(cx).update(cx, |browser, cx| browser.list(sessions, cx));
        let tab = |id: &str| SessionTab {
            id: id.into(),
            label: id.into(),
        };
        view.update(cx, |view, cx| {
            view.tabs = Some(vec![tab("t1"), tab("t2")]);
            cx.notify();
        });
        cx.update(|_, cx| theme::set_interface_size(100, cx));
        cx.simulate_resize(size(px(960.), px(650.)));
        assert!(cx.debug_bounds("watched-tab").is_some());
        assert!(cx.debug_bounds("asks-mark").is_none());
        let field = AppWant::Files { multiple: false };
        hear(&files, asks(1, "t1", field.clone(), false), cx);
        // The person has the tab in another window.
        hear(&files, asks(4, "t1", field.clone(), true), cx);
        view.update_in(cx, |view, window, cx| {
            let mut control = Control::default();
            control.driving = true;
            view.control_changed(control, window, cx);
        });
        hear(&files, asks(2, "t2", field.clone(), true), cx);
        assert!(!cx.did_prompt_for_paths());
        view.read_with(cx, |view, cx| {
            assert!(view.asks_for_files("t2", cx) && !view.asks_for_files("t3", cx));
        });
        assert!(cx.debug_bounds("asks-mark").is_some());
        hear(&files, asks(3, "t1", field, true), cx);
        assert!(cx.did_prompt_for_paths());
    }

    #[gpui::test]
    fn an_ended_watch_asks_nothing_until_the_person_watches_again(cx: &mut TestAppContext) {
        let (view, cx) = watching(cx);
        let (files, mut answered) = session(&view, cx);
        files.update(cx, |files, cx| {
            files.pretend_saving(1, "/tmp/a.pdf".into(), cx)
        });
        answered.try_recv().unwrap();
        hear(&files, download(2), cx);
        view.update_in(cx, |view, window, cx| {
            view.end("The tab closed.".into(), window, cx);
            assert_eq!(view.session_files(), None);
            assert_eq!(view.front_files(cx), Some(&files), "it still runs");
        });
        assert!(answered.is_closed() && answered.try_recv().is_err());
        assert_eq!(
            files.read_with(cx, |files, _| files.line()),
            "Downloading “a.pdf”…"
        );
        let next = view.read_with(cx, |view, _| beside(view, "t2"));
        frame(cx).update_in(cx, |browser, window, cx| browser.go_to(next, window, cx));
        let (again, _answered) = session(&view, cx);
        assert_ne!(again, files);
        hear(&again, download(3), cx);
        view.read_with(cx, |view, cx| {
            assert_eq!(view.front_files(cx), Some(&again))
        });
    }

    #[gpui::test]
    fn the_next_agents_tab_tells_how_a_download_went(cx: &mut TestAppContext) {
        let (view, cx) = watching(cx);
        let (files, mut answered) = session(&view, cx);
        let folder = tempfile::tempdir().unwrap();
        files.update(cx, |files, cx| {
            files.pretend_saving(1, folder.path().join("a.pdf"), cx);
        });
        assert!(matches!(
            answered.try_recv(),
            Ok((1, AppAnswer::Save { .. }))
        ));
        hear(&files, download(2), cx);
        let link = view.read_with(cx, |view, _| Link {
            session: "w2".into(),
            ..view.link.clone()
        });
        let next = Target::Tab(link.into(), Tab("t1".into()));
        frame(cx).update_in(cx, |browser, window, cx| browser.go_to(next, window, cx));
        cx.run_until_parked();
        assert!(answered.try_recv().is_err(), "the question is for others");
        assert!(answered.is_closed(), "it asks nothing more");
        let next = frame(cx).read_with(cx, |browser, _| browser.agent().cloned());
        let next = next.unwrap();
        assert_ne!(next, view);
        let line = |cx: &mut VisualTestContext| {
            next.read_with(cx, |next, cx| {
                next.front_files(cx).map(|files| files.read(cx).line())
            })
        };
        assert_eq!(line(cx).as_deref(), Some("Downloading “a.pdf”…"));

        // This session's own question goes first.
        let (own, mut answered) = session(&next, cx);
        hear(&own, download(1), cx);
        assert_eq!(
            line(cx).as_deref(),
            Some("Save “report.pdf” from shop.example?")
        );
        hear(
            &files,
            News::Done {
                request: 1,
                ok: true,
            },
            cx,
        );
        cx.executor().advance_clock(Duration::from_secs(60));
        cx.run_until_parked();
        let no = cx.debug_bounds("file-no").unwrap().center();
        cx.simulate_click(no, Modifiers::none());
        assert_eq!(answered.try_recv(), Ok((1, AppAnswer::Refuse)));
        assert!(line(cx).unwrap().starts_with("“a.pdf” is in "));
        for _ in 0..12 {
            cx.executor().advance_clock(Duration::from_secs(1));
            cx.run_until_parked();
        }
        assert_eq!(line(cx), None, "the person had time to read it");
    }
}
