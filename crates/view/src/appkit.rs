use std::future::Future;
use std::path::Path;
use std::sync::{Arc, Weak};

use clast_browser_engine::{AppAnswer, Capability, Engine, SearchLink, TabId};
use clast_browser_engine_webkit::{
    Backstage, LoginEvent, LoginForm, SavedLogins, SignIn, StoreId, WebKitEngine, fill_login,
    inspector, off_screen, persistent_stores, search_link, set_automatic_frame,
};
use clast_browser_sdk::Tab;
use clast_browser_sdk::host::{GRANT_ENDED, Host};
use objc2::rc::Retained;
use objc2::runtime::NSObjectProtocol;
use objc2::{MainThreadMarker, sel};
use objc2_app_kit::NSView;
use objc2_foundation::{NSPoint, NSRect, NSSize};
use objc2_web_kit::WKWebView;
use tokio::sync::{broadcast, mpsc, oneshot};

use crate::actions::AgentAction;
use crate::cursor::{AgentCursorState, Overlay};
use crate::hosted::{
    EARLY_FILE_WAIT, HostedViews, NavigateRequest, SleepGuard, SleepRequest, ViewWork,
};
use crate::personal::files::{Desk, FileAnswers, FileEvent};
use crate::{Bounds, Error, Result, ViewHost, engine_error};

/// Notifications for an app presenting service tabs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ViewEvent {
    /// The host attached to the workspace, including on reattachment.
    Attached,
    /// A native view was opened or rebuilt and is ready to mount.
    Ready(Tab),
    /// The native view was destroyed by sleep. The service tab still exists.
    Slept(Tab),
    /// An agent asks the app to show the tab (`select_tab`). Mount its view
    /// in the window without activating the app or making the window key;
    /// the request answers once the view is in a window, or fails at the
    /// instant given. Ignore it after that instant, or to keep showing what
    /// the person chose.
    Select(Tab, std::time::Instant),
    /// The person signed in on the tab's page (#102), for the app to offer
    /// saving the login. It never reaches the service.
    SignedIn(Tab, SignIn),
    /// The tab's page shows a login form, for the app to offer a saved
    /// login (#102).
    LoginForm(Tab, LoginForm),
}

/// Navigation initiated by the person using a live native view.
pub enum ViewNavigation {
    Address(String),
    Back,
    Forward,
    Reload,
}

/// Hosts one service workspace using views in this app's AppKit run loop.
/// Dropping the host disconnects it and disposes of its native views.
pub struct AppKitHost {
    views: Weak<HostedViews>,
    requests: mpsc::Sender<ViewWork>,
    events: Option<broadcast::Receiver<ViewEvent>>,
    task: tokio::task::JoinHandle<clast_browser_sdk::Result<()>>,
    logins: tokio::task::JoinHandle<()>,
    workspace: Option<String>,
    ends_grants: bool,
    store: Option<StoreId>,
}

/// What the views send themselves rather than through the engine: pointer
/// input and holds, showing a tab, what the tab's password fields held, whose
/// pointer they show, and a close that ends the tab's load.
const HOST_PROVIDED: &[&str] = &[
    "pointer",
    "pointer_hold",
    "select_tab",
    "hide_held",
    GRANT_ENDED,
    "close_ends_load",
];

/// The hello's capabilities: every operation the WebKit engine implements,
/// since the views forward those to it, plus [`HOST_PROVIDED`],
/// `fill_login` for a host that has saved logins to fill,
/// `site_cookies` for one whose store is its workspace's own, and
/// `downloads` and `file_picker` for one whose files the workspace's apps
/// answer.
fn declared_capabilities(fill_login: bool, site_cookies: bool, files: bool) -> Vec<&'static str> {
    let files = files.then_some([Capability::Downloads, Capability::FilePicker]);
    WebKitEngine::available_capabilities()
        .iter()
        .copied()
        .chain(fill_login.then_some(Capability::FillLogin))
        .chain(site_cookies.then_some(Capability::SiteCookies))
        .chain(files.into_iter().flatten())
        .map(|c| c.name())
        .chain(HOST_PROVIDED.iter().copied())
        .collect()
}

