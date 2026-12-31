use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use block2::RcBlock;
use clast_browser_engine::passwords::Passwords;
use clast_browser_engine::{
    Capability, Dialog, EVENT_BUFFER, EngineError, Result, StartCheck, TabEvent, TabEventKind,
    TabId, TabInfo, Viewport,
};
use dispatch2::DispatchQueue;
use objc2::rc::{Retained, autoreleasepool};
use objc2::runtime::{AnyObject, NSObjectProtocol, ProtocolObject};
use objc2::{
    ClassType, DefinedClass, MainThreadMarker, MainThreadOnly, Message, define_class, msg_send, sel,
};
use objc2_app_kit::{NSDragOperation, NSEvent, NSImage, NSPasteboard, NSView, NSWindow};
use objc2_foundation::{NSDate, NSError, NSPoint, NSRect, NSSize};
use objc2_web_kit::{
    WKMediaCaptureState, WKMediaPlaybackState, WKUserContentController, WKWebView,
    WKWebViewConfiguration, WKWebsiteDataStore,
};
use tokio::sync::{broadcast, oneshot};

use crate::{
    StoreId, TabRecords, WebKitContext,
    console::ConsoleHandler,
    dialog::{self, DialogDelegate, Shown, Start},
    files::{self, Apps, Asker},
    metadata::{Metadata, TabMetadata},
    navigation::{Navigation, NavigationDelegate},
    network::NetworkDelegate,
    passwords::PasswordHandler,
    picker::Picker,
    popups::PopupHandler,
    records::RawRecords,
    sign_in::{LoginEvent, SignInHandler},
};

pub(super) const TIMEOUT: Duration = Duration::from_secs(30);
/// How often, and how far apart, a refused store removal is tried.
const REMOVE_TRIES: u32 = 20;
const REMOVE_RETRY: Duration = Duration::from_millis(250);

thread_local! {
    static CONTEXTS: RefCell<HashMap<u64, Rc<NativeContext>>> = RefCell::default();
    static NEXT_CONTEXT: Cell<u64> = const { Cell::new(0) };
}

struct NativeContext {
    id: u64,
    store: Retained<WKWebsiteDataStore>,
    next_tab: Cell<u64>,
    tabs: RefCell<Vec<Rc<Tab>>>,
    page_size: Cell<NSSize>,
    events: broadcast::Sender<TabEvent>,
    metadata: broadcast::Sender<(TabId, TabMetadata)>,
    logins: broadcast::Sender<(TabId, LoginEvent)>,
    /// Each tab's open dialog, shared with the context's async handle.
    dialogs: Dialogs,
    /// Whether a window a page opens becomes a tab, shared with that handle.
    popups: Arc<AtomicBool>,
    /// Who answers for its pages' downloads and file pickers.
    apps: RefCell<Option<Apps>>,
}

impl Drop for NativeContext {
    fn drop(&mut self) {
        if let Some(apps) = self.apps.take() {
            files::end_context(self.id, &apps);
        }
    }
}

/// Each tab's open dialog, readable off the AppKit thread.
pub(super) type Dialogs = Arc<Mutex<HashMap<TabId, Shown>>>;

struct Tab {
    id: TabId,
    published: Arc<AtomicBool>,
    view: Retained<WKWebView>,
    delegate: Retained<NavigationDelegate>,
    dialogs: Retained<DialogDelegate>,
    console: Retained<ConsoleHandler>,
    network: Option<Retained<NetworkDelegate>>,
    passwords: Retained<PasswordHandler>,
}

