//! A page's `alert`, `confirm` and `prompt`. WebKit asks the view's UI
//! delegate to show them and blocks the page until the delegate calls the
//! completion handler it was given; this delegate holds that handler until
//! [`DialogDelegate::answer`] or the tab's close.
//!
//! `beforeunload` is not reported: WebKit offers it only through private
//! API, and without a delegate for it WebKit leaves the page without asking.
//!
//! The same delegate makes a tab of a window the page opens (a `_blank`
//! link or `window.open`), and passes on what a file input asks for.

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::future::Future;
use std::sync::Arc;
use std::sync::atomic::{AtomicU8, AtomicU64, Ordering};
use std::time::{Duration, Instant};

use block2::RcBlock;
use clast_browser_engine::{
    Dialog, DialogKind, EngineError, Result, TabEvent, TabEventKind, TabId,
};
use objc2::rc::Retained;
use objc2::runtime::{AnyObject, Bool, NSObject, NSObjectProtocol};
use objc2::{DefinedClass, MainThreadMarker, MainThreadOnly, define_class, msg_send, sel};
use objc2_foundation::{NSArray, NSString, NSURL, NSUUID};
use objc2_web_kit::{
    WKFrameInfo, WKOpenPanelParameters, WKUIDelegate, WKWebView, WKWebViewConfiguration,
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
    /// Tells the latest dialog from every other of this process: a tab
    /// that wakes counts `opened` anew.
    id: u64,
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
    /// The WebKit context the tab is in, which a popup joins.
    context: u64,
    tab: TabId,
    events: broadcast::WeakSender<TabEvent>,
    shown: watch::Sender<Dialogs>,
    pending: RefCell<Option<Pending>>,
    /// Set while the tab closes: a dialog then is dismissed unseen.
    closed: Cell<bool>,
    /// WebKit asked about a window since the page last called `window.open`.
    asked: Cell<bool>,
    /// When the second began in which so many refused windows were reported.
    reported: Cell<Option<(Instant, u32)>>,
}

/// How many refused windows of a tab are reported in a second. A page can try
/// without end, and each report takes a place of another event in the streams
/// up to the agent.
const REFUSED_PER_SECOND: u32 = 5;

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
            // The engine's own question, never a dialog.
            if let Some(run) = self.may_run(&message.to_string()) {
                let refused = (!run).then(|| NSString::from_str(REFUSED_ANSWER));
                let answer = refused
                    .as_ref()
                    .map_or(std::ptr::null_mut(), |s| Retained::as_ptr(s).cast_mut());
                done.call((answer,));
                return;
            }
            let default = default.map(NSString::to_string).filter(|d| !d.is_empty());
            let pending = Pending::Prompt(done.copy(), default.clone());
            self.open(DialogKind::Prompt, message, default, frame, pending);
        }

        #[unsafe(method(webView:runOpenPanelWithParameters:initiatedByFrame:completionHandler:))]
        fn open_panel(
            &self,
            view: &WKWebView,
            parameters: &WKOpenPanelParameters,
            frame: &WKFrameInfo,
            done: &block2::DynBlock<dyn Fn(*mut NSArray<NSURL>)>,
        ) {
            let state = self.ivars();
            // SAFETY: WebKit hands over live parameters on the main thread.
            let wanted = unsafe {
                (parameters.allowsMultipleSelection(), parameters.allowsDirectories())
            };
            crate::files::pick(view, state.context, &state.tab, frame, wanted, done.copy());
        }

        /// A window the page opens becomes a tab of the same context, named
        /// as this one's. WebKit's popup blocker asks only for windows a
        /// click or key press opens; of those, one per input opens. The
        /// others are reported, as `crate::popups` hears of the ones that
        /// the blocker refused.
        #[unsafe(method_id(webView:createWebViewWithConfiguration:forNavigationAction:windowFeatures:))]
        fn create_web_view(
            &self,
            _: &WKWebView,
            config: &WKWebViewConfiguration,
            action: &NSObject,
            _: &AnyObject,
        ) -> Option<Retained<WKWebView>> {
            let state = self.ivars();
            state.asked.set(true);
            // A closing tab opens nothing.
            let popup = (!state.closed.get() && takes_gesture(action))
                .then(|| crate::lifecycle::open_popup(self.mtm(), state.context, &state.tab, config))
                .flatten();
            if popup.is_none() {
                self.report_refused();
            }
            popup
        }
    }
);

/// Whether the input behind navigation action `action` may still open a
/// window, using it up if so. WebKit keeps one private `_WKUserInitiatedAction`
/// per click or key press for this, as Safari limits popups; without it the
/// popup blocker alone decides.
fn takes_gesture(action: &NSObject) -> bool {
    if !action.respondsToSelector(sel!(_userInitiatedAction)) {
        return true;
    }
    // SAFETY: checked above; WebKit returns its gesture object or nil.
    let gesture: Option<Retained<NSObject>> = unsafe { msg_send![action, _userInitiatedAction] };
    let Some(gesture) = gesture else {
        return false;
    };
    if !(gesture.respondsToSelector(sel!(isConsumed)) && gesture.respondsToSelector(sel!(consume)))
    {
        return true;
    }
    // SAFETY: both selectors were checked; they take nothing and return
    // BOOL and void.
    unsafe {
        let consumed: bool = msg_send![&*gesture, isConsumed];
        if !consumed {
            let _: () = msg_send![&*gesture, consume];
        }
        !consumed
    }
}

