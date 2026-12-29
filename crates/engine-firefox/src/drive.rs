//! A person's input to a watched tab ([`DriveInput`]), as BiDi input actions
//! at viewport points, which pages see as trusted. What BiDi has no action
//! for runs in the page sandbox: paste, copy, the choice in a menu or color
//! picker the window shows, and the second click of a double-click, which
//! Firefox counts only within one action chain.

use std::pin::pin;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use clast_browser_engine::drive_script::{COPY_SELECTION, CURSOR_AT, PASTE_EVENT};
use clast_browser_engine::{Chord, DriveInput, Driven, EngineError, Press, Result, TabId, popup};
use futures_util::FutureExt as _;
use futures_util::future::{join, join_all};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::time::Instant;

use crate::bidi::Bidi;
use crate::{CALL, FirefoxContext, SANDBOX, chord_actions, engine, lock, run_script};

/// How long a load that cannot start gets to say so.
const QUICK_FAILURE: Duration = Duration::from_millis(500);
/// How long an input or a dialog's report waits for a document that is not
/// the tab's own, or that may not answer.
pub(crate) const FRAME_WITHIN: Duration = Duration::from_millis(250);
/// How long the documents that did not say within [`FRAME_WITHIN`] whether they
/// hold the focus get, when no other one does. On a loaded machine what is
/// pasted or copied would otherwise miss the frame it belongs to.
const FOCUS_WITHIN: Duration = Duration::from_secs(2);
/// How long each frame a key goes to gets to be armed for it, and then how
/// long the document armed for any input gets to see it and to hand over the
/// popup it kept closed. A loaded machine can take longer than
/// [`FRAME_WITHIN`], and a [`popup::TAKE`] cut short still runs there and loses
/// the popup.
const ARMED_WITHIN: Duration = Duration::from_secs(2);
/// How long after its input began the mouse waits for the documents it goes to
/// to be armed. A frame that was busy can handle a mouse event before a script
/// sent to it earlier, and a menu that opens in a frame not armed takes every
/// later press. Firefox has the mouse wait for a busy frame anyway. A host gives
/// a call 30 seconds, which leaves time to send a release.
const MOUSE_ARMED_WITHIN: Duration = Duration::from_secs(20);
/// How long Firefox gets to bring a window to the front or to change its size.
const FRONT_WITHIN: Duration = Duration::from_secs(1);
/// How long Firefox gets to size and show the window of a popup it told of. One
/// that takes longer can keep the size its page asked for.
const SHOWN_WITHIN: Duration = Duration::from_secs(5);
/// How long the mouse waits for the page to handle an event before it goes on
/// in another tab. A page that hangs has the event by then, unless it began to
/// hang in the milliseconds since it told its size ([`FirefoxContext::inside`]):
/// Firefox asks it once more before it sends a move, which then goes to the tab
/// a button is down in by then.
const HANDLED_WITHIN: Duration = Duration::from_millis(250);
/// How many documents of other origins an input is followed through.
const MAX_FRAME_DEPTH: usize = 8;
/// How far the pointer may move during a press that still counts as a click.
const CLICK_SLOP: f64 = 4.0;

/// Run before the second press of a double-click: remembers it for
/// [`NOTE_CLICK`]. A page that prevents the press gets no word selected.
const NOTE_PRESS: &str = "(() => {
    globalThis.clastPress = null;
    globalThis.clastNotePress ??= (event) => {
        if (!event.isTrusted) return;
        removeEventListener('mousedown', clastNotePress, true);
        globalThis.clastPress = event;
    };
    addEventListener('mousedown', clastNotePress, true);
})()";

/// Makes the next click in this document the second of a double-click: right
/// after it, selects the word there and sends the `dblclick` Firefox does not.
/// The page does this itself, since a call after the click comes too late for a
/// page that reads the selection.
const NOTE_CLICK: &str = "(() => {
    globalThis.clastClick = null;
    globalThis.clastSelectWord ??= (el, x, y) => {
        const word = (text, at) => {
            const segments = new Intl.Segmenter(undefined, { granularity: 'word' }).segment(text);
            const found = segments.containing(Math.min(at, text.length - 1));
            return found && [found.index, found.index + found.segment.length];
        };
        if (el instanceof HTMLTextAreaElement || el instanceof HTMLInputElement) {
            if (el.selectionStart === null || el.type === 'password') return el.select();
            const range = word(el.value, el.selectionStart);
            if (range) el.setSelectionRange(...range);
            return;
        }
        if (getComputedStyle(el).userSelect === 'none') return;
        const roots = [];
        for (let root = el.getRootNode(); root.host; root = root.host.getRootNode()) roots.push(root);
        const at = document.caretPositionFromPoint(x, y, { shadowRoots: roots });
        if (at?.offsetNode?.nodeType !== Node.TEXT_NODE) return;
        const range = word(at.offsetNode.data, at.offset);
        if (range) getSelection().setBaseAndExtent(at.offsetNode, range[0], at.offsetNode, range[1]);
    };
    globalThis.clastDoubleClick ??= () => {
        // In a dialog the page opened from its handler, the click is not over;
        // a timer waits for that.
        if (clastClick?.event.eventPhase) return void setTimeout(clastDoubleClick);
        removeEventListener('click', clastNoteClick, true);
        if (!clastClick) return;
        const { el, event: { clientX, clientY } } = clastClick;
        const prevented = globalThis.clastPress?.defaultPrevented;
        globalThis.clastClick = globalThis.clastPress = null;
        if (!prevented) clastSelectWord(el, clientX, clientY);
        el.dispatchEvent(new MouseEvent('dblclick', {
            bubbles: true, cancelable: true, composed: true, view: window,
            detail: 2, clientX, clientY,
        }));
    };
    globalThis.clastNoteClick ??= (event) => {
        if (!event.isTrusted) return;
        clastClick = { event, el: event.composedPath()[0] };
        // Ahead of the timers the page sets.
        scheduler.postTask(clastDoubleClick, { priority: 'user-blocking' });
    };
    addEventListener('click', clastNoteClick, true);
})()";

/// Run in each document of the tab after the second click, so that the next
/// input finds the word selected also when the page was slow to get to it.
const DOUBLE_CLICK: &str = "globalThis.clastDoubleClick?.()";

/// Ends [`NOTE_CLICK`] without a double-click.
const FORGET_CLICK: &str = "(() => {
    globalThis.clastClick = null;
    removeEventListener('click', globalThis.clastNoteClick ?? null, true);
})()";

/// Called with text to insert where the focus is, followed into open shadow
/// roots and same-origin frames, as an editing command: one undo step, with
/// `beforeinput` and `input`.
const INSERT: &str = "((text) => {
    let focus = document.activeElement;
    let doc = document;
    while (focus) {
        if (focus.shadowRoot?.activeElement) {
            focus = focus.shadowRoot.activeElement;
        } else if (focus.contentDocument) {
            doc = focus.contentDocument;
            focus = doc.activeElement;
        } else {
            break;
        }
    }
    doc.execCommand('insertText', false, text);
})";