impl AppKitHost {
    /// Start the workspace's host connection. Await the result on a Tokio
    /// runtime while the main thread pumps AppKit. Use a separate ordinary
    /// SDK client with the same workspace token for tab operations.
    pub fn connect(
        mtm: MainThreadMarker,
        socket: &Path,
        token: &str,
    ) -> impl Future<Output = Result<Self>> + Send + 'static {
        Self::connect_with_state_dir(mtm, socket, token, None)
    }

    /// Connects with the state directory holding the live view settings.
    pub fn connect_with_state_dir(
        mtm: MainThreadMarker,
        socket: &Path,
        token: &str,
        state_dir: Option<&Path>,
    ) -> impl Future<Output = Result<Self>> + Send + 'static {
        Self::connect_in_store(mtm, socket, token, state_dir, None)
    }

    /// [`AppKitHost::connect_with_state_dir`], with the workspace's cookies
    /// and site storage in persistent store `store` when given, so a later
    /// host of the workspace, in this process or the next, finds them.
    /// Remove it with [`AppKitHost::remove_store`] once the workspace ends.
    /// `store` is the workspace's alone, never the person's profile: the
    /// service may copy a site's cookies into it and delete them again.
    pub fn connect_in_store(
        mtm: MainThreadMarker,
        socket: &Path,
        token: &str,
        state_dir: Option<&Path>,
        store: Option<StoreId>,
    ) -> impl Future<Output = Result<Self>> + Send + 'static {
        let own = store.filter(|_| persistent_stores());
        Self::start(mtm, socket, token, state_dir, store, None, own, false)
    }

    /// [`AppKitHost::connect_in_store`] for a workspace of agents. Its tabs'
    /// downloads and file pickers ask the apps attached to the workspace
    /// ([`clast_browser_sdk::AppHost`]), which this one can be too, and not
    /// [`AppKitHost::answer_files`].
    pub fn connect_for_agents(
        mtm: MainThreadMarker,
        socket: &Path,
        token: &str,
        state_dir: Option<&Path>,
        store: Option<StoreId>,
    ) -> impl Future<Output = Result<Self>> + Send + 'static {
        let own = store.filter(|_| persistent_stores());
        Self::start(mtm, socket, token, state_dir, store, None, own, true)
    }

    /// [`AppKitHost::connect_in_store`] for a window on the person's
    /// profile. With `saved` it declares `fill_login`: an agent joined to
    /// the window may fill a saved login into a password field, and the
    /// engine reads the password from `saved` only to put it there.
    pub fn connect_with_logins(
        mtm: MainThreadMarker,
        socket: &Path,
        token: &str,
        state_dir: Option<&Path>,
        store: Option<StoreId>,
        saved: Option<Arc<dyn SavedLogins>>,
    ) -> impl Future<Output = Result<Self>> + Send + 'static {
        Self::start(mtm, socket, token, state_dir, store, saved, None, false)
    }

    /// `own` is `store` when the service may copy cookies into it. With
    /// `relays` the workspace's apps answer the files of the tabs.
    #[expect(clippy::too_many_arguments)]
    fn start(
        mtm: MainThreadMarker,
        socket: &Path,
        token: &str,
        state_dir: Option<&Path>,
        store: Option<StoreId>,
        saved: Option<Arc<dyn SavedLogins>>,
        own: Option<StoreId>,
        relays: bool,
    ) -> impl Future<Output = Result<Self>> + Send + 'static {
        let engine = WebKitEngine::new(mtm);
        let socket = socket.to_owned();
        let token = token.to_owned();
        let state_dir = state_dir.map(Path::to_owned);
        async move {
            // The store is open before the host attaches: the service, which
            // waits for the attach, sends a `forget` for it only after it.
            let context = match store {
                Some(store) => engine.create_context_in(store).await,
                None => engine.create_context().await,
            }
            .map_err(engine_error)?;
            // The app shows one tab at a time; the others are detached, and
            // agents work in them while the person looks at another.
            context.park_for_input();
            let declared = declared_capabilities(saved.is_some(), own.is_some(), relays);
            if let Some(saved) = saved {
                context.lend_saved_logins(saved);
            }
            let (calls, sender) = Host::connect(socket, &token, "webkit", &declared).await?;
            let workspace = calls.workspace().map(str::to_owned);
            let ends_grants = calls.ends_grants();
            let (events, receiver) = broadcast::channel(64);
            let _ = events.send(ViewEvent::Attached);
            let logins = context.logins();
            let views = Arc::new(HostedViews::new(context, events.clone(), state_dir, own));
            if relays {
                views.relay_files(&sender);
            }
            let (requests, local) = mpsc::channel(8);
            let task = tokio::spawn(views.clone().serve(calls, sender, local));
            let logins = tokio::spawn(relay_logins(logins, Arc::downgrade(&views), events));
            Ok(Self {
                views: Arc::downgrade(&views),
                requests,
                events: Some(receiver),
                task,
                logins,
                workspace,
                ends_grants,
                store,
            })
        }
    }

    /// Deletes persistent store `store` and everything in it. Drop every
    /// host in it first.
    pub fn remove_store(
        mtm: MainThreadMarker,
        store: StoreId,
    ) -> impl Future<Output = Result<()>> + Send + 'static {
        let engine = WebKitEngine::new(mtm);
        async move { engine.remove_store(store).await.map_err(engine_error) }
    }

    /// Has the caller answer the downloads and file pickers of the tabs. Call
    /// it once, inside the Tokio runtime. Until then WebKit cancels both.
    pub fn answer_files(&self) -> (FileAnswers, mpsc::UnboundedReceiver<FileEvent>) {
        let (desk, asked) = Desk::new();
        if let Some(views) = self.views.upgrade() {
            views.ask_about_files(&desk);
        }
        let answers = FileAnswers(desk);
        let (events, received) = mpsc::unbounded_channel();
        tokio::spawn(name_files(
            asked,
            events,
            answers.clone(),
            self.views.clone(),
        ));
        (answers, received)
    }

    /// The id of the workspace this hosts, which is its session's id.
    pub fn workspace(&self) -> Option<&str> {
        self.workspace.as_deref()
    }

    /// The persistent store explicitly selected when this host connected.
    pub fn store_id(&self) -> Option<StoreId> {
        self.store
    }

    /// Take the lifecycle receiver once. It buffers up to 64 events from
    /// connection time. On `Lagged`, reconcile with the SDK's tab list and
    /// mount the live views the app wants to present. `Closed` signals loss
    /// of the host after any buffered events have been read.
    pub fn take_view_events(&mut self) -> Option<broadcast::Receiver<ViewEvent>> {
        self.events.take()
    }

    /// Capture a viewport PNG for the app's placeholder, then destroy the
    /// native view. The service keeps the tab and wakes it on the next page
    /// call. Mount the rebuilt view when it emits [`ViewEvent::Ready`].
    /// A concurrent page call can return `host_unavailable` if it reaches the
    /// host after sleep. It did not run and is safe to retry.
    pub fn sleep(&self, tab: &Tab) -> impl Future<Output = Result<Vec<u8>>> + Send + 'static {
        let sleep = self.request_sleep(tab, None);
        async move {
            Ok(sleep
                .await?
                .expect("explicit sleep always captures a PNG")
                .to_vec())
        }
    }

    /// Put an idle view to sleep if it is still off screen, stable and quiet,
    /// no agent acted in it since `found_idle`, and the app still considers
    /// its committed URL eligible. The sleep waits behind the tab's running
    /// calls, so all of that is checked as the view would close.
    pub async fn sleep_if_idle(
        &self,
        tab: &Tab,
        found_idle: std::time::Instant,
        eligible: impl FnOnce(&str) -> bool + Send + 'static,
    ) -> Result<bool> {
        let (views, id) = (self.views.clone(), tab.0.clone());
        let unused = move |url: &str| {
            let acted = views.upgrade().and_then(|views| views.actions.last(&id));
            acted.is_none_or(|at| at < found_idle) && eligible(url)
        };
        Ok(self
            .request_sleep(tab, Some(Box::new(unused)))
            .await?
            .is_some())
    }

    /// Keeps `tab`'s view running with no window the person sees: it moves
    /// to this thread's backstage window at its current size
    /// (`docs/view-hosting.md`, "Hidden WebKit tabs"), where timers, frames
    /// and input go on. Mounting it anywhere else takes it back.
    pub fn park(&self, tab: &Tab) -> Result<()> {
        thread_local! {
            static BACKSTAGE: std::cell::OnceCell<Backstage> = const { std::cell::OnceCell::new() };
        }
        let mtm = MainThreadMarker::new().ok_or(Error::WrongThread)?;
        let view = self.view(tab)?;
        inspector::close(&view);
        let size = view.frame().size;
        BACKSTAGE.with(|backstage| {
            backstage
                .get_or_init(|| Backstage::new(mtm))
                .park(&view, size);
        });
        if let Some(views) = self.views.upgrade() {
            views.mounted.notify_waiters();
        }
        Ok(())
    }

    /// [`AppKitHost::park`] for every live view that is in no window: after
    /// missed [`ViewEvent::Ready`] events (`Lagged`), so none stays hidden.
    /// Views the app mounted, and parked ones, stay where they are.
    pub fn park_unmounted(&self) -> Result<()> {
        let views = self.views.upgrade().ok_or(Error::Disconnected)?;
        for tab in views.with_views().into_iter().map(Tab) {
            // A view closed or slept meanwhile has nothing to park.
            if self.view(&tab).is_ok_and(|view| view.window().is_none()) {
                self.park(&tab)?;
            }
        }
        Ok(())
    }

    /// Fills the saved login the person chose into `tab`'s login form, if
    /// its page is still on `origin`. The password goes to the page only:
    /// nothing reaches the service. A page that moved on or no longer shows
    /// a form gets nothing.
    pub fn fill_login(
        &self,
        tab: &Tab,
        origin: &str,
        username: &str,
        password: &str,
    ) -> Result<()> {
        let view = self.view(tab)?;
        fill_login(&view, origin, username, password, |result| {
            if let Err(error) = result {
                eprintln!("clast-browser: filling a saved login failed: {error}");
            }
        });
        Ok(())
    }

    /// The OpenSearch description `tab`'s page links to. It reaches the app
    /// only, never the service.
    pub fn search_link(
        &self,
        tab: &Tab,
    ) -> Result<impl Future<Output = Option<SearchLink>> + use<>> {
        let view = self.view(tab)?;
        let (found, link) = oneshot::channel();
        search_link(&view, move |link| {
            let _ = found.send(link);
        });
        Ok(async move { link.await.ok().flatten() })
    }

    /// The size of the app's page area, for tabs opened from now on: an
    /// agent may work in one before the app first mounts it, and mounting
    /// it then leaves its viewport as it was.
    pub fn set_page_area(&self, width: f64, height: f64) -> Result<()> {
        let mtm = MainThreadMarker::new().ok_or(Error::WrongThread)?;
        let views = self.views.upgrade().ok_or(Error::Disconnected)?;
        let size = NSSize::new(width, height);
        views.context.set_page_size(mtm, size).map_err(engine_error)
    }

    /// When an agent last acted on `tab`; none after it closed.
    pub fn agent_acted_at(&self, tab: &Tab) -> Option<std::time::Instant> {
        self.views.upgrade()?.actions.last(&tab.0)
    }

    /// The compressed viewport PNG retained for a sleeping tab.
    pub fn last_look(&self, tab: &Tab) -> Option<Arc<[u8]>> {
        self.views.upgrade()?.last_look(&tab.0)
    }

    /// Drive the local page while the shell's SDK connection holds its lease.
    /// WebKit publishes the same navigation events as for a native link click.
    pub async fn navigate_view(&self, tab: &Tab, action: ViewNavigation) -> Result<()> {
        let (reply, result) = oneshot::channel();
        self.requests
            .send(ViewWork::Navigate(NavigateRequest {
                tab: tab.0.clone(),
                action,
                reply,
            }))
            .await
            .map_err(|_| Error::Disconnected)?;
        result.await.map_err(|_| Error::Disconnected)?
    }

    /// The agent cursor's overlay: a click-through view that shows the
    /// agents' pointer, its presses and the element it acts in, over the
    /// tab that last got pointer input or a ref action. Put it above the view the tabs are
    /// mounted in, in the same window, and keep it on that view's frame; it
    /// hides itself while there is nothing to show. Call it again for the
    /// same view. Screenshots never contain the overlay.
    ///
    /// `settings` is the cursor's settings file (`docs/agent-cursor.md`),
    /// re-read whenever it changes; the first call decides it.
    pub fn agent_cursor_view(&self, settings: Option<&Path>) -> Result<Retained<NSView>> {
        let mtm = MainThreadMarker::new().ok_or(Error::WrongThread)?;
        let views = self.views.upgrade().ok_or(Error::Disconnected)?;
        Ok(Overlay::view(mtm, &views, settings.map(Path::to_owned)))
    }

    /// Where the agent cursor is shown, if it is.
    pub fn agent_cursor(&self) -> Option<AgentCursorState> {
        self.views.upgrade()?.cursor.shown()
    }

    /// The settings the agent cursor draws with, once its view exists: the
    /// settings file as last read, which happens while the cursor shows.
    pub fn agent_cursor_settings(&self) -> Option<clast_browser_cursor::Settings> {
        crate::cursor::drawn_settings(&*self.views.upgrade()?)
    }

    /// The agents' recent actions on `tab` and how each ended, newest
    /// first. A closed tab's log is gone.
    pub fn agent_actions(&self, tab: &Tab) -> Vec<AgentAction> {
        self.views
            .upgrade()
            .map(|views| views.actions.recent(&tab.0))
            .unwrap_or_default()
    }

    /// Counts the actions recorded in any tab, so an app showing a log
    /// can poll this and read [`AppKitHost::agent_actions`] only when it
    /// moved. Recording sends no event: a pointer drag is many actions.
    pub fn agent_actions_recorded(&self) -> u64 {
        self.views
            .upgrade()
            .map_or(0, |views| views.actions.recorded())
    }

    /// Hides the agent cursor in `tab`: call it when a person takes the
    /// tab over (`Event::TakenOver`), which the host does not hear of.
    /// Navigation, sleep, close and [`ViewHost::unmount`] hide it by
    /// themselves. An input call that was already running does not show
    /// it again.
    pub fn clear_agent_cursor(&self, tab: &Tab) {
        if let Some(views) = self.views.upgrade() {
            views.cursor.clear(&tab.0);
        }
    }

    /// Whether the agent cursor goes by itself when its agent's grant ends.
    /// Not with an older service: call [`AppKitHost::clear_agent_cursor`] for
    /// a tab that lost its agent (`Event::TabAgent`).
    pub fn ends_agent_cursors(&self) -> bool {
        self.ends_grants
    }

    fn request_sleep(
        &self,
        tab: &Tab,
        eligible: Option<SleepGuard>,
    ) -> impl Future<Output = Result<Option<Arc<[u8]>>>> + Send + 'static {
        let tab = tab.0.clone();
        let requests = self.requests.clone();
        async move {
            let (reply, result) = oneshot::channel();
            requests
                .send(ViewWork::Sleep(SleepRequest {
                    tab,
                    eligible,
                    reply,
                }))
                .await
                .map_err(|_| Error::Disconnected)?;
            result.await.map_err(|_| Error::Disconnected)?
        }
    }

    /// Follow the selected element without taking additional snapshots.
    pub fn observe_outline(
        &self,
        tab: &Tab,
        observer: std::rc::Weak<dyn Fn([f64; 4])>,
    ) -> Result<()> {
        let mtm = MainThreadMarker::new().ok_or(Error::WrongThread)?;
        let views = self.views.upgrade().ok_or(Error::Disconnected)?;
        let page = views.page(&tab.0)?;
        views
            .context
            .observe_outline(mtm, &page, observer)
            .map_err(engine_error)
    }

    fn view(&self, tab: &Tab) -> Result<Retained<WKWebView>> {
        let mtm = MainThreadMarker::new().ok_or(Error::WrongThread)?;
        let views = self.views.upgrade().ok_or(Error::Disconnected)?;
        let page = views.page(&tab.0)?;
        views.context.view(mtm, &page).map_err(engine_error)
    }
}