impl DialogDelegate {
    pub(crate) fn new(
        mtm: MainThreadMarker,
        context: u64,
        tab: TabId,
        events: broadcast::WeakSender<TabEvent>,
    ) -> Retained<Self> {
        let this = Self::alloc(mtm).set_ivars(DialogState {
            context,
            tab,
            events,
            shown: watch::Sender::default(),
            pending: RefCell::default(),
            closed: Cell::new(false),
            asked: Cell::new(false),
            reported: Cell::new(None),
        });
        // SAFETY: the allocated NSObject is initialized exactly once.
        unsafe { msg_send![super(this), init] }
    }

    /// Whether the first script asking `question` may run: false once a
    /// dialog refused its call. `None` for a page's own prompt.
    fn may_run(&self, question: &str) -> Option<bool> {
        let (start, sent) = ASKING.with(|a| a.borrow_mut().remove(question))?;
        // The count too: the task that refuses the call may not have run yet.
        Some(self.ivars().shown.borrow().opened == sent && start.begin())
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
        static NEXT: AtomicU64 = AtomicU64::new(1);
        let id = NEXT.fetch_add(1, Ordering::Relaxed);
        state.pending.replace(Some(pending));
        // The event first: a call that sees the dialog in `shown` and fails
        // finds the event already queued ahead of its answer.
        self.emit(TabEventKind::DialogOpened(dialog.clone(), Some(id)));
        state.shown.send_modify(|d| {
            d.opened += 1;
            d.id = id;
            d.open = Some(dialog.clone());
            d.latest = Some(dialog);
        });
    }

    /// The open dialog, if any.
    pub(crate) fn current(&self) -> Option<Dialog> {
        self.ivars().shown.borrow().open.clone()
    }

    /// The open dialog and what tells it from the others.
    pub(crate) fn identified(&self) -> Option<(u64, Dialog)> {
        let shown = self.ivars().shown.borrow();
        shown.open.clone().map(|dialog| (shown.id, dialog))
    }

    /// Accepts or dismisses the open dialog, failing with
    /// [`EngineError::NoDialog`] when none is, or another than `id`.
    pub(crate) fn answer(&self, id: Option<u64>, accept: bool, text: Option<&str>) -> Result<()> {
        let state = self.ivars();
        if id.is_some_and(|id| id != state.shown.borrow().id) {
            return Err(EngineError::NoDialog(state.tab.0.clone()));
        }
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

    /// The page calls `window.open`. WebKit asks about its window, if it does,
    /// before the call returns.
    pub(crate) fn open_called(&self) {
        self.ivars().asked.set(false);
    }

    /// That call returned no window. When WebKit did not ask about it, the
    /// popup blocker refused it. Otherwise this delegate decided, and with
    /// `noopener` a call returns none for a tab that opened.
    pub(crate) fn open_returned_none(&self) {
        if !self.ivars().asked.get() {
            self.report_refused();
        }
    }

    /// Up to [`REFUSED_PER_SECOND`], and nothing after the end of the tab.
    fn report_refused(&self) {
        let state = self.ivars();
        let now = Instant::now();
        let (since, count) = state
            .reported
            .get()
            .filter(|(since, _)| now.duration_since(*since) < Duration::from_secs(1))
            .unwrap_or((now, 0));
        if count < REFUSED_PER_SECOND && !state.closed.get() {
            state.reported.set(Some((since, count + 1)));
            self.emit(TabEventKind::PopupRefused);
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
/// [`Start::from_page`], once its first page script asks to run.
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

    /// The call's first page script runs, or its first native input goes:
    /// false once a dialog refused the call.
    fn begin(&self) -> bool {
        self.state
            .compare_exchange(SENT, BEGUN, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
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

/// A [`Start::from_page`] call's first script asks whether it may still run,
/// with a `prompt` from the client world that [`DialogDelegate`] answers
/// itself. WebKit queued that script, and runs it even after its call was
/// refused. The prompt blocks the page until the answer, so no page code runs
/// in between: a dialog the page opened first is counted by then, and one the
/// script opens comes after the call began.
///
/// A document sandboxed without `allow-modals` gets no answer and the script
/// runs; its page can open no dialog either.
const REFUSED_ANSWER: &str = "refused";

thread_local! {
    /// Calls whose first page script has not asked yet, by the question it
    /// asks, which the page cannot read, with the page's dialog count as the
    /// script was sent. Only AppKit's thread registers and answers.
    static ASKING: RefCell<HashMap<String, (Start, u64)>> = RefCell::default();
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

    /// The call begins when the script sent to `view` asks with
    /// [`Asking::refused`] and no dialog has opened since now. Dropping the
    /// guard, once WebKit answered the script, forgets the call.
    pub(crate) fn on_page(self, view: &WKWebView) -> Asking {
        let question = NSUUID::new().UUIDString().to_string();
        let call = (self.0, opened_count(view));
        ASKING.with(|a| a.borrow_mut().insert(question.clone(), call));
        Asking(question)
    }
}

/// A call waiting for its first page script; see [`Begin::on_page`].
pub(crate) struct Asking(String);

impl Asking {
    /// What the script evaluates before it does anything: true once a
    /// dialog refused the call, when the script must do nothing.
    pub(crate) fn refused(&self) -> String {
        format!("prompt('{}') === '{REFUSED_ANSWER}'", self.0)
    }
}

impl Drop for Asking {
    fn drop(&mut self) {
        ASKING.with(|a| a.borrow_mut().remove(&self.0));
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
        // The script asks after the answer: it may not run.
        assert!(!start.begin());
    }

    /// A dialog the first script opens, as from a focus handler, comes
    /// after the script asked to run: the call ran.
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
