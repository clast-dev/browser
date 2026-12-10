//! A page's `alert`, `confirm` and `prompt`. WebKit asks the view's UI
//! delegate to show them and blocks the page until the delegate calls the
//! completion handler it was given; this delegate holds that handler until
//! [`DialogDelegate::answer`] or the tab's close.
//!
//! `beforeunload` is not reported: WebKit offers it only through private
//! API, and without a delegate for it WebKit leaves the page without asking.

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::future::Future;
use std::sync::Arc;
use std::sync::atomic::{AtomicU8, Ordering};

use block2::RcBlock;
use clast_browser_engine::{
    Dialog, DialogKind, EngineError, Result, TabEvent, TabEventKind, TabId,
};
use objc2::rc::Retained;
use objc2::runtime::{AnyObject, Bool, NSObject, NSObjectProtocol, ProtocolObject};
use objc2::{DefinedClass, MainThreadMarker, MainThreadOnly, define_class, msg_send};
use objc2_foundation::NSString;
use objc2_web_kit::{
    WKContentWorld, WKFrameInfo, WKScriptMessage, WKScriptMessageHandler, WKUIDelegate,
    WKUserContentController, WKWebView, WKWebViewConfiguration,
};
use tokio::sync::{broadcast, watch};

/// Longest page text kept, as the Chromium engine keeps it.
const MAX_TEXT: usize = 8 << 10;

/// The tab's dialogs as calls off the AppKit thread see them.
pub(crate) type Shown = watch::Receiver<Dialogs>;

/// The tab's dialogs. `opened` counts every one, so a call still learns of
/// a dialog that opened and was answered before it looked again.
#[derive(Clone, Default)]
pub(crate) struct Dialogs {
    opened: u64,
    open: Option<Dialog>,
    /// The latest dialog to open, answered or not.
    latest: Option<Dialog>,
}

/// The completion handler WebKit is waiting on, by kind.
enum Pending {
    Alert(RcBlock<dyn Fn()>),
    Confirm(RcBlock<dyn Fn(Bool)>),
    /// With the default text as the page gave it: the dialog's copy is cut.
    Prompt(RcBlock<dyn Fn(*mut NSString)>, Option<String>),
}

impl Pending {
    /// Hands the page its answer. `text` answers an accepted prompt; without
    /// it the prompt's default text does, as OK on a person's dialog would.
    fn complete(self, accept: bool, text: Option<&str>) {
        match self {
            Pending::Alert(done) => done.call(()),
            Pending::Confirm(done) => done.call((Bool::new(accept),)),
            Pending::Prompt(done, default) => {
                let answer = accept
                    .then(|| NSString::from_str(text.or(default.as_deref()).unwrap_or_default()));
                let answer = answer
                    .as_ref()
                    .map_or(std::ptr::null_mut(), |s| Retained::as_ptr(s).cast_mut());
                done.call((answer,));
            }
        }
    }
}

pub(crate) struct DialogState {
    tab: TabId,
    events: broadcast::WeakSender<TabEvent>,
    shown: watch::Sender<Dialogs>,
    pending: RefCell<Option<Pending>>,
    /// Set while the tab closes: a dialog then is dismissed unseen.
    closed: Cell<bool>,
}

