//! Badges and outlines drawn in the page's isolated world: a layer for each
//! feature grant, and one for the person's note markers.

use clast_browser_engine::{
    EngineError, MarkerPlacement, MarkerTarget, OverlayItem, OverlayPlacement, Result,
    overlay_expression,
};
use serde_json::json;
use tokio::sync::MutexGuard;

use crate::frames::Element;
use crate::{Deferred, Shared, Tab, Undo};

/// The note markers' layer. The service names the others by number.
const NOTES: &str = "notes";

/// Keeps the note markers out of a capture until dropped.
pub(crate) struct NotesHidden<'a> {
    _show: Option<Undo>,
    _drawn: MutexGuard<'a, bool>,
}

pub(crate) fn stale() -> EngineError {
    EngineError::StaleRevision("the page changed while placing the overlay".into())
}

impl Shared {
    /// Replaces `layer`. The caller holds the tab's busy lock.
    pub(crate) async fn place_overlay(
        &self,
        tab: &Tab,
        layer: &str,
        revision: u64,
        items: &[OverlayItem],
    ) -> Result<OverlayPlacement> {
        if tab.revision.get() != revision {
            return Err(stale());
        }
        let world = self.isolated_world(tab).await?;
        let group = "clast-overlay";
        let _release = Undo::new(
            &self.cdp,
            tab,
            "Runtime.releaseObjectGroup",
            json!({ "objectGroup": group }),
        );
        let result = async {
            let mut args = vec![json!({ "value": layer }), json!({ "value": items })];
            for item in items {
                let argument = match self.page_element(tab, &item.r#ref).await {
                    Ok(Element { node, .. }) => {
                        let resolved = self
                            .on_element(
                                tab,
                                &item.r#ref,
                                &tab.session,
                                "DOM.resolveNode",
                                json!({
                                    "backendNodeId": node,
                                    "executionContextId": world,
                                    "objectGroup": group,
                                }),
                            )
                            .await;
                        match resolved {
                            Ok(value) => value.pointer("/object/objectId").map_or_else(
                                || json!({ "value": null }),
                                |object| json!({ "objectId": object }),
                            ),
                            Err(EngineError::StaleRef(_)) => json!({ "value": null }),
                            Err(error) => return Err(error),
                        }
                    }
                    Err(
                        EngineError::UnknownRef(_)
                        | EngineError::StaleRef(_)
                        | EngineError::NotInteractable(..),
                    ) => {
                        json!({ "value": null })
                    }
                    Err(error) => return Err(error),
                };
                args.push(argument);
            }
            if tab.revision.get() != revision {
                return Err(stale());
            }
            let result = self
                .call(
                    tab,
                    "Runtime.callFunctionOn",
                    json!({
                        "executionContextId": world,
                        "functionDeclaration": overlay_expression(),
                        "arguments": args,
                        "returnByValue": true,
                    }),
                )
                .await?;
            serde_json::from_value(result.pointer("/result/value").cloned().unwrap_or_default())
                .map_err(|error| EngineError::Engine(format!("could not place overlay: {error}")))
        }
        .await;
        if tab.revision.get() != revision {
            return Err(stale());
        }
        result
    }

    /// Removes `layer`. The caller holds the tab's busy lock.
    pub(crate) async fn remove_overlay(&self, tab: &Tab, layer: &str) -> Result<()> {
        let Some((_, world)) = *tab.world.lock().await else {
            return Ok(());
        };
        let expression = format!("({})({}, [])", overlay_expression(), json!(layer));
        let params = json!({ "expression": expression, "contextId": world });
        match self.call(tab, "Runtime.evaluate", params.clone()).await {
            Err(EngineError::DialogOpen(_) | EngineError::DialogOpened(_)) => {
                Deferred::new(&self.cdp, tab).send(vec![("Runtime.evaluate", params)]);
                Ok(())
            }
            // The context disappearing means its drawing went with it.
            Err(EngineError::Engine(message)) if message.contains("Cannot find context") => Ok(()),
            result => result.map(drop),
        }
    }

    /// Replaces the note markers. The caller holds the tab's busy lock.
    pub(crate) async fn place_notes(
        &self,
        tab: &Tab,
        revision: Option<u64>,
        markers: &[MarkerTarget],
    ) -> Result<MarkerPlacement> {
        let mut drawn = tab.notes_drawn.lock().await;
        if markers.is_empty() {
            self.remove_overlay(tab, NOTES).await?;
            *drawn = false;
            return Ok(MarkerPlacement::default());
        }
        let revision = revision
            .filter(|revision| *revision == tab.revision.get())
            .ok_or_else(stale)?;
        for marker in markers.iter().filter(|marker| marker.reveal) {
            if let Ok(element) = self.page_element(tab, &marker.r#ref).await {
                // An element without a box cannot scroll. It counts as hidden.
                let target = json!({ "backendNodeId": element.node });
                let _ = self.call(tab, "DOM.scrollIntoViewIfNeeded", target).await;
            }
        }
        let items: Vec<_> = markers
            .iter()
            .map(|marker| OverlayItem {
                r#ref: marker.r#ref.clone(),
                badge: (!marker.note.is_empty()).then(|| marker.note.clone()),
                outline: marker.outline,
            })
            .collect();
        // Set first: the page may draw them even if its answer is lost.
        *drawn = true;
        let placed = self.place_overlay(tab, NOTES, revision, &items).await?;
        let mut placement = MarkerPlacement::default();
        for marker in markers.iter().filter(|marker| !marker.note.is_empty()) {
            if placed.drawn.contains(&marker.r#ref) {
                placement.drawn.push(marker.note.clone());
            } else if placed.hidden.contains(&marker.r#ref)
                // In a frame, where the overlay does not draw.
                || matches!(
                    self.page_element(tab, &marker.r#ref).await,
                    Err(EngineError::NotInteractable(..))
                )
            {
                placement.hidden.push(marker.note.clone());
            }
        }
        Ok(placement)
    }

    /// Hides the note markers for a capture: they are the person's, and an
    /// agent's screenshot shows the page without them, as on WebKit.
    pub(crate) async fn hide_notes<'a>(&self, tab: &'a Tab) -> Result<NotesHidden<'a>> {
        let drawn = tab.notes_drawn.lock().await;
        let world = tab.world.lock().await.as_ref().map(|(_, world)| *world);
        let show = match world.filter(|_| *drawn) {
            Some(world) => {
                let params = |visibility: &str| {
                    let expression = format!(
                        "for (const {{ box }} of globalThis.__clastOverlay?.layers.get({}) ?? []) \
                         box.style.visibility = {}",
                        json!(NOTES),
                        json!(visibility),
                    );
                    json!({ "expression": expression, "contextId": world })
                };
                let show = Undo::new(&self.cdp, tab, "Runtime.evaluate", params(""));
                match self.call(tab, "Runtime.evaluate", params("hidden")).await {
                    // The context disappearing means its drawing went with it.
                    Err(EngineError::Engine(message))
                        if message.contains("Cannot find context") => {}
                    result => drop(result?),
                }
                Some(show)
            }
            None => None,
        };
        Ok(NotesHidden {
            _show: show,
            _drawn: drawn,
        })
    }
}