define_class!(
    // SAFETY: WKWebView is subclassable and owned by the AppKit thread.
    #[unsafe(super(WKWebView))]
    #[name = "ClastPageView"]
    #[thread_kind = MainThreadOnly]
    #[ivars = Cell<Option<NSRect>>]
    struct PageView;

    impl PageView {
        #[unsafe(method(resizeWithOldSuperviewSize:))]
        fn resize_with_parent(&self, old: NSSize) {
            // The shell resizes the parent before supplying new bounds.
            // Don't let its width and height autoresizing mask stretch an
            // explicit viewport in between.
            if self.ivars().get().is_none() {
                // SAFETY: forward AppKit's resize to WebKit as usual.
                unsafe { msg_send![super(self), resizeWithOldSuperviewSize: old] }
            }
        }

        #[unsafe(method(viewWillMoveToSuperview:))]
        fn will_move_to_superview(&self, parent: Option<&NSView>) {
            release_held(self);
            // SAFETY: forward AppKit's lifecycle callback to WebKit.
            unsafe { msg_send![super(self), viewWillMoveToSuperview: parent] }
        }

        #[unsafe(method(viewWillMoveToWindow:))]
        fn will_move_to_window(&self, window: Option<&NSWindow>) {
            release_held(self);
            // SAFETY: forward AppKit's lifecycle callback to WebKit.
            unsafe { msg_send![super(self), viewWillMoveToWindow: window] }
        }

        #[unsafe(method(mouseDown:))]
        fn mouse_down(&self, event: &NSEvent) {
            crate::pointer::note_button(event, true);
            crate::pointer::note_press(self, event);
            if crate::pointer::picks(self, event) {
                return;
            }
            // SAFETY: forward the press to WebKit.
            unsafe { msg_send![super(self), mouseDown: event] }
        }

        #[unsafe(method(mouseDragged:))]
        fn mouse_dragged(&self, event: &NSEvent) {
            if !crate::pointer::drags_pick(self, event) {
                // SAFETY: forward the move to WebKit.
                unsafe { msg_send![super(self), mouseDragged: event] }
            }
        }

        #[unsafe(method(rightMouseDown:))]
        fn right_mouse_down(&self, event: &NSEvent) {
            crate::pointer::note_press(self, event);
            if crate::pointer::picks(self, event) {
                return;
            }
            // SAFETY: forward the press to WebKit.
            unsafe { msg_send![super(self), rightMouseDown: event] }
        }

        #[unsafe(method(rightMouseUp:))]
        fn right_mouse_up(&self, event: &NSEvent) {
            if !crate::pointer::releases_pick(self, event) {
                // SAFETY: forward the release to WebKit.
                unsafe { msg_send![super(self), rightMouseUp: event] }
            }
        }

        #[unsafe(method(otherMouseDown:))]
        fn other_mouse_down(&self, event: &NSEvent) {
            if !crate::pointer::picks(self, event) {
                // SAFETY: forward the press to WebKit.
                unsafe { msg_send![super(self), otherMouseDown: event] }
            }
        }

        #[unsafe(method(otherMouseUp:))]
        fn other_mouse_up(&self, event: &NSEvent) {
            if !crate::pointer::releases_pick(self, event) {
                // SAFETY: forward the release to WebKit.
                unsafe { msg_send![super(self), otherMouseUp: event] }
            }
        }

        #[unsafe(method(keyDown:))]
        fn key_down(&self, event: &NSEvent) {
            let person = !crate::keys::is_ours(event);
            crate::navigation::note_use(self, person);
            if person && crate::navigation::with_picker(self, |picker| picker.key_down(self, event)) == Some(true) {
                return;
            }
            // SAFETY: forward the key to WebKit.
            unsafe { msg_send![super(self), keyDown: event] }
        }

        #[unsafe(method(keyUp:))]
        fn key_up(&self, event: &NSEvent) {
            if !crate::keys::is_ours(event)
                && crate::navigation::with_picker(self, |picker| picker.key_up(event)) == Some(true)
            {
                return;
            }
            // SAFETY: forward the release to WebKit.
            unsafe { msg_send![super(self), keyUp: event] }
        }

        #[unsafe(method(mouseUp:))]
        fn mouse_up(&self, event: &NSEvent) {
            crate::pointer::note_button(event, false);
            if crate::pointer::releases_pick(self, event) {
                return;
            }
            // SAFETY: forward the release to WebKit.
            unsafe { msg_send![super(self), mouseUp: event] }
        }

        /// A person's drag ends here, without a `mouseUp:`. The engine's own
        /// have no session.
        #[unsafe(method(draggingSession:endedAtPoint:operation:))]
        fn drag_ended(&self, session: Option<&AnyObject>, at: NSPoint, operation: NSDragOperation) {
            if session.is_some() {
                crate::pointer::person_released();
            }
            // SAFETY: forward AppKit's call to the dragging source.
            unsafe {
                msg_send![super(self), draggingSession: session, endedAtPoint: at,
                    operation: operation]
            }
        }

        /// How WebKit on older macOS starts a page's drag.
        #[unsafe(method(dragImage:at:offset:event:pasteboard:source:slideBack:))]
        fn drag_image(
            &self,
            image: &NSImage,
            at: NSPoint,
            offset: NSSize,
            event: Option<&NSEvent>,
            pasteboard: &NSPasteboard,
            source: &AnyObject,
            slide_back: bool,
        ) {
            if crate::pointer::begin_drag(self, event) {
                return;
            }
            // SAFETY: a person's drag, forwarded to AppKit as WebKit asked.
            unsafe {
                msg_send![super(self), dragImage: image, at: at, offset: offset, event: event,
                    pasteboard: pasteboard, source: source, slideBack: slide_back]
            }
        }

        /// How newer WebKit does. Its items are placeholders: the data is on
        /// the drag pasteboard. WebKit takes no session for an answer.
        #[unsafe(method(beginDraggingSessionWithItems:event:source:))]
        fn begin_dragging(
            &self,
            items: &AnyObject,
            event: Option<&NSEvent>,
            source: &AnyObject,
        ) -> *mut AnyObject {
            if crate::pointer::begin_drag(self, event) {
                return std::ptr::null_mut();
            }
            // SAFETY: a person's drag, forwarded to AppKit as WebKit asked.
            unsafe {
                msg_send![super(self), beginDraggingSessionWithItems: items, event: event,
                    source: source]
            }
        }

        #[unsafe(method(_web_didPerformDragOperation:))]
        fn did_perform_drag(&self, handled: bool) {
            crate::drag::performed(self);
            // SAFETY: forward WebKit's own callback, which it just called.
            unsafe { msg_send![super(self), _web_didPerformDragOperation: handled] }
        }
    }
);

/// Remember the host's latest layout during an override. The page's top
/// left stays aligned with its slot even when the viewport is taller.
pub fn set_automatic_frame(view: &WKWebView, frame: NSRect) {
    if let Some(page) = view.downcast_ref::<PageView>()
        && page.ivars().get().is_some()
    {
        page.place(frame, view.frame().size);
    } else {
        view.setFrame(frame);
    }
}

