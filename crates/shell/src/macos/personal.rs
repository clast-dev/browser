//! The service reaches a personal tab only while the person shares it
//! ([`share`]). Only this window has the sender for its Chromium process and
//! the input channel for its view.
mod files;
pub(super) mod share;

use self::share::{Access, Command as ShareCommand, Relays, ShareReply, Shared};
use super::*;
use crate::{PERSONAL_COPIED, share_notice, share_text};
use clast_browser_sdk::settings::{File, Key};
use clast_browser_view::personal::{
    DOWNLOAD_STARTED, EngineError, FileAnswers, FileEvent, Personal, PersonalContext, TabId,
    TabInfo,
};

pub(super) fn prefers_chromium(dir: Option<&std::path::Path>) -> bool {
    dir.and_then(|dir| File::read(dir).ok())
        .is_some_and(|file| file.get(Key::PersonalEngine) == Some("chromium"))
}

pub(super) enum Request {
    Open,
    OpenUrl(String),
    Isolated(String),
    Show(WatchStart),
    Navigate(Action),
    Close(Tab),
    Share(Tab, ShareCommand),
}

pub(super) enum Reply {
    NavigationFailed(Tab, String),
    Opened(Tab),
    Destination(Tab, String),
    Isolated(Tab, String),
    Popup(Tab, bool),
    Closed(Tab),
    Failed(String),
    Exited,
    File(FileEvent, FileAnswers),
    Share(Tab, ShareReply),
    /// The workspace of the shared and annotated tabs, which is no session
    /// to list.
    Lent(String),
    /// The workspace of this id keeps the notes on the tab.
    Noted(Tab, String),
    /// The workspace of this id ended, and the notes in it.
    Unlent(String),
    /// What to say of a dialog the shown tab's agent has yet to answer.
    DialogWaits(Arc<FrameSlot>, Option<String>),
}

pub(super) fn start(
    dir: Option<PathBuf>,
    service: Option<Endpoint>,
    updates: mpsc::Sender<Update>,
) -> (mpsc::Sender<Request>, tokio::task::JoinHandle<()>) {
    let (tx, mut rx) = mpsc::channel(32);
    let task = tokio::spawn(async move {
        let mut runtime = dir.map(|dir| {
            let mut browser = Personal::new(dir);
            let files = browser.answer_files();
            (browser, files)
        });
        let mut stream: Option<(Tab, Stream)> = None;
        let mut relays = Relays::new(service, updates.clone());
        let mut loads = std::collections::HashMap::<String, tokio::task::JoinHandle<()>>::new();
        loop {
            let Some((browser, (answers, files))) = runtime.as_mut() else {
                if rx.recv().await.is_none() {
                    break;
                }
                let _ = updates
                    .send(Update::Personal(Reply::Failed(
                        "Chromium needs a local profile directory.".into(),
                    )))
                    .await;
                continue;
            };
            let request = tokio::select! {
                request = rx.recv() => {
                    let Some(request) = request else { break };
                    Some(request)
                }
                Some(event) = files.recv() => {
                    let over = matches!(event, FileEvent::Saved(..));
                    let event = Reply::File(event, answers.clone());
                    let _ = updates.send(Update::Personal(event)).await;
                    if over {
                        browser.end_unused().await;
                    }
                    continue;
                }
                () = browser.pages_changed() => if browser.exited() {
                    None
                } else {
                    let closed = sync(browser, &mut loads, &updates).await.unwrap_or_default();
                    if stream.as_ref().is_some_and(|(shown, _)| closed.contains(shown)) {
                        stream = None;
                    }
                    continue;
                }
            };
            if browser.exited() {
                stream = None;
                for (_, task) in loads.drain() {
                    task.abort();
                }
                relays.end().await;
                browser.shutdown().await;
                let _ = updates.send(Update::Personal(Reply::Exited)).await;
                if !matches!(
                    request,
                    Some(Request::Open | Request::OpenUrl(_) | Request::Isolated(_))
                ) {
                    continue;
                }
            }
            let Some(request) = request else { continue };
            let result = match request {
                Request::Isolated(url) => browser
                    .open_isolated()
                    .await
                    .map(|id| Some(Reply::Isolated(Tab(id.0), url))),
                Request::OpenUrl(url) => browser
                    .open()
                    .await
                    .map(|id| Some(Reply::Destination(Tab(id.0), url))),
                Request::Open => browser
                    .open()
                    .await
                    .map(|id| Some(Reply::Opened(Tab(id.0)))),
                Request::Close(tab) => {
                    if let Some(task) = loads.remove(&tab.0) {
                        task.abort();
                    }
                    if stream.as_ref().is_some_and(|(active, _)| active == &tab) {
                        stream = None;
                    }
                    browser
                        .close(&TabId(tab.0.clone()))
                        .await
                        .map(|()| Some(Reply::Closed(tab)))
                }
                Request::Show(start) => {
                    if let Some(context) = browser.context_for(&TabId(start.tab.0.clone())) {
                        stream = Some((
                            start.tab.clone(),
                            Stream::personal(context.clone(), start, updates.clone()),
                        ));
                    } else {
                        let _ = updates
                            .send(Update::Personal(Reply::Closed(start.tab)))
                            .await;
                    }
                    continue;
                }
                Request::Share(tab, command) => {
                    // A tab its page opened before the code is known then.
                    if matches!(command, ShareCommand::Copy { .. }) {
                        let Some(closed) = sync(browser, &mut loads, &updates).await else {
                            // One that is not known yet could end up in
                            // reach of the code.
                            let failed = "Chromium did not list its tabs. Try again.";
                            let failed = ShareReply::Failed(failed.into());
                            let failed = Reply::Share(tab, failed);
                            let _ = updates.send(Update::Personal(failed)).await;
                            continue;
                        };
                        if stream
                            .as_ref()
                            .is_some_and(|(shown, _)| closed.contains(shown))
                        {
                            stream = None;
                        }
                    }
                    let id = TabId(tab.0.clone());
                    if let Some(context) = browser.context_for(&id)
                        && !browser.is_isolated(&id)
                    {
                        relays.run(tab, command, context);
                    }
                    continue;
                }
                Request::Navigate(action) => {
                    let tab = match &action {
                        Action::Submit(tab, _)
                        | Action::Back(tab)
                        | Action::Forward(tab)
                        | Action::Reload(tab) => tab.clone(),
                        _ => unreachable!("only personal navigation reaches this channel"),
                    };
                    let Some(context) = browser.context_for(&TabId(tab.0.clone())) else {
                        continue;
                    };
                    if let Some(previous) = loads.remove(&tab.0) {
                        previous.abort();
                    }
                    let load = navigate(context.clone(), tab.clone(), action, updates.clone());
                    loads.insert(tab.0, tokio::spawn(load));
                    continue;
                }
            };
            if let Some(reply) = result.unwrap_or_else(|e| Some(Reply::Failed(e)))
                && updates.send(Update::Personal(reply)).await.is_err()
            {
                break;
            }
        }
        drop(stream);
        for task in loads.into_values() {
            task.abort();
        }
        relays.end().await;
        if let Some((browser, _)) = runtime.as_mut() {
            browser.shutdown().await;
        }
    });
    (tx, task)
}

