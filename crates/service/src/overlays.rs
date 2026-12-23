//! A layer is shared by the connections of one feature or app grant.

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Weak};

use clast_browser_engine::{Context, OverlayItem, TabId};
use clast_browser_engine_hosted::HostedContext;
use clast_browser_protocol::{ErrorBody, ErrorCode, MAX_OVERLAY_BADGE_CHARS, Reply};
use tokio::sync::{Mutex, watch};

use crate::{Ctx, err, error};

pub(crate) struct Overlays<C>(Mutex<HashMap<String, Layer<C>>>);

struct Layer<C> {
    connections: HashSet<u64>,
    tabs: HashMap<TabId, Target<C>>,
}

enum Target<C> {
    Local(Weak<C>),
    Hosted(Weak<HostedContext>),
}

impl<C: Context> Target<C> {
    fn alive(&self) -> bool {
        match self {
            Self::Local(context) => context.strong_count() > 0,
            Self::Hosted(context) => context.strong_count() > 0,
        }
    }

    async fn clear(self, tab: &TabId, grant: &str) {
        // Closed tabs and lost hosts have already lost the drawing.
        match self {
            Self::Local(context) => {
                if let Some(context) = context.upgrade() {
                    let _ = context.clear_overlay(tab, grant).await;
                }
            }
            Self::Hosted(context) => {
                if let Some(context) = context.upgrade() {
                    let _ = context.clear_overlay(tab, grant).await;
                }
            }
        }
    }
}

impl<C> Default for Overlays<C> {
    fn default() -> Self {
        Self(Mutex::default())
    }
}

impl<C: Context> Overlays<Ctx<C>> {
    pub(crate) async fn connected(&self, grant: &str, conn: u64, revoked: &watch::Receiver<bool>) {
        let mut layers = self.0.lock().await;
        if !*revoked.borrow() {
            layers
                .entry(grant.to_owned())
                .or_insert_with(|| Layer {
                    connections: HashSet::new(),
                    tabs: HashMap::new(),
                })
                .connections
                .insert(conn);
        }
    }

    pub(crate) async fn disconnected(&self, grant: &str, conn: u64) {
        let mut layers = self.0.lock().await;
        if let Some(layer) = layers.get_mut(grant) {
            layer.connections.remove(&conn);
            if layer.connections.is_empty() {
                Self::retire(&mut layers, grant).await;
            }
        }
    }

    pub(crate) async fn revoked(&self, grant: &str) {
        Self::retire(&mut *self.0.lock().await, grant).await;
    }

    async fn retire(layers: &mut HashMap<String, Layer<Ctx<C>>>, grant: &str) {
        if let Some(layer) = layers.remove(grant) {
            for (tab, context) in layer.tabs {
                context.clear(&tab, grant).await;
            }
        }
    }

    /// The caller lets this task finish if the socket closes. Holding the
    /// same lock as retirement orders a late engine or host reply before clear.
    pub(crate) async fn apply(
        &self,
        grant: &str,
        conn: u64,
        context: &Arc<Ctx<C>>,
        tab: TabId,
        set: Option<(u64, Vec<OverlayItem>)>,
    ) -> Result<Reply, ErrorBody> {
        let mut layers = self.0.lock().await;
        let layer = layers
            .get_mut(grant)
            .filter(|layer| layer.connections.contains(&conn))
            .ok_or_else(|| err(ErrorCode::Unauthorized, "the grant connection ended"))?;
        let is_set = set.is_some();
        if let Some((revision, mut items)) = set.filter(|(_, items)| !items.is_empty()) {
            for item in &mut items {
                if let Some(badge) = &mut item.badge
                    && let Some((end, _)) = badge.char_indices().nth(MAX_OVERLAY_BADGE_CHARS)
                {
                    badge.truncate(end);
                }
            }
            // Track before sending: the engine may draw even if the answer
            // is lost. Weak pointers let idle contexts retire as usual.
            layer.tabs.retain(|_, context| context.alive());
            // A hosted call creates a fresh Ctx wrapper. Only its inner
            // HostedContext is kept by the workspace between calls.
            let target = match context.as_ref() {
                Ctx::Local(_) => Target::Local(Arc::downgrade(context)),
                Ctx::Hosted(host) => Target::Hosted(Arc::downgrade(host)),
            };
            layer.tabs.insert(tab.clone(), target);
            let placement = context
                .set_overlay(&tab, grant, revision, &items)
                .await
                .map_err(error)?;
            Ok(Reply::OverlayPlacement(placement))
        } else {
            context.clear_overlay(&tab, grant).await.map_err(error)?;
            layer.tabs.remove(&tab);
            Ok(if is_set {
                Reply::OverlayPlacement(Default::default())
            } else {
                Reply::Done
            })
        }
    }
}