/// Called with the text an input method composes and its segment, in UTF-16
/// units: shows it at the focused field, in the top layer, until [`COMPOSED`].
/// The page's own content stays as it is until the text is committed, and the
/// closed shadow root keeps the text from the page and from snapshots.
const COMPOSE: &str = "((text, start, end) => {
    globalThis.clastComposed?.remove();
    let el = document.activeElement;
    for (;;) {
        const inner = el?.shadowRoot?.activeElement ?? el?.contentDocument?.activeElement;
        if (!inner) break;
        el = inner;
    }
    if (!el) return;
    const doc = el.ownerDocument;
    const view = doc.defaultView;
    const selection = doc.getSelection();
    // A field does not tell where its caret is.
    const caret = () => 'value' in el || !selection.rangeCount
        ? null : selection.getRangeAt(0).getClientRects()[0];
    const host = doc.createElement('div');
    host.popover = 'manual';
    const show = doc.createElement('span');
    const marked = doc.createElement('b');
    marked.textContent = text.slice(start, end);
    show.append(text.slice(0, start), marked, text.slice(end));
    host.attachShadow({ mode: 'closed' }).append(show);
    const font = view.getComputedStyle(el);
    const style = (el, values) => {
        for (const [name, value] of Object.entries(values)) el.style.setProperty(name, value, 'important');
    };
    style(host, {
        all: 'initial', display: 'block', position: 'fixed', margin: '0', padding: '2px 6px',
        border: '1px solid #444', background: '#fff', color: '#111', 'white-space': 'pre',
        'font-family': font.fontFamily, 'font-size': font.fontSize, 'line-height': '1.4',
        'text-decoration': 'underline', 'pointer-events': 'none',
    });
    style(marked, { 'font-weight': 'normal', background: '#cde' });
    doc.documentElement.append(host);
    host.showPopover();
    const place = () => {
        const at = caret() ?? el.getBoundingClientRect();
        const box = host.getBoundingClientRect();
        const below = at.bottom + box.height <= view.innerHeight;
        style(host, {
            left: Math.max(0, Math.min(at.left, view.innerWidth - box.width)) + 'px',
            top: Math.max(0, below ? at.bottom : at.top - box.height) + 'px',
            visibility: at.bottom > 0 && at.top < view.innerHeight ? 'visible' : 'hidden',
        });
    };
    place();
    view.addEventListener('scroll', place, true);
    globalThis.clastComposed = {
        remove() {
            host.remove();
            view.removeEventListener('scroll', place, true);
        },
    };
})";

const COMPOSED: &str = "globalThis.clastComposed?.remove()";

/// Called with whether to keep the next release from clicking or dropping. Run
/// in each document from its start too: its listeners then come before the page's
/// own. A page that opens its document anew loses them, so they are added again.
pub(crate) const SWALLOW: &str = "((on) => {
    globalThis.clastSwallows = on;
    globalThis.clastSwallow ??= (event) => {
        if (!clastSwallows) return;
        event.preventDefault();
        event.stopImmediatePropagation();
    };
    for (const type of ['click', 'drop']) addEventListener(type, clastSwallow, true);
})";

/// Run in each document from its start: opens the link of a click with Ctrl or
/// Shift or the middle button as a script of the page would, which the popup
/// blocker counts like any other. Firefox would open it as a second tab of the
/// window, and one with Shift without naming its opener. The handler comes last
/// at every node on the event's way, so the page can prevent the click or stop
/// it. Firefox still opens the link in a closed shadow root or a sandbox that
/// lets scripts open nothing, and of a click that the page stops with
/// `stopImmediatePropagation` or on its way down at the window. The page hears
/// nothing of [`Held::keys`].
pub(crate) const LINKS: &str = "(() => {
    globalThis.clastHideKey ??= (event) => {
        if (!event.isTrusted || !['ControlRight', 'ShiftRight'].includes(event.code)) return;
        event.stopImmediatePropagation();
    };
    globalThis.clastOpenLink ??= (event) => {
        if (event.button > 1 || !(event.button || event.ctrlKey || event.shiftKey)) return;
        const path = event.composedPath();
        const target = path[0];
        // Firefox follows no link there.
        if (target.isContentEditable || target.ownerDocument?.designMode === 'on') return;
        if (['INPUT', 'TEXTAREA'].includes(target.tagName)) return;
        const href = (node) => node.getAttribute('href') ?? node.getAttribute('xlink:href');
        const link = path.find((node) => ['a', 'area'].includes(node.localName) && href(node) !== null);
        if (!link) return;
        // The click before, if its page stopped it. One that is still under way
        // had this one made.
        if (!globalThis.clastLink?.event.eventPhase) globalThis.clastLink?.over.abort();
        const over = new AbortController();
        globalThis.clastLink = { event, over };
        const end = event.bubbles ? window : target;
        const last = (now) => {
            if (now !== event) return;
            const ends = now.eventPhase !== Event.CAPTURING_PHASE && now.currentTarget === end;
            if (!ends && !now.cancelBubble) return;
            over.abort();
            // The page may have changed the link by now.
            const url = URL.parse(href(link), link.baseURI);
            if (now.defaultPrevented || href(link) === null) return;
            if (!url || url.protocol === 'javascript:') return;
            // The click opened a page already.
            if (!navigator.userActivation.isActive) return void now.preventDefault();
            const rel = link.relList?.contains('noreferrer') ? 'noreferrer' : 'noopener';
            const policy = link.referrerPolicy;
            if (policy && window === top && window.origin !== 'null') {
                now.preventDefault();
                const open = document.createElementNS('http://www.w3.org/1999/xhtml', 'a');
                Object.assign(open, { href: url.href, target: '_blank', rel, referrerPolicy: policy });
                open.click();
                return;
            }
            // Unlike a `_blank` link, this tells when a sandbox forbids it, and no
            // script sees the sandbox of a frame of another site. It takes no
            // referrer policy, so a frame's link with one of its own sends none.
            try {
                window.open(url.href, '_blank', policy ? 'noreferrer' : rel);
                now.preventDefault();
            } catch {
                // Left to Firefox.
            }
        };
        for (const node of path) {
            for (const capture of [true, false]) {
                node.addEventListener(event.type, last, { capture, signal: over.signal });
            }
        }
    };
    for (const type of ['keydown', 'keyup']) addEventListener(type, clastHideKey, true);
    for (const type of ['click', 'auxclick']) addEventListener(type, clastOpenLink, true);
})";

/// Whether the focus is in this document or a frame this sandbox reaches.
const HOLDS_FOCUS: &str = "(() => {
    if (!document.hasFocus()) return false;
    let focus = document.activeElement;
    for (;;) {
        const inner = focus?.shadowRoot?.activeElement ?? focus?.contentDocument?.activeElement;
        if (!inner) return !['IFRAME', 'FRAME'].includes(focus?.tagName);
        focus = inner;
    }
})()";

/// Run before Enter or Space: notes the key's events for [`PRESS_UNFOCUSED`],
/// each with whether its document had the focus and, once the page's handlers
/// ran, whether they moved it to another element.
const NOTE_KEY: &str = "(() => {
    globalThis.clastKey?.stop.abort();
    const active = () => {
        let el = document.activeElement;
        for (;;) {
            const inner = el?.shadowRoot?.activeElement ?? el?.contentDocument?.activeElement;
            if (!inner) return el;
            el = inner;
        }
    };
    const view = active()?.ownerDocument.defaultView ?? window;
    const stop = new AbortController();
    const events = [];
    const note = (event) => {
        if (!event.isTrusted) return;
        events.push({ event, el: event.composedPath()[0], focus: view.document.hasFocus() });
    };
    for (const type of ['keydown', 'keypress', 'keyup', 'click']) {
        view.addEventListener(type, note, { capture: true, signal: stop.signal });
        view.addEventListener(type, (event) => {
            const noted = events.find((noted) => noted.event === event);
            if (noted) noted.moved = active() !== noted.el;
        }, { signal: stop.signal });
    }
    globalThis.clastKey = { stop, events, active };
})()";