define_class!(
    // SAFETY: NSObject permits subclassing. WebKit calls its UI delegate on
    // the main thread, and the ivars stay there with the view.
    #[unsafe(super(NSObject))]
    #[thread_kind = MainThreadOnly]
    #[ivars = DialogState]
    pub(crate) struct DialogDelegate;

    unsafe impl NSObjectProtocol for DialogDelegate {}

    impl DialogDelegate {
        /// WebKit's private question for the menu a context click opens. One
        /// the agent's Control-click asked for would open on the person's
        /// screen.
        #[unsafe(method(_webView:getContextMenuFromProposedMenu:forElement:userInfo:completionHandler:))]
        fn context_menu(
            &self,
            view: &WKWebView,
            proposed: &AnyObject,
            _: Option<&AnyObject>,
            _: Option<&AnyObject>,
            done: &block2::DynBlock<dyn Fn(*const AnyObject)>,
        ) {
            let menu = if crate::pointer::asks_for_menu(view) {
                std::ptr::null()
            } else {
                std::ptr::from_ref(proposed)
            };
            done.call((menu,));
        }
    }

    unsafe impl WKUIDelegate for DialogDelegate {
        #[unsafe(method(webView:runJavaScriptAlertPanelWithMessage:initiatedByFrame:completionHandler:))]
        fn alert(
            &self,
            _: &WKWebView,
            message: &NSString,
            frame: &WKFrameInfo,
            done: &block2::DynBlock<dyn Fn()>,
        ) {
            self.open(
                DialogKind::Alert,
                message,
                None,
                frame,
                Pending::Alert(done.copy()),
            );
        }

        #[unsafe(method(webView:runJavaScriptConfirmPanelWithMessage:initiatedByFrame:completionHandler:))]
        fn confirm(
            &self,
            _: &WKWebView,
            message: &NSString,
            frame: &WKFrameInfo,
            done: &block2::DynBlock<dyn Fn(Bool)>,
        ) {
            self.open(
                DialogKind::Confirm,
                message,
                None,
                frame,
                Pending::Confirm(done.copy()),
            );
        }

        #[unsafe(method(webView:runJavaScriptTextInputPanelWithPrompt:defaultText:initiatedByFrame:completionHandler:))]
        fn prompt(
            &self,
            _: &WKWebView,
            message: &NSString,
            default: Option<&NSString>,
            frame: &WKFrameInfo,
            done: &block2::DynBlock<dyn Fn(*mut NSString)>,
        ) {
            let default = default.map(NSString::to_string).filter(|d| !d.is_empty());
            let pending = Pending::Prompt(done.copy(), default.clone());
            self.open(DialogKind::Prompt, message, default, frame, pending);
        }
    }
);

impl DialogDelegate {
    pub(crate) fn new(
        mtm: MainThreadMarker,
        tab: TabId,
        events: broadcast::WeakSender<TabEvent>,
    ) -> Retained<Self> {
        let this = Self::alloc(mtm).set_ivars(DialogState {
            tab,
            events,
            shown: watch::Sender::default(),
            pending: RefCell::default(),
            closed: Cell::new(false),
        });
        // SAFETY: the allocated NSObject is initialized exactly once.
        unsafe { msg_send![super(this), init] }
    }

    /// The open dialog, followed from any thread.
    pub(crate) fn shown(&self) -> Shown {
        self.ivars().shown.subscribe()
    }

    fn open(
        &self,
        kind: DialogKind,
        message: &NSString,
        default: Option<String>,
        frame: &WKFrameInfo,
        pending: Pending,
    ) {
        let state = self.ivars();
        // WebKit asks one at a time per page; a second ask, or one while the
        // tab closes, gets no stage, and its handler must still be called.
        if state.closed.get() || state.pending.borrow().is_some() {
            pending.complete(false, None);
            return;
        }
        // SAFETY: WebKit hands over a live frame on the main thread.
        let url = unsafe { frame.request().URL() }
            .and_then(|url| url.absoluteString())
            .map(|url| url.to_string())
            .unwrap_or_default();
        let dialog = Dialog {
            kind,
            url: bounded(&url),
            message: bounded(&message.to_string()),
            default_prompt: default.as_deref().map(bounded),
        };
        state.pending.replace(Some(pending));
        // The event first: a call that sees the dialog in `shown` and fails
        // finds the event already queued ahead of its answer.
        self.emit(TabEventKind::DialogOpened(dialog.clone()));
        state.shown.send_modify(|d| {
            d.opened += 1;
            d.open = Some(dialog.clone());
            d.latest = Some(dialog);
        });
    }

    /// The open dialog, if any.
    pub(crate) fn current(&self) -> Option<Dialog> {
        self.ivars().shown.borrow().open.clone()
    }

