//! Badges and outlines drawn in the page's isolated world: a layer for each
//! feature grant, and one for the person's note markers.

use clast_browser_engine::{
    EngineError, MarkerPlacement, MarkerTarget, OverlayItem, OverlayPlacement, Result, TabId,
    overlay_expression,
};
use serde_json::json;
use std::sync::Arc;
use tokio::sync::MutexGuard;

use crate::frames::Element;
use crate::note_watch::Round;
use crate::{Deferred, Shared, Tab, Undo};

/// The note markers' layer. The service names the others by number.
const NOTES: &str = "notes";

/// The document a layer was drawn in, by the revision that showed it.
/// [`Tab::world`] can forget the world while the document keeps the drawing.
pub(crate) struct Drawn {
    revision: u64,
    world: i64,
}

impl Drawn {
    /// The world the markers are in; `None` once the document is gone.
    fn world(&self, tab: &Tab) -> Option<i64> {
        (self.revision == tab.revision.get()).then_some(self.world)
    }
}

/// Keeps the note markers as they are for a capture until dropped.
pub(crate) struct NotesSettled<'a> {
    _show: Option<Undo>,
    _drawn: MutexGuard<'a, Option<Drawn>>,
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
            // Set first: the page may draw them even if its answer is lost.
            *tab.drawn.lock().await = Some(Drawn { revision, world });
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

    /// Removes a feature's `layer`. The caller holds the tab's busy lock.
    pub(crate) async fn clear_layer(&self, tab: &Tab, layer: &str) -> Result<()> {
        let world = tab
            .drawn
            .lock()
            .await
            .as_ref()
            .and_then(|drawn| drawn.world(tab));
        match world {
            Some(world) => self.remove_overlay(tab, layer, world).await,
            None => Ok(()),
        }
    }

    /// Removes `layer` from the document `world` belongs to. The caller holds
    /// the tab's busy lock.
    async fn remove_overlay(&self, tab: &Tab, layer: &str, world: i64) -> Result<()> {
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

    /// Replaces the note markers. With `unresolved`, a note has no marker as
    /// its element is not in the page. The caller holds the tab's busy lock.
    pub(crate) async fn place_notes(
        &self,
        id: &TabId,
        tab: &Arc<Tab>,
        revision: Option<u64>,
        markers: &[MarkerTarget],
        unresolved: bool,
    ) -> Result<MarkerPlacement> {
        let mut drawn = tab.notes_drawn.lock().await;
        // Also for an empty set: it may answer for a page that is gone.
        if revision.is_some_and(|revision| revision != tab.revision.get()) {
            return Err(stale());
        }
        if markers.is_empty() {
            if let Some(world) = drawn.as_ref().and_then(|drawn| drawn.world(tab)) {
                self.remove_overlay(tab, NOTES, world).await?;
            }
            *drawn = None;
            if !unresolved {
                self.forget_notes(tab);
                return Ok(MarkerPlacement::default());
            }
        }
        let revision = revision.ok_or_else(stale)?;
        let world = self.isolated_world(tab).await?;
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
        let placed = if items.is_empty() {
            OverlayPlacement::default()
        } else {
            *drawn = Some(Drawn { revision, world });
            self.place_overlay(tab, NOTES, revision, &items).await?
        };
        let mut awaited = unresolved;
        let mut round = self.note_round(id, tab);
        let mut placement = MarkerPlacement::default();
        for marker in markers.iter().filter(|marker| !marker.note.is_empty()) {
            if placed.drawn.contains(&marker.r#ref) {
                placement.drawn.push(marker.note.clone());
                continue;
            }
            let hidden = placed.hidden.contains(&marker.r#ref) || {
                let framed = self.connected_in_frame(tab, &marker.r#ref, &mut round);
                let framed = framed.await;
                // The page can go meanwhile, which also fails the check.
                if tab.revision.get() != revision {
                    return Err(stale());
                }
                framed?
            };
            if hidden {
                placement.hidden.push(marker.note.clone());
            }
            awaited |= !hidden;
        }
        self.watch_notes(tab, world, round, awaited).await?;
        Ok(placement)
    }

    /// Whether `r` is still in a frame's document, where no overlay draws.
    /// Then `round` follows it there.
    async fn connected_in_frame(&self, tab: &Tab, r: &str, round: &mut Round) -> Result<bool> {
        let element = match self.element(tab, r).await {
            Ok(element) if element.frame.is_some() => element,
            Ok(_) | Err(EngineError::UnknownRef(_) | EngineError::StaleRef(_)) => return Ok(false),
            Err(error) => return Err(error),
        };
        self.watch_framed_note(tab, r, &element, round).await
    }

    /// Settles the note markers for a capture: hidden unless it is for the
    /// person, whose they are. An agent's screenshot shows the page without
    /// them, as on WebKit.
    pub(crate) async fn settle_notes<'a>(
        &self,
        tab: &'a Tab,
        show: bool,
    ) -> Result<NotesSettled<'a>> {
        let drawn = tab.notes_drawn.lock().await;
        let hide = drawn.as_ref().filter(|_| !show);
        let Some(world) = hide.and_then(|drawn| drawn.world(tab)) else {
            return Ok(NotesSettled {
                _show: None,
                _drawn: drawn,
            });
        };
        let params = |visibility: &str| {
            let expression = format!(
                "for (const {{ box }} of globalThis.__clastOverlay?.layers.get({}) ?? []) \
                 box.style.visibility = {}",
                json!(NOTES),
                json!(visibility),
            );
            json!({ "expression": expression, "contextId": world })
        };
        let restore = Undo::new(&self.cdp, tab, "Runtime.evaluate", params(""));
        match self.call(tab, "Runtime.evaluate", params("hidden")).await {
            // The context disappearing means its drawing went with it.
            Err(EngineError::Engine(message)) if message.contains("Cannot find context") => {}
            result => drop(result?),
        }
        Ok(NotesSettled {
            _show: Some(restore),
            _drawn: drawn,
        })
    }
}
