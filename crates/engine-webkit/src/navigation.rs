use std::cell::{Cell, RefCell};
use std::rc::Rc;
use std::sync::Arc;

use block2::RcBlock;
use clast_browser_engine::{DOWNLOAD_STARTED, EngineError, Result, TabId};
use objc2::rc::{Retained, Weak};
use objc2::runtime::{AnyObject, NSObject, NSObjectProtocol};
use objc2::{DefinedClass, MainThreadMarker, MainThreadOnly, Message, define_class, msg_send};
use objc2_foundation::{
    NSError, NSKeyValueObservingOptions, NSObjectNSKeyValueObserverRegistration, NSString, NSURL,
    NSURLRequest,
};
use objc2_web_kit::{
    WKBackForwardListItem, WKDownload, WKNavigation, WKNavigationAction, WKNavigationDelegate,
    WKNavigationResponse, WKNavigationResponsePolicy, WKWebView,
};
use tokio::sync::oneshot;

use crate::metadata::{LoadPhase, Metadata, TabMetadata};
use crate::picker::Picker;

const OBSERVED: &[&str] = &["URL", "title", "loading", "canGoBack", "canGoForward"];

pub(super) struct Pending {
    ticket: Arc<()>,
    navigation: Retained<WKNavigation>,
    reply: oneshot::Sender<Result<()>>,
    history: Option<HistoryStep>,
}

struct HistoryStep {
    before: Retained<WKBackForwardListItem>,
    revision: u64,
}

pub(super) enum Navigation {
    Url(String),
    Back,
    Forward,
    Reload,
}

impl Navigation {
    pub(super) fn traverses_history(&self) -> bool {
        matches!(self, Self::Back | Self::Forward)
    }

    pub(super) fn operation(&self) -> &'static str {
        match self {
            Self::Url(_) => "navigate",
            Self::Back => "back",
            Self::Forward => "forward",
            Self::Reload => "reload",
        }
    }
}

/// The main-frame load WebKit is running, whoever started it. Its URL and
/// phase are published with the tab's metadata.
struct Load {
    navigation: Option<Retained<WKNavigation>>,
}

impl Load {
    fn is(&self, navigation: Option<&WKNavigation>) -> bool {
        match (&self.navigation, navigation) {
            (Some(current), Some(navigation)) => std::ptr::eq(&**current, navigation),
            _ => true,
        }
    }
}

pub(super) struct DelegateState {
    pending: RefCell<Option<Pending>>,
    load: RefCell<Option<Load>>,
    picker: Retained<Picker>,
    metadata: Metadata,
    /// Committed main-frame documents so far: the tab's revision.
    revision: Rc<Cell<u64>>,
    context: u64,
    tab: TabId,
    /// Somebody clicked or typed in the page.
    used: Cell<bool>,
    /// The main-frame load WebKit is about to interrupt is a download.
    downloads: Cell<bool>,
    /// The site of that download, when no page asked for it but an address.
    addressed: Cell<Option<String>>,
}

