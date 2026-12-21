//! Page dialogs. Firefox leaves them open (`unhandledPromptBehavior`) and
//! reports them; while one is open it answers page scripts and screenshots,
//! but no input and no navigation. So an operation that opens one ends with
//! [`EngineError::DialogOpened`], and what it had sent finishes in Firefox
//! once the dialog is answered.

use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use clast_browser_engine::{Dialog, DialogKind, EngineError, Result, TabId, popup};
use serde_json::{Value, json};
use tokio::sync::watch;

use crate::drive::UNSWALLOW;
use crate::{CALL, FirefoxContext, bounded, lock};

/// How long Firefox gets to report that an answered dialog is gone.
const CLOSES_WITHIN: Duration = Duration::from_secs(2);

/// The dialog a tab has open. `id` tells it from the next one with the same
/// text.
#[derive(Clone)]
pub(crate) struct Shown {
    pub id: u64,
    /// The browsing context whose document opened it: the tab's or a frame's.
    pub context: String,
    pub dialog: Dialog,
    /// The text a prompt starts with, whole; the dialog's is cut for display.
    default_answer: Option<String>,
}

/// The dialog a `browsingContext.userPromptOpened` event reports, opened by
/// the document at `url`.
pub(crate) fn shown_of(context: &str, url: &str, p: &Value) -> Option<Shown> {
    static NEXT: AtomicU64 = AtomicU64::new(1);
    let kind = match p["type"].as_str()? {
        "alert" => DialogKind::Alert,
        "confirm" => DialogKind::Confirm,
        "prompt" => DialogKind::Prompt,
        "beforeunload" => DialogKind::BeforeUnload,
        _ => return None,
    };
    let default = p["defaultValue"].as_str().filter(|text| !text.is_empty());
    Some(Shown {
        id: NEXT.fetch_add(1, Ordering::Relaxed),
        context: context.to_owned(),
        dialog: Dialog {
            kind,
            url: bounded(url),
            message: bounded(p["message"].as_str().unwrap_or_default()),
            default_prompt: default.map(bounded),
        },
        default_answer: default.map(str::to_owned),
    })
}

impl FirefoxContext {
    /// The dialog open in `tab`, with a number no other dialog has.
    pub fn open_dialog(&self, tab: &TabId) -> Result<Option<(u64, Dialog)>> {
        let shown = self.shown(&self.context(tab)?)?;
        let open = shown.borrow().as_ref().map(|s| (s.id, s.dialog.clone()));
        Ok(open)
    }

    fn shown(&self, context: &str) -> Result<watch::Receiver<Option<Shown>>> {
        self.page(context, |page| page.dialog.subscribe())
    }

    /// Runs `work`, an operation that acts on the page. A dialog already open
    /// refuses it, and one that opens meanwhile ends it.
    pub(crate) async fn unless_dialog<T>(
        &self,
        context: &str,
        work: impl Future<Output = Result<T>>,
    ) -> Result<T> {
        let mut shown = self.shown(context)?;
        if let Some(open) = &*shown.borrow_and_update() {
            return Err(EngineError::DialogOpen(open.dialog.clone()));
        }
        // A release a dialog cut short left the page's clicks swallowed.
        if self.set_swallowing(context, false) {
            self.each_document(context, UNSWALLOW).await;
        }
        let opened = async {
            let open = shown.wait_for(Option::is_some).await;
            let open = open
                .ok()
                .and_then(|open| open.as_ref().map(|s| s.dialog.clone()));
            match open {
                Some(dialog) => dialog,
                // The tab closed; `work` says so.
                None => std::future::pending().await,
            }
        };
        tokio::select! {
            biased;
            dialog = opened => {
                self.each_document(context, popup::DISARM).await;
                Err(EngineError::DialogOpened(dialog))
            }
            done = work => done,
        }
    }

    /// Answers the dialog open in `tab`; returns once it is gone.
    pub(crate) async fn answer(&self, tab: &TabId, accept: bool, text: Option<&str>) -> Result<()> {
        let none = || EngineError::NoDialog(tab.0.clone());
        let context = self.context(tab)?;
        let mut shown = self.shown(&context)?;
        let open = shown.borrow_and_update().clone().ok_or_else(none)?;
        let mut params = json!({ "context": open.context, "accept": accept });
        if accept
            && open.dialog.kind == DialogKind::Prompt
            && let Some(text) = text.or(open.default_answer.as_deref())
        {
            params["userText"] = json!(text);
        }
        let answered = self
            .call("browsingContext.handleUserPrompt", params, CALL)
            .await;
        let answered = match answered {
            Err(EngineError::Engine(why)) if why.starts_with("no such alert") => Err(none()),
            result => result.map(drop),
        };
        if answered.is_ok() {
            let gone = shown.wait_for(|now| now.as_ref().is_none_or(|now| now.id != open.id));
            let _ = tokio::time::timeout(CLOSES_WITHIN, gone).await;
        }
        // Without Firefox's word that it closed, the answer still stands.
        if matches!(answered, Ok(()) | Err(EngineError::NoDialog(_)))
            && let Some(page) = lock(&self.tabs).0.get(&context)
        {
            page.dialog
                .send_if_modified(|now| now.take_if(|now| now.id == open.id).is_some());
        }
        answered
    }
}
