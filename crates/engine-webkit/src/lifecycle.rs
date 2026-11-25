use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use block2::RcBlock;
use clast_browser_engine::{EVENT_BUFFER, EngineError, Result, TabEvent, TabId, TabInfo};
use dispatch2::DispatchQueue;
use objc2::rc::{Retained, autoreleasepool};
use objc2::runtime::{NSObjectProtocol, ProtocolObject};
use objc2::{MainThreadMarker, MainThreadOnly, define_class, msg_send, sel};
use objc2_app_kit::{NSView, NSWindow};
use objc2_foundation::{NSPoint, NSRect, NSSize};
use objc2_web_kit::{
    WKMediaCaptureState, WKMediaPlaybackState, WKWebView, WKWebViewConfiguration,
    WKWebsiteDataStore,
};
use tokio::sync::{broadcast, oneshot};

use crate::{
    WebKitContext,
    metadata::{Metadata, TabMetadata},
    navigation::{Navigation, NavigationDelegate},
    picker::Picker,
};

const TIMEOUT: Duration = Duration::from_secs(30);

thread_local! {
    static CONTEXTS: RefCell<HashMap<u64, Rc<NativeContext>>> = RefCell::default();
    static NEXT_CONTEXT: Cell<u64> = const { Cell::new(0) };
}

struct NativeContext {
    store: Retained<WKWebsiteDataStore>,
    next_tab: Cell<u64>,
    tabs: RefCell<Vec<Rc<Tab>>>,
    events: broadcast::Sender<TabEvent>,
    metadata: broadcast::Sender<(TabId, TabMetadata)>,
}

struct Tab {
    id: TabId,
    published: Arc<AtomicBool>,
    view: Retained<WKWebView>,
    delegate: Retained<NavigationDelegate>,
}

define_class!(
    // SAFETY: WKWebView is subclassable and owned by the AppKit thread.
    #[unsafe(super(WKWebView))]
    #[name = "ClastPageView"]
    #[thread_kind = MainThreadOnly]
    struct PageView;

    impl PageView {
        #[unsafe(method(viewWillMoveToSuperview:))]
        fn will_move_to_superview(&self, parent: Option<&NSView>) {
            crate::pointer::release_now(self);
            // SAFETY: forward AppKit's lifecycle callback to WebKit.
            unsafe { msg_send![super(self), viewWillMoveToSuperview: parent] }
        }

        #[unsafe(method(viewWillMoveToWindow:))]
        fn will_move_to_window(&self, window: Option<&NSWindow>) {
            crate::pointer::release_now(self);
            // SAFETY: forward AppKit's lifecycle callback to WebKit.
            unsafe { msg_send![super(self), viewWillMoveToWindow: window] }
        }
    }
);

impl Tab {
    fn new(mtm: MainThreadMarker, id: TabId, context: &NativeContext) -> Self {
        let frame = NSRect::new(NSPoint::ZERO, NSSize::new(1280.0, 720.0));
        // SAFETY: the marker proves main-thread access. Configure the
        // store before WebKit copies the configuration, and retain its weak delegate.
        let (view, delegate) = unsafe {
            let config = WKWebViewConfiguration::new(mtm);
            config.setWebsiteDataStore(&context.store);
            crate::keys::install(&config);
            crate::pointer::install(&config);
            let picker = Picker::install(&config, id.clone(), context.events.downgrade());
            let metadata = Metadata::new(id.clone(), context.metadata.downgrade());
            let delegate = NavigationDelegate::new(mtm, picker, metadata);
            let view: Retained<PageView> =
                msg_send![PageView::alloc(mtm), initWithFrame: frame, configuration: &*config];
            let view = Retained::into_super(view);
            view.setNavigationDelegate(Some(ProtocolObject::from_ref(&*delegate)));
            delegate.observe(&view);
            (view, delegate)
        };
        Self {
            id,
            published: Arc::default(),
            view,
            delegate,
        }
    }
}

impl Drop for Tab {
    fn drop(&mut self) {
        crate::pointer::release_now(&self.view);
        self.delegate.unobserve(&self.view);
        self.delegate.picker().close(&self.view);
        self.delegate.close(&self.id.0);
        // SAFETY: only the main-thread registry and its callbacks own tabs.
        unsafe {
            self.view.setNavigationDelegate(None);
            self.view.stopLoading();
        }
        // A button held down in it goes with it.
        crate::pointer::forget(&self.view);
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
        drop(tab);
        Ok(())
    }
}