define_class!(
    // SAFETY: NSObject permits subclassing. WebKit calls this delegate on
    // the main thread, and its ivars stay there with the associated view.
    #[unsafe(super(NSObject))]
    #[thread_kind = MainThreadOnly]
    #[ivars = DelegateState]
    pub(super) struct NavigationDelegate;

    unsafe impl NSObjectProtocol for NavigationDelegate {}

    unsafe impl WKNavigationDelegate for NavigationDelegate {
        #[unsafe(method(webView:didFinishNavigation:))]
        fn did_finish(&self, view: &WKWebView, navigation: Option<&WKNavigation>) {
            self.end_load(navigation, false);
            self.finish_after_title(view, navigation);
        }

        #[unsafe(method(webView:didStartProvisionalNavigation:))]
        fn did_start(&self, view: &WKWebView, navigation: Option<&WKNavigation>) {
            self.ivars().load.replace(Some(Load {
                navigation: navigation.map(WKNavigation::retain),
            }));
            self.ivars().metadata.start_load(current_url(view));
        }

        // A new main-frame document; same-document changes do not commit.
        #[unsafe(method(webView:didCommitNavigation:))]
        fn did_commit(&self, view: &WKWebView, navigation: Option<&WKNavigation>) {
            {
                // A redirect can change the URL after the start; the
                // document's own URL is the one a later failure names. A
                // commit with no start seen begins tracking its load; an
                // older load's commit leaves a newer pending load alone.
                let mut load = self.ivars().load.borrow_mut();
                match load.as_ref() {
                    Some(load) if load.is(navigation) => {
                        self.ivars().metadata.retarget_load(current_url(view));
                    }
                    Some(_) => {}
                    None => {
                        *load = Some(Load {
                            navigation: navigation.map(WKNavigation::retain),
                        });
                        drop(load);
                        self.ivars().metadata.start_load(current_url(view));
                    }
                }
            }
            let revision = &self.ivars().revision;
            revision.set(revision.get() + 1);
            crate::pointer::document_gone(view);
            self.picker().clear_markers();
            self.end_picker();
            // Before anybody hears of the new one.
            let state = self.ivars();
            crate::files::document_left(state.context, self.mtm(), &state.tab);
            self.ivars().metadata.refresh(view, revision.get(), true);
            self.picker().invalidate(view);
        }

        #[unsafe(method(webView:didFailProvisionalNavigation:withError:))]
        fn did_fail_provisional(
            &self,
            _: &WKWebView,
            navigation: Option<&WKNavigation>,
            error: &NSError,
        ) {
            let downloads = self.ivars().downloads.take();
            self.end_load(navigation, !downloads);
            let error = match downloads {
                true => EngineError::NavigationFailed(DOWNLOAD_STARTED.into()),
                false => navigation_error(error),
            };
            self.complete(navigation, Err(error));
        }

        #[unsafe(method(webView:decidePolicyForNavigationResponse:decisionHandler:))]
        fn decide_response(
            &self,
            _: &WKWebView,
            response: &WKNavigationResponse,
            decide: &block2::DynBlock<dyn Fn(WKNavigationResponsePolicy)>,
        ) {
            let state = self.ivars();
            let answered = crate::lifecycle::has_apps(state.context, self.mtm());
            let policy = crate::files::policy(response, answered);
            if policy == WKNavigationResponsePolicy::Cancel && !answered {
                crate::files::nobody_saves(state.context, self.mtm(), &state.tab, response);
            }
            // SAFETY: WebKit hands over a live response on the main thread.
            if unsafe { response.isForMainFrame() } {
                let downloads = policy == WKNavigationResponsePolicy::Download;
                state.downloads.set(downloads);
                let addressed = downloads && state.pending.borrow().is_some();
                state.addressed.set(addressed.then(|| crate::files::origin_of_response(response)));
            }
            decide.call((policy,));
        }

        #[unsafe(method(webView:navigationAction:didBecomeDownload:))]
        fn action_downloads(
            &self,
            _: &WKWebView,
            action: &WKNavigationAction,
            download: &WKDownload,
        ) {
            // SAFETY: WebKit hands over a live action on the main thread.
            let origin = unsafe {
                let frame = action.sourceFrame();
                frame.and_then(|frame| crate::files::asking_origin(&frame))
            };
            self.follow(origin, download);
        }

        #[unsafe(method(webView:navigationResponse:didBecomeDownload:))]
        fn response_downloads(
            &self,
            _: &WKWebView,
            response: &WKNavigationResponse,
            download: &WKDownload,
        ) {
            // SAFETY: as above.
            let addressed = unsafe { response.isForMainFrame() }.then(|| self.ivars().addressed.take());
            let inner = || crate::files::origin_of_download(download);
            self.follow(addressed.flatten().or_else(inner), download);
        }

        #[unsafe(method(webView:didFailNavigation:withError:))]
        fn did_fail(&self, _: &WKWebView, navigation: Option<&WKNavigation>, error: &NSError) {
            self.end_load(navigation, true);
            self.complete(navigation, Err(navigation_error(error)));
        }

        #[unsafe(method(webViewWebContentProcessDidTerminate:))]
        fn did_terminate(&self, view: &WKWebView) {
            // Its dialog went with the page; a reload must not be refused.
            crate::dialog::content_terminated(view);
            self.end_picker();
            let state = self.ivars();
            crate::files::document_left(state.context, self.mtm(), &state.tab);
            crate::pointer::document_gone(view);
            self.abandon_load();
            self.picker().clear_markers();
            self.picker().invalidate(view);
            if let Some(pending) = self.ivars().pending.borrow_mut().take() {
                let _ = pending.reply.send(Err(EngineError::NavigationFailed(
                    "WebKit content process terminated".into(),
                )));
            }
        }
    }

    impl NavigationDelegate {
        #[unsafe(method(observeValueForKeyPath:ofObject:change:context:))]
        fn metadata_changed(
            &self,
            _: &NSString,
            object: &AnyObject,
            _: Option<&AnyObject>,
            _: *mut std::ffi::c_void,
        ) {
            if let Some(view) = object.downcast_ref::<WKWebView>() {
                self.ivars().metadata.refresh(view, self.revision(), false);
            }
        }
    }
);

