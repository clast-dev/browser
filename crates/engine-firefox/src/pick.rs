//! The element picker on Firefox: the engine-neutral overlay
//! ([`picker_expression`]) runs in the engine's sandbox of the top document
//! and reports through a BiDi channel, so the page's own scripts see neither
//! its controller nor its report. The DOM projection names the picked
//! element, in the ref series of snapshots, before the report is sent.
//!
//! The overlay's host element is in the page's DOM: page code can remove it,
//! which ends the pick at the overlay's next event.
//!
//! The picked element's anchor finds it again in a later document.

use std::time::Duration;

use clast_browser_engine::{
    AnchorMatch, Bounds, DriveInput, EngineError, MAX_ANCHOR, Result, TabEventKind, TabId,
    anchor_expression, from_page_json, picker_expression,
};
use futures_util::FutureExt as _;
use serde::Deserialize;
use serde_json::{Value, json};

use crate::{CALL, FirefoxContext, Page, SANDBOX, dom_function, engine, lock};

/// The BiDi channel the overlay reports through.
pub(crate) const CHANNEL: &str = "clast-pick";
/// How long a cancel waits for the page to remove the overlay.
const REMOVED_WITHIN: Duration = Duration::from_millis(250);

/// Called with the pick's id, the shared scripts and the channel. The overlay
/// prevents a press, so its mouse events never come, which a person's input
/// waits for ([`popup::SEEN`](clast_browser_engine::popup::SEEN)): the pick
/// notes the press itself, ahead of the overlay.
const START: &str = "(id, makePicker, project, anchor, report) => {
    const presses = ['pointerdown', 'pointerup'];
    const seen = (event) => {
        if (event.isTrusted && globalThis.clastPopup) clastPopup.seen = true;
    };
    for (const type of presses) addEventListener(type, seen, true);
    const pick = makePicker((json) => {
        for (const type of presses) removeEventListener(type, seen, true);
        if (globalThis.clastPick?.id === id) delete globalThis.clastPick;
        const result = JSON.parse(json);
        const node = result.kind === 'pick' ? pick.take() : null;
        const reference = node ? project('pick', [id, node]) : null;
        const described = reference ? anchor('describe', node) : null;
        report(JSON.stringify({ id, result, reference, anchor: described }));
    });
    globalThis.clastPick = { id, cancel: pick.cancel, pick: pick.pick, key: pick.key };
}";

/// Called with the shared scripts, the anchor script's operation, the anchor
/// and the ref number for a match that has none yet. As on WebKit, `find` has
/// no match on a page that already holds the most refs it may: a note's answer
/// is then kept with a picture of the viewport.
const LOOK_UP: &str = "(project, anchor, operation, saved, candidate) => {
    let match = anchor(operation, saved);
    if (operation === 'find') {
        match = match ? { status: 'found', element: match } : { status: 'missing' };
    }
    if (match.status === 'found') {
        const number = project('pick', [candidate, match.element]);
        if (number !== null) match = { status: 'found', number };
        else match = { status: operation === 'find' ? 'missing' : 'full' };
    }
    return JSON.stringify({ url: location.href, match });
}";

/// What [`LOOK_UP`] answers, with the address of the document it read.
#[derive(Deserialize)]
struct LookedUp {
    url: String,
    r#match: Match,
}

#[derive(Deserialize)]
#[serde(tag = "status", rename_all = "lowercase")]
enum Match {
    Found {
        number: u64,
    },
    Ambiguous,
    Missing,
    Invalid,
    Unreadable,
    /// The page already holds the most refs it may.
    Full,
}

/// A number only this document's sandbox has.
const DOCUMENT: &str = "String(globalThis.clastDocument ??= Math.random())";

/// A running pick. Its id is the ref number kept for an element that has
/// none yet.
pub(crate) struct Picking {
    id: u64,
    revision: u64,
}

