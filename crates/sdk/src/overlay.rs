//! Grant-scoped badges and outlines (feature `overlay`).

pub use clast_browser_protocol::{OverlayItem, OverlayPlacement};

use crate::{Client, Op, Reply, Result, Tab, unexpected};

impl Client {
    /// Draws on this grant's overlay layer in its workspace tabs.
    pub fn overlay(&mut self) -> Overlay<'_> {
        Overlay(self)
    }
}

/// Badge and outline operations for feature and app grants.
pub struct Overlay<'a>(&'a mut Client);

impl Overlay<'_> {
    /// Replaces this grant's layer with refs from the supplied tab revision.
    /// An empty list clears the layer.
    pub async fn set(
        self,
        tab: &Tab,
        revision: u64,
        items: &[OverlayItem],
    ) -> Result<OverlayPlacement> {
        let op = Op::SetOverlay {
            tab: tab.0.clone(),
            revision,
            items: items.to_vec(),
        };
        match self.0.request(op).await? {
            Reply::OverlayPlacement(placement) => Ok(placement),
            other => Err(unexpected(other)),
        }
    }

    /// Removes this grant's drawing from a tab.
    pub async fn clear(self, tab: &Tab) -> Result<()> {
        match self
            .0
            .request(Op::ClearOverlay { tab: tab.0.clone() })
            .await?
        {
            Reply::Done => Ok(()),
            other => Err(unexpected(other)),
        }
    }
}