impl NavigationDelegate {
    pub(super) fn revision(&self) -> u64 {
        self.ivars().revision.get()
    }

    /// The revision as a cell the network log reads when a load is sent.
    pub(super) fn revision_cell(&self) -> Rc<Cell<u64>> {
        self.ivars().revision.clone()
    }

    pub(super) fn picker(&self) -> &Picker {
        &self.ivars().picker
    }

    pub(super) fn new(
        mtm: MainThreadMarker,
        context: u64,
        tab: TabId,
        picker: Retained<Picker>,
        metadata: Metadata,
    ) -> Retained<Self> {
        let this = Self::alloc(mtm).set_ivars(DelegateState {
            pending: RefCell::default(),
            load: RefCell::default(),
            picker,
            metadata,
            revision: Rc::default(),
            context,
            tab,
            used: Cell::default(),
            downloads: Cell::default(),
            addressed: Cell::default(),
        });
        // SAFETY: the superclass initializer is called once on an allocated NSObject.
        unsafe { msg_send![super(this), init] }
    }

    /// Follows a download the page began. A tab another page opened that has
    /// shown and done nothing is there for it alone.
    fn follow(&self, origin: Option<String>, download: &WKDownload) {
        let state = self.ivars();
        let only = state.revision.get() == 0 && !state.used.get();
        crate::files::began(
            self.mtm(),
            state.context,
            &state.tab,
            only,
            origin,
            download,
        );
    }

    pub(super) fn end_picker(&self) {
        crate::files::end_picker(self.ivars().context, &self.ivars().tab);
    }

    pub(super) fn committed_url(&self) -> String {
        self.ivars().metadata.current().info.url
    }

    pub(super) fn opener(&self) -> Option<TabId> {
        self.ivars().metadata.current().info.opener
    }

    pub(super) fn observe(&self, view: &WKWebView) {
        for key in OBSERVED {
            // SAFETY: the tab owns both objects on AppKit and calls
            // unobserve with the same view before releasing either one.
            unsafe {
                view.addObserver_forKeyPath_options_context(
                    self,
                    &NSString::from_str(key),
                    NSKeyValueObservingOptions::empty(),
                    std::ptr::null_mut(),
                );
            }
        }
    }

    pub(super) fn unobserve(&self, view: &WKWebView) {
        for key in OBSERVED {
            // SAFETY: the tab registered each key with this observer once.
            unsafe { view.removeObserver_forKeyPath(self, &NSString::from_str(key)) };
        }
    }

    pub(super) fn announce(&self) {
        self.ivars().metadata.announce();
    }

    pub(super) fn metadata(&self, view: &WKWebView) -> TabMetadata {
        self.ivars().metadata.refresh(view, self.revision(), false);
        self.ivars().metadata.current()
    }

    pub(super) fn start(
        &self,
        view: &WKWebView,
        operation: Navigation,
        ticket: Arc<()>,
        reply: oneshot::Sender<Result<()>>,
    ) {
        if self
            .ivars()
            .pending
            .borrow()
            .as_ref()
            .is_some_and(|p| !p.reply.is_closed())
        {
            let _ = reply.send(Err(EngineError::Busy("tab is navigating".into())));
            return;
        }
        let abandoned = self.ivars().pending.borrow_mut().take();
        if abandoned.is_some() {
            // SAFETY: this runs on AppKit with the delegate borrow released.
            unsafe { view.stopLoading() };
        }
        let history = if operation.traverses_history() {
            // SAFETY: the view and its history are read on AppKit.
            unsafe { view.backForwardList().currentItem() }.map(|before| HistoryStep {
                before,
                revision: self.revision(),
            })
        } else {
            None
        };
        match self.load(view, operation, abandoned.is_some()) {
            Ok((navigation, same_document)) => {
                self.ivars().pending.replace(Some(Pending {
                    ticket,
                    navigation: navigation.clone(),
                    reply,
                    history,
                }));
                // WebKit sends no delegate callback for a fragment-only
                // load; its scroll is done once a script round trip returns.
                if same_document {
                    self.finish_after_title(view, Some(&navigation));
                }
            }
            Err(error) => {
                let _ = reply.send(Err(error));
            }
        }
    }