impl PageView {
    fn place(&self, automatic: NSRect, size: NSSize) {
        self.ivars().set(Some(automatic));
        let mut origin = automatic.origin;
        // SAFETY: AppKit owns the parent on the main thread.
        if unsafe { self.superview() }.is_some_and(|parent| !parent.isFlipped()) {
            origin.y += automatic.size.height - size.height;
        }
        self.setFrame(NSRect::new(origin, size));
    }

    fn apply_viewport(&self, viewport: Option<Viewport>) {
        let scale = viewport.map_or(0.0, |v| v.scale);
        // SAFETY: set_viewport checked WKWebView's CGFloat setter. Zero
        // clears its override so the display supplies the scale again.
        unsafe {
            let _: () = msg_send![self, _setOverrideDeviceScaleFactor: scale];
        }
        if let Some(v) = viewport {
            let automatic = self.ivars().get().unwrap_or_else(|| self.frame());
            self.place(automatic, NSSize::new(v.width.into(), v.height.into()));
        } else if let Some(automatic) = self.ivars().take() {
            self.setFrame(automatic);
        }
    }
}

pub(super) fn supports_viewport() -> bool {
    WKWebView::class().responds_to(sel!(_setOverrideDeviceScaleFactor:))
}

pub(super) async fn set_viewport(id: u64, tab: &TabId, viewport: Option<Viewport>) -> Result<()> {
    if !supports_viewport() {
        return Err(EngineError::Unsupported(Capability::SetViewport));
    }
    if viewport.is_some_and(|size| !size.is_valid()) {
        return Err(EngineError::Engine("invalid viewport".into()));
    }
    let check = StartCheck::current();
    let (rendered, frame) = oneshot::channel();
    with_tab(id, tab, "set viewport", move |view, _, reply| {
        let _ = reply.send(check.run().map(|()| {
            let page = view
                .downcast_ref::<PageView>()
                .expect("a tab owns a PageView");
            page.apply_viewport(viewport);
            // WebKit can capture at the new size before the page receives
            // its resize event. Give windowed pages a rendering turn first.
            if view.window().is_some_and(|window| window.isVisible()) {
                crate::page::evaluate_async_script(
                    view,
                    "return new Promise(resolve => requestAnimationFrame(() => resolve('')))",
                    move |_| {
                        let _ = rendered.send(());
                    },
                );
            }
        }));
    })
    .await?;
    // The native change already took effect. A dialog, navigation or
    // throttled page must not hold up the reply or turn it into a failure.
    let _ = tokio::time::timeout(Duration::from_millis(150), frame).await;
    Ok(())
}

impl Tab {
    /// A tab in `context`, numbered `context_id`. A popup's view must be
    /// made from the configuration WebKit gave for it (`popup`), which
    /// already has the store; it gets its own scripts and handlers.
    fn new(
        mtm: MainThreadMarker,
        id: TabId,
        context_id: u64,
        context: &NativeContext,
        popup: Option<(&WKWebViewConfiguration, TabId)>,
    ) -> Self {
        let frame = NSRect::new(NSPoint::ZERO, context.page_size.get());
        let (base, opener) = popup.unzip();
        // SAFETY: the marker proves main-thread access. Configure the
        // store before WebKit copies the configuration, and retain its weak delegate.
        let (view, delegate, console, passwords, popups) = unsafe {
            let config = match base {
                Some(base) => {
                    // The opener's scripts would name the opener's tab.
                    base.setUserContentController(&WKUserContentController::new(mtm));
                    base.retain()
                }
                None => {
                    let config = WKWebViewConfiguration::new(mtm);
                    config.setWebsiteDataStore(&context.store);
                    config
                }
            };
            // WebKit on macOS lets a page open windows without a click
            // unless asked; with this its popup blocker decides.
            config
                .preferences()
                .setJavaScriptCanOpenWindowsAutomatically(false);
            crate::keys::install(&config);
            crate::pointer::install(&config);
            let missing = crate::unthrottle::configure(&config);
            let passwords = PasswordHandler::install(&config);
            let events = context.events.downgrade();
            let picker = Picker::install(&config, id.clone(), events, passwords.clone());
            SignInHandler::install(&config, id.clone(), context.logins.downgrade());
            let console = ConsoleHandler::install(&config);
            let popups = PopupHandler::install(&config);
            let metadata = Metadata::new(id.clone(), opener, context.metadata.downgrade());
            let delegate = NavigationDelegate::new(mtm, context_id, id.clone(), picker, metadata);
            let this = PageView::alloc(mtm).set_ivars(Cell::new(None));
            let view: Retained<PageView> =
                msg_send![super(this), initWithFrame: frame, configuration: &*config];
            let view = Retained::into_super(view);
            crate::unthrottle::finish(&view, missing);
            view.setNavigationDelegate(Some(ProtocolObject::from_ref(&*delegate)));
            delegate.observe(&view);
            (view, delegate, console, passwords, popups)
        };
        let network = NetworkDelegate::install(mtm, &view, delegate.revision_cell());
        let dialogs = DialogDelegate::new(mtm, context_id, id.clone(), context.events.downgrade());
        popups.report_to(&dialogs);
        // SAFETY: the view and its weak UI delegate, retained by this tab,
        // stay on the AppKit thread.
        unsafe { view.setUIDelegate(Some(ProtocolObject::from_ref(&*dialogs))) };
        context
            .dialogs
            .lock()
            .unwrap()
            .insert(id.clone(), dialogs.shown());
        Self {
            id,
            published: Arc::default(),
            view,
            delegate,
            dialogs,
            console,
            network,
            passwords,
        }
    }