impl Drop for AppKitHost {
    fn drop(&mut self) {
        self.task.abort();
        self.logins.abort();
    }
}

/// How long a new tab's login form waits for its service tab: longer than
/// opening a WebKit tab may take (its navigation times out at 30 s), since
/// the page reports a form that stays shown only once.
const EARLY_FORM_WAIT: std::time::Duration = std::time::Duration::from_secs(60);

/// Hand the person's sign-ins and login forms to the app as
/// [`ViewEvent::SignedIn`] and [`ViewEvent::LoginForm`], under the service
/// tab whose view they happened in.
async fn relay_logins(
    mut logins: broadcast::Receiver<(TabId, LoginEvent)>,
    views: Weak<HostedViews>,
    events: broadcast::Sender<ViewEvent>,
) {
    // A new tab's page shows its form before the service tab is recorded,
    // which happens once it has loaded. Such forms wait here, oldest first.
    let mut early: Vec<(TabId, LoginForm, std::time::Instant)> = Vec::new();
    // The native pages whose last report showed a login form.
    let mut showing: std::collections::HashSet<TabId> = std::collections::HashSet::new();
    loop {
        let Some(hosted) = views.upgrade() else {
            return;
        };
        early.retain(|(page, form, since)| match hosted.service_tab(page) {
            Some(tab) => {
                let _ = events.send(ViewEvent::LoginForm(Tab(tab), form.clone()));
                false
            }
            None => since.elapsed() < EARLY_FORM_WAIT,
        });
        drop(hosted);
        let received = if early.is_empty() {
            logins.recv().await
        } else {
            match tokio::time::timeout(std::time::Duration::from_millis(50), logins.recv()).await {
                Ok(received) => received,
                Err(_) => continue,
            }
        };
        let (page, event) = match received {
            Ok(event) => event,
            // A missed event only misses its offer.
            Err(broadcast::error::RecvError::Lagged(_)) => continue,
            Err(broadcast::error::RecvError::Closed) => return,
        };
        let Some(hosted) = views.upgrade() else {
            return;
        };
        if let LoginEvent::Form(form) = &event {
            // Each document reports on load that it shows no form; that
            // matters only to withdraw a form or a password field an
            // earlier report showed.
            if form.shown || form.password_field {
                showing.insert(page.clone());
            } else if !showing.remove(&page) {
                continue;
            }
            // A newer form report for the page replaces a waiting one.
            early.retain(|(waiting, ..)| *waiting != page);
        } else {
            // A sign-in had a password field, even one that came and went
            // between two form reports: the next "no form" report counts.
            showing.insert(page.clone());
        }
        let Some(tab) = hosted.service_tab(&page).map(Tab) else {
            if let LoginEvent::Form(form) = event {
                early.push((page, form, std::time::Instant::now()));
            }
            continue;
        };
        let _ = events.send(match event {
            LoginEvent::SignedIn(sign_in) => ViewEvent::SignedIn(tab, sign_in),
            LoginEvent::Form(form) => ViewEvent::LoginForm(tab, form),
        });
    }
}