    fn load(
        &self,
        view: &WKWebView,
        operation: Navigation,
        abandoned: bool,
    ) -> Result<(Retained<WKNavigation>, bool)> {
        let url = match operation {
            Navigation::Url(url) => url,
            operation => {
                // SAFETY: the view is main-thread-only and the delegate is unborrowed.
                let navigation = unsafe {
                    match operation {
                        Navigation::Back => view.goBack(),
                        Navigation::Forward => view.goForward(),
                        Navigation::Reload => view.reload(),
                        Navigation::Url(_) => unreachable!(),
                    }
                };
                return navigation
                    .map(|navigation| (navigation, false))
                    .ok_or_else(|| {
                        let reason = if operation.traverses_history() {
                            "no history entry"
                        } else {
                            "WebKit did not start the load"
                        };
                        EngineError::NavigationFailed(reason.into())
                    });
            }
        };
        let request_url = NSURL::URLWithString(&NSString::from_str(&url))
            .filter(|url| url.scheme().is_some())
            .ok_or_else(|| EngineError::NavigationFailed("expected an absolute URL".into()))?;
        let request = NSURLRequest::requestWithURL(&request_url);
        let target = request_url.absoluteString().map(|url| url.to_string());
        // SAFETY: the view is main-thread-only and so is this delegate.
        let current = unsafe { view.URL() }
            .and_then(|url| url.absoluteString())
            .map(|url| url.to_string());
        // While an abandoned load is pending, `URL` is its provisional URL,
        // not the committed document that `stopLoading` returns to.
        let same_document = match (&target, &current) {
            (Some(target), Some(current)) if !abandoned => {
                target.contains('#') && document_key(target) == document_key(current)
            }
            _ => false,
        };

        // SAFETY: the delegate and view are main-thread-only.
        unsafe { view.loadRequest(&request) }
            .map(|navigation| (navigation, same_document))
            .ok_or_else(|| EngineError::NavigationFailed("WebKit did not start the load".into()))
    }

    pub(super) fn check_history(&self, view: &WKWebView, ticket: &Arc<()>) {
        let mut pending = self.ivars().pending.borrow_mut();
        let Some(load) = pending
            .as_mut()
            .filter(|load| Arc::ptr_eq(&load.ticket, ticket))
        else {
            return;
        };
        let Some(history) = &load.history else { return };
        // The public delegate has no callback for a same-document traversal.
        // A changed item with loading settled and no main-frame commit also
        // covers distinct history entries with the same top-level URL.
        // SAFETY: both the view and delegate are confined to AppKit.
        let traversed = unsafe {
            !view.isLoading()
                && self.revision() == history.revision
                && view
                    .backForwardList()
                    .currentItem()
                    .is_some_and(|item| !std::ptr::eq(&*item, &*history.before))
        };
        if traversed {
            load.history = None;
            let navigation = load.navigation.clone();
            drop(pending);
            self.finish_after_title(view, Some(&navigation));
        }
    }

    pub(super) fn cancel(&self, view: &WKWebView, ticket: &Arc<()>) {
        let mut pending = self.ivars().pending.borrow_mut();
        if pending
            .as_ref()
            .is_some_and(|p| Arc::ptr_eq(&p.ticket, ticket))
        {
            pending.take();
            drop(pending);
            // SAFETY: the view is on the main thread and the delegate borrow is released.
            unsafe { view.stopLoading() };
        }
    }

    pub(super) fn stop(&self, view: &WKWebView) {
        let pending = self.ivars().pending.borrow_mut().take();
        // SAFETY: this runs on AppKit with the delegate borrow released.
        unsafe { view.stopLoading() };
        if let Some(pending) = pending {
            let _ = pending
                .reply
                .send(Err(EngineError::NavigationFailed("load stopped".into())));
        }
    }

    /// Ends the load `navigation` belongs to. A load WebKit abandoned for a
    /// newer one reports nothing: the newer load owns the tab's progress.
    fn end_load(&self, navigation: Option<&WKNavigation>, failed: bool) {
        let mut load = self.ivars().load.borrow_mut();
        if !load.as_ref().is_some_and(|load| load.is(navigation)) {
            return;
        }
        load.take();
        drop(load);
        self.ivars().metadata.end_load(if failed {
            LoadPhase::Failed
        } else {
            LoadPhase::Finished
        });
    }

    /// A view going away fails the load it was running.
    fn abandon_load(&self) {
        if self.ivars().load.borrow_mut().take().is_some() {
            self.ivars().metadata.end_load(LoadPhase::Failed);
        }
    }