/// Reads which tabs pages opened and closed, tells the window, and answers
/// the closed ones, or `None` if Chromium does not say.
async fn sync(
    browser: &mut Personal,
    loads: &mut std::collections::HashMap<String, tokio::task::JoinHandle<()>>,
    updates: &mpsc::Sender<Update>,
) -> Option<Vec<Tab>> {
    let (opened, closed) = match browser.sync_pages().await {
        Ok(changed) => changed,
        Err(error) => {
            let _ = updates.send(Update::Personal(Reply::Failed(error))).await;
            return None;
        }
    };
    for id in opened {
        let isolated = browser.is_isolated(&id);
        let popup = Reply::Popup(Tab(id.0), isolated);
        let _ = updates.send(Update::Personal(popup)).await;
    }
    let closed: Vec<Tab> = closed.into_iter().map(|id| Tab(id.0)).collect();
    for tab in &closed {
        if let Some(task) = loads.remove(&tab.0) {
            task.abort();
        }
        let gone = Reply::Closed(tab.clone());
        let _ = updates.send(Update::Personal(gone)).await;
    }
    Some(closed)
}

// Loads may wait on the network. The window must still be able to switch
// tabs, close this one, or replace its pending navigation.
async fn navigate(
    context: Arc<PersonalContext>,
    tab: Tab,
    action: Action,
    updates: mpsc::Sender<Update>,
) {
    let id = TabId(tab.0.clone());
    let result = match action {
        Action::Submit(_, url) => context.navigate(&id, &url).await,
        Action::Back(_) => context.back(&id).await,
        Action::Forward(_) => context.forward(&id).await,
        Action::Reload(_) => context.reload(&id).await,
        _ => unreachable!("only personal navigation reaches this channel"),
    };
    match result {
        Ok(()) | Err(EngineError::DialogOpened(_) | EngineError::DialogOpen(_)) => {}
        // The window asks about it.
        Err(EngineError::NavigationFailed(why)) if why == DOWNLOAD_STARTED => {}
        Err(error) => {
            let reply = Reply::NavigationFailed(tab, error.to_string());
            let _ = updates.send(Update::Personal(reply)).await;
        }
    }
}

pub(super) struct Page {
    pub(super) tab: Tab,
    pub(super) info: Option<TabInfo>,
    pub(super) webkit: Option<open_in::NativePage>,
    pub(super) isolated: bool,
    /// The tab on show when a page opened this one.
    from: Option<Tab>,
}

impl Page {
    pub(super) fn new(tab: Tab) -> Self {
        Self {
            tab,
            info: None,
            webkit: None,
            isolated: false,
            from: None,
        }
    }
}

pub(super) struct Ui {
    requests: Option<mpsc::Sender<Request>>,
    _quit: Option<gpui::Subscription>,
    _blur: gpui::Subscription,
    pub(super) tabs: Vec<Page>,
    pub(super) address: Entity<InputState>,
    pub(super) opening: bool,
    /// What agents reach, by the tab the person shared.
    shares: std::collections::HashMap<Tab, Shared>,
    /// The workspaces of these tabs, which are no sessions to list.
    pub(super) workspaces: std::collections::HashSet<String>,
    /// The one of them that the tabs are in now.
    lent: Option<String>,
    /// The tabs the person annotated, which that one knows for their notes.
    pub(super) noted: std::collections::HashSet<Tab>,
    files: files::Files,
    /// The tab the paste notice is about.
    pub(super) share_notice: Option<Tab>,
    _events: gpui::Subscription,
}