    fn records(&self) -> RawRecords {
        RawRecords {
            records: TabRecords {
                console: self.console.messages(),
                network: self.network.as_ref().map(|network| network.requests()),
            },
            passwords: self.passwords.held(),
        }
    }
}

/// Releases the button and keys held in `view`, which is about to detach or
/// close. The button first: it comes up with the modifiers still held.
fn release_held(view: &WKWebView) {
    crate::pointer::release_now(view);
    crate::keys::release_now(view);
}

impl Drop for Tab {
    fn drop(&mut self) {
        release_held(&self.view);
        self.delegate.unobserve(&self.view);
        self.delegate.picker().close(&self.view);
        self.delegate.close(&self.id.0);
        // The page waits on its dialog's answer; it must have one.
        self.dialogs.close();
        self.delegate.end_picker();
        // SAFETY: only the main-thread registry and its callbacks own tabs.
        unsafe {
            self.view.setNavigationDelegate(None);
            self.view.setUIDelegate(None);
            self.view.stopLoading();
        }
        // A button held down in it goes with it.
        crate::pointer::forget(&self.view);
        crate::drag::pressed(&self.view);
        // A docked inspector would stay behind in the superview.
        crate::inspector::close(&self.view);
        self.view.removeFromSuperview();
    }
}

impl NativeContext {
    fn tab(&self, id: &TabId, include_opening: bool) -> Result<Rc<Tab>> {
        self.tabs
            .borrow()
            .iter()
            .find(|tab| tab.id == *id && (include_opening || tab.published.load(Ordering::Relaxed)))
            .cloned()
            .ok_or_else(|| EngineError::UnknownTab(id.0.clone()))
    }

    fn remove_tab(&self, id: &TabId) -> Result<()> {
        let mut tabs = self.tabs.borrow_mut();
        let index = tabs
            .iter()
            .position(|tab| tab.id == *id)
            .ok_or_else(|| EngineError::UnknownTab(id.0.clone()))?;
        let tab = tabs.remove(index);
        drop(tabs);
        self.dialogs.lock().unwrap().remove(id);
        drop(tab);
        Ok(())
    }
}

// The queue carries Rust values only. AppKit objects are created, used and
// dropped inside work running on the process's main thread.
pub(super) fn dispatch(work: impl FnOnce(MainThreadMarker) + Send + 'static) {
    DispatchQueue::main().exec_async(move || {
        let mtm = MainThreadMarker::new().expect("main dispatch queue runs on the AppKit thread");
        autoreleasepool(|_| work(mtm));
    });
}

pub(super) async fn request<T: Send + 'static>(
    operation: &'static str,
    work: impl FnOnce(MainThreadMarker, oneshot::Sender<Result<T>>) + Send + 'static,
) -> Result<T> {
    let (reply, receive) = oneshot::channel();
    dispatch(move |mtm| {
        if !reply.is_closed() {
            work(mtm, reply);
        }
    });
    tokio::time::timeout(TIMEOUT, receive)
        .await
        .map_err(|_| EngineError::Timeout(operation.into()))?
        .map_err(|_| EngineError::Engine(format!("WebKit dropped the reply to {operation}")))?
}

fn context(id: u64, _: MainThreadMarker) -> Result<Rc<NativeContext>> {
    CONTEXTS
        .with(|contexts| contexts.borrow().get(&id).cloned())
        .ok_or_else(|| EngineError::Engine("WebKit context is closed".into()))
}

/// Runs `work` on the tab's view on AppKit without waiting for it: cleanup
/// that must happen even after its caller stopped waiting.
pub(super) fn on_view(id: u64, tab: &TabId, work: impl FnOnce(&WKWebView) + Send + 'static) {
    let tab = tab.clone();
    dispatch(move |mtm| {
        if let Ok(view) = tab_view(id, mtm, &tab) {
            work(&view);
        }
    });
}

pub(super) fn observe_outline(
    id: u64,
    mtm: MainThreadMarker,
    tab: &TabId,
    observer: std::rc::Weak<dyn Fn([f64; 4])>,
) -> Result<()> {
    context(id, mtm)?
        .tab(tab, false)?
        .delegate
        .picker()
        .observe_outline(observer);
    Ok(())
}

pub(super) fn tab_view(id: u64, mtm: MainThreadMarker, tab: &TabId) -> Result<Retained<WKWebView>> {
    Ok(context(id, mtm)?.tab(tab, false)?.view.clone())
}

pub(super) fn set_page_size(id: u64, mtm: MainThreadMarker, size: NSSize) -> Result<()> {
    context(id, mtm)?.page_size.set(size);
    Ok(())
}

async fn with_context<T: Send + 'static>(
    id: u64,
    operation: &'static str,
    work: impl FnOnce(MainThreadMarker, &NativeContext, oneshot::Sender<Result<T>>) + Send + 'static,
) -> Result<T> {
    request(operation, move |mtm, reply| match context(id, mtm) {
        Ok(context) => work(mtm, &context, reply),
        Err(error) => {
            let _ = reply.send(Err(error));
        }
    })
    .await
}