/// Hands on what the pages ask under the ids of their service tabs.
async fn name_files(
    mut asked: mpsc::UnboundedReceiver<FileEvent>,
    events: mpsc::UnboundedSender<FileEvent>,
    answers: FileAnswers,
    views: Weak<HostedViews>,
) {
    loop {
        let event = tokio::select! {
            event = asked.recv() => event,
            () = events.closed() => return answers.0.detach(),
        };
        let Some(mut event) = event else { return };
        if let FileEvent::Asked(request) = &mut event {
            let named = tokio::select! {
                named = HostedViews::named(&views, &request.tab, EARLY_FILE_WAIT) => named,
                () = events.closed() => return answers.0.detach(),
            };
            let Some(tab) = named else {
                answers.answer(request.id, AppAnswer::Refuse);
                continue;
            };
            request.tab = TabId(tab);
        }
        if events.send(event).is_err() {
            return answers.0.detach();
        }
    }
}

impl ViewHost for AppKitHost {
    type Parent = NSView;

    fn mount(&self, tab: &Tab, parent: &NSView, bounds: Bounds) -> Result<()> {
        let frame = frame(bounds)?;
        let view = self.view(tab)?;
        if parent.isDescendantOf(&view) {
            return Err(Error::InvalidParent);
        }
        // SAFETY: AppKit owns the superview on the main thread.
        let current = unsafe { view.superview() };
        let in_parent = current.is_some_and(|view| std::ptr::eq(&*view, parent));
        if !in_parent {
            // A docked inspector would stay behind in the old parent.
            inspector::close(&view);
            parent.addSubview(&view);
        }
        // WebKit splits the parent between the page and a docked inspector.
        // Resetting the page's frame here would cover the inspector until
        // WebKit splits it again.
        if !inspector::is_docked(&view) {
            set_automatic_frame(&view, frame);
        }
        if let Some(views) = self.views.upgrade() {
            views.mounted.notify_waiters();
        }
        Ok(())
    }