    /// Accepts or dismisses the open dialog, failing with
    /// [`EngineError::NoDialog`] when none is.
    pub(crate) fn answer(&self, accept: bool, text: Option<&str>) -> Result<()> {
        let state = self.ivars();
        let pending = state
            .pending
            .take()
            .ok_or_else(|| EngineError::NoDialog(state.tab.0.clone()))?;
        // Ended before the page runs on: a dialog the page opens next is a
        // new one, reported after this close.
        state.shown.send_modify(|d| d.open = None);
        self.emit(TabEventKind::DialogClosed);
        pending.complete(accept, text);
        Ok(())
    }

    /// Ends a dialog whose page is gone, reporting it closed. Unlike
    /// [`Self::close`], later pages can open dialogs again.
    fn page_gone(&self) {
        let state = self.ivars();
        if let Some(pending) = state.pending.take() {
            state.shown.send_modify(|d| d.open = None);
            self.emit(TabEventKind::DialogClosed);
            pending.complete(false, None);
        }
    }

    /// Dismisses an open dialog as the tab goes: WebKit requires every
    /// completion handler to be called.
    pub(crate) fn close(&self) {
        let state = self.ivars();
        state.closed.set(true);
        if let Some(pending) = state.pending.take() {
            state.shown.send_modify(|d| d.open = None);
            pending.complete(false, None);
        }
    }

    fn emit(&self, kind: TabEventKind) {
        if let Some(events) = self.ivars().events.upgrade() {
            let _ = events.send(TabEvent {
                tab: self.ivars().tab.clone(),
                kind,
            });
        }
    }
}

/// How many dialogs the view's page has opened. A call's later stage that
/// finds more than when the call started stops: the dialog ended the call
/// ([`EngineError::DialogOpened`]), and WebKit runs the stage only once it
/// is answered. Read on AppKit, so no answer can come between the opening
/// and this check.
pub(crate) fn opened_count(view: &WKWebView) -> u64 {
    with_delegate(view, |d| d.ivars().shown.borrow().opened).unwrap_or(0)
}

/// The page's content process ended: its dialog went with it, and the
/// view can load another page.
pub(crate) fn content_terminated(view: &WKWebView) {
    with_delegate(view, DialogDelegate::page_gone);
}

fn with_delegate<R>(view: &WKWebView, f: impl FnOnce(&DialogDelegate) -> R) -> Option<R> {
    // SAFETY: called on AppKit with a live view; its UI delegate is weak
    // and retained by the tab.
    let delegate = unsafe { view.UIDelegate() }?;
    AsRef::<AnyObject>::as_ref(&*delegate)
        .downcast_ref::<DialogDelegate>()
        .map(f)
}

/// Fails with [`EngineError::DialogOpen`] while the tab has a dialog open.
pub(crate) fn refuse_open(dialog: Option<Dialog>) -> Result<()> {
    dialog.map_or(Ok(()), |d| Err(EngineError::DialogOpen(d)))
}

const IDLE: u8 = 0;
const SENT: u8 = 1;
const BEGUN: u8 = 2;
const REFUSED: u8 = 3;

/// Whether a call began on the page. AppKit sends the call's work, and a
/// dialog that opens before the call began refuses it: work not sent yet
/// never runs. A call begins as AppKit sends it, or, for one made
/// [`Start::from_page`], once its first page script reports that it runs.
#[derive(Clone, Default)]
pub(crate) struct Start {
    state: Arc<AtomicU8>,
    from_page: bool,
}

impl Start {
    /// A call that begins only when its first page script runs: a busy
    /// page can open its own dialog after AppKit handed it the script and
    /// before it ran (#228).
    pub(crate) fn from_page() -> Self {
        Self {
            from_page: true,
            ..Self::default()
        }
    }