    pub(super) fn close(&self, tab: &str) {
        self.abandon_load();
        if let Some(pending) = self.ivars().pending.borrow_mut().take() {
            let _ = pending.reply.send(Err(EngineError::UnknownTab(tab.into())));
        }
    }

    // WebKit can report the finished navigation before `title` reaches this
    // process. A script reply comes back over the same connection after it.
    fn finish_after_title(&self, view: &WKWebView, navigation: Option<&WKNavigation>) {
        let Some(navigation) = navigation.map(WKNavigation::retain) else {
            return;
        };
        let delegate = Weak::new(self);
        let callback = RcBlock::new(move |_: *mut AnyObject, _: *mut NSError| {
            if let Some(delegate) = delegate.load() {
                delegate.complete(Some(&navigation), Ok(()));
            }
        });
        // SAFETY: called on the main thread from WebKit's delegate callback;
        // WebKit copies the block for asynchronous delivery.
        unsafe {
            view.evaluateJavaScript_completionHandler(&NSString::from_str("0"), Some(&callback));
        }
    }

    fn complete(&self, navigation: Option<&WKNavigation>, result: Result<()>) {
        let mut pending = self.ivars().pending.borrow_mut();
        if pending.as_ref().is_some_and(|p| {
            navigation.is_some_and(|navigation| std::ptr::eq(navigation, &*p.navigation))
        }) {
            let _ = pending.take().unwrap().reply.send(result);
        }
    }
}

/// Somebody clicked or typed in `view`: the `person`, or an agent.
pub(crate) fn note_use(view: &WKWebView, person: bool) {
    with_delegate(view, |delegate| {
        let state = delegate.ivars();
        state.used.set(true);
        if person {
            crate::lifecycle::person_acts(state.context, delegate.mtm(), &state.tab);
        }
    });
}

/// Whether a file input of the page waits for its app.
pub(crate) fn asks_for_files(view: &WKWebView) -> bool {
    let asks = with_delegate(view, |delegate| {
        crate::files::has_picker(delegate.ivars().context, &delegate.ivars().tab)
    });
    asks.unwrap_or(false)
}

pub(crate) fn with_picker<R>(view: &WKWebView, f: impl FnOnce(&Picker) -> R) -> Option<R> {
    with_delegate(view, |delegate| f(delegate.picker()))
}

fn with_delegate<R>(view: &WKWebView, f: impl FnOnce(&NavigationDelegate) -> R) -> Option<R> {
    // SAFETY: called on AppKit with a live view; the tab keeps its delegate.
    let delegate = unsafe { view.navigationDelegate() }?;
    AsRef::<AnyObject>::as_ref(&*delegate)
        .downcast_ref::<NavigationDelegate>()
        .map(f)
}

/// `url` without its fragment, with the scheme and host lowercased and an
/// empty path written as `/`, as WebKit commits it. Percent-encoding is
/// compared as spelled.
fn document_key(url: &str) -> String {
    let base = url.split('#').next().unwrap_or_default();
    let Some((scheme, rest)) = base.split_once("://") else {
        return base.to_owned();
    };
    let end = rest.find(['/', '?']).unwrap_or(rest.len());
    let (authority, tail) = rest.split_at(end);
    let tail = if tail.starts_with('/') {
        tail.to_owned()
    } else {
        format!("/{tail}")
    };
    format!(
        "{}://{}{tail}",
        scheme.to_ascii_lowercase(),
        authority.to_ascii_lowercase()
    )
}

fn current_url(view: &WKWebView) -> String {
    // SAFETY: WebKit calls the delegate on AppKit, where the view lives.
    unsafe { view.URL() }
        .and_then(|url| url.absoluteString())
        .map_or_else(|| "about:blank".into(), |url| url.to_string())
}

fn navigation_error(error: &NSError) -> EngineError {
    EngineError::NavigationFailed(format!(
        "{} ({} {})",
        error.localizedDescription(),
        error.domain(),
        error.code(),
    ))
}

#[cfg(test)]
mod tests {
    use super::document_key;

    #[test]
    fn document_key_matches_webkit_canonical_spelling() {
        assert_eq!(
            document_key("https://Example.com#x"),
            document_key("https://example.com/")
        );
        assert_eq!(
            document_key("HTTPS://example.com?q#x"),
            document_key("https://example.com/?q")
        );
        assert_ne!(
            document_key("https://example.com/a#x"),
            document_key("https://example.com/b")
        );
        assert_eq!(document_key("file:///tmp/a.html#x"), "file:///tmp/a.html");
    }
}
