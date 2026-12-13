//! Personal tabs never receive a workspace token. Only this window has
//! the sender for its Chromium process and the input channel for its view.
use super::*;
use clast_browser_view::personal::{Personal, TabId, TabInfo};

pub(super) enum Request {
    Open,
    Show(WatchStart),
    Navigate(Action),
    Close(Tab),
}

pub(super) enum Reply {
    Opened(Tab),
    Closed(Tab),
    Failed(String),
    Exited,
}

pub(super) fn start(dir: Option<PathBuf>, updates: mpsc::Sender<Update>) -> mpsc::Sender<Request> {
    let (tx, mut rx) = mpsc::channel(32);
    tokio::spawn(async move {
        let mut runtime = dir.map(Personal::new);
        let mut stream: Option<(Tab, Stream)> = None;
        while let Some(request) = rx.recv().await {
            let Some(browser) = runtime.as_mut() else {
                let _ = updates
                    .send(Update::Personal(Reply::Failed(
                        "Chromium needs a local profile directory.".into(),
                    )))
                    .await;
                continue;
            };
            if browser.exited() {
                stream = None;
                browser.shutdown().await;
                let _ = updates.send(Update::Personal(Reply::Exited)).await;
                if !matches!(request, Request::Open) {
                    continue;
                }
            }
            let result = match request {
                Request::Open => browser
                    .open()
                    .await
                    .map(|id| Some(Reply::Opened(Tab(id.0)))),
                Request::Close(tab) => {
                    if stream.as_ref().is_some_and(|(active, _)| active == &tab) {
                        stream = None;
                    }
                    browser
                        .close(&TabId(tab.0.clone()))
                        .await
                        .map(|()| Some(Reply::Closed(tab)))
                }
                Request::Show(start) => {
                    if let Some(context) = browser.context() {
                        stream = Some((
                            start.tab.clone(),
                            Stream::personal(context.clone(), start, updates.clone()),
                        ));
                    } else {
                        let _ = updates.send(Update::Personal(Reply::Exited)).await;
                    }
                    continue;
                }
                Request::Navigate(action) => {
                    let Some(context) = browser.context() else {
                        continue;
                    };
                    match action {
                        Action::Submit(tab, url) => context.navigate(&TabId(tab.0), &url).await,
                        Action::Back(tab) => context.back(&TabId(tab.0)).await,
                        Action::Forward(tab) => context.forward(&TabId(tab.0)).await,
                        Action::Reload(tab) => context.reload(&TabId(tab.0)).await,
                        _ => unreachable!("only personal navigation reaches this channel"),
                    }
                    .map(|()| None)
                    .map_err(|e| e.to_string())
                }
            };
            if let Some(reply) = result.unwrap_or_else(|e| Some(Reply::Failed(e)))
                && updates.send(Update::Personal(reply)).await.is_err()
            {
                break;
            }
        }
        drop(stream);
        if let Some(browser) = runtime.as_mut() {
            browser.shutdown().await;
        }
    });
    tx
}

pub(super) struct Page {
    pub(super) tab: Tab,
    pub(super) info: Option<TabInfo>,
}

impl Page {
    fn new(tab: Tab) -> Self {
        Self { tab, info: None }
    }
}

pub(super) struct Ui {
    pub(super) tabs: Vec<Page>,
    pub(super) address: Entity<InputState>,
    pub(super) opening: bool,
    _events: gpui::Subscription,
}

impl Ui {
    pub(super) fn new(window: &mut Window, cx: &mut Context<Shell>) -> Self {
        let address = cx.new(|cx| InputState::new(window, cx).placeholder("Enter a URL"));
        let events = cx.subscribe_in(&address, window, |shell, _, event, window, cx| {
            if matches!(
                event,
                InputEvent::PressEnter {
                    shift: false,
                    secondary: false
                }
            ) {
                shell.submit_personal(window, cx);
            }
        });
        Self {
            tabs: vec![],
            address,
            opening: false,
            _events: events,
        }
    }
}

impl Shell {
    pub(super) fn personal_tab(&self) -> Option<&Tab> {
        self.watching
            .as_ref()
            .filter(|w| w.personal)
            .map(|w| &w.tab)
    }

    pub(super) fn open_personal(&mut self, cx: &mut Context<Self>) {
        if !self.personal.opening && self.send(Command::Personal(Request::Open), cx) {
            self.personal.opening = true;
        }
    }

    pub(super) fn close_personal(&mut self, tab: Tab, cx: &mut Context<Self>) {
        self.send(Command::Personal(Request::Close(tab)), cx);
    }