/// Run a callback with the tab's main-thread view. Only its owned reply crosses threads.
pub(super) async fn with_tab<T: Send + 'static>(
    id: u64,
    tab: &TabId,
    operation: &'static str,
    work: impl FnOnce(&WKWebView, &Retained<NavigationDelegate>, oneshot::Sender<Result<T>>)
    + Send
    + 'static,
) -> Result<T> {
    with_native(id, tab, operation, move |tab, reply| {
        work(&tab.view, &tab.delegate, reply)
    })
    .await
}

/// [`with_tab`] for work the tab's page must answer: while a dialog blocks
/// the page it fails with [`EngineError::DialogOpen`], checked on AppKit
/// right before `work` would run. `blocked` runs on the view instead, for
/// state that must not outlive the refusal, such as a held button. `work`
/// does not run once the caller took `start`.
pub(super) async fn on_page<T: Send + 'static>(
    id: u64,
    tab: &TabId,
    operation: &'static str,
    start: Start,
    blocked: impl FnOnce(&WKWebView) + Send + 'static,
    work: impl FnOnce(&WKWebView, &Retained<NavigationDelegate>, oneshot::Sender<Result<T>>)
    + Send
    + 'static,
) -> Result<T> {
    with_native(
        id,
        tab,
        operation,
        move |tab, reply| match dialog::refuse_open(tab.dialogs.current()) {
            Ok(()) if start.send() => work(&tab.view, &tab.delegate, reply),
            // A dialog, answered by now, ended the call.
            Ok(()) => {}
            Err(error) => {
                blocked(&tab.view);
                let _ = reply.send(Err(error));
            }
        },
    )
    .await
}

async fn with_native<T: Send + 'static>(
    id: u64,
    tab: &TabId,
    operation: &'static str,
    work: impl FnOnce(&Tab, oneshot::Sender<Result<T>>) + Send + 'static,
) -> Result<T> {
    let tab = tab.clone();
    with_context(id, operation, move |_, context, reply| {
        match context.tab(&tab, false) {
            Ok(tab) => work(&tab, reply),
            Err(error) => {
                let _ = reply.send(Err(error));
            }
        }
    })
    .await
}

pub(super) async fn dialog(id: u64, tab: &TabId) -> Result<Option<(u64, Dialog)>> {
    with_native(id, tab, "read the dialog", |tab, reply| {
        let _ = reply.send(Ok(tab.dialogs.identified()));
    })
    .await
}

/// What the tab recorded. Kept in this process, so an open dialog or a busy
/// page does not hold it up.
pub(super) async fn records(id: u64, tab: &TabId) -> Result<RawRecords> {
    with_native(id, tab, "read the tab's records", |tab, reply| {
        let _ = reply.send(Ok(tab.records()));
    })
    .await
}

pub(super) async fn network_record<T: Send + 'static>(
    id: u64,
    tab: &TabId,
    capability: Capability,
    read: impl FnOnce(&NetworkDelegate, u64) -> Result<T> + Send + 'static,
) -> Result<(T, Passwords)> {
    with_native(id, tab, "read the tab's traffic", move |tab, reply| {
        let result = tab
            .network
            .as_ref()
            .ok_or(EngineError::Unsupported(capability))
            .and_then(|network| read(network, tab.delegate.revision()))
            .map(|record| (record, tab.passwords.held()));
        let _ = reply.send(result);
    })
    .await
}

/// What the tab's password fields held so far, with `seen` of what they hold
/// now.
pub(super) async fn passwords(id: u64, tab: &TabId, seen: Vec<String>) -> Result<Vec<String>> {
    with_native(id, tab, "read what to hide", |tab, reply| {
        let _ = reply.send(Ok(tab.passwords.held_with(seen)));
    })
    .await
}

pub(super) async fn restore_passwords(id: u64, tab: &TabId, earlier: Passwords) -> Result<()> {
    with_native(id, tab, "restore what to hide", |tab, reply| {
        tab.passwords.restore(earlier);
        let _ = reply.send(Ok(()));
    })
    .await
}

pub(super) async fn answer_dialog(
    id: u64,
    tab: &TabId,
    dialog: Option<u64>,
    accept: bool,
    text: Option<String>,
) -> Result<()> {
    with_native(id, tab, "answer the dialog", move |tab, reply| {
        let answered = tab.dialogs.answer(dialog, accept, text.as_deref());
        let ok = answered.is_ok();
        let _ = reply.send(answered);
        // The release a dialog blocked goes now. Its check that the page saw
        // it would wait on a next dialog, so the answer does not wait for it.
        if ok {
            crate::pointer::release_blocked(tab.view.clone());
        }
    })
    .await
}

/// Persistent stores by identifier, which WebKit has from macOS 14.
pub(super) fn persistent_stores() -> bool {
    objc2::available!(macos = 14.0)
}