    /// Taken on AppKit right before the work: false once a dialog refused
    /// the call, when the work must not run.
    pub(crate) fn send(&self) -> bool {
        let to = if self.from_page { SENT } else { BEGUN };
        self.state
            .compare_exchange(IDLE, to, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
    }

    /// The call's first page script runs, or its first native input goes.
    fn begin(&self) {
        let _ = self
            .state
            .compare_exchange(SENT, BEGUN, Ordering::AcqRel, Ordering::Acquire);
    }

    /// Taken when a dialog opens: true when the call had not begun, which
    /// it now never will.
    fn refuse(&self) -> bool {
        let mut state = self.state.load(Ordering::Acquire);
        while state != BEGUN {
            match self
                .state
                .compare_exchange(state, REFUSED, Ordering::AcqRel, Ordering::Acquire)
            {
                Ok(_) => return true,
                Err(now) => state = now,
            }
        }
        false
    }
}

/// Reports that a call's first page script runs, from the client world:
/// the script posts its number before it does anything, so a dialog it
/// opens reaches AppKit after the report, and one the page opened before
/// it ran reaches AppKit first. The page's own world has no such handler.
///
/// That order is WebKit's, not a documented contract: both messages travel
/// on the content process's one connection and AppKit handles them in
/// arrival order. While AppKit itself waits on the page, as for an input
/// method's query, WebKit handles the dialog's synchronous message first,
/// and a call that ran would be refused.
const BEGUN_BINDING: &str = "clastBegun";

thread_local! {
    /// Calls whose first page script has not reported yet, by number. Only
    /// AppKit's thread registers and reports.
    static WAITING: RefCell<HashMap<u64, Start>> = RefCell::default();
    static NUMBER: Cell<u64> = const { Cell::new(0) };
}

/// A [`Start::from_page`] call's work, as AppKit sends it.
pub(crate) struct Begin(Start);

impl Begin {
    pub(crate) fn new(start: Start) -> Self {
        Self(start)
    }

    /// The call begins now: its first step is native input, not script.
    pub(crate) fn now(self) {
        self.0.begin();
    }