    pub(super) fn select_personal(
        &mut self,
        tab: Tab,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(page) = self.personal.tabs.iter().find(|p| p.tab == tab) else {
            return;
        };
        let url = page
            .info
            .as_ref()
            .map_or("", |info| visible_url(info))
            .to_owned();
        if self.personal_tab() == Some(&tab) {
            return;
        }
        let (watch, start) = Watching::personal(tab);
        if !self.send(Command::Personal(Request::Show(start)), cx) {
            return;
        }
        self.stop_watching(cx);
        self.dismiss_address_suggestions(cx);
        self.history = None;
        self.settings = None;
        self.notes.visible = false;
        self.show_activity(false, cx);
        self.watching = Some(watch);
        self.personal
            .address
            .update(cx, |field, cx| field.set_value(url.clone(), window, cx));
        self.page_should_have_focus = false;
        self.focus_page_on_mount = false;
        focus_chrome(window);
        self.focus.focus(window, cx);
        if url.is_empty() {
            self.focus_address(window, cx);
        }
        cx.notify();
    }

    fn submit_personal(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(tab) = self.personal_tab().cloned() else {
            return;
        };
        let Some(text) = self
            .personal
            .address
            .update(cx, |state, cx| submitted_address(state, window, cx))
        else {
            return;
        };
        match submission_url(&text, &search_engine(self.preferences.as_deref())) {
            Ok(url) => {
                if self.send(
                    Command::Personal(Request::Navigate(Action::Submit(tab, url))),
                    cx,
                ) {
                    self.focus.focus(window, cx);
                }
            }
            Err(error) => {
                self.error = Some(error.to_string());
                cx.notify();
            }
        }
    }

    pub(super) fn personal_reply(
        &mut self,
        reply: Reply,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match reply {
            Reply::Opened(tab) => {
                self.personal.opening = false;
                self.personal.tabs.push(Page::new(tab.clone()));
                self.select_personal(tab, window, cx);
            }
            Reply::Closed(tab) => {
                self.personal.tabs.retain(|p| p.tab != tab);
                if self.personal_tab() == Some(&tab) {
                    self.stop_watching(cx);
                    if let Some(page) = self.personal.tabs.last() {
                        self.select_personal(page.tab.clone(), window, cx);
                    }
                }
            }
            Reply::Failed(error) => {
                self.personal.opening = false;
                self.error = Some(format!("Chromium: {error}"));
            }
            Reply::Exited => {
                self.personal.tabs.clear();
                if self.personal_tab().is_some() {
                    self.stop_watching(cx);
                }
                self.error = Some("Chromium stopped. Open a new Chromium tab to try again.".into());
            }
        }
        cx.notify();
    }

    pub(super) fn personal_page(
        &mut self,
        slot: &Arc<FrameSlot>,
        info: TabInfo,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(watch) = self
            .watching
            .as_ref()
            .filter(|w| w.personal && Arc::ptr_eq(&w.slot, slot))
        else {
            return;
        };
        let Some(page) = self.personal.tabs.iter_mut().find(|p| p.tab == watch.tab) else {
            return;
        };
        if page.info.as_ref().is_none_or(|old| old.url != info.url) {
            self.personal.address.update(cx, |field, cx| {
                if !field.focus_handle(cx).is_focused(window) {
                    field.set_value(visible_url(&info).to_owned(), window, cx);
                }
            });
        }
        page.info = Some(info);
        cx.notify();
    }
}