    fn set_bounds(&self, tab: &Tab, bounds: Bounds) -> Result<()> {
        let view = self.view(tab)?;
        require_mounted(&view, tab)?;
        let frame = frame(bounds)?;
        // A docked inspector shares these bounds; WebKit sizes the page.
        if !inspector::is_docked(&view) {
            set_automatic_frame(&view, frame);
        }
        Ok(())
    }

    fn focus(&self, tab: &Tab) -> Result<()> {
        let view = self.view(tab)?;
        require_mounted(&view, tab)?;
        let window = view.window().ok_or(Error::FocusRejected)?;
        if window.makeFirstResponder(Some(&view)) {
            Ok(())
        } else {
            Err(Error::FocusRejected)
        }
    }

    /// Enable inspection, then select the tab in Safari's Develop menu.
    /// Disabling inspection closes an open inspector for this view.
    fn devtools(&self, tab: &Tab, enabled: bool) -> Result<()> {
        let view = self.view(tab)?;
        require_mounted(&view, tab)?;
        if !set_inspectable(&view, enabled) {
            return Err(Error::InspectorUnavailable);
        }
        Ok(())
    }

    fn inspector(&self, tab: &Tab, open: bool) -> Result<()> {
        let view = self.view(tab)?;
        require_mounted(&view, tab)?;
        if !open {
            inspector::close(&view);
        } else if !inspector::show(&view) {
            return Err(Error::InspectorUnavailable);
        }
        Ok(())
    }

