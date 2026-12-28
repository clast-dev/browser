//! The shell's personal Chromium process and persistent profile.

use std::collections::HashSet;
use std::os::unix::fs::DirBuilderExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

pub(crate) mod files;
mod host;
#[cfg(target_os = "macos")]
pub mod webkit;

use self::files::Desk;
pub use self::files::{FileAnswers, FileEvent, FileRequest, next_file_request};
pub use self::host::{Pages, TabHost, service_tab};
pub use clast_browser_engine::{
    AppAnswer, AppWant, Bounds, DOWNLOAD_STARTED, DriveInput, Driven, EngineError, FrameStream,
    LoadState, Popup, SearchLink, TabEvent, TabEventKind, TabId, TabInfo,
};
use clast_browser_engine::{Context, Engine, Result as EngineResult};
use clast_browser_engine_chromium::{
    Chromium, ChromiumContext, HeldChrome, LaunchOptions, default_cache_dir, hold_chrome,
};
use tokio::sync::{Notify, broadcast, mpsc, watch};

/// Only presentation and navigation reach the window. Opening, closing
/// and the lifetime of the profile stay with the view host. The service
/// reaches a tab only while a [`TabHost`] serves it.
///
/// The second field has the tabs whose dialogs an agent answers.
pub struct PersonalContext(
    ChromiumContext,
    Mutex<HashSet<TabId>>,
    Option<Asking>,
    Loading,
);

/// Which tabs load, also those no window shows meanwhile.
struct Loading(watch::Receiver<HashSet<TabId>>, tokio::task::JoinHandle<()>);

impl Loading {
    fn follow(context: &ChromiumContext) -> Self {
        let (sender, loading) = watch::channel(HashSet::new());
        let events = context.events();
        let task = tokio::spawn(async move {
            let Ok(mut events) = events else { return };
            loop {
                let (tab, loads) = match events.recv().await {
                    Ok(TabEvent { tab, kind }) => match kind {
                        TabEventKind::NavigationStarted { .. } => (tab, true),
                        TabEventKind::Load(state) => (tab, state != LoadState::Complete),
                        // The end of the load may be among the missed events,
                        // and a tab that seems to load for good could not be
                        // reloaded.
                        TabEventKind::NavigationFailed { .. }
                        | TabEventKind::Closed
                        | TabEventKind::Missed => (tab, false),
                        _ => continue,
                    },
                    Err(broadcast::error::RecvError::Lagged(_)) => {
                        sender.send_replace(HashSet::new());
                        continue;
                    }
                    Err(broadcast::error::RecvError::Closed) => return,
                };
                sender.send_if_modified(|loading| match loads {
                    true => loading.insert(tab),
                    false => loading.remove(&tab),
                });
            }
        });
        Self(loading, task)
    }
}

impl Drop for Loading {
    fn drop(&mut self) {
        self.1.abort();
    }
}

/// How long Chromium gets to say which tabs pages opened.
const SETTLE_WITHIN: Duration = Duration::from_secs(2);

/// The desk, and this context's number there.
struct Asking(Arc<Desk>, u64);