/// A context in the persistent store `store`, created on first use, or in
/// a store of its own that ends with it when `None` or before macOS 14.
pub(super) async fn create_context(store: Option<StoreId>) -> Result<WebKitContext> {
    let store = store.filter(|_| persistent_stores());
    request("create context", move |mtm, reply| {
        let Some(id) = NEXT_CONTEXT.with(next_id) else {
            let _ = reply.send(Err(EngineError::Engine(
                "WebKit context IDs exhausted".into(),
            )));
            return;
        };
        // SAFETY: WebKit's store constructors require main-thread access;
        // a `StoreId` is never all zeros, which `dataStoreForIdentifier`
        // throws on.
        let store = match store {
            Some(store) => unsafe {
                WKWebsiteDataStore::dataStoreForIdentifier(&store.uuid(), mtm)
            },
            None => unsafe { WKWebsiteDataStore::nonPersistentDataStore(mtm) },
        };
        let (events, _) = broadcast::channel(EVENT_BUFFER);
        let (metadata, _) = broadcast::channel(EVENT_BUFFER);
        let (logins, _) = broadcast::channel(EVENT_BUFFER);
        let dialogs = Dialogs::default();
        let popups = Arc::new(AtomicBool::new(true));
        let context = NativeContext {
            id,
            store,
            next_tab: Cell::new(0),
            tabs: RefCell::default(),
            page_size: Cell::new(NSSize::new(1280.0, 720.0)),
            events: events.clone(),
            metadata: metadata.clone(),
            logins: logins.clone(),
            dialogs: dialogs.clone(),
            popups: popups.clone(),
            apps: RefCell::default(),
        };
        CONTEXTS.with(|contexts| contexts.borrow_mut().insert(id, Rc::new(context)));
        // A dropped reply owns this handle and so also cleans up the native context.
        let _ = reply.send(Ok(WebKitContext {
            id,
            events,
            metadata,
            dialogs,
            logins,
            saved: OnceLock::new(),
            bindings: Mutex::default(),
            input_needs_window: Default::default(),
            popups,
        }));
    })
    .await
}

/// Deletes persistent store `store` once no view uses it. Its data is
/// cleared first: a store object a dropped view still holds keeps its
/// cookies in memory, and the next context in that store would get that
/// object back even after the files are gone. Removal is queued behind the
/// drops of the contexts that used it, but their web content processes may
/// still hold it for a moment, so a refusal is retried for a few seconds.
pub(super) async fn remove_store(store: StoreId) -> Result<()> {
    if !persistent_stores() {
        return Ok(());
    }
    request("clear a data store", move |mtm, reply| {
        let reply = Cell::new(Some(reply));
        let done = RcBlock::new(move || {
            if let Some(reply) = reply.take() {
                let _ = reply.send(Ok(()));
            }
        });
        // SAFETY: on the main thread, with a non-zero identifier.
        unsafe {
            WKWebsiteDataStore::dataStoreForIdentifier(&store.uuid(), mtm)
                .removeDataOfTypes_modifiedSince_completionHandler(
                    &WKWebsiteDataStore::allWebsiteDataTypes(mtm),
                    &NSDate::distantPast(),
                    &done,
                );
        }
    })
    .await?;
    let mut last = String::new();
    for _ in 0..REMOVE_TRIES {
        let removed = request("remove a data store", move |mtm, reply| {
            let reply = Cell::new(Some(reply));
            let done = RcBlock::new(move |error: *mut NSError| {
                // SAFETY: WebKit passes a valid error or null.
                let error = unsafe { error.as_ref() }.map(|e| e.localizedDescription().to_string());
                if let Some(reply) = reply.take() {
                    let _ = reply.send(Ok(error));
                }
            });
            // SAFETY: on the main thread, with a non-zero identifier.
            unsafe {
                WKWebsiteDataStore::removeDataStoreForIdentifier_completionHandler(
                    &store.uuid(),
                    &done,
                    mtm,
                );
            }
        })
        .await?;
        match removed {
            None => return Ok(()),
            Some(error) => last = error,
        }
        tokio::time::sleep(REMOVE_RETRY).await;
    }
    Err(EngineError::Engine(format!(
        "WebKit kept the data store: {last}"
    )))
}

pub(super) fn drop_context(id: u64) {
    dispatch(move |_| {
        let removed = CONTEXTS.with(|contexts| contexts.borrow_mut().remove(&id));
        drop(removed);
    });
}

fn next_id(counter: &Cell<u64>) -> Option<u64> {
    let id = counter.get().checked_add(1)?;
    counter.set(id);
    Some(id)
}

// A tab is hidden until its initial load succeeds and the caller receives its ID.
struct OpeningTab {
    context: u64,
    id: Option<TabId>,
    published: Arc<AtomicBool>,
    shown: Shown,
}

impl Drop for OpeningTab {
    fn drop(&mut self) {
        if let Some(tab) = self.id.take() {
            let id = self.context;
            dispatch(move |mtm| {
                if let Ok(context) = context(id, mtm) {
                    let _ = context.remove_tab(&tab);
                }
            });
        }
    }
}

