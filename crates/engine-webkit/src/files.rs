//! Downloads and file pickers, which the context's app answers
//! ([`AppRequests`]). WebKit asks through completion handlers and waits:
//! a download loads nothing before it has a place, so an open question
//! holds no file. Without an app WebKit cancels both.

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::ptr::null_mut;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use block2::{DynBlock, RcBlock};
use clast_browser_engine::{
    AppAnswer, AppDecision, AppRequests, AppState, AppWant, FileActivity, FileOutcome, TabId,
};
use clast_browser_os::downloads::{self, Saves, Staging};
use objc2::rc::Retained;
use objc2::runtime::{AnyObject, NSObject, NSObjectProtocol, ProtocolObject};
use objc2::{DefinedClass, MainThreadMarker, MainThreadOnly, Message, define_class, msg_send, sel};
use objc2_foundation::{
    NSArray, NSData, NSError, NSHTTPURLResponse, NSString, NSURL, NSURLResponse,
};
use objc2_web_kit::{
    WKContentWorld, WKDownload, WKDownloadDelegate, WKErrorCode, WKFrameInfo, WKNavigationResponse,
    WKNavigationResponsePolicy, WKWebView,
};
use tokio::runtime::Handle;
use tokio::sync::{oneshot, watch};

use crate::lifecycle::{self, dispatch};
use crate::sign_in::origin_text;

type Place = RcBlock<dyn Fn(*mut NSURL)>;
type Chosen = RcBlock<dyn Fn(*mut NSArray<NSURL>)>;

/// The pauses between the looks at a frame that waits for a file.
const FRAME_LOOKS: Duration = Duration::from_millis(500);

/// Who answers for a context's pages, and where its downloads wait until
/// they are whole.
#[derive(Clone)]
pub(super) struct Apps {
    requests: Arc<dyn AppRequests>,
    runtime: Handle,
    staging: Option<Arc<Staging>>,
    saves: Arc<Saves>,
    open: Arc<AtomicBool>,
}

impl Apps {
    /// Call it inside the runtime that waits for the answers.
    pub(super) fn new(requests: Arc<dyn AppRequests>) -> Self {
        let folder = std::env::temp_dir().join("clast-browser-webkit");
        Self {
            requests,
            runtime: Handle::current(),
            staging: Staging::new(&folder).ok().map(Arc::new),
            saves: Arc::default(),
            open: Arc::new(AtomicBool::new(true)),
        }
    }

    /// Whether somebody still listens.
    pub(super) fn answer(&self) -> bool {
        *self.requests.attached().borrow() == AppState::Attached
    }

    pub(super) fn person_acts(&self, tab: &TabId) {
        self.requests.person_acts(tab);
    }

    fn refused(&self, tab: &TabId, activity: FileActivity) {
        (self.requests).report(tab, activity, FileOutcome::Refused, None);
    }
}

/// A page that wants something of its app.
pub(super) struct Asker {
    pub(super) apps: Apps,
    pub(super) tab: TabId,
    /// The address of its document.
    pub(super) url: String,
    pub(super) passwords: Vec<String>,
}