/// What [`PersonalContext::dismiss_dialog`] did with an open dialog, by its
/// kind.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DialogOutcome {
    Dismissed(&'static str),
    /// An agent has the tab and answers it.
    Left(&'static str),
}

impl PersonalContext {
    fn new(context: ChromiumContext, desk: Option<&Arc<Desk>>, changed: &Arc<Notify>) -> Self {
        let changed = changed.clone();
        context.observe_tabs(Box::new(move |_, _| changed.notify_one()));
        let asking = desk.map(|desk| {
            let (sink, number) = desk.sink();
            context.set_app_requests(sink);
            context.close_download_tabs();
            Asking(desk.clone(), number)
        });
        let loading = Loading::follow(&context);
        Self(context, Mutex::default(), asking, loading)
    }

    /// The tabs that load now.
    pub fn loading(&self) -> watch::Receiver<HashSet<TabId>> {
        self.3.0.clone()
    }

    /// Whether `tab` waits for a page that has yet to replace the one it
    /// shows. Holds where [`PersonalContext::loading`] missed events.
    pub async fn opening(&self, tab: &TabId) -> bool {
        self.0.opening(tab).await.unwrap_or(false)
    }

    /// Whether `tab` has no page because its page crashed.
    pub async fn crashed(&self, tab: &TabId) -> bool {
        self.0.crashed(tab).await.unwrap_or(false)
    }

    /// Whether a download goes on that the person wants.
    fn saving(&self) -> bool {
        let asking = self.2.as_ref();
        asking.is_some_and(|Asking(desk, number)| desk.saving(*number))
    }

    /// Whether it has no tab and no wanted download. A page may have opened a
    /// tab just before the last one closed.
    async fn unused(&self) -> bool {
        if self.saving() {
            return false;
        }
        let _ = tokio::time::timeout(SETTLE_WITHIN, self.0.settle_popups()).await;
        self.0.tab_ids().await.is_empty() && !self.saving()
    }

    /// An agent put files in an input of `tab`, whose question may be open.
    fn uploaded(&self, tab: &TabId) {
        if let Some(Asking(desk, number)) = &self.2 {
            desk.uploaded(*number, tab);
        }
    }

    /// Who acts in `tab` now, so who a file picker that opens is for. A tab
    /// somebody acts in is not there for a download only.
    fn acts(&self, tab: &TabId, agent: bool) {
        self.0.keep_tab(tab);
        if let Some(Asking(desk, number)) = &self.2 {
            desk.acts(*number, tab, agent);
        }
    }

    fn person_acts(&self, tab: &TabId, input: &DriveInput) {
        use DriveInput::{Copy, Move, Scale, Up, Wheel};
        // What only looks, or ends what began before, may come at any time.
        let looks = matches!(input, Move { .. } | Wheel(..) | Scale(_) | Copy { .. });
        if !looks && !matches!(input, Up { .. }) {
            self.acts(tab, false);
        }
    }

    fn closed(&self, tab: &TabId) {
        if let Some(Asking(desk, number)) = &self.2 {
            desk.closed(*number, tab);
        }
    }

    pub fn events(&self) -> EngineResult<tokio::sync::broadcast::Receiver<TabEvent>> {
        self.0.events()
    }

    pub async fn frames(&self, tab: &TabId) -> EngineResult<FrameStream> {
        self.0.frames(tab).await
    }

    /// Lays the tab out for the view showing it: its size in points and
    /// the display's pixels per point.
    pub async fn set_view(&self, tab: &TabId, css: [f64; 2], scale: f64) -> EngineResult<()> {
        self.0.set_view(tab, css, scale).await
    }

    pub async fn tab_info(&self, tab: &TabId) -> EngineResult<TabInfo> {
        self.0.tab_info(tab).await
    }

    pub async fn search_link(&self, tab: &TabId) -> EngineResult<Option<SearchLink>> {
        self.0.search_link(tab).await
    }

    /// The streamed view has no native dialog sheet. Never approve a prompt
    /// on the person's behalf, or leave the renderer blocked on its answer,
    /// unless an agent has the tab and answers it.
    pub async fn dismiss_dialog(&self, tab: &TabId) -> EngineResult<Option<DialogOutcome>> {
        let Some(dialog) = self.0.dialog(tab).await? else {
            return Ok(None);
        };
        let kind = dialog.kind.name();
        if self.agent_answers().contains(tab) {
            return Ok(Some(DialogOutcome::Left(kind)));
        }
        self.0.answer_dialog(tab, false, None).await?;
        Ok(Some(DialogOutcome::Dismissed(kind)))
    }

    fn agent_answers(&self) -> std::sync::MutexGuard<'_, HashSet<TabId>> {
        self.1.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Whether an agent answers `tab`'s dialogs. True when one did and none
    /// does any more.
    fn leave_dialogs(&self, tab: &TabId, leave: bool) -> bool {
        let mut answers = self.agent_answers();
        if leave {
            answers.insert(tab.clone());
            return false;
        }
        answers.remove(tab)
    }

    pub async fn navigate(&self, tab: &TabId, url: &str) -> EngineResult<()> {
        self.0.navigate(tab, url).await
    }

    pub async fn back(&self, tab: &TabId) -> EngineResult<()> {
        self.0.back(tab).await
    }

    pub async fn forward(&self, tab: &TabId) -> EngineResult<()> {
        self.0.forward(tab).await
    }

    pub async fn reload(&self, tab: &TabId) -> EngineResult<()> {
        self.0.reload(tab).await
    }

    pub async fn stop(&self, tab: &TabId) -> EngineResult<()> {
        self.0.stop(tab).await
    }

    pub async fn drive(&self, tab: &TabId, input: &DriveInput) -> EngineResult<Driven> {
        self.person_acts(tab, input);
        self.0.drive(tab, input).await
    }

    pub async fn drive_popups(&self, tab: &TabId, input: &DriveInput) -> EngineResult<Driven> {
        self.person_acts(tab, input);
        self.0.drive_popups(tab, input).await
    }
}

/// Owns the window's personal browser. The service has no session, token or
/// agent endpoint for a tab that nobody shares.
pub struct Personal {
    profile: PathBuf,
    /// Asks the window about downloads and file pickers.
    desk: Option<Arc<Desk>>,
    running: Option<Running>,
}

struct Running {
    /// Once set, it is only there to be closed.
    ending: bool,
    desk: Option<Arc<Desk>>,
    isolated: Vec<Session>,
    /// Told when a tab of any session opens or closes.
    changed: Arc<Notify>,
    engine: Chromium,
    context: Arc<PersonalContext>,
    tabs: HashSet<TabId>,
    _held: HeldChrome,
}

struct Session {
    context: Arc<PersonalContext>,
    tabs: HashSet<TabId>,
}

impl Personal {
    /// Resolves when [`Personal::sync_pages`] may have something new, or
    /// Chromium is gone.
    pub async fn pages_changed(&self) {
        let Some(running) = &self.running else {
            return std::future::pending().await;
        };
        tokio::select! {
            () = running.changed.notified() => {}
            () = running.engine.ended() => {}
        }
    }

    /// Waits until each page there is now is a tab [`Personal::sync_pages`]
    /// knows, or refused.
    pub async fn settle_pages(&self) -> Result<(), String> {
        let Some(running) = &self.running else {
            return Ok(());
        };
        let isolated = running.isolated.iter().map(|session| &session.context);
        let settled = async {
            for context in isolated.chain([&running.context]) {
                context.0.settle_popups().await?;
            }
            Ok::<_, EngineError>(())
        };
        match tokio::time::timeout(SETTLE_WITHIN, settled).await {
            Ok(settled) => settled.map_err(|e| e.to_string()),
            Err(_) => Err("Chromium did not list its tabs.".into()),
        }
    }

    /// The tabs that pages opened and those that closed since the last call.
    /// Never waits for a server.
    pub async fn sync_pages(&mut self) -> (Vec<TabId>, Vec<TabId>) {
        let Some(running) = &mut self.running else {
            return Default::default();
        };
        let mut tabs = running.context.0.tab_ids().await;
        for session in &mut running.isolated {
            let now = session.context.0.tab_ids().await;
            let before = std::mem::replace(&mut session.tabs, now);
            for tab in before.difference(&session.tabs) {
                session.context.closed(tab);
            }
            tabs.extend(session.tabs.iter().cloned());
        }
        let opened = tabs.difference(&running.tabs).cloned().collect();
        let closed: Vec<TabId> = running.tabs.difference(&tabs).cloned().collect();
        // Those of an isolated session are told above. No other has their ids.
        for tab in &closed {
            running.context.closed(tab);
        }
        running.tabs = tabs;
        self.end_unused().await;
        (opened, closed)
    }

    /// Ends what no tab and no wanted download needs any more. To be called
    /// after each [`FileEvent::Saved`] too.
    pub async fn end_unused(&mut self) {
        let Some(running) = &mut self.running else {
            return;
        };
        let mut at = 0;
        while let Some(session) = running.isolated.get(at) {
            if session.tabs.is_empty() && session.context.unused().await {
                running.isolated.remove(at);
            } else {
                at += 1;
            }
        }
        if running.tabs.is_empty() && running.isolated.is_empty() && running.context.unused().await
        {
            self.shutdown().await;
        }
    }

    pub fn new(state_dir: PathBuf) -> Self {
        Self {
            profile: state_dir.join("personal-chromium"),
            desk: None,
            running: None,
        }
    }

    /// Has the caller answer the downloads and file pickers of the tabs. To
    /// be called before the first tab opens.
    pub fn answer_files(&mut self) -> (FileAnswers, mpsc::UnboundedReceiver<FileEvent>) {
        let (desk, events) = Desk::new();
        self.desk = Some(desk.clone());
        (FileAnswers(desk), events)
    }

    pub fn context(&self) -> Option<&Arc<PersonalContext>> {
        let running = self.running.as_ref()?;
        (!running.engine.exited() && !running.tabs.is_empty()).then_some(&running.context)
    }

    pub fn exited(&self) -> bool {
        self.running
            .as_ref()
            .is_some_and(|running| running.engine.exited())
    }

    pub async fn open(&mut self) -> Result<TabId, String> {
        self.open_in(false).await
    }

    pub async fn open_isolated(&mut self) -> Result<TabId, String> {
        self.open_in(true).await
    }

    pub fn context_for(&self, tab: &TabId) -> Option<&Arc<PersonalContext>> {
        let running = self.running.as_ref()?;
        if running.engine.exited() || !running.tabs.contains(tab) {
            return None;
        }
        Some(running.context_for(tab))
    }

    pub fn is_isolated(&self, tab: &TabId) -> bool {
        self.running
            .as_ref()
            .is_some_and(|r| r.isolated.iter().any(|s| s.tabs.contains(tab)))
    }

    async fn open_in(&mut self, isolated: bool) -> Result<TabId, String> {
        if self
            .running
            .as_ref()
            .is_some_and(|running| running.engine.exited() || running.ending)
        {
            self.shutdown().await;
        }
        if let Some(running) = &mut self.running {
            return running.open(isolated).await;
        }

        let mut running = Running::launch(&self.profile, self.desk.clone()).await?;
        match running.open(isolated).await {
            Ok(tab) => {
                self.running = Some(running);
                Ok(tab)
            }
            Err(error) => {
                running.engine.close().await;
                Err(error)
            }
        }
    }

    pub async fn close(&mut self, tab: &TabId) -> Result<(), String> {
        let Some(running) = &mut self.running else {
            return Ok(());
        };
        if !running.engine.exited() && running.tabs.contains(tab) {
            let closed = running.context_for(tab).0.close_tab(tab).await;
            if !running.engine.exited() {
                closed.map_err(|error| error.to_string())?;
            }
            running.context_for(tab).closed(tab);
            running.tabs.remove(tab);
            for session in &mut running.isolated {
                session.tabs.remove(tab);
            }
        }
        if running.engine.exited() {
            self.shutdown().await;
        }
        self.end_unused().await;
        Ok(())
    }

    pub async fn shutdown(&mut self) {
        if let Some(running) = &mut self.running {
            // Keep the process until it is reaped, even if this call is
            // cancelled. The next open will finish closing it first.
            running.tabs.clear();
            running.ending = true;
            running.engine.close().await;
            self.running = None;
        }
    }
}

impl Running {
    async fn launch(profile: &Path, desk: Option<Arc<Desk>>) -> Result<Self, String> {
        let held = tokio::task::spawn_blocking(|| hold_chrome(&default_cache_dir()))
            .await
            .map_err(|error| error.to_string())?
            .map_err(|error| format!("Could not prepare Chromium: {error}"))?;
        std::fs::DirBuilder::new()
            .mode(0o700)
            .recursive(true)
            .create(profile)
            .map_err(|error| format!("Could not create the personal Chromium profile: {error}"))?;
        let engine = Chromium::launch(
            &held.exe,
            &LaunchOptions {
                profile: Some(profile.to_owned()),
                adopt_popups: true,
                ..LaunchOptions::default()
            },
        )
        .await
        .map_err(|error| error.to_string())?;
        let changed = Arc::new(Notify::new());
        let context = match engine.create_context().await {
            Ok(context) => Arc::new(PersonalContext::new(context, desk.as_ref(), &changed)),
            Err(error) => {
                engine.close().await;
                return Err(error.to_string());
            }
        };
        Ok(Self {
            ending: false,
            desk,
            isolated: Vec::new(),
            changed,
            engine,
            context,
            tabs: HashSet::new(),
            _held: held,
        })
    }

    fn context_for(&self, tab: &TabId) -> &Arc<PersonalContext> {
        self.isolated
            .iter()
            .find(|s| s.tabs.contains(tab))
            .map_or(&self.context, |s| &s.context)
    }

    async fn open(&mut self, isolated: bool) -> Result<TabId, String> {
        if isolated {
            let context = self
                .engine
                .isolated_context()
                .await
                .map_err(|e| e.to_string())?;
            // Before the tab: its page gets the file handling as it opens.
            let context = Arc::new(PersonalContext::new(
                context,
                self.desk.as_ref(),
                &self.changed,
            ));
            let tab = (context.0.open_tab(None).await).map_err(|e| e.to_string())?;
            self.isolated.push(Session {
                context,
                tabs: HashSet::from([tab.clone()]),
            });
            self.tabs.insert(tab.clone());
            return Ok(tab);
        }
        let tab = self
            .context
            .0
            .open_tab(None)
            .await
            .map_err(|error| error.to_string())?;
        self.tabs.insert(tab.clone());
        Ok(tab)
    }
}

// The native shell runs on macOS. Linux CI may lack Chromium's sandbox.
#[cfg(all(test, target_os = "macos"))]
mod tests {
    use super::*;
    use std::process::Command;

    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    use tokio::net::TcpListener;

    #[tokio::test]
    async fn isolated_tabs_never_reuse_the_profile_or_each_other() {
        let state = tempfile::tempdir().unwrap();
        let mut browser = Personal::new(state.path().into());
        let normal = browser.open().await.unwrap();
        let first = browser.open_isolated().await.unwrap();
        let second = browser.open_isolated().await.unwrap();
        assert_ne!(normal, first);
        assert_ne!(first, second);
        let profile = browser.context_for(&normal).unwrap().clone();
        let isolated = browser.context_for(&first).unwrap().clone();
        assert!(!Arc::ptr_eq(&profile, &isolated));
        assert!(!Arc::ptr_eq(
            &isolated,
            browser.context_for(&second).unwrap()
        ));
        assert!(profile.tab_info(&first).await.is_err());
        let origin = storage_fixture().await;
        profile
            .navigate(&normal, &format!("{origin}/write"))
            .await
            .unwrap();
        isolated
            .navigate(&first, &format!("{origin}/read"))
            .await
            .unwrap();
        assert_eq!(isolated.tab_info(&first).await.unwrap().title, "empty");
        isolated
            .navigate(&first, &format!("{origin}/write"))
            .await
            .unwrap();
        let other = browser.context_for(&second).unwrap();
        other
            .navigate(&second, &format!("{origin}/read"))
            .await
            .unwrap();
        assert_eq!(other.tab_info(&second).await.unwrap().title, "empty");
        browser.close(&first).await.unwrap();
        assert!(browser.context_for(&first).is_none());
        browser.close(&normal).await.unwrap();
        browser
            .context_for(&second)
            .unwrap()
            .tab_info(&second)
            .await
            .unwrap();
        browser.close(&second).await.unwrap();
        assert!(browser.context().is_none());
    }

    #[tokio::test]
    async fn uses_one_browser_until_the_last_tab_closes() {
        let state = tempfile::tempdir().unwrap();
        let mut personal = Personal::new(state.path().join("shell"));
        assert!(personal.context().is_none());
        assert!(!state.path().join("shell").exists());
        let first = personal.open().await.unwrap();
        let context = Arc::clone(personal.context().unwrap());
        let second = personal.open().await.unwrap();
        assert_ne!(first, second);
        assert!(Arc::ptr_eq(&context, personal.context().unwrap()));
        assert_eq!(context.0.list_tabs().await.unwrap().len(), 2);

        personal.close(&first).await.unwrap();
        assert!(Arc::ptr_eq(&context, personal.context().unwrap()));
        let remaining = context.0.list_tabs().await.unwrap();
        assert_eq!(remaining.len(), 1);
        assert_eq!(remaining[0].0, second);
        personal.close(&second).await.unwrap();
        assert!(personal.context().is_none());
        assert!(context.0.list_tabs().await.is_err());
    }

    #[tokio::test]
    async fn site_storage_survives_restarting_the_shell_and_stays_in_its_profile() {
        let state = tempfile::tempdir().unwrap();
        let origin = storage_fixture().await;
        let mut personal = Personal::new(state.path().join("shell"));
        let tab = personal.open().await.unwrap();
        let context = personal.context().unwrap();
        context
            .navigate(&tab, &format!("{origin}/write"))
            .await
            .unwrap();
        assert_eq!(
            context.tab_info(&tab).await.unwrap().title,
            "stored fixture=kept",
        );
        personal.shutdown().await;
        drop(personal);

        for (dir, expected) in [("shell", "stored fixture=kept"), ("other", "empty")] {
            let mut personal = Personal::new(state.path().join(dir));
            let tab = personal.open().await.unwrap();
            let context = personal.context().unwrap();
            context
                .navigate(&tab, &format!("{origin}/read"))
                .await
                .unwrap();
            assert_eq!(context.tab_info(&tab).await.unwrap().title, expected);
            personal.close(&tab).await.unwrap();
        }
    }

    #[tokio::test]
    async fn a_crashed_browser_is_replaced_on_the_next_open() {
        let state = tempfile::tempdir().unwrap();
        let mut personal = Personal::new(state.path().to_path_buf());
        personal.open().await.unwrap();
        let before = Arc::clone(personal.context().unwrap());
        let pid = personal.running.as_ref().unwrap().engine.pid().to_string();
        let status = Command::new("kill").args(["-KILL", &pid]).status().unwrap();
        assert!(status.success());

        tokio::time::timeout(Duration::from_secs(10), async {
            while !personal.exited() {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("the killed browser disconnected");
        assert!(personal.context().is_none());
        let tab = personal.open().await.unwrap();
        let context = personal.context().unwrap();
        assert!(!Arc::ptr_eq(&before, context));
        assert_eq!(context.tab_info(&tab).await.unwrap().url, "about:blank",);
        personal.close(&tab).await.unwrap();
    }

    /// Serves `body` as a page, and never answers `/silent`.
    async fn page_beside_a_silent_one(body: &'static str) -> String {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let origin = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                tokio::spawn(async move {
                    let mut stream = BufReader::new(stream);
                    let mut request = String::new();
                    let read = stream.read_line(&mut request).await;
                    if read.is_err() || request.starts_with("GET /silent") {
                        return std::future::pending().await;
                    }
                    let reply = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = stream.write_all(reply.as_bytes()).await;
                });
            }
        });
        origin
    }

    async fn click(browser: &Personal, tab: &TabId) {
        let click = DriveInput::Click {
            at: [40., 40.],
            count: 1,
            extend: false,
        };
        let context = browser.context_for(tab).unwrap();
        context.drive(tab, &click).await.unwrap();
    }

    /// The tabs a page opened, once the window hears of one.
    async fn opened(browser: &mut Personal) -> Vec<TabId> {
        let opened = async {
            loop {
                browser.pages_changed().await;
                let mut opened = browser.sync_pages().await.0;
                if !opened.is_empty() {
                    browser.settle_pages().await.unwrap();
                    opened.extend(browser.sync_pages().await.0);
                    return opened;
                }
            }
        };
        let opened = tokio::time::timeout(Duration::from_secs(5), opened);
        opened.await.expect("a tab, whatever its server does")
    }

    #[tokio::test]
    async fn a_link_to_a_silent_server_opens_a_tab_that_holds_up_no_other() {
        let state = tempfile::tempdir().unwrap();
        let link = "<a href=/silent target=_blank style='position:fixed;inset:0'>open</a>";
        let origin = page_beside_a_silent_one(link).await;
        let mut browser = Personal::new(state.path().into());
        for isolated in [false, true] {
            let tab = browser.open_in(isolated).await.unwrap();
            let context = browser.context_for(&tab).unwrap().clone();
            context.navigate(&tab, &origin).await.unwrap();
            click(&browser, &tab).await;
            let opened = opened(&mut browser).await;
            let [silent] = &opened[..] else {
                panic!("expected one tab, got {opened:?}")
            };
            assert_eq!(browser.is_isolated(silent), isolated);
            assert!(context.loading().borrow().contains(silent));

            let others = async {
                let other = browser.open().await.unwrap();
                let context = browser.context_for(&other).unwrap().clone();
                context.navigate(&other, &origin).await.unwrap();
                browser.close(&other).await.unwrap();
            };
            let others = tokio::time::timeout(Duration::from_secs(5), others);
            others.await.expect("the silent tab holds nothing up");

            context.stop(silent).await.unwrap();
            // What Chromium held back comes with the stop.
            tokio::time::sleep(Duration::from_millis(300)).await;
            assert!(!context.loading().borrow().contains(silent));
            browser.close(silent).await.unwrap();
        }
        browser.shutdown().await;
    }

    #[tokio::test]
    async fn one_click_opens_one_tab_and_a_load_none() {
        let state = tempfile::tempdir().unwrap();
        let mut browser = Personal::new(state.path().into());
        for page in [
            "<body style='position:fixed;inset:0' onclick=\"for (let i = 0; i < 4; i++) window.open('/silent?' + i)\"><script>window.open('/silent')</script>",
            "<body style='position:fixed;inset:0' onclick=\"for (let i = 0; i < 4; i++) window.open('/silent?' + i, '_blank', 'noopener')\">",
        ] {
            let origin = page_beside_a_silent_one(page).await;
            let tab = browser.open().await.unwrap();
            let context = browser.context_for(&tab).unwrap().clone();
            context.navigate(&tab, &origin).await.unwrap();
            browser.settle_pages().await.unwrap();
            assert_eq!(browser.sync_pages().await.0, [], "without a click");
            for _ in 0..2 {
                click(&browser, &tab).await;
                assert_eq!(opened(&mut browser).await.len(), 1);
            }
        }
        browser.shutdown().await;
    }

    #[tokio::test]
    async fn a_tab_opened_just_before_the_last_one_closes_stays() {
        let state = tempfile::tempdir().unwrap();
        let link = "<a href=/silent target=_blank style='position:fixed;inset:0'>open</a>";
        let origin = page_beside_a_silent_one(link).await;
        let mut browser = Personal::new(state.path().into());
        for isolated in [false, true] {
            let tab = browser.open_in(isolated).await.unwrap();
            let context = browser.context_for(&tab).unwrap().clone();
            context.navigate(&tab, &origin).await.unwrap();
            click(&browser, &tab).await;
            browser.close(&tab).await.unwrap();
            let opened = opened(&mut browser).await;
            assert_eq!(opened.len(), 1);
            assert_eq!(browser.is_isolated(&opened[0]), isolated);
            browser.close(&opened[0]).await.unwrap();
            assert!(browser.running.is_none(), "nothing is left");
        }
    }

    async fn storage_fixture() -> String {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let origin = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                tokio::spawn(async move {
                    let mut stream = BufReader::new(stream);
                    let mut request = String::new();
                    if stream.read_line(&mut request).await.is_err() {
                        return;
                    }
                    let set = if request.starts_with("GET /write ") {
                        "localStorage.setItem('test', 'stored'); document.cookie = 'fixture=kept; Max-Age=3600';"
                    } else {
                        ""
                    };
                    let body = format!(
                        "<script>{set}\ndocument.title = (localStorage.getItem('test') || 'empty') + (document.cookie ? ' ' + document.cookie : '');</script>"
                    );
                    let reply = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = stream.write_all(reply.as_bytes()).await;
                });
            }
        });
        origin
    }
}
