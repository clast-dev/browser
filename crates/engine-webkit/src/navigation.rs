use std::cell::{Cell, RefCell};
use std::sync::Arc;

use block2::RcBlock;
use clast_browser_engine::{EngineError, Result};
use objc2::rc::{Retained, Weak};
use objc2::runtime::{AnyObject, NSObject, NSObjectProtocol};
use objc2::{DefinedClass, MainThreadMarker, MainThreadOnly, Message, define_class, msg_send};
use objc2_foundation::{NSError, NSString, NSURL, NSURLRequest};
use objc2_web_kit::{WKNavigation, WKNavigationDelegate, WKWebView};
use tokio::sync::oneshot;

use crate::picker::Picker;

pub(super) struct Pending {
    ticket: Arc<()>,
    navigation: Retained<WKNavigation>,
    reply: oneshot::Sender<Result<()>>,
}

pub(super) struct DelegateState {
    pending: RefCell<Option<Pending>>,
    picker: Retained<Picker>,
    /// Committed main-frame documents so far: the tab's revision.
    revision: Cell<u64>,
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
            self.finish_after_title(view, navigation);
        }

        // A new main-frame document; same-document changes do not commit.
        #[unsafe(method(webView:didCommitNavigation:))]
        fn did_commit(&self, view: &WKWebView, _: Option<&WKNavigation>) {
            let revision = &self.ivars().revision;
            revision.set(revision.get() + 1);
            self.picker().invalidate(view);
        }

        #[unsafe(method(webView:didFailProvisionalNavigation:withError:))]
        fn did_fail_provisional(
            &self,
            _: &WKWebView,
            navigation: Option<&WKNavigation>,
            error: &NSError,
        ) {
            self.complete(navigation, Err(navigation_error(error)));
        }

        #[unsafe(method(webView:didFailNavigation:withError:))]
        fn did_fail(&self, _: &WKWebView, navigation: Option<&WKNavigation>, error: &NSError) {
            self.complete(navigation, Err(navigation_error(error)));
        }

        #[unsafe(method(webViewWebContentProcessDidTerminate:))]
        fn did_terminate(&self, view: &WKWebView) {
            self.picker().invalidate(view);
            if let Some(pending) = self.ivars().pending.borrow_mut().take() {
                let _ = pending.reply.send(Err(EngineError::NavigationFailed(
                    "WebKit content process terminated".into(),
                )));
            }
        }
    }
);

impl NavigationDelegate {
    pub(super) fn revision(&self) -> u64 {
        self.ivars().revision.get()
    }

    pub(super) fn picker(&self) -> &Picker {
        &self.ivars().picker
    }

    pub(super) fn new(mtm: MainThreadMarker, picker: Retained<Picker>) -> Retained<Self> {
        let this = Self::alloc(mtm).set_ivars(DelegateState {
            pending: RefCell::default(),
            picker,
            revision: Cell::new(0),
        });
        // SAFETY: the superclass initializer is called once on an allocated NSObject.
        unsafe { msg_send![super(this), init] }
    }

    pub(super) fn start(
        &self,
        view: &WKWebView,
        url: &str,
        ticket: Arc<()>,
        reply: oneshot::Sender<Result<()>>,
    ) {
        match self.load(view, url) {
            Ok((navigation, same_document)) => {
                self.ivars().pending.replace(Some(Pending {
                    ticket,
                    navigation: navigation.clone(),
                    reply,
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

    fn load(&self, view: &WKWebView, url: &str) -> Result<(Retained<WKNavigation>, bool)> {
        let request_url = NSURL::URLWithString(&NSString::from_str(url))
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
        let abandoning = self.ivars().pending.borrow().is_some();
        let same_document = match (&target, &current) {
            (Some(target), Some(current)) if !abandoning => {
                target.contains('#') && document_key(target) == document_key(current)
            }
            _ => false,
        };

        if self
            .ivars()
            .pending
            .borrow()
            .as_ref()
            .is_some_and(|p| !p.reply.is_closed())
        {
            return Err(EngineError::Busy("tab is navigating".into()));
        }
        let cancelled = self.ivars().pending.borrow_mut().take();
        // SAFETY: the delegate and view are main-thread-only. Release the
        // ivar borrow before calling WebKit, which can call the delegate.
        unsafe {
            if cancelled.is_some() {
                view.stopLoading();
            }
            view.loadRequest(&request)
        }
        .map(|navigation| (navigation, same_document))
        .ok_or_else(|| EngineError::NavigationFailed("WebKit did not start the load".into()))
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

    pub(super) fn close(&self, tab: &str) {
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