fn visible_url(info: &TabInfo) -> &str {
    if info.url == "about:blank" {
        ""
    } else {
        &info.url
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn failed_start_keeps_existing_data_and_allows_another_attempt() {
        let state = tempfile::tempdir().unwrap();
        let profile = state.path().join("personal-chromium");
        std::fs::write(&profile, b"existing data").unwrap();
        let (updates, mut rx) = mpsc::channel(8);
        let tx = start(Some(state.path().to_owned()), updates);
        tx.send(Request::Open).await.unwrap();
        assert!(matches!(
            rx.recv().await,
            Some(Update::Personal(Reply::Failed(_)))
        ));
        assert_eq!(std::fs::read(&profile).unwrap(), b"existing data");
        std::fs::rename(&profile, state.path().join("original")).unwrap();
        tx.send(Request::Open).await.unwrap();
        let Some(Update::Personal(Reply::Opened(tab))) = rx.recv().await else {
            panic!("failed to recover")
        };
        tx.send(Request::Close(tab)).await.unwrap();
        assert!(matches!(
            rx.recv().await,
            Some(Update::Personal(Reply::Closed(_)))
        ));
    }

    #[tokio::test]
    async fn personal_page_accepts_composition_paste_scroll_and_history_navigation() {
        use super::super::watch::DriveCommand;
        use clast_browser_sdk::DriveInput;
        let state = tempfile::tempdir().unwrap();
        let (updates, mut rx) = mpsc::channel(32);
        let tx = start(Some(state.path().to_owned()), updates);
        tx.send(Request::Open).await.unwrap();
        let Some(Update::Personal(Reply::Opened(tab))) = rx.recv().await else {
            panic!("open failed")
        };
        let (watch, start) = Watching::personal(tab.clone());
        // Back must not replay the scroll event used as the wheel receipt.
        let page = "data:text/html,<title>form</title><script>history.scrollRestoration='manual'</script><body style='height:3000px' onscroll='document.title=\"scrolled\"'><input style='position:fixed;inset:0;width:100%;height:100%' oninput='document.title=this.value'>";
        tx.send(Request::Navigate(Action::Submit(tab.clone(), page.into())))
            .await
            .unwrap();
        tx.send(Request::Show(start)).await.unwrap();
        async fn title(rx: &mut mpsc::Receiver<Update>, want: &str) {
            let mut observed = vec![];
            tokio::time::timeout(Duration::from_secs(10), async {
                loop {
                    match rx.recv().await.unwrap() {
                        Update::PersonalPage(_, info) if info.title == want => return,
                        Update::PersonalPage(_, info) => observed.push(info.title),
                        Update::Personal(Reply::Failed(e))
                        | Update::Watch(_, WatchUpdate::DriveFailed(e) | WatchUpdate::Ended(e)) => {
                            panic!("{e}")
                        }
                        _ => {}
                    }
                }
            })
            .await
            .unwrap_or_else(|_| panic!("missing title {want}, observed {observed:?}"));
        }
        title(&mut rx, "form").await;
        let input = |event| watch.drive.send(DriveCommand::Input(event)).unwrap();
        input(DriveInput::Click {
            x: 40.,
            y: 40.,
            count: 1,
        });
        input(DriveInput::Compose {
            text: "a".into(),
            selection: None,
        });
        title(&mut rx, "a").await;
        input(DriveInput::Text { text: "ä".into() });
        title(&mut rx, "ä").await;
        watch
            .drive
            .send(DriveCommand::Paste(Some("bc".into())))
            .unwrap();
        title(&mut rx, "äbc").await;
        input(DriveInput::Wheel {
            x: 40.,
            y: 40.,
            delta_x: 0.,
            delta_y: 120.,
        });
        title(&mut rx, "scrolled").await;
        for (action, expected) in [
            (
                Action::Submit(tab.clone(), "data:text/html,<script>document.title=performance.getEntriesByType('navigation')[0].type==='reload'?'reloaded':'second'</script>".into()),
                "second",
            ),
            (Action::Back(tab.clone()), "form"),
            (Action::Forward(tab.clone()), "second"),
            (Action::Reload(tab.clone()), "reloaded"),
        ] {
            tx.send(Request::Navigate(action)).await.unwrap();
            title(&mut rx, expected).await;
        }
        drop(watch);
        tx.send(Request::Close(tab)).await.unwrap();
        while !matches!(rx.recv().await.unwrap(), Update::Personal(Reply::Closed(_))) {}
    }

    #[gpui::test]
    fn personal_navigation_never_uses_the_webkit_workspace(cx: &mut gpui::TestAppContext) {
        cx.update(gpui_component::init);
        let (actions, mut commands) = mpsc::channel(8);
        let window = cx.add_window(move |window, cx| {
            let (_, updates) = mpsc::channel(1);
            Shell::new(window, cx, actions, updates, None)
        });
        window.update(cx, |shell, window, cx| {
            shell.connected = true;
            let tab = Tab("t1".into());
            shell.frame.opened(tab.clone());
            shell.personal.tabs.push(Page::new(tab.clone()));
            shell.select_personal(tab.clone(), window, cx);
            assert!(shell.driving());
            assert!(shell.own_page().is_none());
            assert!(matches!(commands.try_recv(), Ok(Command::Personal(Request::Show(_)))));
            shell.personal.address.update(cx, |field, cx| {
                field.set_value("https://example.org/", window, cx);
            });
            shell.submit_personal(window, cx);
            assert!(matches!(commands.try_recv(), Ok(Command::Personal(Request::Navigate(Action::Submit(id, url)))) if id == tab && url == "https://example.org/"));
            shell.send(Action::Select(tab.clone()), cx);
            assert!(shell.personal_tab().is_none());
            assert!(matches!(commands.try_recv(), Ok(Command::Browser(Action::Select(id))) if id == tab));
            shell.submit_personal(window, cx);
            assert!(commands.try_recv().is_err());
        }).unwrap();
    }
}