#[derive(Deserialize)]
struct Report {
    id: u64,
    result: Outcome,
    reference: Option<u64>,
    anchor: Option<String>,
}

#[derive(Deserialize)]
#[serde(tag = "kind", rename_all = "lowercase")]
enum Outcome {
    Pick {
        x: f64,
        y: f64,
        width: f64,
        height: f64,
        #[serde(default)]
        extend: bool,
        #[serde(default)]
        in_row: bool,
    },
    Cancel,
}

impl Page {
    fn end_pick(&mut self, kind: TabEventKind) {
        if let Some(pick) = self.picking.take() {
            self.pick_ends.push((pick.id, kind));
        }
    }

    /// Another document replaced the one the pick ran in. An element picked in
    /// it and not yet told of is gone as well.
    pub(crate) fn leave_pick(&mut self) {
        for (_, end) in &mut self.pick_ends {
            *end = TabEventKind::PickCancelled;
        }
        self.end_pick(TabEventKind::PickCancelled);
    }

    /// Applies an overlay's report; whether it ended the running pick.
    pub(crate) fn picked(&mut self, report: &Value) -> bool {
        let Some(report) = report["value"]
            .as_str()
            .and_then(|json| from_page_json::<Report>(json).ok())
        else {
            return false;
        };
        let Some(revision) = self
            .picking
            .as_ref()
            .filter(|pick| pick.id == report.id)
            .map(|pick| pick.revision)
        else {
            return false;
        };
        let kind = match (report.result, report.reference) {
            (
                Outcome::Pick {
                    x,
                    y,
                    width,
                    height,
                    extend,
                    in_row,
                },
                Some(number),
            ) => {
                if number == report.id {
                    self.issue(number..number + 1);
                }
                TabEventKind::Picked {
                    r#ref: format!("e{number}"),
                    bounds: Bounds {
                        x,
                        y,
                        width,
                        height,
                    },
                    revision,
                    anchor: report.anchor.filter(|a| a.len() <= MAX_ANCHOR),
                    extend,
                    in_row,
                }
            }
            _ => TabEventKind::PickCancelled,
        };
        self.end_pick(kind);
        true
    }
}

/// Undoes a start that failed or was cut short: no pick runs, none ended, and
/// the script that installs the overlay, which may still run, is followed by
/// one that removes it.
struct Starting<'a> {
    tab: &'a FirefoxContext,
    context: &'a str,
    id: u64,
    done: bool,
}

impl Drop for Starting<'_> {
    fn drop(&mut self) {
        if let Some(page) = lock(&self.tab.tabs).0.get_mut(self.context) {
            page.starting_pick = None;
            if !self.done {
                page.picking.take_if(|pick| pick.id == self.id);
                page.pick_ends.retain(|(id, _)| *id != self.id);
            }
        }
        if self.done {
            // It can have ended already.
            self.tab.changes.notify_one();
        } else {
            self.tab.send_removal(self.context, self.id);
        }
    }
}

impl FirefoxContext {
    /// How the tab's picks ended since the last call, oldest first. One whose
    /// start has not succeeded yet is left out: it may never have been one.
    pub fn pick_ends(&self, tab: &TabId) -> Result<Vec<TabEventKind>> {
        let context = self.context(tab)?;
        let mut tabs = lock(&self.tabs);
        let ends = tabs.0.get_mut(&context).map_or_else(Vec::new, |page| {
            let starting = page.starting_pick;
            let ends = std::mem::take(&mut page.pick_ends);
            let (kept, ends) = ends.into_iter().partition(|(id, _)| Some(*id) == starting);
            page.pick_ends = kept;
            ends
        });
        drop(tabs);
        for (id, end) in &ends {
            // A new document ended the pick, and its overlay may have come in
            // that document. One that is gone stays gone.
            if matches!(end, TabEventKind::PickCancelled) {
                self.send_removal(&context, *id);
            }
        }
        Ok(ends.into_iter().map(|(_, end)| end).collect())
    }