/// Run once Enter is down or Space is up again: clicks the control Firefox would
/// have pressed with the focus. Enter presses at its `keypress`, or with Alt or
/// Meta, which have none, at its `keydown`. Space presses where it went down.
/// Neither does when the page prevents that event or moves the focus meanwhile.
const PRESS_UNFOCUSED: &str = "(() => {
    const { events, stop, active } = globalThis.clastKey ?? {};
    stop?.abort();
    globalThis.clastKey = null;
    if (!events || events.some(({ event }) => event.type === 'click')) return;
    const of = (type, name) => events.find(({ event }) => event.type === type && event.key === name);
    const down = of('keydown', 'Enter');
    const enter = of('keypress', 'Enter') ?? (down?.event.altKey || down?.event.metaKey ? down : null);
    const space = of('keyup', ' ');
    const last = enter ?? space;
    const first = enter ?? of('keydown', ' ');
    if (!last || last.focus || first?.el !== last.el) return;
    if (first.event.defaultPrevented || last.event.defaultPrevented) return;
    const buttons = 'button, details > summary:first-of-type, input:is([type=button],'
        + '[type=submit], [type=reset], [type=image], [type=color], [type=file])';
    const presses = enter ? buttons : `${buttons}, input:is([type=checkbox], [type=radio])`;
    // A handler that stops the event leaves only the focus of now.
    const moved = last.moved ?? active() !== last.el;
    if (!moved && last.el.isConnected && last.el.matches(presses)) last.el.click();
})()";

/// An agent's turn at the keys of a tab. When a dialog or the caller's deadline
/// cuts it short, Firefox lets go of the keys once the page answers again, and
/// the next turn waits for that: the keys of its own would come up unheard.
pub(crate) struct AgentKeys {
    bidi: Arc<Bidi>,
    context: String,
    turn: Option<tokio::sync::OwnedMutexGuard<()>>,
}

impl AgentKeys {
    pub(crate) async fn let_go(mut self) -> Result<()> {
        let params = json!({ "context": self.context });
        let released = self.bidi.call("input.releaseActions", params, CALL).await;
        if !matches!(released, Err(EngineError::Timeout(_))) {
            self.turn = None;
        }
        released.map(drop)
    }
}

impl Drop for AgentKeys {
    fn drop(&mut self) {
        let Some(turn) = self.turn.take() else { return };
        let Ok(runtime) = tokio::runtime::Handle::try_current() else {
            return;
        };
        let (bidi, context) = (self.bidi.clone(), self.context.clone());
        runtime.spawn(async move {
            // Ends [`NOTE_KEY`].
            let forget = json!({
                "expression": "globalThis.clastKey?.stop.abort()",
                "target": { "context": context, "sandbox": SANDBOX },
                "awaitPromise": false,
            });
            let release = json!({ "context": context });
            let _ = tokio::join!(
                bidi.call("script.evaluate", forget, CALL),
                // Firefox answers once the page does, or its process is gone.
                bidi.call("input.releaseActions", release, Duration::MAX),
            );
            drop(turn);
        });
    }
}

/// What [`FirefoxContext::arm`] armed.
struct Armed {
    /// The browsing contexts, each with its place.
    armed: Vec<(String, popup::Place)>,
    /// The frame the input goes to, when it did not answer in time.
    late: Option<String>,
}

impl Armed {
    /// The document the input goes to, if any was armed.
    fn target(&self) -> Option<String> {
        let last = || self.armed.last().map(|(document, _)| document);
        self.late.as_ref().or_else(last).cloned()
    }
}

/// Where the person's button went down.
pub(crate) struct Pressed {
    at: [f64; 2],
    document: String,
}

/// Disarms what an input leaves armed, once it is over: a frame that has not
/// answered yet, or every document when a dialog or the caller's deadline cut
/// the input short. A document that is still busy handles this after what it
/// was sent before, the input included, so nobody waits for it.
struct Disarm<'a>(&'a FirefoxContext, &'a str);

impl Drop for Disarm<'_> {
    fn drop(&mut self) {
        let Self(tab, context) = self;
        let armed = tab.set_armed(context, Vec::new());
        if tokio::runtime::Handle::try_current().is_ok() {
            for document in armed {
                // The first poll sends it, ahead of any later input.
                let _ = tab.read::<Value>(&document, popup::DISARM).now_or_never();
            }
        }
    }
}

/// Ends [`NOTE_CLICK`] when a dialog or the caller's deadline cuts the click
/// short: a later click would become a double-click.
struct Noted<'a> {
    tab: &'a FirefoxContext,
    context: &'a str,
    /// The document the click goes to.
    target: String,
    /// How long the others get after it: none once one of them was busy.
    others: Duration,
    done: bool,
}

impl Noted<'_> {
    async fn double_click(mut self) {
        let by = Instant::now() + CALL;
        let _ = self
            .tab
            .each_but_busy(self.context, &self.target, DOUBLE_CLICK, by, self.others)
            .await;
        self.done = true;
    }
}

impl Drop for Noted<'_> {
    fn drop(&mut self) {
        if self.done || tokio::runtime::Handle::try_current().is_err() {
            return;
        }
        for document in self.tab.documents(self.context) {
            // The first poll sends it, ahead of any later input.
            let _ = self
                .tab
                .read::<Value>(&document, FORGET_CLICK)
                .now_or_never();
        }
    }
}

/// A popup that Firefox may still have to size and show.
pub(crate) struct Popup {
    window: String,
    opener: Option<String>,
    since: Instant,
}

/// Gives `window` the size of every other one, if Firefox takes it. The focus
/// stays where it is.
pub(crate) async fn fill_screen(bidi: &Bidi, window: &str) {
    let [width, height] = crate::WINDOW;
    let params = json!({
        "clientWindow": window,
        "state": "normal",
        "x": 0,
        "y": 0,
        "width": width,
        "height": height,
    });
    let _ = bidi
        .call("browser.setClientWindowState", params, FRONT_WITHIN)
        .await;
}

/// Firefox's one mouse. While a button is down, the window it went down in gets
/// the mouse, also over another one, until another window comes to the front.
#[derive(Default)]
pub(crate) struct Mouse {
    turn: tokio::sync::Mutex<()>,
    /// Held while the windows of new popups are settled: those that Firefox has
    /// not given another size, as it still may or as the page asked for none.
    pub(crate) popups: tokio::sync::Mutex<Vec<Popup>>,
    /// The browsing context of the person's newest input, which keeps the focus
    /// until an agent acts there: the person has handed it back by then.
    person_in: Mutex<Option<String>>,
    /// The browsing context in front, as far as the engine put one there.
    pub(crate) front: Mutex<Option<String>>,
}

impl Mouse {
    /// Settles the new `popup`, which opened in `window`, and those before it in
    /// `unsized_yet`. An input waits for this.
    pub(crate) async fn settle_popup(
        &self,
        bidi: &Bidi,
        window: String,
        popup: &str,
        opener: Option<String>,
        unsized_yet: &mut Vec<Popup>,
    ) {
        let _turn = self.turn.lock().await;
        // Firefox tells of a popup before it gives its window the size the page
        // asked for, which would undo ours. It shows the window right after
        // that, and this mostly waits until it is in front.
        let shown = json!({ "context": popup });
        let _ = bidi
            .call("browsingContext.activate", shown, SHOWN_WITHIN)
            .await;
        unsized_yet.push(Popup {
            window,
            opener: opener.clone(),
            since: Instant::now(),
        });
        self.size_popups(bidi, unsized_yet).await;
        self.front_after_popup(bidi, opener).await;
    }

    /// Looks after the popups that [`Self::settle_popup`] found without another
    /// size. The window of one that opened together with others, or as its page
    /// did more, can be in front before Firefox sizes and shows it.
    pub(crate) async fn settle_late_popups(&self, bidi: &Bidi) {
        let mut wait = Duration::from_millis(50);
        while !self.popups.lock().await.is_empty() {
            tokio::time::sleep(wait).await;
            wait *= 2;
            let mut unsized_yet = self.popups.lock().await;
            let _turn = self.turn.lock().await;
            if let Some(opener) = self.size_popups(bidi, &mut unsized_yet).await {
                self.front_after_popup(bidi, opener).await;
            }
        }
    }