// The queue carries Rust values only. AppKit objects are created, used and
// dropped inside work running on the process's main thread.
fn dispatch(work: impl FnOnce(MainThreadMarker) + Send + 'static) {
    DispatchQueue::main().exec_async(move || {
        let mtm = MainThreadMarker::new().expect("main dispatch queue runs on the AppKit thread");
        autoreleasepool(|_| work(mtm));
    });
}

async fn request<T: Send + 'static>(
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

pub(super) fn tab_view(id: u64, mtm: MainThreadMarker, tab: &TabId) -> Result<Retained<WKWebView>> {
    Ok(context(id, mtm)?.tab(tab, false)?.view.clone())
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
    let tab = tab.clone();
    with_context(id, operation, move |_, context, reply| {
        match context.tab(&tab, false) {
            Ok(tab) => work(&tab.view, &tab.delegate, reply),
            Err(error) => {
                let _ = reply.send(Err(error));
            }
        }
    })
    .await
}

pub(super) async fn create_context() -> Result<WebKitContext> {
    request("create context", |mtm, reply| {
        let Some(id) = NEXT_CONTEXT.with(next_id) else {
            let _ = reply.send(Err(EngineError::Engine(
                "WebKit context IDs exhausted".into(),
            )));
            return;
        };
        // SAFETY: WebKit's store constructor requires main-thread access.
        let store = unsafe { WKWebsiteDataStore::nonPersistentDataStore(mtm) };
        let (events, _) = broadcast::channel(EVENT_BUFFER);
        let (metadata, _) = broadcast::channel(EVENT_BUFFER);
        let context = NativeContext {
            store,
            next_tab: Cell::new(0),
            tabs: RefCell::default(),
            events: events.clone(),
            metadata: metadata.clone(),
        };
        CONTEXTS.with(|contexts| contexts.borrow_mut().insert(id, Rc::new(context)));
        // A dropped reply owns this handle and so also cleans up the native context.
        let _ = reply.send(Ok(WebKitContext {
            id,
            events,
            metadata,
            input_needs_window: Default::default(),
        }));
    })
    .await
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
        let tab = Tab::new(mtm, tab_id.clone(), context);
        let published = tab.published.clone();
        context.tabs.borrow_mut().push(Rc::new(tab));
        let _ = reply.send(Ok(OpeningTab {
            context: id,
            id: Some(tab_id),
            published,
        }));
    })
    .await?;
    navigate(
        id,
        opening.id.as_ref().unwrap(),
        Navigation::Url(url.into()),
        true,
    )
    .await?;
    opening.published.store(true, Ordering::Relaxed);
    Ok(opening.id.take().unwrap())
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

pub(super) async fn close_tab(id: u64, tab: &TabId, cancel_pick: bool) -> Result<()> {
    let tab = tab.clone();
    with_context(id, "close tab", move |_, context, reply| {
        let result = context.tab(&tab, false).and_then(|native| {
            if cancel_pick {
                native.delegate.picker().invalidate(&native.view);
            }
            context.remove_tab(&tab)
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
) -> Result<Option<TabMetadata>> {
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
        if !view.respondsToSelector(sel!(requestMediaPlaybackStateWithCompletionHandler:)) {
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
                        || view.window().is_some()
                        || unsafe { view.isLoading() }
                        || revision != metadata.info.revision
                        || !eligible(&metadata.info.url)
                    {
                        return Ok(None);
                    }
                    native.delegate.picker().invalidate(view);
                    context.remove_tab(&tab)?;
                    Ok(Some(metadata))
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

pub(super) async fn navigate(
    id: u64,
    tab: &TabId,
    operation: Navigation,
    include_opening: bool,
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
    let done = with_context(id, name, move |_, context, reply| {
        match context.tab(&tab, include_opening) {
            Ok(tab) => tab.delegate.start(&tab.view, operation, ticket, reply),
            Err(error) => {
                let _ = reply.send(Err(error));
            }
        }
    });
    let result = if traverses_history {
        tokio::select! {
            result = done => result,
            error = probe_history(id, probe_tab, probe_ticket) => Err(error),
        }
    } else {
        done.await
    };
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
