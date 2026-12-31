//! The service reaches a personal tab only while the person shares it
//! ([`share`]). Only this window has the sender for its Chromium process and
//! the input channel for its view.
mod files;
pub(super) mod share;

pub(super) use self::files::Answers;
use self::share::{Access, Command as ShareCommand, Relays, ShareReply, Shared};
use super::*;
use crate::search_engines::Engines;
use crate::sessions::SessionKey;
use crate::{PERSONAL_COPIED, share_notice, share_text};
use clast_browser_sdk::TabAgent;
use clast_browser_sdk::settings::{File, Key};
use clast_browser_view::personal::{
    DOWNLOAD_STARTED, EngineError, FileAnswers, FileEvent, Personal, TabId, TabInfo,
};

pub(super) fn prefers_chromium(dir: Option<&std::path::Path>) -> bool {
    dir.and_then(|dir| File::read(dir).ok())
        .is_some_and(|file| file.get(Key::PersonalEngine) == Some("chromium"))
}

pub(super) enum Request {
    Tab(TabCommand),
    /// Opens a tab with sign-ins of its own.
    Isolated(String),
    Show(WatchStart),
    Share(Tab, ShareCommand),
}

pub(super) enum Reply {
    Tab(TabChange),
    Destination(Tab, String),
    Isolated(Tab, String),
    Popup(Tab, bool),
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
    /// Whether the shown tab's page crashed and no other has loaded yet.
    Crashed(Arc<FrameSlot>, bool),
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
                    .send(failed(None, "Chromium needs a local profile directory."))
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
                    let closed = sync(browser, &mut loads, &updates).await;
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
                    Some(Request::Tab(TabCommand::Open(_)) | Request::Isolated(_))
                ) {
                    continue;
                }
            }
            let Some(request) = request else { continue };
            let result = match request {
                Request::Isolated(url) => browser
                    .open_isolated()
                    .await
                    .map(|id| Reply::Isolated(Tab(id.0), url)),
                Request::Tab(TabCommand::Open(url)) => browser.open().await.map(|id| {
                    let tab = Tab(id.0);
                    match url {
                        Some(url) => Reply::Destination(tab, url),
                        None => Reply::Tab(TabChange::Opened(tab)),
                    }
                }),
                // Which tab shows is the window's to say, with `Show`.
                Request::Tab(TabCommand::Select(_)) => continue,
                Request::Tab(TabCommand::Close(tab)) => {
                    if let Some(task) = loads.remove(&tab.0) {
                        task.abort();
                    }
                    if stream.as_ref().is_some_and(|(active, _)| active == &tab) {
                        stream = None;
                    }
                    browser
                        .close(&TabId(tab.0.clone()))
                        .await
                        .map(|()| Reply::Tab(TabChange::Closed(tab)))
                }
                Request::Show(start) => {
                    if let Some(context) = browser.context_for(&TabId(start.tab.0.clone())) {
                        stream = Some((
                            start.tab.clone(),
                            Stream::personal(context.clone(), start, updates.clone()),
                        ));
                    } else {
                        let _ = updates
                            .send(Update::Personal(Reply::Tab(TabChange::Closed(start.tab))))
                            .await;
                    }
                    continue;
                }
                Request::Share(tab, command) => {
                    // A tab its page opened before the code is known then.
                    if matches!(command, ShareCommand::Copy { .. }) {
                        if browser.settle_pages().await.is_err() {
                            // One that is not known yet could end up in
                            // reach of the code.
                            let failed = "Chromium did not list its tabs. Try again.";
                            let failed = ShareReply::Failed(failed.into());
                            let failed = Reply::Share(tab, failed);
                            let _ = updates.send(Update::Personal(failed)).await;
                            continue;
                        }
                        let closed = sync(browser, &mut loads, &updates).await;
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
                Request::Tab(TabCommand::Load(tab, load)) => {
                    start_load(browser, &mut loads, tab, Some(load), &updates);
                    continue;
                }
                Request::Tab(TabCommand::Stop(tab)) => {
                    start_load(browser, &mut loads, tab, None, &updates);
                    continue;
                }
            };
            let update = match result {
                Ok(reply) => Update::Personal(reply),
                Err(error) => failed(None, &error),
            };
            if updates.send(update).await.is_err() {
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

fn failed(tab: Option<Tab>, why: &str) -> Update {
    let failed = TabChange::Failed(tab, format!("Chromium: {why}"));
    Update::Personal(Reply::Tab(failed))
}

/// Reads which tabs pages opened and closed, tells the window, and answers
/// the closed ones.
async fn sync(
    browser: &mut Personal,
    loads: &mut std::collections::HashMap<String, tokio::task::JoinHandle<()>>,
    updates: &mpsc::Sender<Update>,
) -> Vec<Tab> {
    let (opened, closed) = browser.sync_pages().await;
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
        let gone = Reply::Tab(TabChange::Closed(tab.clone()));
        let _ = updates.send(Update::Personal(gone)).await;
    }
    closed
}

/// Starts `load` in `tab`, or without one ends the load the tab has. Loads
/// may wait on the network. The window must still be able to switch tabs,
/// close this one, or replace its pending navigation.
fn start_load(
    browser: &Personal,
    loads: &mut std::collections::HashMap<String, tokio::task::JoinHandle<()>>,
    tab: Tab,
    load: Option<Load>,
    updates: &mpsc::Sender<Update>,
) {
    let id = TabId(tab.0.clone());
    let Some(context) = browser.context_for(&id).cloned() else {
        return;
    };
    if let Some(previous) = loads.remove(&tab.0) {
        previous.abort();
    }
    let (key, updates) = (tab.0.clone(), updates.clone());
    let task = tokio::spawn(async move {
        let result = match load {
            Some(Load::Address(url)) => context.navigate(&id, &url).await,
            Some(Load::Back) => context.back(&id).await,
            Some(Load::Forward) => context.forward(&id).await,
            Some(Load::Reload) => context.reload(&id).await,
            None => context.stop(&id).await,
        };
        match result {
            Ok(()) | Err(EngineError::DialogOpened(_) | EngineError::DialogOpen(_)) => {}
            // The window asks about it.
            Err(EngineError::NavigationFailed(why)) if why == DOWNLOAD_STARTED => {}
            Err(error) => {
                let _ = updates.send(failed(Some(tab), &error.to_string())).await;
            }
        }
    });
    loads.insert(key, task);
}

/// The row of a tab the service does not know.
pub(super) fn row(tab: Tab, info: TabInfo, loading: bool) -> TabRow {
    let mut row = TabRow::new(tab);
    row.url = info.url;
    row.title = info.title;
    row.can_go_back = info.can_go_back;
    row.can_go_forward = info.can_go_forward;
    row.loading = loading;
    row
}

pub(super) struct Page {
    pub(super) tab: Tab,
    /// What the tab shows, once its page said.
    pub(super) row: Option<TabRow>,
    pub(super) webkit: Option<open_in::NativePage>,
    pub(super) isolated: bool,
    /// The tab on show when a page opened this one.
    from: Option<Tab>,
}

impl Page {
    pub(super) fn new(tab: Tab) -> Self {
        Self {
            tab,
            row: None,
            webkit: None,
            isolated: false,
            from: None,
        }
    }
}

pub(super) struct Ui {
    pub(super) requests: Option<mpsc::Sender<Request>>,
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

    /// What the window keeps of `tab`, if it is one of these.
    pub(super) fn page(&self, tab: &Tab) -> Option<&Page> {
        self.tabs.iter().find(|page| page.tab == *tab)
    }

    /// Passes `request` to the worker that has Chromium.
    pub(super) fn send(&self, request: Request) -> Result<(), String> {
        let sent = (self.requests.as_ref()).is_some_and(|tx| tx.try_send(request).is_ok());
        sent.then_some(())
            .ok_or_else(|| "Chromium is busy. Try again.".into())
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

    /// Whether the page of a tab waits for the person's answer.
    pub(super) fn asks(&self, kind: &Kind, tab: &Tab) -> bool {
        self.files.asks(kind, tab)
    }

    /// What an agent has of `tab`, shared itself or opened by a shared one.
    pub(super) fn access(&self, tab: &Tab) -> Option<&Access> {
        self.shares.get(&self.owner(tab)?)?.pages.get(tab)
    }

    /// Each agent that has `tab`, through its own code or that of a tab whose
    /// page opened it.
    pub(super) fn agents(&self, tab: &Tab) -> Vec<&TabAgent> {
        let shares = self.shares.values();
        let has = shares.filter(|shared| shared.claimed && shared.pages.contains_key(tab));
        let mut agents: Vec<_> = has.filter_map(|shared| shared.agent.as_ref()).collect();
        agents.sort_by(|a, b| a.grant.cmp(&b.grant));
        agents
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
        self.go_on();
        self.error = self.personal.send(request).err();
        cx.notify();
        self.error.is_none()
    }

    /// The address of the personal tab on show, empty for a blank one.
    pub(super) fn personal_url(&self) -> Option<&str> {
        let tab = self.personal_tab()?;
        let page = self.personal.page(tab)?;
        Some(page.row.as_ref().map_or("", visible_url))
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
        let sent = self.send(Action::Tab(TabCommand::Open(None)), cx);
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
        if self.personal.opening || !self.send_personal(Request::Tab(TabCommand::Open(url)), cx) {
            return false;
        }
        self.personal.opening = true;
        true
    }

    pub(super) fn select_personal(
        &mut self,
        tab: Tab,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(page) = self.personal.page(&tab) else {
            return;
        };
        let url = page.row.as_ref().map_or("", visible_url).to_owned();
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
        self.notes_visible &= watch.notes.tab.is_some();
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

    /// Loads `url` in a personal tab and takes the focus off the address.
    pub(super) fn go_personal(
        &mut self,
        tab: Tab,
        url: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        let go = TabCommand::Load(tab, Load::Address(url));
        let sent = self.control(&Kind::Personal, go, window, cx);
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
                self.go_personal(tab, url, window, cx);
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
                let load = Load::Address(url.clone());
                self.send_personal(Request::Tab(TabCommand::Load(tab.clone(), load)), cx);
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
            Reply::Tab(change) => self.personal_changed(change, window, cx),
            Reply::File(event, answers) => {
                self.page_file(Kind::Personal, event, Answers::Page(answers), window, cx)
            }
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
                if let Some(watch) = self.watching_in(&slot) {
                    watch.waiting = message;
                }
            }
            Reply::Crashed(slot, crashed) => {
                if let Some(watch) = self.watching_in(&slot) {
                    watch.crashed = crashed;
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

    /// The watch whose stream fills `slot`, unless a later one replaced it.
    fn watching_in(&mut self, slot: &Arc<FrameSlot>) -> Option<&mut Watching> {
        self.watching
            .as_mut()
            .filter(|w| Arc::ptr_eq(&w.slot, slot))
    }

    /// Follows a change of the personal tabs, of either engine.
    pub(super) fn personal_changed(
        &mut self,
        change: TabChange,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match change {
            TabChange::Opened(tab) => {
                self.personal.opening = false;
                self.personal.tabs.push(Page::new(tab.clone()));
                self.select_personal(tab, window, cx);
            }
            TabChange::Changed(row) => self.personal_row(row, window, cx),
            TabChange::Shown(_) => {}
            TabChange::Closed(tab) => self.personal_closed(&tab, window, cx),
            TabChange::Failed(Some(tab), error) => {
                if self.personal_tab() == Some(&tab) {
                    self.page_trouble(error);
                }
            }
            TabChange::Failed(None, error) => {
                self.personal.opening = false;
                self.error = Some(error);
            }
        }
        cx.notify();
    }

    pub(super) fn personal_closed(
        &mut self,
        tab: &Tab,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let tabs = &mut self.personal.tabs;
        let gone = tabs.iter().position(|p| p.tab == *tab);
        let from = gone.and_then(|at| tabs.remove(at).from);
        if self.personal_tab() == Some(tab) {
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

    /// Has the service know `tab` for its notes; `known` hears the workspace.
    pub(super) fn annotate_personal(
        &mut self,
        tab: Tab,
        known: oneshot::Sender<SessionKey>,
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
                self.sync_share_notice();
            }
            ShareReply::State(shared) => {
                let claimed = shared.claimed && !self.personal.shares(&tab);
                self.personal.shares.insert(tab.clone(), shared);
                if claimed && self.personal.share_notice.as_ref() == Some(&tab) {
                    self.drop_share_notice(None);
                }
            }
            ShareReply::Failed(message) if self.personal_tab() == Some(&tab) => {
                self.page_trouble(message);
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

    fn personal_row(&mut self, row: TabRow, window: &mut Window, cx: &mut Context<Self>) {
        let shown = self.personal_tab() == Some(&row.tab);
        let Some(page) = self.personal.tabs.iter_mut().find(|p| p.tab == row.tab) else {
            return;
        };
        if shown && page.row.as_ref().is_none_or(|old| old.url != row.url) {
            self.personal.address.update(cx, |field, cx| {
                let editing = field.focus_handle(cx).is_focused(window)
                    && (field.value().as_ref() != page.row.as_ref().map_or("", visible_url)
                        || field.marked_text_range(window, cx).is_some());
                if !editing {
                    field.set_value(visible_url(&row).to_owned(), window, cx);
                }
            });
        }
        page.row = Some(row);
    }
}

fn visible_url(row: &TabRow) -> &str {
    if row.url == "about:blank" {
        ""
    } else {
        &row.url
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
            Some(Update::Personal(Reply::Tab(TabChange::Failed(None, _))))
        ));

        let state = tempfile::tempdir().unwrap();
        let (updates, mut rx) = mpsc::channel(8);
        let (tx, _task) = start(Some(state.path().to_owned()), None, updates);
        tx.send(Request::Tab(TabCommand::Open(None))).await.unwrap();
        let Some(Update::Personal(Reply::Tab(TabChange::Opened(original)))) = rx.recv().await
        else {
            panic!("original")
        };
        tx.send(Request::Isolated("http://127.0.0.1:1/".into()))
            .await
            .unwrap();
        let Some(Update::Personal(Reply::Isolated(tab, url))) = rx.recv().await else {
            panic!("isolated tab")
        };
        tx.send(Request::Tab(TabCommand::Load(
            tab.clone(),
            Load::Address(url),
        )))
        .await
        .unwrap();
        assert!(
            matches!(rx.recv().await, Some(Update::Personal(Reply::Tab(TabChange::Failed(Some(id), _)))) if id == tab)
        );
        for id in [tab, original] {
            tx.send(Request::Tab(TabCommand::Close(id.clone())))
                .await
                .unwrap();
            assert!(
                matches!(rx.recv().await, Some(Update::Personal(Reply::Tab(TabChange::Closed(closed)))) if closed == id)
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
        tx.send(Request::Tab(TabCommand::Open(None))).await.unwrap();
        assert!(matches!(
            rx.recv().await,
            Some(Update::Personal(Reply::Tab(TabChange::Failed(None, _))))
        ));
        assert_eq!(std::fs::read(&profile).unwrap(), b"existing data");
        std::fs::rename(&profile, state.path().join("original")).unwrap();
        tx.send(Request::Tab(TabCommand::Open(None))).await.unwrap();
        let Some(Update::Personal(Reply::Tab(TabChange::Opened(tab)))) = rx.recv().await else {
            panic!("failed to recover")
        };
        tx.send(Request::Tab(TabCommand::Close(tab))).await.unwrap();
        assert!(matches!(
            rx.recv().await,
            Some(Update::Personal(Reply::Tab(TabChange::Closed(_))))
        ));
    }

    #[tokio::test]
    async fn a_stalled_navigation_does_not_block_another_tab() {
        let state = tempfile::tempdir().unwrap();
        let (updates, mut rx) = mpsc::channel(32);
        let (tx, task) = start(Some(state.path().to_owned()), None, updates);
        tx.send(Request::Tab(TabCommand::Open(None))).await.unwrap();
        let Some(Update::Personal(Reply::Tab(TabChange::Opened(tab)))) = rx.recv().await else {
            panic!("open failed")
        };
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/", listener.local_addr().unwrap());
        tx.send(Request::Tab(TabCommand::Load(
            tab.clone(),
            Load::Address(url),
        )))
        .await
        .unwrap();
        let (_held, _) = tokio::time::timeout(Duration::from_secs(5), listener.accept())
            .await
            .unwrap()
            .unwrap();
        tx.send(Request::Tab(TabCommand::Open(None))).await.unwrap();
        let Some(Update::Personal(Reply::Tab(TabChange::Opened(second)))) =
            tokio::time::timeout(Duration::from_secs(5), rx.recv())
                .await
                .expect("second tab blocked by first")
        else {
            panic!("second open failed")
        };
        tx.send(Request::Tab(TabCommand::Close(tab.clone())))
            .await
            .unwrap();
        assert!(
            matches!(rx.recv().await, Some(Update::Personal(Reply::Tab(TabChange::Closed(closed)))) if closed == tab)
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
    async fn stop_ends_the_load_a_personal_tab_shows() {
        let state = tempfile::tempdir().unwrap();
        let (updates, mut rx) = mpsc::channel(32);
        let (tx, _task) = start(Some(state.path().to_owned()), None, updates);
        tx.send(Request::Tab(TabCommand::Open(None))).await.unwrap();
        let Some(Update::Personal(Reply::Tab(TabChange::Opened(tab)))) = rx.recv().await else {
            panic!("open failed")
        };
        let (_watch, show) = Watching::personal(tab.clone());
        tx.send(Request::Show(show)).await.unwrap();
        async fn loading(rx: &mut mpsc::Receiver<Update>, want: bool) {
            tokio::time::timeout(Duration::from_secs(10), async {
                loop {
                    match rx.recv().await.unwrap() {
                        Update::Personal(Reply::Tab(TabChange::Changed(row)))
                            if row.loading == want =>
                        {
                            return;
                        }
                        Update::Personal(Reply::Tab(TabChange::Failed(_, why))) => panic!("{why}"),
                        _ => {}
                    }
                }
            })
            .await
            .unwrap_or_else(|_| panic!("loading never was {want}"));
        }
        // The document came, and an image of it never does.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let image = format!("http://{}/", listener.local_addr().unwrap());
        let page = state.path().join("slow.html");
        std::fs::write(&page, format!("<title>slow</title><img src='{image}'>")).unwrap();
        let address = url::Url::from_file_path(page).unwrap().to_string();
        let load = TabCommand::Load(tab.clone(), Load::Address(address));
        tx.send(Request::Tab(load)).await.unwrap();
        let (_held, _) = tokio::time::timeout(Duration::from_secs(10), listener.accept())
            .await
            .unwrap()
            .unwrap();
        loading(&mut rx, true).await;

        // It still loads after a look at another tab, though the page says
        // nothing new.
        tx.send(Request::Tab(TabCommand::Open(None))).await.unwrap();
        let other = loop {
            if let Update::Personal(Reply::Tab(TabChange::Opened(tab))) = rx.recv().await.unwrap() {
                break tab;
            }
        };
        let mut watches = Vec::new();
        for (shown, loads) in [(&other, false), (&tab, true)] {
            let (watch, show) = Watching::personal(shown.clone());
            watches.push(watch);
            tx.send(Request::Show(show)).await.unwrap();
            let row = tokio::time::timeout(Duration::from_secs(10), async {
                loop {
                    if let Update::Personal(Reply::Tab(TabChange::Changed(row))) =
                        rx.recv().await.unwrap()
                        && row.tab == *shown
                    {
                        break row;
                    }
                }
            });
            assert_eq!(row.await.unwrap().loading, loads, "{shown:?}");
        }

        tx.send(Request::Tab(TabCommand::Stop(tab))).await.unwrap();
        loading(&mut rx, false).await;
    }

    #[tokio::test]
    async fn personal_page_created_tabs_are_visible_and_close_with_the_page() {
        use super::super::watch::DriveCommand;
        use clast_browser_sdk::DriveInput;
        let state = tempfile::tempdir().unwrap();
        let (updates, mut rx) = mpsc::channel(32);
        let (tx, task) = start(Some(state.path().to_owned()), None, updates);
        tx.send(Request::Tab(TabCommand::Open(None))).await.unwrap();
        let Some(Update::Personal(Reply::Tab(TabChange::Opened(parent)))) = rx.recv().await else {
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
            tx.send(Request::Tab(TabCommand::Load(
                parent.clone(),
                Load::Address(url.to_string()),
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
                        extend: false,
                    }))
                    .unwrap()
            };
            tokio::time::timeout(Duration::from_secs(8), async {
                loop {
                    if let Update::Personal(Reply::Tab(TabChange::Changed(row))) =
                        rx.recv().await.unwrap()
                        && row.tab == watch.tab
                        && row.title == format!("parent-{title}")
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
                    if let Update::Personal(Reply::Tab(TabChange::Changed(row))) =
                        rx.recv().await.unwrap()
                        && row.tab == popup.tab
                        && row.title == title
                    {
                        break;
                    }
                }
                click(&popup);
                loop {
                    if let Update::Personal(Reply::Tab(TabChange::Closed(id))) =
                        rx.recv().await.unwrap()
                    {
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
    async fn a_tab_of_a_silent_server_shows_that_it_loads() {
        shows_that_it_loads("").await;
    }

    /// More messages than the window's events hold.
    #[tokio::test]
    async fn a_tab_of_a_silent_server_loads_when_events_are_lost() {
        shows_that_it_loads(
            "setTimeout(() => { for (let i = 0; i < 5000; i++) console.log(i) }, 75)",
        )
        .await;
    }

    /// Opens a tab of a silent server from a page whose click runs `script`.
    async fn shows_that_it_loads(script: &str) {
        use super::super::watch::DriveCommand;
        use clast_browser_sdk::DriveInput;
        let silent = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let state = tempfile::tempdir().unwrap();
        let page = state.path().join("page.html");
        let link = format!(
            "<title>page</title><a href='http://{}/' target=_blank onclick='{script}' style='position:fixed;inset:0'>open</a>",
            silent.local_addr().unwrap()
        );
        std::fs::write(&page, link).unwrap();
        let url = url::Url::from_file_path(&page).unwrap();
        let (updates, mut rx) = mpsc::channel(32);
        let (tx, task) = start(Some(state.path().to_owned()), None, updates);
        tx.send(Request::Tab(TabCommand::Open(None))).await.unwrap();
        let Some(Update::Personal(Reply::Tab(TabChange::Opened(tab)))) = rx.recv().await else {
            panic!("open failed")
        };
        let (watch, show) = Watching::personal(tab.clone());
        tx.send(Request::Show(show)).await.unwrap();
        let load = Load::Address(url.to_string());
        tx.send(Request::Tab(TabCommand::Load(tab, load)))
            .await
            .unwrap();
        let shown = tokio::time::timeout(Duration::from_secs(8), async {
            loop {
                if let Update::Personal(Reply::Tab(TabChange::Changed(row))) =
                    rx.recv().await.unwrap()
                    && row.title == "page"
                    && !row.loading
                {
                    break;
                }
            }
            let click = DriveInput::Click {
                x: 40.,
                y: 40.,
                count: 1,
                extend: false,
            };
            watch.drive.send(DriveCommand::Input(click)).unwrap();
            let opened = loop {
                if let Update::Personal(Reply::Popup(id, false)) = rx.recv().await.unwrap() {
                    break id;
                }
            };
            let (_popup, show) = Watching::personal(opened.clone());
            tx.send(Request::Show(show)).await.unwrap();
            loop {
                if let Update::Personal(Reply::Tab(TabChange::Changed(row))) =
                    rx.recv().await.unwrap()
                    && row.tab == opened
                {
                    break row;
                }
            }
        });
        assert!(
            shown
                .await
                .expect("a row before the server answers")
                .loading
        );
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
        tx.send(Request::Tab(TabCommand::Open(None))).await.unwrap();
        let Some(Update::Personal(Reply::Tab(TabChange::Opened(tab)))) = rx.recv().await else {
            panic!("open failed")
        };
        let (_watch, show) = Watching::personal(tab.clone());
        tx.send(Request::Show(show)).await.unwrap();
        tx.send(Request::Tab(TabCommand::Load(
            tab.clone(),
            Load::Address(url.to_string()),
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
        tx.send(Request::Tab(TabCommand::Open(None))).await.unwrap();
        let Some(Update::Personal(Reply::Tab(TabChange::Opened(tab)))) = rx.recv().await else {
            panic!("open failed")
        };
        let (watch, start) = Watching::personal(tab.clone());
        // Back must not replay the scroll event used as the wheel receipt.
        let page = "data:text/html,<title>form</title><script>history.scrollRestoration='manual'</script><body style='height:3000px' onscroll='document.title=\"scrolled\"'><input style='position:fixed;inset:0;width:100%;height:100%' oninput='document.title=this.value'>";
        tx.send(Request::Tab(TabCommand::Load(
            tab.clone(),
            Load::Address(page.into()),
        )))
        .await
        .unwrap();
        tx.send(Request::Show(start)).await.unwrap();
        async fn title(rx: &mut mpsc::Receiver<Update>, want: &str) {
            let mut observed = vec![];
            tokio::time::timeout(Duration::from_secs(10), async {
                loop {
                    match rx.recv().await.unwrap() {
                        Update::Personal(Reply::Tab(TabChange::Changed(row)))
                            if row.title == want =>
                        {
                            return;
                        }
                        Update::Personal(Reply::Tab(TabChange::Changed(row))) => {
                            observed.push(row.title)
                        }
                        Update::Personal(Reply::Tab(TabChange::Failed(None, e)))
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
            extend: false,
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
        for (load, expected) in [
            (
                Load::Address("data:text/html,<script>document.title=performance.getEntriesByType('navigation')[0].type==='reload'?'reloaded':'second'</script>".into()),
                "second",
            ),
            (Load::Back, "form"),
            (Load::Forward, "second"),
            (Load::Reload, "reloaded"),
        ] {
            let load = TabCommand::Load(tab.clone(), load);
            tx.send(Request::Tab(load)).await.unwrap();
            title(&mut rx, expected).await;
        }
        let dialog = "data:text/html,<script>document.title=confirm('Continue?')?'accepted':'dismissed'</script>";
        tx.send(Request::Tab(TabCommand::Load(
            tab.clone(),
            Load::Address(dialog.into()),
        )))
        .await
        .unwrap();
        title(&mut rx, "dismissed").await;
        drop(watch);
        tx.send(Request::Tab(TabCommand::Close(tab))).await.unwrap();
        while !matches!(
            rx.recv().await.unwrap(),
            Update::Personal(Reply::Tab(TabChange::Closed(_)))
        ) {}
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
                shell.personal_reply(Reply::Tab(TabChange::Opened(tab.clone())), window, cx);
                let changed = |url: &str| {
                    let mut row = TabRow::new(tab.clone());
                    row.url = url.into();
                    TabChange::Changed(row)
                };
                shell.personal_changed(changed("https://old.test/"), window, cx);
                shell.focus_address(window, cx);
                shell.personal_changed(changed("https://redirect.test/"), window, cx);
                assert_eq!(shell.address_text(cx).as_ref(), "https://redirect.test/");
                shell.personal.address.update(cx, |field, cx| {
                    field.set_value("unfinished", window, cx);
                });
                shell.personal_changed(changed("https://final.test/"), window, cx);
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
            shell.send(Action::Tab(TabCommand::Select(tab.clone())), cx);
            assert!(shell.personal_tab().is_none());
            assert_eq!(shell.notice_bar(), shell.notice.clone());

            // Another personal page says nothing of that tab, in either.
            shell.personal.tabs.push(Page::new(other.clone()));
            shell.select_personal(other.clone(), window, cx);
            assert_eq!(shell.strip().as_ref(), Some(&banner));
            assert_eq!(shell.notice_bar(), None);

            // Once an agent has the tab, the strip says so for as long.
            let state = |held| {
                let access = Access { held };
                let pages = [tab.clone(), popup.clone()].map(|tab| (tab, access.clone()));
                let shared = Shared {
                    claimed: true,
                    agent: agent("g1"),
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

            // Another agent comes to the tab the shared one opened.
            let own = Shared {
                claimed: true,
                agent: agent("g2"),
                pages: [(popup.clone(), Access::default())].into(),
            };
            let own = Reply::Share(popup.clone(), ShareReply::State(own));
            shell.personal_reply(own, window, cx);
            let grants = |shell: &Shell, tab| -> Vec<_> {
                let agents = shell.personal.agents(tab).into_iter();
                agents.map(|agent| agent.grant.clone()).collect()
            };
            assert_eq!(grants(shell, &popup), ["g1", "g2"]);
            assert_eq!(grants(shell, &tab), ["g1"]);
            assert_eq!(shell.strip().as_deref(), Some(crate::PERSONAL_SHARED));
            shell.select_personal(popup.clone(), window, cx);
            assert_eq!(shell.strip().as_deref(), Some(crate::PERSONAL_SHARED_MORE));
            let ended = Reply::Share(popup.clone(), ShareReply::Ended);
            shell.personal_reply(ended, window, cx);
            assert_eq!(shell.strip().as_deref(), Some(crate::PERSONAL_SHARED));

            shell.personal_reply(state(true), window, cx);
            assert_eq!(shell.strip().as_deref(), Some(crate::PERSONAL_HELD));
            let ended = Reply::Share(tab, ShareReply::Ended);
            shell.personal_reply(ended, window, cx);
            assert_eq!(shell.strip(), Some(banner));
            assert_eq!(shell.notice_bar(), None);
        });
        shown.unwrap();
    }

    /// #782: the rail has room for one agent. A click on a badge shows the tab.
    #[gpui::test]
    fn a_click_on_an_agents_badge_shows_its_tab(cx: &mut gpui::TestAppContext) {
        cx.update(gpui_component::init);
        let (actions, _commands) = mpsc::channel(8);
        let window = cx.add_window(move |window, cx| {
            let (_, updates) = mpsc::channel(1);
            Shell::new(window, cx, actions, updates, None)
        });
        let [tab, other] = ["t1", "t2"].map(|id| Tab(id.into()));
        let (requests, _rx) = mpsc::channel(8);
        let set_up = window.update(cx, |shell, window, cx| {
            shell.connected = true;
            shell.personal.requests = Some(requests);
            for page in [&tab, &other] {
                shell.personal.tabs.push(Page::new(page.clone()));
            }
            shell.select_personal(other.clone(), window, cx);
            // Each has the tab through a code of its own, one for `other`.
            for (root, grant) in [(&tab, "g1"), (&other, "g2")] {
                let shared = Shared {
                    claimed: true,
                    agent: agent(grant),
                    pages: [(tab.clone(), Access::default())].into(),
                };
                let state = Reply::Share(root.clone(), ShareReply::State(shared));
                shell.personal_reply(state, window, cx);
            }
        });
        set_up.unwrap();

        let mut cx = gpui::VisualTestContext::from_window(window.into(), cx);
        for collapsed in [false, true] {
            let set_up = |shell: &mut Shell, window: &mut Window, cx: &mut Context<Shell>| {
                shell.sidebar_collapsed = collapsed;
                shell.select_personal(other.clone(), window, cx);
                cx.notify();
            };
            window.update(&mut cx, set_up).unwrap();
            cx.run_until_parked();
            let second = cx.debug_bounds("chromium-agent-t1-1");
            assert_eq!(second.is_some(), !collapsed);
            let first = cx.debug_bounds("chromium-agent-t1-0").unwrap();
            let badge = second.unwrap_or(first).center();
            cx.simulate_click(badge, gpui::Modifiers::none());
            let shown = window.update(&mut cx, |shell, _, _| shell.personal_tab().cloned());
            assert_eq!(shown.unwrap().as_ref(), Some(&tab));
        }
    }

    fn agent(grant: &str) -> Option<TabAgent> {
        let mark = clast_browser_sdk::AgentMark {
            color: 1,
            glyph: grant.into(),
        };
        Some(TabAgent {
            grant: grant.into(),
            name: "Shared tab agent".into(),
            mark,
        })
    }

    /// A bar would take its height from the page.
    #[gpui::test]
    fn what_goes_wrong_on_a_personal_page_is_said_in_its_strip(cx: &mut gpui::TestAppContext) {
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
            let tab = Tab("t1".into());
            shell.personal.tabs.push(Page::new(tab.clone()));
            shell.select_personal(tab.clone(), window, cx);
            let banner = shell.strip();
            let slot = shell.watching.as_ref().unwrap().slot.clone();
            let says = |shell: &Shell, said: &str| {
                assert_eq!(shell.strip().as_deref(), Some(said));
                assert!(shell.page_wrong().is_some());
                assert_eq!(shell.error, None);
            };

            shell.watch_update(&slot, WatchUpdate::Dialog(false, "dismissed".into()), cx);
            says(shell, "dismissed");
            shell.watch_update(&slot, WatchUpdate::Clicked, cx);
            assert_eq!(shell.strip(), banner);
            assert!(shell.page_wrong().is_none());

            let failed = TabChange::Failed(Some(tab.clone()), "no such host".into());
            shell.personal_changed(failed, window, cx);
            says(shell, "no such host");
            shell.watch_update(&slot, WatchUpdate::DriveFailed("lost".into()), cx);
            says(shell, "lost");
            let crash = |crashed| Reply::Crashed(slot.clone(), crashed);
            shell.personal_reply(crash(true), window, cx);
            says(shell, crate::PERSONAL_CRASHED);
            let reload = TabCommand::Load(tab.clone(), Load::Reload);
            assert!(shell.control(&Kind::Personal, reload, window, cx));
            shell.personal_reply(crash(false), window, cx);
            assert_eq!(shell.strip(), banner);
            // An input refused between two looks at the page, which is back.
            let refused = WatchUpdate::DriveFailed(crate::PERSONAL_CRASHED.into());
            shell.watch_update(&slot, refused, cx);
            assert_eq!(shell.strip(), banner);

            let failed = |tab| Reply::Share(tab, ShareReply::Failed("no code".into()));
            shell.personal_reply(failed(tab.clone()), window, cx);
            says(shell, "no code");
            // Who has the tab shows beside it.
            let state = |held| {
                let access = Access { held };
                let shared = Shared {
                    claimed: true,
                    agent: None,
                    pages: [(tab.clone(), access)].into(),
                };
                Reply::Share(tab.clone(), ShareReply::State(shared))
            };
            shell.personal_reply(state(false), window, cx);
            says(shell, "An agent has this tab. no code");
            shell.personal_reply(state(true), window, cx);
            says(shell, "You have control. no code");
            shell.personal_reply(state(false), window, cx);
            shell.watch_update(&slot, WatchUpdate::Clicked, cx);
            assert_eq!(shell.strip().as_deref(), Some(crate::PERSONAL_SHARED));

            // Another tab's stays out of this one's strip.
            shell.personal_reply(failed(Tab("t2".into())), window, cx);
            assert_eq!(shell.strip().as_deref(), Some(crate::PERSONAL_SHARED));
            assert_eq!(shell.error.as_deref(), Some("no code"));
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
            let access = Access { held: true };
            let shared = Shared {
                claimed: true,
                agent: None,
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
            shell.personal_reply(Reply::Tab(TabChange::Closed(popup)), window, cx);
            assert_eq!(shell.personal_tab(), Some(&opener));
            shell.personal_reply(Reply::Tab(TabChange::Closed(opener)), window, cx);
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
            assert!(matches!(personal.try_recv(), Ok(Request::Tab(TabCommand::Load(id, Load::Address(url)))) if id == tab && url == "https://example.org/"));
            shell.send(Action::Tab(TabCommand::Select(tab.clone())), cx);
            assert!(shell.personal_tab().is_none());
            assert!(matches!(commands.try_recv(), Ok(Command::Browser(Action::Tab(TabCommand::Select(id)))) if id == tab));
            shell.submit_personal(window, cx);
            assert!(commands.try_recv().is_err());
            assert!(personal.try_recv().is_err());
        }).unwrap();
    }
}