impl Ui {
    pub(super) fn connect(
        &mut self,
        (tx, task): (mpsc::Sender<Request>, tokio::task::JoinHandle<()>),
        cx: &mut Context<Shell>,
    ) {
        self.requests = Some(tx);
        let mut task = Some(task);
        self._quit = Some(cx.on_app_quit(move |shell, _| {
            shell.personal.requests.take();
            let pending = task.take();
            async move {
                if let Some(pending) = pending {
                    let _ = pending.await;
                }
            }
        }));
    }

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
        let blur = cx.on_focus_out(
            &address.read(cx).focus_handle(cx),
            window,
            |shell, _, window, cx| shell.restore_personal_address(window, cx),
        );
        Self {
            requests: None,
            _quit: None,
            _blur: blur,
            tabs: vec![],
            address,
            opening: false,
            shares: Default::default(),
            workspaces: Default::default(),
            lent: None,
            noted: Default::default(),
            files: Default::default(),
            share_notice: None,
            _events: events,
        }
    }

    /// Whether an agent claimed the code of `tab`.
    fn shares(&self, tab: &Tab) -> bool {
        self.shares.get(tab).is_some_and(|shared| shared.claimed)
    }

    /// The shared tab whose agent has `tab`: itself, or one whose page
    /// opened it.
    fn owner(&self, tab: &Tab) -> Option<Tab> {
        if self.shares(tab) {
            return Some(tab.clone());
        }
        let mut claimed = self.shares.iter().filter(|(_, shared)| shared.claimed);
        let owner = claimed.find(|(_, shared)| shared.pages.contains_key(tab));
        owner.map(|(owner, _)| owner.clone())
    }

    /// Whether the page of `tab` waits for the person's answer.
    pub(super) fn asks(&self, tab: &Tab) -> bool {
        self.files.asks(tab)
    }

    /// What an agent has of `tab`, shared itself or opened by a shared one.
    pub(super) fn access(&self, tab: &Tab) -> Option<&Access> {
        self.shares.get(&self.owner(tab)?)?.pages.get(tab)
    }
}

impl Shell {
    pub(super) fn restore_personal_address(&self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(url) = self.personal_url() else {
            return;
        };
        if self.personal.address.read(cx).value().as_ref() != url {
            self.personal
                .address
                .update(cx, |field, cx| field.set_value(url.to_owned(), window, cx));
        }
    }

    pub(super) fn send_personal(&mut self, request: Request, cx: &mut Context<Self>) -> bool {
        if let Request::Navigate(action) = &request
            && self.navigate_private_webkit(action, cx)
        {
            return true;
        }
        let sent = self
            .personal
            .requests
            .as_ref()
            .is_some_and(|tx| tx.try_send(request).is_ok());
        self.error = (!sent).then(|| "Chromium is busy. Try again.".to_owned());
        cx.notify();
        sent
    }

    /// The address of the personal tab on show, empty for a blank one.
    pub(super) fn personal_url(&self) -> Option<&str> {
        let tab = self.personal_tab()?;
        let page = self.personal.tabs.iter().find(|p| &p.tab == tab)?;
        Some(page.info.as_ref().map_or("", visible_url))
    }

    pub(super) fn personal_tab(&self) -> Option<&Tab> {
        self.watching
            .as_ref()
            .filter(|w| w.personal)
            .map(|w| &w.tab)
    }

    pub(super) fn leave_watch(&mut self, cx: &mut Context<Self>) {
        if self.personal_tab().is_some() && self.frame.active().is_none() {
            self.open_webkit_tab(cx);
        } else {
            self.stop_watching(cx);
        }
    }

    pub(super) fn open_webkit_tab(&mut self, cx: &mut Context<Self>) -> bool {
        let sent = self.send(Action::Open, cx);
        if sent {
            self.page_should_have_focus = false;
            self.focus_page_on_mount = false;
        }
        sent
    }

    pub(super) fn open_personal(&mut self, cx: &mut Context<Self>) {
        self.open_personal_url(None, cx);
    }

    pub(super) fn open_personal_url(
        &mut self,
        url: Option<String>,
        cx: &mut Context<Self>,
    ) -> bool {
        if self.personal.opening
            || !self.send_personal(url.map_or(Request::Open, Request::OpenUrl), cx)
        {
            return false;
        }
        self.personal.opening = true;
        true
    }

    pub(super) fn close_personal(&mut self, tab: Tab, window: &mut Window, cx: &mut Context<Self>) {
        if self
            .personal
            .tabs
            .iter()
            .any(|p| p.tab == tab && p.webkit.is_some())
        {
            self.personal_reply(Reply::Closed(tab), window, cx);
            return;
        }
        self.send_personal(Request::Close(tab), cx);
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
        let focus_address = url.is_empty() && !page.isolated;
        let (mut watch, start) = Watching::personal(tab);
        if page.isolated {
            let engine = if page.webkit.is_some() {
                "WebKit"
            } else {
                "Chromium"
            };
            watch.banner = format!("{engine} · Isolated session · No agent access");
            // The service, which would keep the notes, never hears of it.
            watch.notes.tab = None;
        }
        if page.webkit.is_none() && !self.send_personal(Request::Show(start), cx) {
            return;
        }
        self.stop_watching(cx);
        self.home = None;
        self.reset_address_edit(cx);
        self.history = None;
        self.settings = None;
        self.notes.visible &= watch.notes.tab.is_some();
        self.watch_note_agents();
        self.show_activity(false, cx);
        self.watching = Some(watch);
        self.start_watched_notes(cx);
        self.personal
            .address
            .update(cx, |field, cx| field.set_value(url.clone(), window, cx));
        self.page_should_have_focus = false;
        self.focus_page_on_mount = false;
        focus_chrome(window);
        self.focus.focus(window, cx);
        if focus_address {
            self.focus_address(window, cx);
        }
        cx.notify();
    }