    pub(crate) async fn start_pick(&self, tab: &TabId) -> Result<()> {
        let context = &self.awake(tab).await?;
        // No click reaches the overlay behind a dialog.
        self.unless_dialog(context, self.install_pick(tab, context))
            .await
    }

    async fn install_pick(&self, tab: &TabId, context: &str) -> Result<()> {
        let id = self.reserve_refs(1)?;
        {
            let mut tabs = lock(&self.tabs);
            let page = tabs
                .0
                .get_mut(context)
                .ok_or_else(|| EngineError::UnknownTab(tab.0.clone()))?;
            if page.picking.is_some() {
                let why = "a pick is already running on this tab";
                return Err(EngineError::Busy(why.into()));
            }
            page.picking = Some(Picking {
                id,
                revision: page.revision,
            });
            page.starting_pick = Some(id);
        }
        let mut starting = Starting {
            tab: self,
            context,
            id,
            done: false,
        };
        // Firefox runs a script again in the next document when the page is
        // replaced under it, and the overlay must not come in that one.
        let document = self.evaluate(context, DOCUMENT.to_owned()).await?;
        let install = format!(
            "(report) => {{
                if (globalThis.clastDocument !== {document} || globalThis.clastEnded >= {id}) return false;
                ({START})({id}, ({}), ({}), ({}), report);
                return true;
            }}",
            picker_expression(),
            dom_function(),
            anchor_expression(),
        );
        let params = json!({
            "functionDeclaration": install,
            "arguments": [{ "type": "channel", "value": { "channel": CHANNEL } }],
            "target": { "context": context, "sandbox": SANDBOX },
            "awaitPromise": false,
            "resultOwnership": "none",
        });
        let started = self.call("script.callFunction", params, CALL).await?;
        if started["result"]["value"] == false {
            return Err(engine("the page changed as the picker started; retry"));
        }
        if started["type"] != "success" {
            return Err(engine("the picker did not start"));
        }
        starting.done = true;
        Ok(())
    }

    /// The element `anchor` names in the current document, by `operation` of
    /// the anchor script: `find` or `lookup`.
    pub(crate) async fn look_up(
        &self,
        tab: &TabId,
        operation: &str,
        anchor: &str,
    ) -> Result<AnchorMatch> {
        let context = &*self.awake(tab).await?;
        let (url, revision) = self.page(context, |p| (p.url.clone(), p.revision))?;
        let candidate = self.reserve_refs(1)?;
        let call = format!(
            "({LOOK_UP})(({}), ({}), {}, {}, {candidate})",
            dom_function(),
            anchor_expression(),
            json!(operation),
            json!(anchor),
        );
        let found: LookedUp = from_page_json(&self.evaluate(context, call).await?)
            .map_err(|e| engine(format!("invalid anchor result: {e}")))?;
        // As for a snapshot: a ref counts for the document the events describe.
        if found.url != url || self.page(context, |p| p.revision)? != revision {
            return Err(EngineError::StaleRevision(
                "page changed while looking up the anchor".into(),
            ));
        }
        match found.r#match {
            Match::Found { number } => {
                if number == candidate
                    && let Some(page) = lock(&self.tabs).0.get_mut(context)
                {
                    page.issue(number..number + 1);
                }
                Ok(AnchorMatch::Found {
                    r#ref: format!("e{number}"),
                })
            }
            Match::Ambiguous => Ok(AnchorMatch::Ambiguous),
            Match::Missing => Ok(AnchorMatch::Missing),
            Match::Invalid => Err(EngineError::InvalidAnchor),
            Match::Unreadable => Err(engine("could not read the anchor's matches")),
            Match::Full => Err(engine("too many element refs on this page")),
        }
    }

    /// Ends the pick at once. Its overlay is gone when this returns, unless
    /// the page is busy: it then goes before the page handles anything else.
    pub(crate) async fn end_pick(&self, tab: &TabId) -> Result<()> {
        let context = &self.context(tab)?;
        let ended = {
            let mut tabs = lock(&self.tabs);
            tabs.0.get_mut(context).and_then(|page| {
                let id = page.picking.as_ref()?.id;
                page.end_pick(TabEventKind::PickCancelled);
                Some(id)
            })
        };
        let Some(id) = ended else { return Ok(()) };
        self.changes.notify_one();
        let removed = self.remove_overlay(context, id);
        let _ = tokio::time::timeout(REMOVED_WITHIN, removed).await;
        Ok(())
    }

    /// Takes a person's click while a pick runs: the picker names what is
    /// there, and the page gets no press. `false` leaves the input to the
    /// page. Also while the page is about to be replaced: it may stay, and
    /// its picker answers until then.
    pub(crate) async fn pick_takes(&self, context: &str, input: &DriveInput) -> Result<bool> {
        if let DriveInput::Key(chord) = input
            && let Some((key, extend)) = chord.picker_key()
        {
            let Some(pick) =
                self.page(context, |page| page.picking.as_ref().map(|pick| pick.id))?
            else {
                return Ok(false);
            };
            let key = json!(key);
            let script = format!(
                "(() => {{
                    if (globalThis.clastPick?.id === {pick}) clastPick.key({key}, {extend});
                    return '';
                }})()"
            );
            self.unless_dialog(context, self.evaluate(context, script))
                .await?;
            return Ok(true);
        }
        let up = matches!(input, DriveInput::Up { .. });
        let (pick, at) = {
            let mut tabs = lock(&self.tabs);
            let Some(page) = tabs.0.get_mut(context) else {
                return Ok(false);
            };
            let pick = page.picking.as_ref().map(|pick| pick.id);
            let at = match input {
                DriveInput::Down { .. } => {
                    page.pick_pressed = pick;
                    None
                }
                // The page has no button down.
                DriveInput::Move { pressed: true, .. } if page.pick_pressed.is_some() => {
                    return Ok(true);
                }
                DriveInput::Up { at, .. } => match page.pick_pressed {
                    None => return Ok(false),
                    // Outside the page, the service lets go of the button.
                    owner if owner == pick => {
                        Some((*at, false)).filter(|([x, y], _)| *x >= 0.0 && *y >= 0.0)
                    }
                    // Its pick is over, and no other one gets it.
                    _ => None,
                },
                DriveInput::Click { at, extend, .. } => Some((*at, *extend)),
                DriveInput::RightClick { .. } => None,
                _ => return Ok(false),
            };
            (pick, at)
        };
        if pick.is_none() && !up {
            return Ok(false);
        }
        let mut picked = Ok(String::new());
        if let (Some(pick), Some(([x, y], extend))) = (pick, at) {
            let script = format!(
                "(() => {{
                    if (globalThis.clastPick?.id === {pick}) clastPick.pick({x}, {y}, {extend});
                    return '';
                }})()"
            );
            picked = self
                .unless_dialog(context, self.evaluate(context, script))
                .await;
        }
        // Not before: a release that failed, or that nobody waited for, comes
        // again, also at a hand back. The service counts one that a dialog
        // interrupts as a release.
        if up
            && matches!(picked, Ok(_) | Err(EngineError::DialogOpened(_)))
            && let Some(page) = lock(&self.tabs).0.get_mut(context)
        {
            page.pick_pressed = None;
        }
        picked.map(|_| true)
    }

    /// Has the overlay removed without waiting for it.
    fn send_removal(&self, context: &str, id: u64) {
        if tokio::runtime::Handle::try_current().is_ok() {
            // The first poll sends it.
            let _ = self.remove_overlay(context, id).now_or_never();
        }
    }

    /// Removes pick `id`'s overlay, also one that is still to come.
    async fn remove_overlay(&self, context: &str, id: u64) -> Result<String> {
        let remove = format!(
            "(() => {{
                globalThis.clastEnded = Math.max(globalThis.clastEnded ?? 0, {id});
                if (globalThis.clastPick?.id === {id}) clastPick.cancel();
                return '';
            }})()"
        );
        self.evaluate(context, remove).await
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex, atomic::AtomicU64};

    use clast_browser_engine::Context as _;
    use futures_util::{SinkExt, StreamExt};
    use tokio::sync::{Notify, mpsc};
    use tokio_tungstenite::tungstenite::Message;

    use super::*;
    use crate::{Tabs, bidi::Bidi, record};

    /// A context with one tab, and Firefox's end of its BiDi session.
    async fn session() -> (
        FirefoxContext,
        TabId,
        mpsc::UnboundedReceiver<Value>,
        mpsc::UnboundedSender<Value>,
    ) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let ws = format!("ws://{}", listener.local_addr().unwrap());
        let (heard, calls) = mpsc::unbounded_channel();
        let (say, mut said) = mpsc::unbounded_channel::<Value>();
        tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let socket = tokio_tungstenite::accept_async(stream).await.unwrap();
            let (mut sink, mut source) = socket.split();
            tokio::spawn(async move {
                while let Some(Ok(Message::Text(text))) = source.next().await {
                    let _ = heard.send(serde_json::from_str(&text).unwrap());
                }
            });
            while let Some(message) = said.recv().await {
                sink.send(Message::text(message.to_string())).await.unwrap();
            }
        });
        let tabs = Arc::new(Mutex::new(Tabs::default()));
        lock(&tabs).0.insert("top".into(), Page::default());
        let events = tabs.clone();
        let on_event = move |method: &str, params: &Value| {
            record(&mut lock(&events), method, params);
        };
        let bidi = Bidi::connect(&ws, Box::new(on_event)).await.unwrap();
        let tab = TabId("t1".into());
        let context = FirefoxContext {
            bidi: Arc::new(bidi),
            tabs,
            next_ref: Arc::new(AtomicU64::new(1)),
            changes: Arc::new(Notify::new()),
            mouse: Arc::default(),
            downloads: Arc::new(
                crate::files::Downloads::new(tempfile::tempdir().unwrap().path()).unwrap(),
            ),
            feeds: Arc::default(),
            files: Mutex::default(),
            user_context: "u".into(),
            opened: Mutex::new((vec![(tab.clone(), "top".into())], 1)).into(),
        };
        (context, tab, calls, say)
    }

    /// What Firefox is asked next.
    async fn next(calls: &mut mpsc::UnboundedReceiver<Value>) -> Value {
        let within = Duration::from_secs(10);
        let call = tokio::time::timeout(within, calls.recv()).await;
        call.expect("a call in time").unwrap()
    }

    /// The install call of a start, whose question for the document is
    /// answered.
    async fn installs(
        calls: &mut mpsc::UnboundedReceiver<Value>,
        say: &mpsc::UnboundedSender<Value>,
    ) -> Value {
        let asked = next(calls).await;
        say.send(answer(&asked, json!({ "type": "string", "value": "0.5" })))
            .unwrap();
        let install = next(calls).await;
        assert_eq!(install["method"], "script.callFunction");
        install
    }

    fn answer(call: &Value, value: Value) -> Value {
        let result = json!({ "type": "success", "realm": "r", "result": value });
        json!({ "type": "success", "id": call["id"], "result": result })
    }

    /// The pick whose overlay the next call removes.
    async fn removed(calls: &mut mpsc::UnboundedReceiver<Value>) -> u64 {
        let call = next(calls).await;
        assert_eq!(call["method"], "script.evaluate");
        let script = call["params"]["expression"].as_str().unwrap();
        let (_, id) = script.split_once("clastPick?.id === ").expect(script);
        id.split(')').next().unwrap().parse().unwrap()
    }

    #[tokio::test]
    async fn a_start_cut_short_or_failed_removes_its_overlay_and_ends_no_pick() {
        let (context, tab, mut calls, say) = session().await;
        let running = || lock(&context.tabs).0["top"].picking.is_some();

        // Dropped while Firefox installs the overlay.
        tokio::select! {
            started = context.start_pick(&tab) => panic!("{started:?}"),
            _ = installs(&mut calls, &say) => {}
        }
        assert_eq!(removed(&mut calls).await, 1);
        assert!(!running());

        // The page is replaced meanwhile. The caller hears of that from the
        // error alone: an event could end the pick it starts next.
        let commit = json!({ "context": "top", "url": "https://a.test/" });
        let method = "browsingContext.navigationCommitted";
        let commit = json!({ "type": "event", "method": method, "params": commit });
        let replaced = async {
            let install = installs(&mut calls, &say).await;
            say.send(commit.clone()).unwrap();
            while running() {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
            // Asked for between the commit and Firefox's answer.
            assert!(context.pick_ends(&tab).unwrap().is_empty());
            let refused = json!({ "type": "boolean", "value": false });
            say.send(answer(&install, refused)).unwrap();
        };
        let (started, ()) = tokio::join!(context.start_pick(&tab), replaced);
        assert!(
            matches!(started, Err(EngineError::Engine(_))),
            "{started:?}"
        );
        assert!(!running());
        assert!(context.pick_ends(&tab).unwrap().is_empty());
        assert_eq!(removed(&mut calls).await, 2);

        // The commit is heard of only after the start: the overlay may be in
        // the new document.
        let installed = async {
            let install = installs(&mut calls, &say).await;
            let done = json!({ "type": "boolean", "value": true });
            say.send(answer(&install, done)).unwrap();
        };
        let (started, ()) = tokio::join!(context.start_pick(&tab), installed);
        started.unwrap();
        say.send(commit.clone()).unwrap();
        while running() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        let ends = context.pick_ends(&tab).unwrap();
        assert!(
            matches!(ends[..], [TabEventKind::PickCancelled]),
            "{ends:?}"
        );
        assert_eq!(removed(&mut calls).await, 3);
    }

    #[tokio::test]
    async fn a_title_read_while_the_page_is_replaced_is_read_again() {
        let (context, tab, mut calls, say) = session().await;
        let title = |text: &str| json!({ "type": "string", "value": json!(text).to_string() });
        let replaced = async {
            let read = next(&mut calls).await;
            let commit = json!({ "context": "top", "url": "https://b.test/" });
            let method = "browsingContext.navigationCommitted";
            say.send(json!({ "type": "event", "method": method, "params": commit }))
                .unwrap();
            say.send(answer(&read, title("A"))).unwrap();
            let read = next(&mut calls).await;
            say.send(answer(&read, title("B"))).unwrap();
        };
        let (info, ()) = tokio::join!(context.tab_info(&tab), replaced);
        let info = info.unwrap();
        assert_eq!(
            (&*info.title, &*info.url, info.revision),
            ("B", "https://b.test/", 1)
        );
    }

    #[test]
    fn an_element_of_a_replaced_document_is_not_reported_as_picked() {
        let mut page = Page {
            picking: Some(Picking { id: 7, revision: 0 }),
            ..Page::default()
        };
        let result = json!({ "kind": "pick", "x": 0, "y": 0, "width": 1, "height": 1 });
        let report = json!({ "id": 7, "result": result, "reference": 7, "anchor": null });
        let report = json!({ "type": "string", "value": report.to_string() });
        assert!(page.picked(&report));
        assert!(!page.picked(&report), "one result for a pick");
        assert!(matches!(
            page.pick_ends[..],
            [(7, TabEventKind::Picked { .. })]
        ));
        page.leave_pick();
        assert!(matches!(
            page.pick_ends[..],
            [(7, TabEventKind::PickCancelled)]
        ));
    }
}