    /// Gives the windows of `unsized_yet` that have another size by now that of
    /// the other tabs, each only once and soon: a page may resize its popup
    /// later. Answers the opener of one that Firefox has shown, if any. The
    /// caller has the turn.
    async fn size_popups(
        &self,
        bidi: &Bidi,
        unsized_yet: &mut Vec<Popup>,
    ) -> Option<Option<String>> {
        unsized_yet.retain(|popup| popup.since.elapsed() < SHOWN_WITHIN);
        let listed = bidi
            .call("browser.getClientWindows", json!({}), FRONT_WITHIN)
            .await
            .ok()?;
        let [width, height] = crate::WINDOW;
        let mut shown = None;
        for popup in std::mem::take(unsized_yet) {
            let mut windows = listed["clientWindows"].as_array().into_iter().flatten();
            // One that is closed, or at rest and so sized long ago.
            let Some(now) =
                windows.find(|now| now["clientWindow"] == popup.window && now["state"] == "normal")
            else {
                continue;
            };
            if now["active"] == true {
                shown = Some(popup.opener.clone());
            }
            if now["width"] == width && now["height"] == height {
                unsized_yet.push(popup);
                continue;
            }
            shown = Some(popup.opener);
            fill_screen(bidi, &popup.window).await;
        }
        shown
    }

    /// Gives the front back after a popup took it: to the tab that had it, or to
    /// `opener` when that one is gone. The caller has the turn.
    async fn front_after_popup(&self, bidi: &Bidi, opener: Option<String>) {
        let had_it = lock(&self.front).clone();
        for context in had_it.into_iter().chain(opener) {
            if self.bring_to_front(bidi, &context).await.is_ok() {
                break;
            }
        }
    }

    /// Notes that the new tab `context` came up in front, and gives the front
    /// back to the tab a person is in.
    pub(crate) async fn opened(&self, bidi: &Bidi, context: &str) {
        let _turn = self.turn.lock().await;
        let person = lock(&self.person_in).clone();
        let kept = match person {
            Some(person) => self.bring_to_front(bidi, &person).await.is_ok(),
            None => false,
        };
        if !kept {
            // Nobody is in a tab, or theirs is gone. A popup settled meanwhile
            // gave the front to the tab before this one.
            let _ = self.bring_to_front(bidi, context).await;
        }
    }

    /// Brings the tab an input goes to, `context`, to the front, or the one a
    /// person went on to, unless the mouse is at it.
    pub(crate) async fn front_for(&self, bidi: &Bidi, context: &str) {
        let Ok(_turn) = self.turn.try_lock() else {
            return;
        };
        let person = lock(&self.person_in).clone();
        if let Some(person) = person {
            if self.bring_to_front(bidi, &person).await.is_ok() {
                return;
            }
            // Their tab is gone.
            lock(&self.person_in).take_if(|tab| *tab == person);
        }
        if self.bring_to_front(bidi, context).await.is_err() {
            *lock(&self.front) = None;
        }
    }

    /// Notes that an agent acts in `context`.
    pub(crate) fn agent_in(&self, context: &str) {
        lock(&self.person_in).take_if(|tab| tab == context);
    }

    /// Brings the tab's window to the front, where Firefox gives a page the
    /// focus. A page that is there already does not notice.
    async fn bring_to_front(&self, bidi: &Bidi, context: &str) -> Result<()> {
        *lock(&self.front) = Some(context.to_owned());
        let params = json!({ "context": context });
        let activated = bidi.call("browsingContext.activate", params, FRONT_WITHIN);
        match activated.await {
            Ok(_) | Err(EngineError::Timeout(_)) => Ok(()),
            Err(e) => Err(e),
        }
    }

    /// Brings the tab the person went on to back to the front after an event in
    /// `context`, the one before. The caller has the turn.
    async fn back_to_person(&self, bidi: &Bidi, context: &str) {
        let newest = lock(&self.person_in).clone();
        if let Some(newest) = newest.filter(|newest| newest != context) {
            let _ = self.bring_to_front(bidi, &newest).await;
        }
    }
}

/// What is held with a press that is no plain one of the left button.
struct Held {
    keys: Vec<&'static str>,
    /// The document it goes to.
    document: String,
}

/// The keys held with `press`. Those on the right, which nothing else sends, so
/// that [`LINKS`] can tell them from keys the page is to hear.
fn held_keys(press: Press) -> Vec<&'static str> {
    // There is a pinned Firefox for Linux only.
    let platform = press.platform.then_some("\u{E051}");
    let shift = press.shift.then_some("\u{E050}");
    platform.into_iter().chain(shift).collect()
}

/// The mouse in one tab, apart from the call that uses it: a click that a
/// dialog cuts short still lets go of the button.
struct Pointer {
    bidi: Arc<Bidi>,
    mouse: Arc<Mouse>,
    context: String,
}

impl Pointer {
    /// Does `actions` one by one, each with the tab in front. Sent together,
    /// Firefox would hold the later ones back until the page handled the first,
    /// and send them to the tab that is in front then.
    async fn run(
        self,
        device: &'static str,
        actions: Vec<Value>,
        held: Option<Held>,
    ) -> Result<()> {
        for action in actions {
            let presses = action["type"] == "pointerDown";
            let held = held.as_ref().filter(|_| action["type"] != "pointerMove");
            if let Some(held) = held {
                self.keys("keyDown", &held.keys).await;
            }
            let turn = self.mouse.turn.lock().await;
            self.mouse.bring_to_front(&self.bidi, &self.context).await?;
            let source = json!({
                "type": device,
                "id": format!("person-{device}"),
                "actions": [action],
            });
            let params = json!({ "context": self.context, "actions": [source] });
            let acts = self
                .bidi
                .call("input.performActions", params, Duration::MAX);
            // Sent right behind it, not after its answer: nothing else that goes
            // to the tab finds the keys down.
            let let_go = async {
                if let Some(held) = held {
                    self.keys("keyUp", &held.keys).await;
                }
            };
            let mut acts = std::pin::pin!(join(acts, let_go).map(|(acted, ())| acted));
            let handled = tokio::time::timeout(HANDLED_WITHIN, &mut acts).await;
            self.mouse.back_to_person(&self.bidi, &self.context).await;
            drop(turn);
            match handled {
                Ok(done) => done?,
                Err(_) => acts.await?,
            };
            if let Some(held) = held.filter(|_| presses) {
                self.renew_activation(&held.document).await;
            }
        }
        Ok(())
    }

    /// Presses or lets go of `keys`. Firefox notes that before it tells the page,
    /// so a page that is gone changes nothing. Each goes in a call of its own: one
    /// that fails would keep the rest of its call from Firefox.
    async fn keys(&self, kind: &str, keys: &[&str]) {
        let calls = keys.iter().map(|key| {
            let action = json!({ "type": kind, "value": key });
            let source = json!({ "type": "key", "id": "person-held", "actions": [action] });
            let params = json!({ "context": self.context, "actions": [source] });
            let method = "input.performActions";
            self.bidi.call(method, params, Duration::MAX)
        });
        join_all(calls).await;
    }

    /// Gives `document` the user activation of the press once more, unless the
    /// page used it. Firefox keeps the keys and the button with it, and would
    /// open what the click opens as a second tab of the window.
    async fn renew_activation(&self, document: &str) {
        let active = format!("{LINKS}(); String(navigator.userActivation.isActive)");
        let renewed = async {
            let active = run_script(&self.bidi, document, active, false).await;
            if active.is_ok_and(|active| active == "true") {
                let _ = run_script(&self.bidi, document, "''".into(), true).await;
            }
        };
        let _ = tokio::time::timeout(ARMED_WITHIN, renewed).await;
    }
}

