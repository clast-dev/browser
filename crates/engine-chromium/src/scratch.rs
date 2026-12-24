//! A browser context for one question to the browser, apart from every
//! workspace: what it is asked there changes nothing anywhere else.

use std::sync::Arc;

use clast_browser_engine::Result;
use serde_json::{Value, json};

use crate::cdp::{Cdp, Late};
use crate::{engine, str_field};

/// Disposed of when dropped, pages included.
pub(crate) struct Scratch {
    cdp: Arc<Cdp>,
    pub context: String,
}

fn dispose(cdp: &Cdp, context: &Value) {
    let params = json!({ "browserContextId": context });
    cdp.send_and_forget(None, "Target.disposeBrowserContext", params);
}

impl Drop for Scratch {
    fn drop(&mut self) {
        dispose(&self.cdp, &json!(self.context));
    }
}

impl Scratch {
    pub async fn new(cdp: &Arc<Cdp>) -> Result<Self> {
        // Not disposed on detach: one made after its call was given up would
        // stay until the browser exits.
        let late = cdp.clone();
        let late: Late = Box::new(move |made| dispose(&late, &made["browserContextId"]));
        let params = json!({ "disposeOnDetach": false });
        let made = cdp.call_creating(None, "Target.createBrowserContext", params, late);
        let context = str_field(&made.await.map_err(engine)?, "browserContextId")?;
        let cdp = cdp.clone();
        Ok(Self { cdp, context })
    }

    /// The session of a new blank page.
    pub async fn page(&self) -> Result<String> {
        let params = json!({ "url": "about:blank", "browserContextId": self.context });
        let made = self.cdp.call(None, "Target.createTarget", params).await;
        let target = str_field(&made.map_err(engine)?, "targetId")?;
        let params = json!({ "targetId": target, "flatten": true });
        let attached = self.cdp.call(None, "Target.attachToTarget", params).await;
        str_field(&attached.map_err(engine)?, "sessionId")
    }
}
