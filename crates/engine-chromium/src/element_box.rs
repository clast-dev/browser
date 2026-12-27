//! Where an element is in its document, for a screenshot of it. The page
//! stays where the person scrolled it (#795): Chromium also draws what lies
//! outside the view. What a scrolling part of the page cuts off it does not
//! draw, so only such parts move, until the screenshot is taken.

use clast_browser_engine::reveal::{PUT_BACK, script};
use clast_browser_engine::{EngineError, Result, from_page_json};
use futures_util::future::join_all;
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::sync::OwnedMutexGuard;

use crate::{Clipping, Object, Shared, Tab, Undo, str_field};

/// Run on an element in the isolated world, with whether to reveal it, and
/// then what [`Shared::closed_slots`] found: its border box in the document's
/// CSS pixels as `[left, top, width, height]`, and whether that changed the
/// page, which [`PUT_BACK`] undoes. JSON, or `null` when the element left the
/// document.
const MEASURE: &str = "function (reveals, ...slotted) {
    HELPERS;
    if (!this.isConnected) return 'null';
    const slots = new Map();
    for (let i = 0; i < slotted.length; i += 2) slots.set(slotted[i], slotted[i + 1]);
    const changed = reveals && reveal(this, slots, false);
    const r = rectOf(this);
    return JSON.stringify({ rect: [r.left + scrollX, r.top + scrollY, r.width, r.height],
        changed });
}";

/// Run on a node in the isolated world: it and what is above it, for a slot
/// only `within` its shadow root, without those whose slot a script can see.
const ABOVE: &str = "function (within) {
    HELPERS;
    // Slots are assigned with the layout.
    Element.prototype.getBoundingClientRect.call(this);
    const end = within ? rootOf(this).host : null;
    const found = [];
    for (let n = this; n && n !== end; n = up(n)) {
        if (!slotOf(n)) found.push(n);
    }
    return found;
}";

#[derive(Deserialize)]
struct Measured {
    rect: [f64; 4],
    changed: bool,
}

/// The tab's capture lock, and what a screenshot of an element has to undo
/// before it lets go: the next picture must show the page as it was.
pub(crate) struct Capturing {
    /// Dropped first, being declared first.
    pub(crate) put_back: Option<Undo>,
    pub(crate) clipping: Option<Clipping>,
    _lock: OwnedMutexGuard<()>,
}

impl From<OwnedMutexGuard<()>> for Capturing {
    fn from(lock: OwnedMutexGuard<()>) -> Self {
        Self {
            put_back: None,
            clipping: None,
            _lock: lock,
        }
    }
}

impl Shared {
    /// Border box of the element behind `r` in document CSS pixels:
    /// `[x, y, width, height]`. Main-frame elements only: one inside a frame
    /// has other coordinates.
    pub(crate) async fn element_box(&self, tab: &Tab, r: &str) -> Result<[f64; 4]> {
        Ok(self.box_of(tab, r, false).await?.rect)
    }

    /// [`Self::element_box`], with the element in view in every part of the
    /// page that scrolls. Dropping the guard puts those back.
    pub(crate) async fn revealed_box(
        &self,
        tab: &Tab,
        r: &str,
    ) -> Result<([f64; 4], Option<Undo>)> {
        // First: the call can be dropped before the page's answer is in.
        let put_back = Undo::new(
            &self.cdp,
            tab,
            "Runtime.evaluate",
            json!({ "expression": PUT_BACK, "contextId": self.isolated_world(tab).await? }),
        );
        let measured = self.box_of(tab, r, true).await?;
        if measured.changed {
            return Ok((measured.rect, Some(put_back)));
        }
        put_back.disarm();
        Ok((measured.rect, None))
    }

    async fn box_of(&self, tab: &Tab, r: &str, reveal: bool) -> Result<Measured> {
        let element = self.page_element(tab, r).await?;
        let group = "clast-element-box";
        let object = self.isolated_element(tab, r, &element, group).await?;
        let got = async {
            let mut args = vec![json!({ "value": reveal })];
            if reveal {
                args.extend(self.closed_slots(tab, &object, group).await?);
            }
            self.on_isolated(tab, &object, &script(MEASURE), json!(args))
                .await
        }
        .await;
        let release = json!({ "objectGroup": group });
        let _ = self.call(tab, "Runtime.releaseObjectGroup", release).await;
        let measured = from_page_json::<Option<Measured>>(&got?)
            .map_err(|e| EngineError::Engine(format!("element box: {e}")))?
            .ok_or_else(|| EngineError::StaleRef(r.to_owned()))?;
        let [_, _, width, height] = measured.rect;
        if width < 1.0 || height < 1.0 {
            return Err(EngineError::NotInteractable(
                r.to_owned(),
                "the element has no size".into(),
            ));
        }
        Ok(measured)
    }

    /// The nodes at and above `object` that are slotted into a closed shadow
    /// root, each followed by its slot, as arguments of a call. `assignedSlot`
    /// hides such a slot from every script, DevTools do not (#809).
    async fn closed_slots(&self, tab: &Tab, object: &Object, group: &str) -> Result<Vec<Value>> {
        let world = self.isolated_world(tab).await?;
        let argument = |id: &str| json!({ "objectId": id });
        let mut slots = Vec::new();
        // Above a slot, only up to its host: that one is listed already.
        let mut from = vec![(object.id.clone(), false)];
        while let Some((id, within)) = from.pop() {
            let above = json!({
                "objectId": id,
                "functionDeclaration": script(ABOVE),
                "arguments": [{ "value": within }],
                "objectGroup": group,
            });
            let above = self.call(tab, "Runtime.callFunctionOn", above).await?;
            let above = json!({
                "objectId": str_field(&above["result"], "objectId")?,
                "ownProperties": true,
            });
            let above = self.call(tab, "Runtime.getProperties", above).await?;
            let nodes = above["result"].as_array().into_iter().flatten();
            let nodes = nodes
                .filter(|property| property["enumerable"] == true)
                .filter_map(|property| property["value"]["objectId"].as_str());
            let slot_of = async |node: &str| {
                let told = self.call(tab, "DOM.describeNode", argument(node)).await;
                let slot = told.ok()?["node"]["assignedSlot"]["backendNodeId"].as_i64()?;
                let slot = json!({
                    "backendNodeId": slot, "executionContextId": world, "objectGroup": group,
                });
                let slot = self.call(tab, "DOM.resolveNode", slot).await.ok()?;
                Some((argument(node), str_field(&slot["object"], "objectId").ok()?))
            };
            for (node, slot) in join_all(nodes.map(slot_of)).await.into_iter().flatten() {
                slots.extend([node, argument(&slot)]);
                from.push((slot, true));
            }
        }
        Ok(slots)
    }
}