impl FirefoxContext {
    /// Notes the tab of the person's newest input. One that only ends what they
    /// began there can come late: a release outside the page or an empty
    /// composition for the one shown. A density is their display's.
    pub(crate) fn person_in(&self, tab: &TabId, input: &DriveInput) -> Result<()> {
        use DriveInput as D;
        let context = self.context(tab)?;
        let ends = match input {
            D::Move { at, .. } | D::Up { at, .. } => at[0] < 0.0 || at[1] < 0.0,
            D::Compose { text, .. } => text.is_empty() && self.composing(&context).is_some(),
            D::Scale(_) => true,
            _ => false,
        };
        if !ends {
            *lock(&self.mouse.person_in) = Some(context);
        }
        Ok(())
    }

    pub(crate) async fn drive_input(
        &self,
        tab: &TabId,
        input: &DriveInput,
        press: Press,
        popups: bool,
    ) -> Result<Driven> {
        use DriveInput as D;
        let in_use = self.awake(tab).await?;
        let context: &String = &in_use;
        // A pick takes the middle button as the right one, which picks nothing.
        let other_button = match input {
            D::Click { at, .. } if press.middle => Some(D::RightClick { at: *at }),
            _ => None,
        };
        let picks = other_button.as_ref().unwrap_or(input);
        if self.pick_takes(context, picks).await? {
            return Ok(Driven::Done);
        }
        // As for a Chromium tab, input to a page that is being replaced is
        // dropped; a release still lets go of the button.
        let ends = matches!(input, D::Compose { text, .. } if text.is_empty());
        let kept = ends
            || matches!(
                input,
                D::Up { .. }
                    | D::Back
                    | D::Forward
                    | D::Navigate(_)
                    | D::Reload
                    | D::Stop
                    | D::Scale(_)
            );
        if !kept && self.status(tab)?.opening.is_some() {
            if matches!(input, D::Text(_)) {
                // It ended the composition, and the page may stay.
                self.composed(context).await;
            }
            return Ok(match input {
                D::Move { pressed: false, .. } => Driven::Text("default".into()),
                D::Copy { .. } => Driven::Text(String::new()),
                _ => Driven::Done,
            });
        }
        self.settle_popups(context).await;
        let sent = self.page(context, |page| page.sent)?;
        let _disarm = popups.then(|| Disarm(self, context));
        let driven = self
            .unless_dialog(context, self.send_input(context, input, press, popups))
            .await;
        let Err(EngineError::DialogOpened(dialog)) = driven else {
            return driven;
        };
        // The page's own dialog came before the release was sent, so the
        // button is still down.
        if matches!(input, D::Up { .. }) && self.page(context, |page| page.sent)? == sent {
            return Err(EngineError::DialogOpen(dialog));
        }
        Err(EngineError::DialogOpened(dialog))
    }

    async fn send_input(
        &self,
        context: &str,
        input: &DriveInput,
        press: Press,
        popups: bool,
    ) -> Result<Driven> {
        let mouse_by = Instant::now() + MOUSE_ARMED_WITHIN;
        let goes_on = matches!(
            input,
            DriveInput::Compose { .. }
                | DriveInput::Move { .. }
                | DriveInput::Up { .. }
                | DriveInput::Wheel(..)
                | DriveInput::Scale(_)
        );
        if !goes_on {
            self.composed(context).await;
        }
        match input {
            DriveInput::Down { at, count } => {
                self.note_press(context, *count == 2).await;
                let armed = self
                    .arm(context, popups, true, Some((*at, mouse_by)))
                    .await?;
                let document = match armed.target() {
                    Some(document) => document,
                    None => self.document_at(context, *at, mouse_by).await,
                };
                let at = *at;
                let held = held(press, &document);
                self.set_pressed(context, Some(Pressed { at, document }));
                let down = [button("pointerDown", 0)];
                let pressed = self.press_mouse(context, at, &down, held).await;
                return self.taken(context, armed, pressed).await;
            }
            // The service lets go of a press outside the page when it takes the
            // tab back: the button comes up, and nothing is clicked or dropped.
            DriveInput::Up { at, .. } if at[0] < 0.0 || at[1] < 0.0 => {
                // Firefox clicks in the document the button went down in,
                // wherever it comes up.
                let target = self.pressed(context, |pressed| pressed.document.clone());
                let target = target.unwrap_or_else(|| context.to_owned());
                self.set_swallowing(context, Some(target.clone()));
                let swallow = format!("{SWALLOW}(true)");
                let all = self
                    .each_but_busy(context, &target, &swallow, mouse_by, FRAME_WITHIN)
                    .await?;
                let released = self.mouse(context, *at, &[button("pointerUp", 0)]).await;
                self.set_pressed(context, None);
                let others = if all { FRAME_WITHIN } else { Duration::ZERO };
                self.unswallow(context, &target, others).await;
                self.set_swallowing(context, None);
                released?;
            }
            DriveInput::Up { at, count } => {
                let still = self
                    .pressed(context, |Pressed { at: from, .. }| {
                        (from[0] - at[0]).hypot(from[1] - at[1]) <= CLICK_SLOP
                    })
                    .unwrap_or(false);
                let second = *count == 2 && still;
                let noted = self.note_click(context, second, *at, mouse_by).await;
                let armed = self
                    .arm(context, popups, false, Some((*at, mouse_by)))
                    .await?;
                let held = held(press, context);
                let up = [button("pointerUp", 0)];
                let released = self.press_mouse(context, *at, &up, held).await;
                self.set_pressed(context, None);
                if let Some(noted) = noted {
                    noted.double_click().await;
                }
                return self.taken(context, armed, released).await;
            }
            DriveInput::Click { at, count, .. } => {
                let second = *count == 2;
                let note = self.note_press(context, second);
                let (noted, ()) =
                    tokio::join!(self.note_click(context, second, *at, mouse_by), note);
                // The middle button opens no menu.
                let popups = popups && !press.middle;
                let armed = self
                    .arm(context, popups, true, Some((*at, mouse_by)))
                    .await?;
                let held = match (press == Press::default(), armed.target()) {
                    (true, _) => None,
                    (false, Some(document)) => held(press, &document),
                    (false, None) => held(press, &self.document_at(context, *at, mouse_by).await),
                };
                let which = u8::from(press.middle);
                let click = [button("pointerDown", which), button("pointerUp", which)];
                let clicked = self.press_mouse(context, *at, &click, held).await;
                if let Some(noted) = noted {
                    noted.double_click().await;
                }
                return self.taken(context, armed, clicked).await;
            }
            DriveInput::RightClick { at } => {
                let click = [button("pointerDown", 2), button("pointerUp", 2)];
                self.mouse(context, *at, &click).await?;
            }
            DriveInput::Move { at, pressed } => {
                self.mouse(context, *at, &[]).await?;
                if !pressed {
                    let cursor = format!("({CURSOR_AT})({}, {})", at[0], at[1]);
                    // A page between documents shows the arrow.
                    let cursor = self.read(context, &cursor).await;
                    return Ok(Driven::Text(cursor.unwrap_or_else(|_| "default".into())));
                }
            }
            DriveInput::Wheel([x, y], [dx, dy]) => {
                let [x, y] = self.inside(context, [*x, *y]).await?;
                let [dx, dy] = self.whole_pixels(context, [*dx, *dy]);
                let scroll = json!({
                    "type": "scroll",
                    "x": x as i64,
                    "y": y as i64,
                    "deltaX": dx,
                    "deltaY": dy,
                });
                self.point(context, "wheel", vec![scroll], None).await?;
            }
            DriveInput::Text(text) => self.type_keys(context, text).await?,
            DriveInput::Key(chord) => {
                let code = chord.key.code.as_str();
                let opens = popup::MENU_KEYS.contains(&code) || popup::CLICK_KEYS.contains(&code);
                let armed = self.arm(context, popups && opens, false, None).await?;
                let pressed = self.type_as_person(context, chord_actions(chord)).await;
                return self.taken(context, armed, pressed).await;
            }
            // BiDi has no composition: the page gets the text once it is
            // committed. An empty one is how the window takes control.
            DriveInput::Compose { text, selection } => {
                if text.is_empty() {
                    self.composed(context).await;
                    let _turn = self.mouse.turn.lock().await;
                    let shown = self.mouse.bring_to_front(&self.bidi, context).await;
                    self.mouse.back_to_person(&self.bidi, context).await;
                    self.named(shown)?;
                } else {
                    let focused = self.focused(context).await;
                    if self.composing(context).as_ref() != Some(&focused) {
                        self.composed(context).await;
                    }
                    if let Some(page) = lock(&self.tabs).0.get_mut(context) {
                        page.composing = Some(focused.clone());
                    }
                    let end = text.encode_utf16().count();
                    let [start, end] = selection.unwrap_or([end, end]);
                    let call = format!("({COMPOSE})({}, {start}, {end})", json!(text));
                    self.read::<Value>(&focused, &call).await?;
                }
            }
            DriveInput::Paste(text) => {
                let focused = &self.focused(context).await;
                let call = format!("({PASTE_EVENT})({})", json!(text));
                if self.read::<String>(focused, &call).await? == "insert" {
                    self.insert(focused, text).await?;
                }
            }
            DriveInput::Copy { cut } => {
                let focused = &self.focused(context).await;
                let call = format!("({COPY_SELECTION})({cut})");
                let (text, editable): (String, bool) = self.read(focused, &call).await?;
                if text.is_empty() && self.went_blank(context).await {
                    return Err(EngineError::PageCrashed);
                }
                if *cut && editable && !text.is_empty() {
                    let delete = "Backspace".parse().expect("a named key");
                    self.type_as_person(context, chord_actions(&delete)).await?;
                }
                return Ok(Driven::Text(text));
            }
            DriveInput::Choose { popup, index } => {
                self.pick(context, "select", *popup, json!(index)).await?;
            }
            DriveInput::Color { popup, value } => {
                self.pick(context, "color", *popup, json!(value)).await?;
            }
            DriveInput::Scale(scale) => {
                let ratio = (*scale != 1.0).then_some(*scale);
                let sizing = self.page(context, |page| page.sizing.clone())?;
                let mut sizing = sizing.lock().await;
                if sizing.explicit.is_none() {
                    let params = json!({ "context": context, "devicePixelRatio": ratio });
                    self.call("browsingContext.setViewport", params, CALL)
                        .await?;
                }
                sizing.automatic_scale = ratio;
            }
            DriveInput::Back => self.traverse(context, -1).await?,
            DriveInput::Forward => self.traverse(context, 1).await?,
            DriveInput::Navigate(url) => {
                let params = json!({ "context": context, "url": url, "wait": "none" });
                self.load("browsingContext.navigate", params).await?;
            }
            DriveInput::Reload => {
                let params = json!({ "context": context, "wait": "none" });
                self.load("browsingContext.reload", params).await?;
            }
            DriveInput::Stop => {
                self.read::<Value>(context, "window.stop()").await?;
                // Firefox does not report the end of what it stopped.
                if let Some(page) = lock(&self.tabs).0.get_mut(context) {
                    page.opening = None;
                    page.unfinished = false;
                }
                self.changes.notify_one();
            }
        }
        Ok(Driven::Done)
    }

