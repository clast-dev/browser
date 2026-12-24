//! The element picker on Firefox: the engine-neutral overlay
//! ([`picker_expression`]) runs in the engine's sandbox of the top document
//! and reports through a BiDi channel, so the page's own scripts see neither
//! its controller nor its report. The DOM projection names the picked
//! element, in the ref series of snapshots, before the report is sent.
//!
//! The overlay's host element is in the page's DOM: page code can remove it,
//! which ends the pick at the overlay's next event.

use clast_browser_engine::{
    Bounds, EngineError, MAX_ANCHOR, Result, TabEventKind, TabId, anchor_expression,
    from_page_json, picker_expression,
};
use futures_util::FutureExt as _;
use serde::Deserialize;
use serde_json::{Value, json};

use crate::{CALL, FirefoxContext, Page, SANDBOX, dom_function, engine, lock};

/// The BiDi channel the overlay reports through.
pub(crate) const CHANNEL: &str = "clast-pick";

/// Called with the pick's id, the shared scripts and the channel. The overlay
/// prevents a press, so its mouse events never come, which a person's input
/// waits for ([`popup::SEEN`](clast_browser_engine::popup::SEEN)): the pick
/// notes the press itself, ahead of the overlay.
const START: &str = "(id, makePicker, project, anchor, report) => {
    const presses = ['pointerdown', 'pointerup'];
    const seen = () => { if (globalThis.clastPopup) clastPopup.seen = true; };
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
    globalThis.clastPick = { id, cancel: pick.cancel };
}";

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
    },
    Cancel,
}

impl Page {
    /// Ends the running pick with `kind`; whether one ran.
    fn end_pick(&mut self, kind: TabEventKind) -> bool {
        let ran = self.picking.take().is_some();
        if ran {
            self.pick_ends.push(kind);
        }
        ran
    }

    /// The document the pick ran in is gone.
    pub(crate) fn cancel_pick(&mut self) {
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
                }
            }
            _ => TabEventKind::PickCancelled,
        };
        self.end_pick(kind)
    }
}

/// Removes the overlay of a start that failed or was cut short: the script
/// that installs it may still run, and Firefox runs this one after it.
struct Starting<'a> {
    tab: &'a FirefoxContext,
    context: &'a str,
    id: u64,
    runs: bool,
}

impl Drop for Starting<'_> {
    fn drop(&mut self) {
        if self.runs {
            return;
        }
        if let Some(page) = lock(&self.tab.tabs).0.get_mut(self.context) {
            page.picking.take_if(|pick| pick.id == self.id);
        }
        if tokio::runtime::Handle::try_current().is_ok() {
            // The first poll sends it, ahead of any later pick.
            let _ = self
                .tab
                .remove_overlay(self.context, self.id)
                .now_or_never();
        }
    }
}

impl FirefoxContext {
    /// How the tab's picks ended since the last call, oldest first.
    pub fn pick_ends(&self, tab: &TabId) -> Result<Vec<TabEventKind>> {
        let context = self.context(tab)?;
        let mut tabs = lock(&self.tabs);
        let page = tabs.0.get_mut(&context);
        Ok(page.map_or_else(Vec::new, |page| std::mem::take(&mut page.pick_ends)))
    }

    pub(crate) async fn start_pick(&self, tab: &TabId) -> Result<()> {
        let context = &self.context(tab)?;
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
        }
        let mut starting = Starting {
            tab: self,
            context,
            id,
            runs: false,
        };
        let install = format!(
            "(report) => {{ ({START})({id}, ({}), ({}), ({}), report); }}",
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
        if started["type"] != "success" {
            return Err(engine("the picker did not start"));
        }
        // A document that replaced the page meanwhile ended the pick, but may
        // have got the overlay.
        starting.runs = self.page(context, |page| {
            page.picking.as_ref().is_some_and(|pick| pick.id == id)
        })?;
        Ok(())
    }

    /// Ends the pick at once. A busy page removes the overlay when it answers
    /// again, before it runs anything sent later.
    pub(crate) async fn end_pick(&self, tab: &TabId) -> Result<()> {
        let context = &self.context(tab)?;
        let ended = {
            let mut tabs = lock(&self.tabs);
            tabs.0.get_mut(context).and_then(|page| {
                let id = page.picking.as_ref()?.id;
                page.cancel_pick();
                Some(id)
            })
        };
        let Some(id) = ended else { return Ok(()) };
        self.changes.notify_one();
        self.remove_overlay(context, id).await
    }

    async fn remove_overlay(&self, context: &str, id: u64) -> Result<()> {
        let cancel = format!(
            "(() => {{ if (globalThis.clastPick?.id === {id}) clastPick.cancel(); return ''; }})()"
        );
        self.evaluate(context, cancel).await.map(drop)
    }
}