    /// The call begins when the script that starts with
    /// [`Reporting::report`] runs. Dropping the guard, once WebKit
    /// answered the script, forgets the call.
    pub(crate) fn on_page(self, _: MainThreadMarker) -> Reporting {
        let number = NUMBER.with(|n| {
            n.set(n.get() + 1);
            n.get()
        });
        WAITING.with(|w| w.borrow_mut().insert(number, self.0));
        Reporting(number)
    }
}

/// A call waiting for its first page script; see [`Begin::on_page`].
pub(crate) struct Reporting(u64);

impl Reporting {
    /// The statement the script starts with.
    pub(crate) fn report(&self) -> String {
        format!(
            "globalThis.webkit.messageHandlers.{BEGUN_BINDING}.postMessage('{}');",
            self.0
        )
    }
}

impl Drop for Reporting {
    fn drop(&mut self) {
        WAITING.with(|w| w.borrow_mut().remove(&self.0));
    }
}

define_class!(
    // SAFETY: NSObject permits subclassing and WebKit delivers script
    // messages on the AppKit main thread.
    #[unsafe(super(NSObject))]
    #[thread_kind = MainThreadOnly]
    #[name = "ClastCallBegun"]
    struct BegunHandler;

    unsafe impl NSObjectProtocol for BegunHandler {}

    unsafe impl WKScriptMessageHandler for BegunHandler {
        #[unsafe(method(userContentController:didReceiveScriptMessage:))]
        fn receive(&self, _: &WKUserContentController, message: &WKScriptMessage) {
            // SAFETY: WebKit's message, read during its main-thread callback.
            let body = unsafe { message.body() };
            let Some(number) = body
                .downcast_ref::<NSString>()
                .and_then(|b| b.to_string().parse::<u64>().ok())
            else {
                return;
            };
            if let Some(start) = WAITING.with(|w| w.borrow_mut().remove(&number)) {
                start.begin();
            }
        }
    }
);

/// Registers the handler that [`Reporting::report`] posts to, in the
/// client world the engine's page scripts run in.
pub(crate) fn install_begun(config: &WKWebViewConfiguration) {
    let mtm = config.mtm();
    // SAFETY: a plain NSObject subclass, initialized on the AppKit thread;
    // the configuration is being built there too, and the controller
    // retains the handler.
    unsafe {
        let handler: Retained<BegunHandler> =
            msg_send![super(BegunHandler::alloc(mtm).set_ivars(())), init];
        config
            .userContentController()
            .addScriptMessageHandler_contentWorld_name(
                ProtocolObject::from_ref(&*handler),
                &WKContentWorld::defaultClientWorld(mtm),
                &NSString::from_str(BEGUN_BINDING),
            );
    }
}

/// Runs `work`, which needs the tab's page and takes `start` as it begins
/// there: with a dialog open it fails at once with
/// [`EngineError::DialogOpen`], and as soon as one opens, with
/// [`EngineError::DialogOpened`] if it began and [`EngineError::DialogOpen`]
/// if not. The page is blocked then, and `work` would wait until the dialog
/// closes; it is dropped, and its late reply finds no waiter.
pub(crate) async fn unless_open<T>(
    shown: Option<Shown>,
    start: Start,
    work: impl Future<Output = Result<T>>,
) -> Result<T> {
    watch(shown, true, start, work).await
}

/// Runs `work` until it finishes or a dialog opens, then fails as
/// [`unless_open`] does. Work that must run with a dialog open, such as
/// ending a pointer hold, uses this without [`unless_open`]'s refusal.
pub(crate) async fn until_opened<T>(
    shown: Option<Shown>,
    start: Start,
    work: impl Future<Output = Result<T>>,
) -> Result<T> {
    watch(shown, false, start, work).await
}

async fn watch<T>(
    shown: Option<Shown>,
    refuse: bool,
    start: Start,
    work: impl Future<Output = Result<T>>,
) -> Result<T> {
    let Some(mut shown) = shown else {
        // An unknown tab: `work` reports it.
        return work.await;
    };
    // One reading: a dialog that opens after the check is past `before`.
    let before = {
        let dialogs = shown.borrow_and_update();
        if refuse {
            refuse_open(dialogs.open.clone())?;
        }
        dialogs.opened
    };
    tokio::select! {
        biased;
        dialog = opened(&mut shown, before) => Err(if start.refuse() {
            EngineError::DialogOpen(dialog)
        } else {
            EngineError::DialogOpened(dialog)
        }),
        done = work => done,
    }
}

/// Resolves with the first dialog to open after the `before`th, even one
/// already answered; never when the tab closes.
async fn opened(shown: &mut Shown, before: u64) -> Dialog {
    if let Ok(dialogs) = shown.wait_for(|d| d.opened > before).await
        && let Some(dialog) = &dialogs.latest
    {
        return dialog.clone();
    }
    std::future::pending().await
}

/// A copy of at most [`MAX_TEXT`] bytes of page text.
pub(crate) fn bounded(s: &str) -> String {
    if s.len() <= MAX_TEXT {
        return s.to_owned();
    }
    let mut cut = MAX_TEXT;
    while !s.is_char_boundary(cut) {
        cut -= 1;
    }
    format!("{} …", &s[..cut])
}

#[cfg(test)]
mod tests {
    use super::*;

    fn alert() -> Dialog {
        Dialog {
            kind: DialogKind::Alert,
            url: "about:blank".into(),
            message: "hi".into(),
            default_prompt: None,
        }
    }

    fn open(d: &mut Dialogs) {
        d.opened += 1;
        d.open = Some(alert());
        d.latest = Some(alert());
    }

    fn started() -> Start {
        let start = Start::default();
        assert!(start.send());
        start
    }

    /// A dialog between the call and its work refuses the call, and the
    /// work finds its start taken.
    #[tokio::test]
    async fn a_dialog_that_opens_before_a_call_begins_refuses_it() {
        let (shown, receiver) = watch::channel(Dialogs::default());
        let start = Start::default();
        let work = std::future::pending::<Result<()>>();
        let call = unless_open(Some(receiver), start.clone(), work);
        let open = async {
            tokio::task::yield_now().await;
            shown.send_modify(open);
        };
        let (ran, ()) = tokio::join!(call, open);
        assert!(matches!(ran, Err(EngineError::DialogOpen(d)) if d == alert()));
        assert!(!start.send());
    }