impl Asker {
    fn ask(&self, origin: Option<String>, want: AppWant) -> Option<AppDecision> {
        let activity = want.activity();
        let origin = origin.unwrap_or_else(|| origin_of(&self.url));
        let requests = &self.apps.requests;
        let decision = requests.request(&self.tab, origin, want, &self.passwords);
        if decision.is_none() {
            self.apps.refused(&self.tab, activity);
        }
        decision
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Progress {
    Running,
    Complete,
    Failed,
}

enum Waiting {
    Download {
        /// WebKit's question for the file's place, until it is answered.
        place: Option<Place>,
        progress: watch::Sender<Progress>,
        download: Retained<WKDownload>,
        _delegate: Retained<DownloadDelegate>,
    },
    Picker {
        chosen: Option<Chosen>,
        /// The one that asked, unless it is the page itself.
        frame: Option<(Retained<WKWebView>, Retained<WKFrameInfo>)>,
        /// Dropped with the picker, which ends the wait for the answer.
        _gone: oneshot::Sender<()>,
    },
}

/// WebKit raises an exception for a handler that is never called.
impl Drop for Waiting {
    fn drop(&mut self) {
        match self {
            Self::Download { place, .. } => {
                if let Some(place) = place.take() {
                    place.call((null_mut(),));
                }
            }
            Self::Picker { chosen, .. } => {
                if let Some(chosen) = chosen.take() {
                    chosen.call((null_mut(),));
                }
            }
        }
    }
}

struct Request {
    context: u64,
    tab: TabId,
    waiting: Waiting,
}

thread_local! {
    static REQUESTS: RefCell<HashMap<u64, Request>> = RefCell::default();
    static NEXT: Cell<u64> = const { Cell::new(0) };
}

fn next() -> u64 {
    NEXT.replace(NEXT.get() + 1)
}

/// Takes the requests that match, for the caller to drop: WebKit may call
/// back while it hears of their end. As the thread ends, the requests can go
/// before the tabs.
fn take(matches: impl Fn(&Request) -> bool) -> Vec<Request> {
    let taken = REQUESTS.try_with(|requests| {
        let mut requests = requests.borrow_mut();
        let taken = requests.extract_if(|_, request| matches(request));
        taken.map(|(_, request)| request).collect()
    });
    taken.unwrap_or_default()
}

fn is_picker(request: &Request) -> bool {
    matches!(request.waiting, Waiting::Picker { .. })
}

/// Another document replaced the tab's.
pub(super) fn document_left(context: u64, mtm: MainThreadMarker, tab: &TabId) {
    if let Some(apps) = lifecycle::apps(context, mtm) {
        apps.requests.cancel(Some(tab));
    }
}

/// The tab's document or its view goes, and its file picker with it.
pub(super) fn end_picker(context: u64, tab: &TabId) {
    drop(take(|request| {
        is_picker(request) && request.context == context && request.tab == *tab
    }));
}

/// Whether a file input of the tab's page waits for an answer.
pub(super) fn has_picker(context: u64, tab: &TabId) -> bool {
    REQUESTS.with_borrow(|requests| {
        let mut own = requests
            .values()
            .filter(|r| r.context == context && r.tab == *tab);
        own.any(is_picker)
    })
}

/// Whether the tab's page waits for an answer.
pub(super) fn asks(context: u64, tab: &TabId) -> bool {
    REQUESTS.with_borrow(|requests| {
        requests.values().any(|request| {
            let open = match &request.waiting {
                Waiting::Download { place, .. } => place.is_some(),
                Waiting::Picker { .. } => true,
            };
            open && request.context == context && request.tab == *tab
        })
    })
}

/// Ends everything its pages asked for as the context goes.
pub(super) fn end_context(context: u64, apps: &Apps) {
    apps.open.store(false, Ordering::Release);
    for request in take(|request| request.context == context) {
        if let Waiting::Download { download, .. } = &request.waiting {
            cancel(download);
        }
    }
    apps.requests.cancel(None);
}

fn cancel(download: &WKDownload) {
    let done = RcBlock::new(|_: *mut NSData| {});
    // SAFETY: the download lives on the main thread, and the block takes
    // the resume data WebKit has, if any.
    unsafe { download.cancel(Some(&done)) };
}

/// What WebKit does with `response`. Without an app, `answered`, it shows
/// what it can and nothing else, as if nobody decided.
pub(super) fn policy(
    response: &WKNavigationResponse,
    answered: bool,
) -> WKNavigationResponsePolicy {
    // SAFETY: WebKit hands over a live response on the main thread.
    let (mut shown, response) = unsafe { (response.canShowMIMEType(), response.response()) };
    if let Some(url) = response.URL().filter(|url| url.isFileURL()) {
        let path = url.path().map(|path| path.to_string());
        shown &= path.is_some_and(|path| std::path::Path::new(&path).is_file());
    } else if answered {
        let http = response.downcast_ref::<NSHTTPURLResponse>();
        let named = NSString::from_str("Content-Disposition");
        let disposition = http.and_then(|http| http.valueForHTTPHeaderField(&named));
        if !shown || disposition.is_some_and(|value| is_attachment(&value.to_string())) {
            return WKNavigationResponsePolicy::Download;
        }
    }
    match shown {
        true => WKNavigationResponsePolicy::Allow,
        false => WKNavigationResponsePolicy::Cancel,
    }
}

/// Tells whoever decides about files that `response`, which the page cannot
/// show, was refused as no app answers.
pub(super) fn nobody_saves(
    context: u64,
    mtm: MainThreadMarker,
    tab: &TabId,
    response: &WKNavigationResponse,
) {
    // SAFETY: WebKit hands over a live response on the main thread.
    let url = unsafe { response.response() }.URL();
    let apps = lifecycle::apps(context, mtm);
    if let Some(apps) = apps.filter(|_| url.is_some_and(|url| !url.isFileURL())) {
        (apps.requests).report(tab, FileActivity::Download, FileOutcome::NoApp, None);
    }
}

fn is_attachment(disposition: &str) -> bool {
    let kind = disposition.split(';').next().unwrap_or_default();
    kind.trim().eq_ignore_ascii_case("attachment")
}

/// Follows a download that tab `tab` of `context` began. A tab that a page
/// opened for it alone, `only`, closes, and the page that opened it asks.
/// Without an `origin` it is the page's.
pub(super) fn began(
    mtm: MainThreadMarker,
    context: u64,
    tab: &TabId,
    only: bool,
    origin: Option<String>,
    download: &WKDownload,
) {
    let opener = only
        .then(|| lifecycle::close_for_download(context, mtm, tab))
        .flatten();
    let tab = opener.as_ref().unwrap_or(tab);
    let key = next();
    let delegate = DownloadDelegate::new(mtm, key, origin);
    // SAFETY: the download holds its delegate weakly, and the request
    // below keeps both until the download ends.
    unsafe { download.setDelegate(Some(ProtocolObject::from_ref(&*delegate))) };
    let request = Request {
        context,
        tab: tab.clone(),
        waiting: Waiting::Download {
            place: None,
            progress: watch::Sender::new(Progress::Running),
            download: download.retain(),
            _delegate: delegate,
        },
    };
    REQUESTS.with_borrow_mut(|requests| requests.insert(key, request));
}

define_class!(
    // SAFETY: NSObject permits subclassing. WebKit calls this delegate on
    // the main thread.
    #[unsafe(super(NSObject))]
    #[thread_kind = MainThreadOnly]
    #[ivars = (u64, Option<String>)]
    struct DownloadDelegate;

    unsafe impl NSObjectProtocol for DownloadDelegate {}

    unsafe impl WKDownloadDelegate for DownloadDelegate {
        #[unsafe(method(download:decideDestinationUsingResponse:suggestedFilename:completionHandler:))]
        fn decide_place(
            &self,
            _: &WKDownload,
            response: &NSURLResponse,
            filename: &NSString,
            place: &DynBlock<dyn Fn(*mut NSURL)>,
        ) {
            self.ask(response, filename, place.copy());
        }

        #[unsafe(method(downloadDidFinish:))]
        fn did_finish(&self, _: &WKDownload) {
            self.end(Progress::Complete);
        }

        #[unsafe(method(download:didFailWithError:resumeData:))]
        fn did_fail(&self, _: &WKDownload, _: &NSError, _: Option<&NSData>) {
            self.end(Progress::Failed);
        }
    }
);

impl DownloadDelegate {
    fn new(mtm: MainThreadMarker, key: u64, origin: Option<String>) -> Retained<Self> {
        let this = Self::alloc(mtm).set_ivars((key, origin));
        // SAFETY: the allocated NSObject is initialized exactly once.
        unsafe { msg_send![super(this), init] }
    }

    fn end(&self, how: Progress) {
        let (key, _) = self.ivars();
        let ended = REQUESTS.with_borrow_mut(|requests| requests.remove(key));
        if let Some(Waiting::Download { progress, .. }) = ended.as_ref().map(|r| &r.waiting) {
            progress.send_replace(how);
        }
    }

    fn ask(&self, response: &NSURLResponse, filename: &NSString, place: Place) {
        let (key, origin) = self.ivars();
        let key = *key;
        let source = REQUESTS.with_borrow(|requests| {
            let request = requests.get(&key)?;
            let Waiting::Download { progress, .. } = &request.waiting else {
                return None;
            };
            Some((request.context, request.tab.clone(), progress.subscribe()))
        });
        let asked = source.and_then(|(context, tab, progress)| {
            let asker = lifecycle::asker(context, self.mtm(), &tab)?;
            let staging = asker.apps.staging.clone()?;
            let url = response.URL().and_then(|url| url.absoluteString());
            let want = AppWant::Download {
                url: url.map(|url| url.to_string()).unwrap_or_default(),
                filename: filename.to_string(),
            };
            let decision = asker.ask(origin.clone(), want)?;
            Some((asker, staging, decision, progress))
        });
        let Some((asker, staging, decision, progress)) = asked else {
            REQUESTS.with_borrow_mut(|requests| requests.remove(&key));
            place.call((null_mut(),));
            return;
        };
        REQUESTS.with_borrow_mut(|requests| {
            if let Some(Waiting::Download { place: open, .. }) =
                requests.get_mut(&key).map(|request| &mut request.waiting)
            {
                *open = Some(place);
            }
        });
        let runtime = asker.apps.runtime.clone();
        runtime.spawn(save(asker, staging, key, decision, progress));
    }
}

/// Waits for the answer to a download and brings the file where it says.
async fn save(
    asker: Asker,
    staging: Arc<Staging>,
    key: u64,
    mut decision: AppDecision,
    mut progress: watch::Receiver<Progress>,
) {
    let Asker { apps, tab, .. } = asker;
    let report = |decision: &AppDecision, outcome| {
        let request = Some(decision.request());
        (apps.requests).report(&tab, FileActivity::Download, outcome, request);
    };
    let answer = tokio::select! {
        biased;
        answer = decision.wait() => Some(answer),
        _ = progress.wait_for(|p| *p == Progress::Failed) => None,
    };
    let Some(answer) = answer else {
        // A yes may have come just before, and waits for the end.
        if decision.withdraw() || matches!(decision.wait().await, Some(AppAnswer::Save { .. })) {
            report(&decision, FileOutcome::Failed);
        }
        return;
    };
    let Some(AppAnswer::Save { path, replace }) = answer else {
        dispatch(move |_| set_place(key, None));
        return;
    };
    let name = key.to_string();
    let staged = staging.path().join(&name);
    dispatch(move |_| set_place(key, staged.to_str()));
    let complete = progress
        .wait_for(|p| *p != Progress::Running)
        .await
        .is_ok_and(|p| *p == Progress::Complete);
    let (saves, open) = (apps.saves.clone(), apps.open.clone());
    let outcome = tokio::task::spawn_blocking(move || {
        let path = std::path::Path::new(&path.0);
        let saved =
            complete && downloads::save(&staging, &name, path, replace, &open, &saves).is_ok();
        staging.discard(&name);
        saved
    });
    let outcome = match outcome.await {
        Ok(true) => FileOutcome::Finished,
        _ => FileOutcome::Failed,
    };
    report(&decision, outcome);
}

/// Answers WebKit's question for the place of download `key`. None cancels
/// the download.
fn set_place(key: u64, path: Option<&str>) {
    let place = REQUESTS.with_borrow_mut(|requests| {
        match requests.get_mut(&key).map(|request| &mut request.waiting) {
            Some(Waiting::Download { place, .. }) => place.take(),
            _ => None,
        }
    });
    let Some(place) = place else { return };
    let url = path.map(|path| NSURL::fileURLWithPath(&NSString::from_str(path)));
    // Borrowed: WebKit reads the address during the call.
    let place_at = url
        .as_ref()
        .map_or(null_mut(), |url| Retained::as_ptr(url).cast_mut());
    place.call((place_at,));
    if path.is_none() {
        REQUESTS.with_borrow_mut(|requests| requests.remove(&key));
    }
}

/// Asks for the files of a file input in `frame` of the tab.
pub(super) fn pick(
    view: &WKWebView,
    context: u64,
    tab: &TabId,
    frame: &WKFrameInfo,
    (multiple, folders): (bool, bool),
    chosen: Chosen,
) {
    let mtm = view.mtm();
    // WebKit keeps one per page.
    end_picker(context, tab);
    let asker = lifecycle::asker(context, mtm, tab);
    let decision = asker.as_ref().and_then(|asker| {
        if folders {
            asker.apps.refused(tab, FileActivity::FilePicker);
            return None;
        }
        // SAFETY: WebKit hands over a live frame on the main thread.
        let origin = unsafe { frame_origin(frame) };
        asker.ask(Some(origin), AppWant::Files { multiple })
    });
    let (Some(asker), Some(mut decision)) = (asker, decision) else {
        chosen.call((null_mut(),));
        return;
    };
    let key = next();
    let (_gone, mut gone) = oneshot::channel::<()>();
    // SAFETY: as above.
    let inner = !unsafe { frame.isMainFrame() };
    let request = Request {
        context,
        tab: tab.clone(),
        waiting: Waiting::Picker {
            chosen: Some(chosen),
            frame: inner.then(|| (view.retain(), frame.retain())),
            _gone,
        },
    };
    REQUESTS.with_borrow_mut(|requests| requests.insert(key, request));
    if inner {
        look_at_frame(key, true);
    }
    asker.apps.runtime.spawn(async move {
        let answer = loop {
            tokio::select! {
                biased;
                answer = decision.wait() => break answer,
                _ = &mut gone => return,
                () = tokio::time::sleep(FRAME_LOOKS), if inner => {
                    dispatch(move |_| look_at_frame(key, false));
                }
            }
        };
        let paths = match answer {
            Some(AppAnswer::Files { paths }) => paths,
            _ => Vec::new(),
        };
        dispatch(move |_| {
            let request = REQUESTS.with_borrow_mut(|requests| requests.remove(&key));
            let Some(mut request) = request else { return };
            let Waiting::Picker { chosen, .. } = &mut request.waiting else {
                return;
            };
            // None is a cancel, which dropping the request tells WebKit.
            if let Some(chosen) = chosen.take_if(|_| !paths.is_empty()) {
                let file = |path: &clast_browser_engine::SecretValue| {
                    NSURL::fileURLWithPath(&NSString::from_str(&path.0))
                };
                let files: Vec<_> = paths.iter().map(file).collect();
                let files = NSArray::from_retained_slice(&files);
                chosen.call((Retained::as_ptr(&files).cast_mut(),));
            }
        });
    });
}

/// Ends picker `key` if the document that asked has left its frame, which no
/// delegate hears of. The first look marks the document.
fn look_at_frame(key: u64, first: bool) {
    let frame =
        REQUESTS.with_borrow(
            |requests| match requests.get(&key).map(|request| &request.waiting) {
                Some(Waiting::Picker { frame, .. }) => frame.clone(),
                _ => None,
            },
        );
    let Some((view, frame)) = frame else { return };
    let script = match first {
        true => format!("globalThis.__clastPicker = '{key}'"),
        false => "String(globalThis.__clastPicker)".into(),
    };
    let looked = RcBlock::new(move |mark: *mut AnyObject, error: *mut NSError| {
        // SAFETY: WebKit supplies live objects for the duration of this block.
        let (mark, error) = unsafe { (mark.as_ref(), error.as_ref()) };
        let mark = mark.and_then(|mark| mark.downcast_ref::<NSString>());
        if mark.is_some_and(|mark| mark.to_string() == key.to_string()) {
            return;
        }
        let gone =
            error.is_some_and(|error| error.code() == WKErrorCode::JavaScriptInvalidFrameTarget.0);
        let ended = REQUESTS.with_borrow_mut(|requests| {
            // A frame that takes no script cannot be followed.
            if first && !gone {
                if let Some(Waiting::Picker { frame, .. }) =
                    requests.get_mut(&key).map(|request| &mut request.waiting)
                {
                    *frame = None;
                }
                return None;
            }
            requests.remove(&key)
        });
        drop(ended);
    });
    // SAFETY: main-thread objects and a block WebKit copies, in the frame's
    // isolated world.
    unsafe {
        let world = WKContentWorld::defaultClientWorld(view.mtm());
        view.evaluateJavaScript_inFrame_inContentWorld_completionHandler(
            &NSString::from_str(&script),
            Some(&frame),
            &world,
            Some(&looked),
        );
    }
}

/// The origin of the frame that began `download`, where WebKit names it.
pub(super) fn origin_of_download(download: &WKDownload) -> Option<String> {
    if !download.respondsToSelector(sel!(originatingFrame)) {
        return None;
    }
    // SAFETY: checked above, on the main thread.
    unsafe { asking_origin(&download.originatingFrame()) }
}

/// The origin of `frame`. `None` for the page itself without one, which is
/// then known by its address.
///
/// # Safety
/// On the main thread, with a live frame.
pub(super) unsafe fn asking_origin(frame: &WKFrameInfo) -> Option<String> {
    // SAFETY: the caller's promise.
    let (page, origin) = unsafe { (frame.isMainFrame(), frame_origin(frame)) };
    (!page || origin != "null").then_some(origin)
}

/// The origin of the address that `response` is for.
pub(super) fn origin_of_response(response: &WKNavigationResponse) -> String {
    // SAFETY: WebKit hands over a live response on the main thread.
    let url = unsafe { response.response() }.URL();
    let url = url.and_then(|url| url.absoluteString());
    origin_of(&url.map(|url| url.to_string()).unwrap_or_default())
}

/// `null` for a frame without a site of its own.
///
/// # Safety
/// On the main thread, with a live frame.
unsafe fn frame_origin(frame: &WKFrameInfo) -> String {
    // SAFETY: the caller's promise.
    let (scheme, host, port) = unsafe {
        let origin = frame.securityOrigin();
        (origin.protocol(), origin.host(), origin.port())
    };
    let (scheme, host) = (scheme.to_string(), host.to_string());
    if host.is_empty() {
        return "null".into();
    }
    origin_text(&scheme, &host, port)
}

fn origin_of(url: &str) -> String {
    let url = NSURL::URLWithString(&NSString::from_str(url));
    let parts = url.and_then(|url| Some((url.scheme()?, url.host()?, url.port())));
    match parts {
        Some((scheme, host, port)) if host.length() > 0 => match port {
            Some(port) => format!("{scheme}://{host}:{port}"),
            None => format!("{scheme}://{host}"),
        },
        _ => "null".into(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_an_attachment_is_one() {
        assert!(is_attachment("attachment"));
        assert!(is_attachment(" Attachment ; filename=\"inline.txt\""));
        assert!(!is_attachment("inline; filename=\"attachment\""));
        assert!(!is_attachment(""));
    }

    #[test]
    fn an_origin_leaves_out_the_rest_of_the_address() {
        assert_eq!(
            origin_of("https://shop.example/a?b#c"),
            "https://shop.example"
        );
        assert_eq!(origin_of("http://127.0.0.1:81/a"), "http://127.0.0.1:81");
        assert_eq!(origin_of("about:blank"), "null");
        assert_eq!(origin_of("file:///tmp/a.html"), "null");
    }
}
