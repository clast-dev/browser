//! A layer is shared by the connections of one feature or app grant.

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Weak};

use clast_browser_engine::{Context, OverlayItem, TabId};
use clast_browser_engine_hosted::HostedContext;
use clast_browser_protocol::{ErrorBody, ErrorCode, MAX_OVERLAY_BADGE_CHARS, Reply};
use futures_util::future::join_all;
use tokio::sync::{Mutex, OnceCell, watch};

use crate::{Ctx, err, error, lock};

pub(crate) struct Overlays<C>(std::sync::Mutex<Registry<C>>);

struct Registry<C> {
    next_layer: u64,
    grants: HashMap<String, GrantLayer<C>>,
}

struct GrantLayer<C> {
    connections: HashSet<u64>,
    layer: Arc<Layer<C>>,
}

struct Layer<C> {
    id: String,
    /// Also orders each grant's set/clear operations with retirement.
    tabs: Mutex<HashMap<TabId, Target<C>>>,
    retired: OnceCell<()>,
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

    async fn clear(self, tab: TabId, layer: &str) {
        // Closed tabs and lost hosts have already lost the drawing.
        match self {
            Self::Local(context) => {
                if let Some(context) = context.upgrade() {
                    let _ = context.clear_overlay(&tab, layer).await;
                }
            }
            Self::Hosted(context) => {
                if let Some(context) = context.upgrade() {
                    let _ = context.clear_overlay(&tab, layer).await;
                }
            }
        }
    }
}

impl<C> Default for Overlays<C> {
    fn default() -> Self {
        Self(std::sync::Mutex::new(Registry {
            next_layer: 0,
            grants: HashMap::new(),
        }))
    }
}

impl<C: Context> Overlays<Ctx<C>> {
    pub(crate) fn connected(&self, grant: &str, conn: u64, revoked: &watch::Receiver<bool>) {
        let mut state = lock(&self.0);
        if *revoked.borrow() {
            return;
        }
        if let Some(active) = state.grants.get_mut(grant)
            && !active.connections.is_empty()
        {
            active.connections.insert(conn);
            return;
        }
        // A reconnect may draw while the previous layer is still clearing.
        // Give the new layer its own id, independent of the grant id.
        state.next_layer += 1;
        let id = state.next_layer.to_string();
        state.grants.insert(
            grant.to_owned(),
            GrantLayer {
                connections: HashSet::from([conn]),
                layer: Arc::new(Layer {
                    id,
                    tabs: Mutex::default(),
                    retired: OnceCell::new(),
                }),
            },
        );
    }

    pub(crate) async fn disconnected(&self, grant: &str, conn: u64) {
        self.end(grant, |connections| {
            connections.remove(&conn);
        })
        .await;
    }

    pub(crate) async fn revoked(&self, grant: &str) {
        self.end(grant, HashSet::clear).await;
    }

    async fn end(&self, grant: &str, close: impl FnOnce(&mut HashSet<u64>)) {
        let layer = {
            let mut state = lock(&self.0);
            let Some(active) = state.grants.get_mut(grant) else {
                return;
            };
            close(&mut active.connections);
            if !active.connections.is_empty() {
                return;
            }
            active.layer.clone()
        };
        // Disconnect and revoke can meet here. Both wait for the same
        // cleanup, without holding the registry or delaying other grants.
        layer
            .retired
            .get_or_init(|| async {
                let tabs = std::mem::take(&mut *layer.tabs.lock().await);
                join_all(
                    tabs.into_iter()
                        .map(|(tab, context)| context.clear(tab, &layer.id)),
                )
                .await;
            })
            .await;
        let mut state = lock(&self.0);
        if state
            .grants
            .get(grant)
            .is_some_and(|active| Arc::ptr_eq(&active.layer, &layer))
        {
            state.grants.remove(grant);
        }
    }

    fn layer(&self, grant: &str, conn: u64) -> Result<Arc<Layer<Ctx<C>>>, ErrorBody> {
        lock(&self.0)
            .grants
            .get(grant)
            .filter(|active| active.connections.contains(&conn))
            .map(|active| active.layer.clone())
            .ok_or_else(|| err(ErrorCode::Unauthorized, "the grant connection ended"))
    }

    /// The caller lets this task finish if the socket closes. Only the
    /// current grant's layer is locked while the engine or host answers.
    pub(crate) async fn apply(
        &self,
        grant: &str,
        conn: u64,
        context: &Arc<Ctx<C>>,
        tab: TabId,
        set: Option<(u64, Vec<OverlayItem>)>,
    ) -> Result<Reply, ErrorBody> {
        let layer = self.layer(grant, conn)?;
        let mut tabs = layer.tabs.lock().await;
        // The connection may have closed while waiting for an earlier set.
        self.layer(grant, conn)?;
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
            tabs.retain(|_, context| context.alive());
            // A hosted call creates a fresh Ctx wrapper. Only its inner
            // HostedContext is kept by the workspace between calls.
            let target = match context.as_ref() {
                Ctx::Local(_) => Target::Local(Arc::downgrade(context)),
                Ctx::Hosted(host) => Target::Hosted(Arc::downgrade(host)),
            };
            tabs.insert(tab.clone(), target);
            let placement = context
                .set_overlay(&tab, &layer.id, revision, &items)
                .await
                .map_err(error)?;
            Ok(Reply::OverlayPlacement(placement))
        } else {
            context
                .clear_overlay(&tab, &layer.id)
                .await
                .map_err(error)?;
            tabs.remove(&tab);
            Ok(if is_set {
                Reply::OverlayPlacement(Default::default())
            } else {
                Reply::Done
            })
        }
    }
}