pub(super) async fn open_tab(id: u64, url: &str) -> Result<TabId> {
    let mut opening = with_context(id, "create tab", move |mtm, context, reply| {
        let Some(number) = next_id(&context.next_tab) else {
            let _ = reply.send(Err(EngineError::Engine("WebKit tab IDs exhausted".into())));
            return;
        };
        let tab_id = TabId(format!("t{number}"));
        let tab = Tab::new(mtm, tab_id.clone(), id, context, None);
        let published = tab.published.clone();
        let shown = tab.dialogs.shown();
        context.tabs.borrow_mut().push(Rc::new(tab));
        let _ = reply.send(Ok(OpeningTab {
            context: id,
            id: Some(tab_id),
            published,
            shown,
        }));
    })
    .await?;
    let loaded = navigate(
        id,
        opening.id.as_ref().unwrap(),
        Navigation::Url(url.into()),
        true,
        Some(opening.shown.clone()),
    )
    .await;
    // A dialog while it loads is an open that worked: the page is there,
    // with the dialog on it.
    match loaded {
        Ok(()) | Err(EngineError::DialogOpened(_)) => {}
        Err(error) => return Err(error),
    }
    opening.published.store(true, Ordering::Relaxed);
    Ok(opening.id.take().unwrap())
}

/// Makes a listed tab of the window tab `opener` of context `id` opens, from
/// the configuration WebKit gave for it; WebKit then loads the page there.
/// `None` refuses the window.
pub(crate) fn open_popup(
    mtm: MainThreadMarker,
    id: u64,
    opener: &TabId,
    config: &WKWebViewConfiguration,
) -> Option<Retained<WKWebView>> {
    let context = context(id, mtm)
        .ok()
        .filter(|context| context.popups.load(Ordering::Relaxed))?;
    let number = next_id(&context.next_tab)?;
    let tab = Tab::new(
        mtm,
        TabId(format!("t{number}")),
        id,
        &context,
        Some((config, opener.clone())),
    );
    tab.published.store(true, Ordering::Relaxed);
    let view = tab.view.clone();
    let delegate = tab.delegate.clone();
    context.tabs.borrow_mut().push(Rc::new(tab));
    delegate.announce();
    Some(view)
}

pub(super) fn set_apps(id: u64, apps: Apps) {
    dispatch(move |mtm| {
        if let Ok(context) = context(id, mtm) {
            context.apps.replace(Some(apps));
        }
    });
}

pub(super) fn apps(id: u64, mtm: MainThreadMarker) -> Option<Apps> {
    context(id, mtm).ok()?.apps.borrow().clone()
}

pub(super) fn has_apps(id: u64, mtm: MainThreadMarker) -> bool {
    apps(id, mtm).is_some_and(|apps| apps.answer())
}

/// What tab `tab` of context `id` asks its app with. `None` without an app,
/// and for a tab that is not open yet or not any more.
pub(super) fn asker(id: u64, mtm: MainThreadMarker, tab: &TabId) -> Option<Asker> {
    let context = context(id, mtm).ok()?;
    let apps = context.apps.borrow().clone()?;
    let native = context.tab(tab, false).ok()?;
    Some(Asker {
        apps,
        tab: tab.clone(),
        url: native.delegate.committed_url(),
        passwords: native.passwords.held().values(),
    })
}

/// The person used the page of tab `tab` of context `id`.
pub(super) fn person_acts(id: u64, mtm: MainThreadMarker, tab: &TabId) {
    if let Some(apps) = apps(id, mtm) {
        apps.person_acts(tab);
    }
}

/// Closes tab `tab` of context `id`, which a page opened only to download,
/// and names the tab that opened it. The tab goes after WebKit's callback.
pub(super) fn close_for_download(id: u64, mtm: MainThreadMarker, tab: &TabId) -> Option<TabId> {
    let context = context(id, mtm).ok()?;
    context.apps.borrow().as_ref()?;
    let native = context.tab(tab, false).ok()?;
    let opener = native.delegate.opener()?;
    let tab = tab.clone();
    dispatch(move |mtm| {
        if let Ok(context) = self::context(id, mtm)
            && context.remove_tab(&tab).is_ok()
        {
            let kind = TabEventKind::Closed;
            let _ = context.events.send(TabEvent { tab, kind });
        }
    });
    Some(opener)
}

pub(super) async fn list_tabs(id: u64) -> Result<Vec<(TabId, TabInfo)>> {
    with_context(id, "list tabs", |_, context, reply| {
        let tabs = context.tabs.borrow().clone();
        let listed = tabs
            .iter()
            .filter(|tab| tab.published.load(Ordering::Relaxed))
            .map(|tab| (tab.id.clone(), tab.delegate.metadata(&tab.view).info))
            .collect();
        let _ = reply.send(Ok(listed));
    })
    .await
}

pub(super) async fn close_tab(id: u64, tab: &TabId) -> Result<()> {
    let tab = tab.clone();
    let check = StartCheck::current();
    with_context(id, "close tab", move |_, context, reply| {
        let result = context.tab(&tab, false).and_then(|_| check.run());
        let _ = reply.send(result.and_then(|_| context.remove_tab(&tab)));
    })
    .await
}

pub(super) async fn close_for_sleep(id: u64, tab: &TabId) -> Result<RawRecords> {
    let tab = tab.clone();
    with_context(id, "close tab", move |_, context, reply| {
        let result = context.tab(&tab, false).and_then(|native| {
            native.delegate.picker().invalidate(&native.view);
            let records = native.records();
            context.remove_tab(&tab)?;
            Ok(records)
        });
        let _ = reply.send(result);
    })
    .await
}