    pub(super) fn navigate_personal(
        &mut self,
        tab: Tab,
        url: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        let sent = self.send_personal(Request::Navigate(Action::Submit(tab, url)), cx);
        if sent {
            self.focus.focus(window, cx);
        }
        sent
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
        let engines = Engines::read(self.preferences.as_deref());
        if let Some((prefix, rest)) = address_prefix::parse(&text, &engines.active) {
            self.submit_prefixed_address(prefix, rest, window, cx);
            return;
        }
        match submission_url(&text, &engines.default) {
            Ok(url) => {
                self.navigate_personal(tab, url, window, cx);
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
            Reply::Isolated(ref tab, ref url) | Reply::Destination(ref tab, ref url) => {
                self.personal.opening = false;
                let mut page = Page::new(tab.clone());
                page.isolated = matches!(reply, Reply::Isolated(..));
                self.personal.tabs.push(page);
                self.select_personal(tab.clone(), window, cx);
                self.focus.focus(window, cx);
                self.send_personal(
                    Request::Navigate(Action::Submit(tab.clone(), url.clone())),
                    cx,
                );
            }
            Reply::Popup(tab, isolated) => {
                let mut page = Page::new(tab.clone());
                page.isolated = isolated;
                page.from = self.personal_tab().cloned();
                self.personal.tabs.push(page);
                if self.personal_tab().is_some() {
                    self.select_personal(tab, window, cx);
                }
            }
            Reply::Opened(tab) => {
                self.personal.opening = false;
                self.personal.tabs.push(Page::new(tab.clone()));
                self.select_personal(tab, window, cx);
            }
            Reply::Closed(tab) => {
                let tabs = &mut self.personal.tabs;
                let gone = tabs.iter().position(|p| p.tab == tab);
                let from = gone.and_then(|at| tabs.remove(at).from);
                if self.personal_tab() == Some(&tab) {
                    self.stop_watching(cx);
                    let tabs = &self.personal.tabs;
                    let back = tabs.iter().find(|p| Some(&p.tab) == from.as_ref());
                    if let Some(page) = back.or(tabs.last()) {
                        self.select_personal(page.tab.clone(), window, cx);
                    } else if self.frame.active().is_none() {
                        self.show_home(window, cx);
                    }
                }
            }
            Reply::NavigationFailed(tab, error) => {
                if self.personal_tab() == Some(&tab) {
                    self.error = Some(format!("Chromium: {error}"));
                }
            }
            Reply::Failed(error) => {
                self.personal.opening = false;
                self.error = Some(format!("Chromium: {error}"));
            }
            Reply::File(event, answers) => self.personal_file(event, answers, window, cx),
            Reply::Share(tab, reply) => self.personal_share(tab, reply, cx),
            Reply::Lent(id) => {
                self.personal.workspaces.insert(id.clone());
                self.personal.lent = Some(id);
                self.personal.noted.clear();
            }
            // Of an earlier Chromium, whose relay still ends, neither counts.
            Reply::Noted(tab, id) => {
                if self.personal.lent == Some(id) {
                    self.personal.noted.insert(tab);
                }
            }
            Reply::Unlent(id) => {
                if self.personal.lent == Some(id) {
                    self.personal.lent = None;
                    self.personal.noted.clear();
                }
            }
            Reply::DialogWaits(slot, message) => {
                let shown = self
                    .watching
                    .as_mut()
                    .filter(|w| Arc::ptr_eq(&w.slot, &slot));
                if let Some(watch) = shown {
                    watch.waiting = message;
                }
            }
            Reply::Exited => {
                self.personal.tabs.retain(|p| p.webkit.is_some());
                if self
                    .personal_tab()
                    .is_some_and(|tab| !self.personal.tabs.iter().any(|p| &p.tab == tab))
                {
                    self.stop_watching(cx);
                }
                self.error = Some("Chromium stopped. Open a new Chromium tab to try again.".into());
            }
        }
        cx.notify();
    }

    /// Has the service know `tab` for its notes; `known` hears the workspace.
    pub(super) fn annotate_personal(
        &mut self,
        tab: Tab,
        known: oneshot::Sender<String>,
        cx: &mut Context<Self>,
    ) -> bool {
        self.send_personal(Request::Share(tab, ShareCommand::Annotate(known)), cx)
    }

    /// Makes a code for `tab`, which hands over its drafts too if `notes`.
    pub(super) fn copy_personal(&mut self, tab: Tab, notes: bool, cx: &mut Context<Self>) {
        self.send_personal(Request::Share(tab, ShareCommand::Copy { notes }), cx);
    }

    fn personal_share(&mut self, tab: Tab, reply: ShareReply, cx: &mut Context<Self>) {
        match reply {
            // A tab that closed meanwhile took its code along.
            ShareReply::Copied { .. } if !self.personal.tabs.iter().any(|p| p.tab == tab) => {}
            ShareReply::Copied { code, notes } => {
                let notice = share_notice(PERSONAL_COPIED, notes.unwrap_or(0));
                self.copy_code(&share_text(&code, notes.is_some()), notice);
                self.personal.share_notice = Some(tab);
            }
            ShareReply::State(shared) => {
                let claimed = shared.claimed && !self.personal.shares(&tab);
                self.personal.shares.insert(tab.clone(), shared);
                if claimed && self.personal.share_notice.as_ref() == Some(&tab) {
                    self.drop_share_notice(None);
                }
            }
            ShareReply::Failed(message) => self.error = Some(message),
            ShareReply::Ended => {
                self.personal.shares.remove(&tab);
                if self.personal.share_notice.as_ref() == Some(&tab) {
                    self.drop_share_notice(None);
                }
            }
        }
        cx.notify();
    }

    /// The menu of a personal tab's row: who has it, and Copy for Agent.
    pub(super) fn show_personal_menu(
        &mut self,
        tab: Tab,
        at: gpui::Point<gpui::Pixels>,
        window: &gpui::Window,
        cx: &mut Context<Self>,
    ) {
        let access = self.personal.access(&tab);
        let held = access.is_some_and(|access| access.held);
        let shared = self.personal.shares(&tab);
        // One that a shared tab's page opened ends with the share it is in.
        let owner = self.personal.owner(&tab);
        // An isolated session promises that no agent reaches it.
        let shareable = (self.personal.tabs.iter())
            .any(|p| p.tab == tab && !p.isolated && p.webkit.is_none())
            && self.can_act();
        if !shared && !shareable && access.is_none() {
            return;
        }
        let hold = if held { "Hand back" } else { "Take control" };
        let share = if shared {
            "Stop Sharing"
        } else {
            "Copy for Agent"
        };
        let mut items = vec![
            (hold.to_owned(), access.is_some()),
            (share.to_owned(), shared || shareable),
        ];
        if owner.is_some() && !shared {
            items.push(("Stop Sharing".to_owned(), true));
        }
        let corner = popup::Corner::TopLeft;
        self.show_menu(items, at, corner, window, cx, move |shell, index, cx| {
            // Neither may have changed while the menu was open.
            if shell.personal.shares(&tab) != shared || shell.personal.owner(&tab) != owner {
                return;
            }
            let (tab, command) = match (index, owner.clone()) {
                (0, _) => (tab.clone(), ShareCommand::Hold(!held)),
                (1, _) if !shared => return shell.copy_personal(tab.clone(), false, cx),
                (_, Some(owner)) => (owner, ShareCommand::Stop),
                (_, None) => return,
            };
            shell.send_personal(Request::Share(tab, command), cx);
        });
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
                let editing = field.focus_handle(cx).is_focused(window)
                    && (field.value().as_ref() != page.info.as_ref().map_or("", visible_url)
                        || field.marked_text_range(window, cx).is_some());
                if !editing {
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
    async fn isolated_open_reports_an_unavailable_browser_and_a_failed_load() {
        let (updates, mut rx) = mpsc::channel(8);
        let (tx, _task) = start(None, None, updates);
        tx.send(Request::Isolated("https://example.org/".into()))
            .await
            .unwrap();
        assert!(matches!(
            rx.recv().await,
            Some(Update::Personal(Reply::Failed(_)))
        ));

        let state = tempfile::tempdir().unwrap();
        let (updates, mut rx) = mpsc::channel(8);
        let (tx, _task) = start(Some(state.path().to_owned()), None, updates);
        tx.send(Request::Open).await.unwrap();
        let Some(Update::Personal(Reply::Opened(original))) = rx.recv().await else {
            panic!("original")
        };
        tx.send(Request::Isolated("http://127.0.0.1:1/".into()))
            .await
            .unwrap();
        let Some(Update::Personal(Reply::Isolated(tab, url))) = rx.recv().await else {
            panic!("isolated tab")
        };
        tx.send(Request::Navigate(Action::Submit(tab.clone(), url)))
            .await
            .unwrap();
        assert!(
            matches!(rx.recv().await, Some(Update::Personal(Reply::NavigationFailed(id, _))) if id == tab)
        );
        for id in [tab, original] {
            tx.send(Request::Close(id.clone())).await.unwrap();
            assert!(
                matches!(rx.recv().await, Some(Update::Personal(Reply::Closed(closed))) if closed == id)
            );
        }
    }

    #[tokio::test]
    async fn failed_start_keeps_existing_data_and_allows_another_attempt() {
        let state = tempfile::tempdir().unwrap();
        let profile = state.path().join("personal-chromium");
        std::fs::write(&profile, b"existing data").unwrap();
        let (updates, mut rx) = mpsc::channel(8);
        let (tx, _task) = start(Some(state.path().to_owned()), None, updates);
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
    async fn a_stalled_navigation_does_not_block_another_tab() {
        let state = tempfile::tempdir().unwrap();
        let (updates, mut rx) = mpsc::channel(32);
        let (tx, task) = start(Some(state.path().to_owned()), None, updates);
        tx.send(Request::Open).await.unwrap();
        let Some(Update::Personal(Reply::Opened(tab))) = rx.recv().await else {
            panic!("open failed")
        };
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/", listener.local_addr().unwrap());
        tx.send(Request::Navigate(Action::Submit(tab.clone(), url)))
            .await
            .unwrap();
        let (_held, _) = tokio::time::timeout(Duration::from_secs(5), listener.accept())
            .await
            .unwrap()
            .unwrap();
        tx.send(Request::Open).await.unwrap();
        let Some(Update::Personal(Reply::Opened(second))) =
            tokio::time::timeout(Duration::from_secs(5), rx.recv())
                .await
                .expect("second tab blocked by first")
        else {
            panic!("second open failed")
        };
        tx.send(Request::Close(tab.clone())).await.unwrap();
        assert!(
            matches!(rx.recv().await, Some(Update::Personal(Reply::Closed(closed))) if closed == tab)
        );
        // Quitting with an open tab must stop the actor too.
        assert_ne!(tab, second);
        drop(tx);
        tokio::time::timeout(Duration::from_secs(12), task)
            .await
            .unwrap()
            .unwrap();
    }

    #[tokio::test]
    async fn personal_page_created_tabs_are_visible_and_close_with_the_page() {
        use super::super::watch::DriveCommand;
        use clast_browser_sdk::DriveInput;
        let state = tempfile::tempdir().unwrap();
        let (updates, mut rx) = mpsc::channel(32);
        let (tx, task) = start(Some(state.path().to_owned()), None, updates);
        tx.send(Request::Open).await.unwrap();
        let Some(Update::Personal(Reply::Opened(parent))) = rx.recv().await else {
            panic!("open failed")
        };
        let dir = state.path();
        std::fs::write(dir.join("popup.html"), "<title>popup</title><body onclick='window.close()' style='position:fixed;inset:0'><script>document.title=opener?'connected':'isolated'</script>").unwrap();
        for (link, title) in [
            ("<a href='popup.html' target='_blank'>open</a>", "isolated"),
            (
                "<button onclick=\"window.open('popup.html')\">open</button>",
                "connected",
            ),
        ] {
            let file = dir.join(format!("{title}.html"));
            std::fs::write(&file, format!("<title>parent-{title}</title><style>a,button{{position:fixed;inset:0}}</style>{link}")).unwrap();
            let url = url::Url::from_file_path(file).unwrap();
            let (watch, show) = Watching::personal(parent.clone());
            tx.send(Request::Show(show)).await.unwrap();
            tx.send(Request::Navigate(Action::Submit(
                parent.clone(),
                url.to_string(),
            )))
            .await
            .unwrap();
            let click = |watch: &Watching| {
                watch
                    .drive
                    .send(DriveCommand::Input(DriveInput::Click {
                        x: 40.,
                        y: 40.,
                        count: 1,
                    }))
                    .unwrap()
            };
            tokio::time::timeout(Duration::from_secs(8), async {
                loop {
                    if let Update::PersonalPage(slot, info) = rx.recv().await.unwrap()
                        && Arc::ptr_eq(&slot, &watch.slot)
                        && info.title == format!("parent-{title}")
                    {
                        break;
                    }
                }
                click(&watch);
                let child = loop {
                    if let Update::Personal(Reply::Popup(id, false)) = rx.recv().await.unwrap() {
                        break id;
                    }
                };
                assert_ne!(parent, child);
                let (popup, show) = Watching::personal(child.clone());
                tx.send(Request::Show(show)).await.unwrap();
                loop {
                    if let Update::PersonalPage(slot, info) = rx.recv().await.unwrap()
                        && Arc::ptr_eq(&slot, &popup.slot)
                        && info.title == title
                    {
                        break;
                    }
                }
                click(&popup);
                loop {
                    if let Update::Personal(Reply::Closed(id)) = rx.recv().await.unwrap() {
                        assert_eq!(id, child);
                        break;
                    }
                }
            })
            .await
            .expect("popup must appear in the sidebar and close itself");
        }
        drop(tx);
        task.await.unwrap();
    }

    #[tokio::test]
    async fn a_loaded_page_reports_the_description_it_links_to() {
        let state = tempfile::tempdir().unwrap();
        let page = state.path().join("page.html");
        std::fs::write(&page, "<base href='https://wiki.example/a/'><link rel='icon search' type='application/opensearchdescription+xml' href='../o.xml'>").unwrap();
        let url = url::Url::from_file_path(&page).unwrap();
        let (updates, mut rx) = mpsc::channel(32);
        let (tx, _task) = start(Some(state.path().to_owned()), None, updates);
        tx.send(Request::Open).await.unwrap();
        let Some(Update::Personal(Reply::Opened(tab))) = rx.recv().await else {
            panic!("open failed")
        };
        let (_watch, show) = Watching::personal(tab.clone());
        tx.send(Request::Show(show)).await.unwrap();
        tx.send(Request::Navigate(Action::Submit(
            tab.clone(),
            url.to_string(),
        )))
        .await
        .unwrap();
        let link = tokio::time::timeout(std::time::Duration::from_secs(20), async {
            loop {
                if let Update::SearchLink(from, link) = rx.recv().await.unwrap() {
                    assert_eq!(from, tab);
                    return link;
                }
            }
        })
        .await
        .expect("the page's link");
        assert_eq!(link.page, url.as_str());
        assert_eq!(link.href, "https://wiki.example/o.xml");
    }

    #[tokio::test]
    async fn personal_page_accepts_composition_paste_scroll_and_history_navigation() {
        use super::super::watch::DriveCommand;
        use clast_browser_sdk::DriveInput;
        let state = tempfile::tempdir().unwrap();
        let (updates, mut rx) = mpsc::channel(32);
        let (tx, _task) = start(Some(state.path().to_owned()), None, updates);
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
            .send(DriveCommand::Paste {
                held: Some("bc".into()),
                after_copy: false,
            })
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
        let dialog = "data:text/html,<script>document.title=confirm('Continue?')?'accepted':'dismissed'</script>";
        tx.send(Request::Navigate(Action::Submit(
            tab.clone(),
            dialog.into(),
        )))
        .await
        .unwrap();
        title(&mut rx, "dismissed").await;
        drop(watch);
        tx.send(Request::Close(tab)).await.unwrap();
        while !matches!(rx.recv().await.unwrap(), Update::Personal(Reply::Closed(_))) {}
    }

    #[gpui::test]
    fn webkit_changes_do_not_replace_the_personal_page(cx: &mut gpui::TestAppContext) {
        cx.update(gpui_component::init);
        let (actions, _commands) = mpsc::channel(8);
        let window = cx.add_window(move |window, cx| {
            let (_, updates) = mpsc::channel(1);
            Shell::new(window, cx, actions, updates, None)
        });
        window
            .update(cx, |shell, window, cx| {
                shell.connected = true;
                let (requests, _rx) = mpsc::channel(8);
                shell.personal.requests = Some(requests);
                let tab = Tab("personal".into());
                shell.frame.opened(Tab("background".into()));
                shell.personal_reply(Reply::Opened(tab.clone()), window, cx);
                let slot = shell.watching.as_ref().unwrap().slot.clone();
                let info = |url: &str| TabInfo {
                    url: url.into(),
                    title: String::new(),
                    revision: 1,
                    can_go_back: false,
                    can_go_forward: false,
                    opener: None,
                };
                shell.personal_page(&slot, info("https://old.test/"), window, cx);
                shell.focus_address(window, cx);
                shell.personal_page(&slot, info("https://redirect.test/"), window, cx);
                assert_eq!(shell.address_text(cx).as_ref(), "https://redirect.test/");
                shell.personal.address.update(cx, |field, cx| {
                    field.set_value("unfinished", window, cx);
                });
                shell.personal_page(&slot, info("https://final.test/"), window, cx);
                assert_eq!(shell.address_text(cx).as_ref(), "unfinished");
                shell.update(Update::Changed(Frame::default()), window, cx);
                assert_eq!(shell.personal_tab(), Some(&tab));
                shell.update(Update::Restarting, window, cx);
                assert_eq!(shell.personal.tabs[0].tab, tab);
            })
            .unwrap();
        cx.run_until_parked();
        window
            .update(cx, |shell, window, cx| {
                assert!(shell.address_has_focus(window, cx));
                shell.focus_page(window, cx);
            })
            .unwrap();
        cx.run_until_parked();
        window
            .update(cx, |shell, window, cx| {
                assert!(!shell.address_has_focus(window, cx));
                assert_eq!(shell.address_text(cx).as_ref(), "https://final.test/");
            })
            .unwrap();
    }

    #[gpui::test]
    fn the_strip_says_who_has_the_personal_tab_it_is_above(cx: &mut gpui::TestAppContext) {
        cx.update(gpui_component::init);
        let (actions, _commands) = mpsc::channel(8);
        let window = cx.add_window(move |window, cx| {
            let (_, updates) = mpsc::channel(1);
            Shell::new(window, cx, actions, updates, None)
        });
        let shown = window.update(cx, |shell, window, cx| {
            shell.connected = true;
            let (requests, _rx) = mpsc::channel(8);
            shell.personal.requests = Some(requests);
            let [tab, popup, other] = ["t1", "t2", "t3"].map(|id| Tab(id.into()));
            shell.frame.opened(tab.clone());
            shell.personal.tabs.push(Page::new(tab.clone()));
            shell.select_personal(tab.clone(), window, cx);
            let banner = shell.strip().expect("a personal page has a strip");
            let code = "ab12".to_owned();
            let copied = Reply::Share(tab.clone(), ShareReply::Copied { code, notes: None });
            shell.personal_reply(copied, window, cx);
            // The strip is there anyway; a bar would take the page's height.
            assert_eq!(shell.notice_bar(), None);
            assert_eq!(shell.strip(), shell.notice.clone());
            assert_ne!(shell.strip(), Some(banner.clone()));

            // On a page of the window's own there is no strip to say it in.
            shell.send(Action::Select(tab.clone()), cx);
            assert!(shell.personal_tab().is_none());
            assert_eq!(shell.notice_bar(), shell.notice.clone());

            // Another personal page says nothing of that tab, in either.
            shell.personal.tabs.push(Page::new(other.clone()));
            shell.select_personal(other.clone(), window, cx);
            assert_eq!(shell.strip().as_ref(), Some(&banner));
            assert_eq!(shell.notice_bar(), None);

            // Once an agent has the tab, the strip says so for as long.
            let state = |held| {
                let access = Access { held, agent: None };
                let pages = [tab.clone(), popup.clone()].map(|tab| (tab, access.clone()));
                let shared = Shared {
                    claimed: true,
                    pages: pages.into(),
                };
                Reply::Share(tab.clone(), ShareReply::State(shared))
            };
            shell.personal_reply(state(false), window, cx);
            assert_eq!(shell.notice, None);
            assert_eq!(shell.strip().as_ref(), Some(&banner));
            shell.personal.tabs.push(Page::new(popup.clone()));
            for reached in [&popup, &tab] {
                shell.select_personal(reached.clone(), window, cx);
                assert_eq!(shell.strip().as_deref(), Some(crate::PERSONAL_SHARED));
                assert_eq!(shell.personal.owner(reached).as_ref(), Some(&tab));
            }
            shell.personal_reply(state(true), window, cx);
            assert_eq!(shell.strip().as_deref(), Some(crate::PERSONAL_HELD));
            let ended = Reply::Share(tab, ShareReply::Ended);
            shell.personal_reply(ended, window, cx);
            assert_eq!(shell.strip(), Some(banner));
            assert_eq!(shell.notice_bar(), None);
        });
        shown.unwrap();
    }

    #[gpui::test]
    fn the_service_hears_of_a_personal_tab_only_once_it_is_annotated(
        cx: &mut gpui::TestAppContext,
    ) {
        cx.update(gpui_component::init);
        let (actions, mut commands) = mpsc::channel(8);
        let window = cx.add_window(move |window, cx| {
            let (_, updates) = mpsc::channel(1);
            Shell::new(window, cx, actions, updates, None)
        });
        let shown = window.update(cx, |shell, window, cx| {
            shell.connected = true;
            let (requests, mut asked) = mpsc::channel(16);
            shell.personal.requests = Some(requests);
            let [tab, other, isolated] = ["t1", "t2", "t3"].map(|id| Tab(id.into()));
            for id in [&tab, &other, &isolated] {
                shell.personal.tabs.push(Page::new(id.clone()));
            }
            shell.personal.tabs[2].isolated = true;
            let mut annotated = || {
                let mut tabs = Vec::new();
                while let Ok(request) = asked.try_recv() {
                    if let Request::Share(tab, ShareCommand::Annotate(_)) = request {
                        tabs.push(tab);
                    }
                }
                tabs
            };

            // The panel alone tells the service nothing.
            shell.select_personal(tab.clone(), window, cx);
            assert!(shell.takes_notes(), "the toolbar has the buttons");
            assert_eq!(shell.annotate_blocked(), None);
            assert!(!shell.start_watched_notes(cx));
            assert_eq!(annotated(), []);
            let notes = shell.notes_tab().expect("a tab to annotate");
            assert_eq!(notes, Tab("p-t1".into()));
            assert!(shell.act_on_notes(NotesAction::Annotate(notes), cx));
            assert!(shell.annotating_watched());
            assert_eq!(annotated(), std::slice::from_ref(&tab));
            assert!(matches!(commands.try_recv(), Ok(Command::WatchNotes(_))));

            // Only the annotated tab has its notes again when it comes back,
            // also when the workspace before this one is only ending now.
            let noted = |id: &str| Reply::Noted(tab.clone(), id.into());
            for reply in [
                Reply::Lent("old".into()),
                noted("old"),
                Reply::Lent("new".into()),
                noted("new"),
                Reply::Unlent("old".into()),
            ] {
                shell.personal_reply(reply, window, cx);
            }
            shell.select_personal(other, window, cx);
            assert!(!shell.annotating_watched());
            assert_eq!(annotated(), []);
            shell.select_personal(tab.clone(), window, cx);
            assert_eq!(annotated(), std::slice::from_ref(&tab));

            // The person's own hold is in the way of their picking.
            let access = Access {
                held: true,
                agent: None,
            };
            let shared = Shared {
                claimed: true,
                pages: [(tab.clone(), access)].into(),
            };
            let held = Reply::Share(tab.clone(), ShareReply::State(shared));
            shell.personal_reply(held, window, cx);
            assert!(shell.annotate_blocked().unwrap().contains("Hand back"));
            shell.select_personal(isolated, window, cx);
            assert!(!shell.takes_notes());

            // The workspace ended, and the notes with it.
            shell.personal_reply(Reply::Unlent("new".into()), window, cx);
            shell.personal_reply(noted("old"), window, cx);
            shell.select_personal(tab, window, cx);
            assert_eq!(annotated(), []);
        });
        shown.unwrap();
    }

    #[gpui::test]
    fn a_tab_a_page_opened_closes_back_to_where_it_came_from(cx: &mut gpui::TestAppContext) {
        cx.update(gpui_component::init);
        let (actions, _commands) = mpsc::channel(8);
        let window = cx.add_window(move |window, cx| {
            let (_, updates) = mpsc::channel(1);
            Shell::new(window, cx, actions, updates, None)
        });
        let shown = window.update(cx, |shell, window, cx| {
            shell.connected = true;
            let (requests, _rx) = mpsc::channel(16);
            shell.personal.requests = Some(requests);
            let [opener, other, popup] = ["t1", "t2", "t3"].map(|id| Tab(id.into()));
            for id in [&opener, &other] {
                shell.personal.tabs.push(Page::new(id.clone()));
            }
            shell.select_personal(opener.clone(), window, cx);
            shell.personal_reply(Reply::Popup(popup.clone(), false), window, cx);
            assert_eq!(shell.personal_tab(), Some(&popup));
            shell.personal_reply(Reply::Closed(popup), window, cx);
            assert_eq!(shell.personal_tab(), Some(&opener));
            shell.personal_reply(Reply::Closed(opener), window, cx);
            assert_eq!(shell.personal_tab(), Some(&other));
        });
        shown.unwrap();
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
            let (requests, mut personal) = mpsc::channel(8);
            shell.personal.requests = Some(requests);
            let tab = Tab("t1".into());
            shell.frame.opened(tab.clone());
            shell.personal.tabs.push(Page::new(tab.clone()));
            shell.select_personal(tab.clone(), window, cx);
            assert!(shell.driving());
            assert!(shell.own_page().is_none());
            assert!(matches!(personal.try_recv(), Ok(Request::Show(_))));
            shell.personal.address.update(cx, |field, cx| {
                field.set_value("https://example.org/", window, cx);
            });
            shell.submit_personal(window, cx);
            assert!(matches!(personal.try_recv(), Ok(Request::Navigate(Action::Submit(id, url))) if id == tab && url == "https://example.org/"));
            shell.send(Action::Select(tab.clone()), cx);
            assert!(shell.personal_tab().is_none());
            assert!(matches!(commands.try_recv(), Ok(Command::Browser(Action::Select(id))) if id == tab));
            shell.submit_personal(window, cx);
            assert!(commands.try_recv().is_err());
            assert!(personal.try_recv().is_err());
        }).unwrap();
    }
}