    /// The viewport's size in CSS pixels.
    pub(crate) async fn viewport_size(&self, context: &str) -> Result<[f64; 2]> {
        self.read(context, "[innerWidth, innerHeight]").await
    }

    /// `expression`'s value, evaluated in the sandbox.
    async fn read<T: for<'de> Deserialize<'de>>(
        &self,
        context: &str,
        expression: &str,
    ) -> Result<T> {
        let json = self
            .evaluate(context, format!("JSON.stringify({expression} ?? null)"))
            .await?;
        clast_browser_engine::from_page_json(&json)
            .map_err(|e| engine(format!("invalid page script result: {e}")))
    }

    /// Notes where the button went down, until it is up: a release that is cut
    /// short before it is sent is made again.
    fn set_pressed(&self, context: &str, pressed: Option<Pressed>) {
        if let Some(page) = lock(&self.tabs).0.get_mut(context) {
            page.pressed = pressed;
        }
    }

    fn pressed<T>(&self, context: &str, read: impl FnOnce(&Pressed) -> T) -> Option<T> {
        lock(&self.tabs).0.get(context)?.pressed.as_ref().map(read)
    }

    fn composing(&self, context: &str) -> Option<String> {
        self.page(context, |page| page.composing.clone())
            .ok()
            .flatten()
    }

    /// Takes away the text shown by [`COMPOSE`], if any.
    async fn composed(&self, context: &str) {
        if let Some(document) = self.composing(context) {
            // Gone with its document otherwise. A busy frame does it later and
            // holds up no input.
            let gone = self.read::<Value>(&document, COMPOSED);
            let _ = tokio::time::timeout(FRAME_WITHIN, gone).await;
            if let Some(page) = lock(&self.tabs).0.get_mut(context) {
                page.composing = None;
            }
        }
    }

    /// Notes the document whose click is swallowed; answers the one noted.
    pub(crate) fn set_swallowing(&self, context: &str, target: Option<String>) -> Option<String> {
        let mut tabs = lock(&self.tabs);
        let page = tabs.0.get_mut(context)?;
        std::mem::replace(&mut page.swallowing, target)
    }

    /// Ends [`SWALLOW`], which `target` ran for its click. The other documents
    /// get `others`.
    pub(crate) async fn unswallow(&self, context: &str, target: &str, others: Duration) {
        let by = Instant::now() + CALL;
        let _ = self
            .each_but_busy(context, target, &format!("{SWALLOW}(false)"), by, others)
            .await;
    }

    /// The whole pixels to scroll by, all BiDi takes; the rest is kept for
    /// the next scroll, as a touchpad sends many small ones.
    fn whole_pixels(&self, context: &str, delta: [f64; 2]) -> [i64; 2] {
        let mut tabs = lock(&self.tabs);
        let Some(page) = tabs.0.get_mut(context) else {
            return delta.map(|d| d as i64);
        };
        [0, 1].map(|axis| {
            let owed = page.scrolled[axis] + delta[axis];
            page.scrolled[axis] = owed.fract();
            owed.trunc() as i64
        })
    }

    async fn type_as_person(&self, context: &str, actions: Vec<Value>) -> Result<()> {
        // A key ends at a frame of another site, too, unless it goes there.
        let target = &self.focused(context).await;
        self.type_in(context, target, "person-key", actions).await
    }

    /// Presses Enter or Space as an agent does. Firefox presses a control with
    /// them only in the tab that has the focus. A person can take it meanwhile,
    /// so the page tells afterwards whether it had it.
    pub(crate) async fn press_control(&self, context: &str, chord: &Chord) -> Result<()> {
        // Between two documents there is no control to press.
        lenient(self.read::<Value>(context, NOTE_KEY).await)?;
        let mut keys = chord_actions(chord);
        let mut up = Vec::new();
        if chord.key.code == "Enter" {
            let first_up = keys.iter().position(|key| key["type"] == "keyUp");
            up = keys.split_off(first_up.unwrap_or(keys.len()));
        }
        self.type_in(context, context, "keyboard", keys).await?;
        // The key may have had the page replaced. Its user activation is the
        // click's too: one popup for the two.
        lenient(self.read::<Value>(context, PRESS_UNFOCUSED).await)?;
        if up.is_empty() {
            return Ok(());
        }
        self.type_in(context, context, "keyboard", up).await
    }