pub(super) async fn close_idle_tab(
    id: u64,
    tab: &TabId,
    revision: u64,
    eligible: impl FnOnce(&str) -> bool + Send + 'static,
) -> Result<Option<(TabMetadata, RawRecords)>> {
    let tab = tab.clone();
    request("check media before sleeping", move |mtm, reply| {
        let native = context(id, mtm).and_then(|context| context.tab(&tab, false));
        let native = match native {
            Ok(native) => native,
            Err(error) => {
                let _ = reply.send(Err(error));
                return;
            }
        };
        let view = &native.view;
        // A page waiting on its dialog's answer is not idle.
        if native.dialogs.current().is_some()
            || files::asks(id, &tab)
            || !view.respondsToSelector(sel!(requestMediaPlaybackStateWithCompletionHandler:))
        {
            let _ = reply.send(Ok(None));
            return;
        }
        let completion = Cell::new(Some((reply, eligible)));
        let callback = RcBlock::new(move |state| {
            let Some((reply, eligible)) = completion.take() else {
                return;
            };
            let idle = matches!(
                state,
                WKMediaPlaybackState::None
                    | WKMediaPlaybackState::Paused
                    | WKMediaPlaybackState::Suspended
            );
            let result = if idle && !reply.is_closed() {
                let mtm = MainThreadMarker::new().expect("WebKit media completion runs on AppKit");
                context(id, mtm).and_then(|context| {
                    let native = context.tab(&tab, false)?;
                    let view = &native.view;
                    let metadata = native.delegate.metadata(view);
                    // A page can capture camera or microphone input with no
                    // playing media element; closing it would end the call.
                    // SAFETY: WebKit delivers this completion on the main thread,
                    // and both capture states exist wherever the playback
                    // request above does (macOS 12).
                    let capturing = unsafe {
                        view.cameraCaptureState() != WKMediaCaptureState::None
                            || view.microphoneCaptureState() != WKMediaCaptureState::None
                    };
                    // SAFETY: WebKit delivers this completion on the main thread.
                    if capturing
                        || native.dialogs.current().is_some()
                        || files::asks(id, &tab)
                        || !crate::backstage::off_screen(view)
                        || unsafe { view.isLoading() }
                        || revision != metadata.info.revision
                        || !eligible(&metadata.info.url)
                    {
                        return Ok(None);
                    }
                    native.delegate.picker().invalidate(view);
                    let records = native.records();
                    context.remove_tab(&tab)?;
                    Ok(Some((metadata, records)))
                })
            } else {
                Ok(None)
            };
            let _ = reply.send(result);
        });
        // SAFETY: AppKit owns the view, which supports the selector checked
        // above. The block captures ids and a reply and runs on AppKit.
        unsafe { view.requestMediaPlaybackStateWithCompletionHandler(&callback) };
    })
    .await
}

struct CancelNavigation {
    context: u64,
    tab: TabId,
    ticket: Option<Arc<()>>,
}

impl Drop for CancelNavigation {
    fn drop(&mut self) {
        if let Some(ticket) = self.ticket.take() {
            let id = self.context;
            let tab = self.tab.clone();
            dispatch(move |mtm| {
                if let Ok(tab) = context(id, mtm).and_then(|context| context.tab(&tab, true)) {
                    tab.delegate.cancel(&tab.view, &ticket);
                }
            });
        }
    }
}

/// Fails with [`EngineError::DialogOpen`] while the tab's page has a
/// dialog open or opens one before the load begins, and with
/// [`EngineError::DialogOpened`] when the page opens one before its load
/// finishes; the load is left running then.
pub(super) async fn navigate(
    id: u64,
    tab: &TabId,
    operation: Navigation,
    include_opening: bool,
    shown: Option<Shown>,
) -> Result<()> {
    let ticket = Arc::new(());
    let mut cancel = CancelNavigation {
        context: id,
        tab: tab.clone(),
        ticket: Some(ticket.clone()),
    };
    let name = operation.operation();
    let traverses_history = operation.traverses_history();
    let probe_ticket = ticket.clone();
    let probe_tab = tab.clone();
    let tab = tab.clone();
    let start = Start::default();
    let begin = start.clone();
    let check = StartCheck::current();
    let done = with_context(id, name, move |_, context, reply| {
        let started = context.tab(&tab, include_opening).and_then(|tab| {
            dialog::refuse_open(tab.dialogs.current())?;
            check.run()?;
            Ok(tab)
        });
        match started {
            Ok(tab) if begin.send() => tab.delegate.start(&tab.view, operation, ticket, reply),
            // A dialog, answered by now, ended the call.
            Ok(_) => {}
            Err(error) => {
                let _ = reply.send(Err(error));
            }
        }
    });
    let done = async {
        if traverses_history {
            tokio::select! {
                result = done => result,
                error = probe_history(id, probe_tab, probe_ticket) => Err(error),
            }
        } else {
            done.await
        }
    };
    let result = dialog::unless_open(shown, start, done).await;
    if !matches!(result, Err(EngineError::Timeout(_))) {
        cancel.ticket = None;
    }
    result
}

async fn probe_history(id: u64, tab: TabId, ticket: Arc<()>) -> EngineError {
    loop {
        tokio::time::sleep(Duration::from_millis(25)).await;
        let ticket = ticket.clone();
        if let Err(error) = with_tab(id, &tab, "read history", move |view, delegate, reply| {
            delegate.check_history(view, &ticket);
            let _ = reply.send(Ok(()));
        })
        .await
        {
            return error;
        }
    }
}