    fn inspector_open(&self, tab: &Tab) -> bool {
        self.view(tab).is_ok_and(|view| inspector::is_open(&view))
    }

    fn unmount(&self, tab: &Tab) -> Result<()> {
        self.clear_agent_cursor(tab);
        let view = self.view(tab)?;
        // A docked inspector stays in the parent when its page leaves.
        inspector::close(&view);
        set_inspectable(&view, false);
        view.removeFromSuperview();
        Ok(())
    }
}

fn frame(bounds: Bounds) -> Result<NSRect> {
    let Bounds {
        x,
        y,
        width,
        height,
    } = bounds;
    if ![x, y, width, height].into_iter().all(f64::is_finite) || width < 0.0 || height < 0.0 {
        return Err(Error::InvalidBounds);
    }
    Ok(NSRect::new(NSPoint::new(x, y), NSSize::new(width, height)))
}

fn require_mounted(view: &NSView, tab: &Tab) -> Result<()> {
    // SAFETY: AppKit owns the superview on the main thread.
    let detached = unsafe { view.superview() }.is_none();
    // A view parked for an agent's input is not where the app mounted it.
    if detached || (view.window().is_some() && off_screen(view)) {
        return Err(Error::NotMounted(tab.0.clone()));
    }
    Ok(())
}