    pub(crate) async fn agent_keys(&self, context: &str) -> Result<AgentKeys> {
        let keys = self.page(context, |page| page.keys.clone())?;
        Ok(AgentKeys {
            bidi: self.bidi.clone(),
            context: context.to_owned(),
            turn: Some(keys.lock_owned().await),
        })
    }

    /// Types in `target`, the tab `context` or a frame of it, with the tab in
    /// front unless a person went on to another one.
    pub(crate) async fn type_in(
        &self,
        context: &str,
        target: &str,
        id: &str,
        actions: Vec<Value>,
    ) -> Result<()> {
        let source = json!({ "type": "key", "id": id, "actions": actions });
        let params = json!({ "context": target, "actions": [source] });
        let mut typed = std::pin::pin!(self.call("input.performActions", params, CALL));
        let turn = self.mouse.turn.lock().await;
        let person = lock(&self.mouse.person_in).clone();
        if person.is_none_or(|person| person == context) {
            let shown = self.mouse.bring_to_front(&self.bidi, context).await;
            self.named(shown)?;
            // A page that hangs keeps the front no longer than with the mouse.
            if let Ok(done) = tokio::time::timeout(HANDLED_WITHIN, &mut typed).await {
                return done.map(drop);
            }
        }
        drop(turn);
        typed.await.map(drop)
    }

    /// Moves the mouse to `at` and does `then` there. Firefox refuses points
    /// outside the viewport, where a drag may end: the nearest one inside
    /// takes their place.
    async fn mouse(&self, context: &str, at: [f64; 2], then: &[Value]) -> Result<()> {
        self.press_mouse(context, at, then, None).await
    }

    /// [`Self::mouse`] with what is held.
    async fn press_mouse(
        &self,
        context: &str,
        at: [f64; 2],
        then: &[Value],
        held: Option<Held>,
    ) -> Result<()> {
        let [x, y] = self.inside(context, at).await?;
        let mut actions = vec![json!({ "type": "pointerMove", "x": x, "y": y })];
        actions.extend_from_slice(then);
        self.point(context, "pointer", actions, held).await
    }

    async fn point(
        &self,
        context: &str,
        device: &'static str,
        actions: Vec<Value>,
        held: Option<Held>,
    ) -> Result<()> {
        if let Some(page) = lock(&self.tabs).0.get_mut(context) {
            page.sent += 1;
        }
        let pointer = Pointer {
            bidi: self.bidi.clone(),
            mouse: self.mouse.clone(),
            context: context.to_owned(),
        };
        let run = tokio::spawn(pointer.run(device, actions, held));
        let done = tokio::time::timeout(CALL, run).await;
        let done = done.map_err(|_| EngineError::Timeout("input.performActions".into()))?;
        self.named(done.map_err(|e| engine(format!("the mouse stopped: {e}")))?)
    }

    async fn inside(&self, context: &str, at: [f64; 2]) -> Result<[f64; 2]> {
        let [width, height] = self.viewport_size(context).await?;
        Ok([
            at[0].clamp(0.0, (width - 1.0).max(0.0)),
            at[1].clamp(0.0, (height - 1.0).max(0.0)),
        ])
    }

    /// Runs `script` in the tab's document and those of its frames: a click
    /// in a frame reaches no listener outside it. One that cannot run it, as
    /// it is being replaced, has no click to handle. `target`, the one the click
    /// goes to, gets until `by`. The others, a frame in the target's process
    /// among them, get `within` from then on: one that is busy runs `script`
    /// later. Answers whether none was, and fails when the target still is.
    async fn each_but_busy(
        &self,
        context: &str,
        target: &str,
        script: &str,
        by: Instant,
        within: Duration,
    ) -> Result<bool> {
        let documents = self.documents(context);
        let others = documents.iter().filter(|document| *document != target);
        let mut others = pin!(join_all(
            others.map(|document| self.read::<Value>(document, script))
        ));
        let wanted = self.read::<Value>(target, script);
        let mut wanted = pin!(tokio::time::timeout_at(by, wanted));
        let busy = |_| EngineError::Timeout("a click's document".into());
        tokio::select! {
            biased;
            _ = &mut others => wanted.await.map(|_| true).map_err(busy),
            ran = &mut wanted => {
                let _ = ran.map_err(busy)?;
                Ok(tokio::time::timeout(within, others).await.is_ok())
            }
        }
    }

    /// The document a click at `at` goes to, as [`popup::ARM`] finds it.
    async fn document_at(&self, context: &str, at: [f64; 2], by: Instant) -> String {
        let _disarm = Disarm(self, context);
        let found = self.arm(context, true, false, Some((at, by))).await;
        let found = found.ok().and_then(|armed| armed.target());
        found.unwrap_or_else(|| context.to_owned())
    }

    /// Has the documents of the tab remember the next press, if it is the second
    /// of a double-click. A frame that is busy does not hold the press back: it
    /// may be for another one.
    async fn note_press(&self, context: &str, second: bool) {
        if !second {
            return;
        }
        let documents = self.documents(context);
        let noted = documents.iter().map(|document| {
            let note = self.read::<Value>(document, NOTE_PRESS);
            tokio::time::timeout(FRAME_WITHIN, note)
        });
        join_all(noted).await;
    }