    /// A busy page opens its own dialog after AppKit sent the call's first
    /// script and before it ran: the call never began (#228).
    #[tokio::test]
    async fn a_dialog_before_the_first_script_runs_refuses_the_call() {
        let (shown, receiver) = watch::channel(Dialogs::default());
        let start = Start::from_page();
        assert!(start.send());
        let call = unless_open(
            Some(receiver),
            start.clone(),
            std::future::pending::<Result<()>>(),
        );
        let open = async {
            tokio::task::yield_now().await;
            shown.send_modify(open);
        };
        let (ran, ()) = tokio::join!(call, open);
        assert!(matches!(ran, Err(EngineError::DialogOpen(d)) if d == alert()));
        // The script runs after the answer: its late report changes nothing.
        start.begin();
        assert!(start.refuse());
    }

    /// A dialog the first script opens, as from a focus handler, reaches
    /// AppKit after the script's report: the call ran.
    #[tokio::test]
    async fn a_dialog_the_first_script_opens_ends_the_call_that_ran() {
        let (shown, receiver) = watch::channel(Dialogs::default());
        let start = Start::from_page();
        assert!(start.send());
        let call = unless_open(
            Some(receiver),
            start.clone(),
            std::future::pending::<Result<()>>(),
        );
        let open = async {
            tokio::task::yield_now().await;
            start.begin();
            shown.send_modify(open);
        };
        let (ran, ()) = tokio::join!(call, open);
        assert!(matches!(ran, Err(EngineError::DialogOpened(d)) if d == alert()));
    }

    #[tokio::test]
    async fn a_call_fails_at_once_while_a_dialog_is_open() {
        let (shown, receiver) = watch::channel(Dialogs::default());
        shown.send_modify(open);
        let ran = unless_open(Some(receiver), Start::default(), async { Ok(()) }).await;
        assert!(matches!(ran, Err(EngineError::DialogOpen(d)) if d == alert()));
    }

    #[tokio::test]
    async fn a_dialog_that_opens_while_a_call_runs_ends_it() {
        let (shown, receiver) = watch::channel(Dialogs::default());
        let call = unless_open(
            Some(receiver),
            started(),
            std::future::pending::<Result<()>>(),
        );
        let open = async {
            tokio::task::yield_now().await;
            shown.send_modify(open);
        };
        let (ran, ()) = tokio::join!(call, open);
        assert!(matches!(ran, Err(EngineError::DialogOpened(d)) if d == alert()));
    }

    #[tokio::test]
    async fn a_dialog_answered_before_the_call_looks_again_still_ends_it() {
        let (shown, receiver) = watch::channel(Dialogs::default());
        let call = unless_open(
            Some(receiver),
            started(),
            std::future::pending::<Result<()>>(),
        );
        let open_and_answer = async {
            tokio::task::yield_now().await;
            shown.send_modify(open);
            shown.send_modify(|d| d.open = None);
        };
        let (ran, ()) = tokio::join!(call, open_and_answer);
        assert!(matches!(ran, Err(EngineError::DialogOpened(d)) if d == alert()));
    }

    #[tokio::test]
    async fn a_dialog_answered_before_the_call_does_not_end_it() {
        let (shown, receiver) = watch::channel(Dialogs::default());
        shown.send_modify(open);
        shown.send_modify(|d| d.open = None);
        let ran = unless_open(Some(receiver), Start::default(), async { Ok(7) }).await;
        assert_eq!(ran.unwrap(), 7);
    }

    #[tokio::test]
    async fn a_closed_tab_leaves_the_call_to_finish() {
        let (shown, receiver) = watch::channel(Dialogs::default());
        drop(shown);
        let ran = unless_open(Some(receiver), Start::default(), async { Ok(7) }).await;
        assert_eq!(ran.unwrap(), 7);
    }

    #[test]
    fn page_text_is_cut_on_a_character_boundary() {
        let long = "é".repeat(MAX_TEXT);
        let cut = bounded(&long);
        assert!(cut.len() <= MAX_TEXT + " …".len() && cut.ends_with(" …"));
        assert_eq!(bounded("short"), "short");
    }
}