fn set_inspectable(view: &WKWebView, enabled: bool) -> bool {
    if !view.respondsToSelector(sel!(setInspectable:)) {
        return false;
    }
    // SAFETY: the view is main-thread-only and supports this selector.
    unsafe { view.setInspectable(enabled) };
    true
}

#[cfg(test)]
mod tests {
    use clast_browser_engine_hosted::declared_capability;

    use super::*;

    /// The shell declares exactly what its engine implements (#947): an
    /// engine capability no host can declare would be silently dropped, and
    /// a declared one the engine lacks would fail as `Unsupported`.
    #[test]
    fn the_hello_declares_what_the_webkit_engine_implements() {
        for capability in WebKitEngine::CAPABILITIES {
            assert!(
                declared_capability(capability.name()).is_some(),
                "a host cannot declare {capability:?}"
            );
        }
        let declared = declared_capabilities(false, false, false);
        assert!(!declared.contains(&"fill_login"), "{declared:?}");
        assert!(declared_capabilities(true, false, false).contains(&"fill_login"));
        // Never the person's profile, whose cookies a revoke would delete.
        assert!(!declared_capabilities(true, false, false).contains(&"site_cookies"));
        assert!(declared_capabilities(false, true, false).contains(&"site_cookies"));
        for files in ["downloads", "file_picker"] {
            assert!(!declared.contains(&files), "the app answers its own");
            assert!(declared_capabilities(false, true, true).contains(&files));
            assert!(declared_capability(files).is_some());
        }
        assert!(declared_capability("site_cookies").is_some());
        let from_engine: Vec<Capability> = declared
            .iter()
            .filter(|n| !HOST_PROVIDED.contains(n))
            .map(|n| declared_capability(n).unwrap())
            .collect();
        assert_eq!(from_engine, WebKitEngine::available_capabilities());
        let no_capability = ["pointer_hold", "hide_held", GRANT_ENDED, "close_ends_load"];
        for name in HOST_PROVIDED.iter().filter(|n| !no_capability.contains(n)) {
            assert!(declared_capability(name).is_some(), "{name}");
        }
        // Without it the service shows what the page copied of a password.
        for name in ["select_option", "hide_held"] {
            assert!(declared.contains(&name), "{declared:?}");
        }
    }
}