    /// Has the documents of the tab take the next click, at `at`, as the second
    /// of a double-click, if it is one. The one it goes to gets until `by`: once
    /// it is no longer busy, it could handle the click before a script sent to it
    /// earlier.
    async fn note_click<'a>(
        &'a self,
        context: &'a str,
        second: bool,
        at: [f64; 2],
        by: Instant,
    ) -> Option<Noted<'a>> {
        if !second {
            return None;
        }
        let mut noted = Noted {
            tab: self,
            context,
            target: self.document_at(context, at, by).await,
            others: FRAME_WITHIN,
            done: false,
        };
        let all = self.each_but_busy(context, &noted.target, NOTE_CLICK, by, FRAME_WITHIN);
        if !matches!(all.await, Ok(true)) {
            noted.others = Duration::ZERO;
        }
        Some(noted)
    }

    /// Types `text` key by key, so a date field takes it too. A line break
    /// would be the Enter key, which submits a form, and WebDriver reads
    /// private use characters as named keys: a text with one is inserted
    /// whole.
    async fn type_keys(&self, context: &str, text: &str) -> Result<()> {
        let named = |c: char| c.is_control() || ('\u{E000}'..='\u{F8FF}').contains(&c);
        if text.chars().any(named) {
            let focused = self.focused(context).await;
            return self.insert(&focused, text).await;
        }
        let actions = text
            .chars()
            .flat_map(|c| ["keyDown", "keyUp"].map(|kind| json!({ "type": kind, "value": c })))
            .collect();
        self.type_as_person(context, actions).await
    }

    async fn insert(&self, context: &str, text: &str) -> Result<()> {
        let call = format!("({INSERT})({})", json!(text));
        self.read::<Value>(context, &call).await.map(drop)
    }

    /// The browsing contexts of the tab and of its frames.
    fn documents(&self, context: &str) -> Vec<String> {
        let tabs = lock(&self.tabs);
        let frames = tabs.1.iter().filter(|(_, frame)| frame.top == context);
        std::iter::once(context.to_owned())
            .chain(frames.map(|(frame, _)| frame.clone()))
            .collect()
    }

    /// The browsing context the focus is in: the tab's, or that of a
    /// cross-origin frame its sandbox does not reach.
    async fn focused(&self, context: &str) -> String {
        let holds = async |document: &str, within| {
            tokio::time::timeout(within, self.read::<bool>(document, HOLDS_FOCUS)).await
        };
        let mut slow = Vec::new();
        for candidate in self.documents(context) {
            match holds(&candidate, FRAME_WITHIN).await {
                Ok(Ok(true)) => return candidate,
                Ok(_) => {}
                Err(_) => slow.push(candidate),
            }
        }
        let answers = join_all(slow.iter().map(|document| holds(document, FOCUS_WITHIN))).await;
        let holder = answers
            .iter()
            .position(|holds| matches!(holds, Ok(Ok(true))));
        holder.map_or_else(|| context.to_owned(), |at| slow.swap_remove(at))
    }

    async fn traverse(&self, context: &str, delta: i64) -> Result<()> {
        let params = json!({ "context": context, "delta": delta });
        match self.load("browsingContext.traverseHistory", params).await {
            Err(EngineError::NavigationFailed(why)) if why.starts_with("no such history entry") => {
                Err(EngineError::NavigationFailed("no history entry".into()))
            }
            result => result,
        }
    }

    /// Starts a load. Firefox answers once the server has, which may take
    /// long: waited for only as long as a failure to start takes.
    async fn load(&self, method: &'static str, params: Value) -> Result<()> {
        // In a task, which sees to it also when this no longer waits.
        let started = tokio::spawn(self.go(method, params));
        let Ok(Ok(started)) = tokio::time::timeout(QUICK_FAILURE, started).await else {
            return Ok(());
        };
        match self.named(started) {
            // A 204, a download or a newer load: the page stays, as in a
            // browser.
            Err(EngineError::Engine(why)) if !why.contains("NS_BINDING_ABORTED") => {
                Err(EngineError::NavigationFailed(why))
            }
            Err(EngineError::Engine(_)) => Ok(()),
            result => result.map(drop),
        }
    }

    /// With `popups`, keeps the popups the next input would open closed
    /// ([`popup::ARM`]) until [`Self::taken`]; `mouse` is where a press or
    /// release goes and until when it waits, and `fresh` is for a press, which
    /// fails when a document it goes to is not armed by then.
    async fn arm(
        &self,
        context: &str,
        popups: bool,
        fresh: bool,
        mouse: Option<([f64; 2], Instant)>,
    ) -> Result<Armed> {
        let mut armed = Vec::new();
        let mut late = None;
        if !popups {
            return Ok(Armed { armed, late });
        }
        if fresh {
            self.set_popup_in(context, None);
        }
        let id = popup::next_id();
        let keys = json!(popup::MENU_KEYS);
        let (at, mouse_by) = mouse.unzip();
        let refused = || {
            let why = format!("the page took no press within {MOUSE_ARMED_WITHIN:?}");
            EngineError::Timeout(why)
        };
        let mut next = Some((context.to_owned(), popup::Place::TAB));
        while let Some((document, place)) = next.take() {
            let point = json!(at.map(|at| place.point(at)));
            let call = format!("({})({id}, {fresh}, {keys}, {point})", popup::ARM);
            // Noted first, for [`Disarm`].
            let mut documents: Vec<_> = armed.iter().map(|(d, _)| d.clone()).collect();
            documents.push(document.clone());
            self.set_armed(context, documents);
            let arm = self.read::<Option<[f64; 4]>>(&document, &call);
            let within = if armed.is_empty() { CALL } else { ARMED_WITHIN };
            let by = mouse_by.unwrap_or_else(|| Instant::now() + within);
            let frame = match tokio::time::timeout_at(by, arm).await {
                Ok(Ok(frame)) => frame,
                Err(_) if fresh => return Err(refused()),
                // A page that cannot be read opens what it opens, and a frame
                // that does not answer holds up no input for good.
                _ => {
                    late = Some(document);
                    break;
                }
            };
            armed.push((document.clone(), place));
            if let Some(at) = frame
                && armed.len() < MAX_FRAME_DEPTH
            {
                let by = mouse_by.unwrap_or_else(|| Instant::now() + CALL);
                let frame = match tokio::time::timeout_at(by, self.armed_frame(&document)).await {
                    Err(_) if fresh => return Err(refused()),
                    frame => frame.ok().flatten(),
                };
                next = frame.map(|frame| (frame, place.inner(at)));
            }
        }
        Ok(Armed { armed, late })
    }

    /// The browsing context of the frame [`popup::ARM`] found in `document`.
    async fn armed_frame(&self, document: &str) -> Option<String> {
        let params = json!({
            "expression": format!("{}.contentWindow", popup::FRAME),
            "target": { "context": document, "sandbox": SANDBOX },
            "awaitPromise": false,
            "resultOwnership": "none",
        });
        let found = self.call("script.evaluate", params, CALL).await.ok()?;
        let frame = found["result"]["value"]["context"].as_str()?;
        Some(frame.to_owned())
    }

    /// Notes the armed documents; answers those noted before.
    fn set_armed(&self, context: &str, documents: Vec<String>) -> Vec<String> {
        match lock(&self.tabs).0.get_mut(context) {
            Some(page) => std::mem::replace(&mut page.armed, documents),
            None => Vec::new(),
        }
    }

    fn set_popup_in(&self, context: &str, document: Option<String>) {
        if let Some(page) = lock(&self.tabs).0.get_mut(context) {
            page.popup_in = document;
        }
    }

    /// The popup the input `sent` kept closed, else what `sent` answered.
    async fn taken(
        &self,
        context: &str,
        Armed { armed, late }: Armed,
        sent: Result<()>,
    ) -> Result<Driven> {
        let mut opened = None;
        // The input went to the last one, which may handle it only after
        // Firefox answered: a frame of another site has its own process.
        if late.is_none()
            && let Some((document, _)) = armed.last()
        {
            let reached = async {
                while matches!(self.read(document, popup::SEEN).await, Ok(false)) {
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
            };
            let _ = tokio::time::timeout(ARMED_WITHIN, reached).await;
        }
        for (document, place) in armed {
            let taken = self.read(&document, popup::TAKE);
            let taken = tokio::time::timeout(ARMED_WITHIN, taken).await;
            if let Ok(Ok(taken)) = taken
                && let Some(popup) = popup::parse(&taken, place)
            {
                self.set_popup_in(context, Some(document));
                opened = Some(popup);
            }
        }
        // [`Disarm`] sees to a late one after the input: disarmed before it, the
        // frame would open a menu nobody sees.
        self.set_armed(context, late.into_iter().collect());
        sent?;
        Ok(opened.map_or(Driven::Done, Driven::Popup))
    }

    async fn pick(&self, context: &str, kind: &str, id: u64, wanted: Value) -> Result<()> {
        let call = format!("({})({}, {id}, {wanted})", popup::PICK, json!(kind));
        let document = self.page(context, |page| page.popup_in.clone())?;
        let document = document.as_deref().unwrap_or(context);
        let why: String = self.read(document, &call).await?;
        if why.is_empty() {
            return Ok(());
        }
        let what = match kind {
            "select" => "the menu",
            _ => "the color picker",
        };
        Err(EngineError::NotInteractable(what.into(), why))
    }
}

/// `result`, but no failure of the page's own script.
fn lenient<T>(result: Result<T>) -> Result<()> {
    match result {
        Ok(_) | Err(EngineError::Engine(_)) => Ok(()),
        Err(e) => Err(e),
    }
}

/// What is held with `press`, which goes to `document`, if it is no plain one.
fn held(press: Press, document: &str) -> Option<Held> {
    (press != Press::default()).then(|| Held {
        keys: held_keys(press),
        document: document.to_owned(),
    })
}

fn button(kind: &str, button: u8) -> Value {
    json!({ "type": kind, "button": button })
}
