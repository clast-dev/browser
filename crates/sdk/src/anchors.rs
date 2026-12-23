//! Finding a picked element again in a later document (feature `anchors`,
//! #529).

use crate::{AnchorLookup, Client, ElementAnchor, Op, Reply, Result, Tab, unexpected};

impl Client {
    /// Saves and looks up element anchors in this connection's tabs.
    pub fn anchors(&mut self) -> Anchors<'_> {
        Anchors(self)
    }
}

/// Saves a picked element's anchor and finds it again; from
/// [`Client::anchors`]. Each call uses the handle up:
/// `client.anchors().lookup(..)`.
pub struct Anchors<'a>(&'a mut Client);

impl Anchors<'_> {
    /// Saves the anchor of a picked ref at the tab's current revision.
    /// The anchor may embed untrusted page text.
    pub async fn picked(self, tab: &Tab, reference: &str) -> Result<ElementAnchor> {
        let op = Op::PickedAnchor {
            tab: tab.0.clone(),
            r#ref: reference.to_owned(),
        };
        match self.0.request(op).await? {
            Reply::Anchor { anchor } => Ok(anchor),
            other => Err(unexpected(other)),
        }
    }

    /// Finds an anchor saved by [`Anchors::picked`]. A found ref is valid at
    /// the revision in the answer.
    pub async fn lookup(self, tab: &Tab, anchor: &ElementAnchor) -> Result<AnchorLookup> {
        let op = Op::LookupAnchor {
            tab: tab.0.clone(),
            anchor: anchor.clone(),
        };
        match self.0.request(op).await? {
            Reply::AnchorLookup { outcome } => Ok(outcome),
            other => Err(unexpected(other)),
        }
    }
}
