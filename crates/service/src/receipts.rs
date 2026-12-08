//! Action receipts (#819, #812 R17): what became of each change a client
//! sent with its own action id, so a client that lost the reply can ask
//! instead of guessing whether to repeat it.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use clast_browser_engine::TrafficPoint;
use clast_browser_protocol::{
    ErrorBody, ErrorCode, MAX_ACTION_ID, MAX_RECEIPTS, Op, RECEIPT_TTL_MS, Receipt, ReceiptState,
    Reply, Step,
};

use crate::lock;

/// The most bytes of an error message a receipt keeps.
const MAX_MESSAGE: usize = 1024;

/// How long receipts are kept and how many a workspace holds.
#[derive(Clone, Copy)]
pub(crate) struct Limits {
    pub(crate) ttl: Duration,
    pub(crate) cap: usize,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            ttl: Duration::from_millis(RECEIPT_TTL_MS),
            cap: MAX_RECEIPTS,
        }
    }
}

struct Held {
    received: Instant,
    receipt: Receipt,
    /// The tab the call ran in, and its traffic just before.
    started: Option<(String, TrafficPoint)>,
}

/// One workspace's receipts. None is evicted before its time: a full
/// workspace refuses new ids instead.
#[derive(Default)]
pub(crate) struct Receipts {
    held: Arc<Mutex<HashMap<String, Held>>>,
}

impl Receipts {
    /// Starts the receipt for `action`, running until the returned
    /// [`Pending`] finishes it. Refused, with nothing recorded, for an op
    /// that is no change, a malformed id, an id still held, or a full
    /// workspace.
    pub(crate) fn begin(
        &self,
        action: String,
        op: &Op,
        limits: Limits,
    ) -> Result<Pending, ErrorBody> {
        if !takes_action(op) {
            return Err(bad(
                "only a change (an op that needs a lease, open_tab or workflow) takes an action id",
            ));
        }
        check_id(&action)?;
        let mut held = lock(&self.held);
        let now = Instant::now();
        held.retain(|_, h| {
            h.receipt.state == ReceiptState::Running || now - h.received < limits.ttl
        });
        if held.contains_key(&action) {
            return Err(ErrorBody {
                code: ErrorCode::DuplicateAction,
                message: format!("action {action} has a receipt already; look it up with receipt"),
            });
        }
        if held.len() >= limits.cap {
            return Err(ErrorBody {
                code: ErrorCode::ReceiptsFull,
                message: format!(
                    "the workspace holds {} receipts; new action ids are refused until some expire",
                    limits.cap
                ),
            });
        }
        let receipt = Receipt {
            action: action.clone(),
            state: ReceiptState::Running,
            error: None,
            before_dispatch: false,
            dialog_open: false,
            tab: None,
        };
        held.insert(
            action.clone(),
            Held {
                received: now,
                receipt,
                started: None,
            },
        );
        Ok(Pending {
            held: self.held.clone(),
            action: Some(action),
        })
    }

    /// The receipt for `action`, or [`ReceiptState::NotFound`].
    pub(crate) fn lookup(&self, action: &str, limits: Limits) -> Result<Reply, ErrorBody> {
        check_id(action)?;
        let held = lock(&self.held);
        let receipt = held
            .get(action)
            .filter(|h| {
                h.receipt.state == ReceiptState::Running || h.received.elapsed() < limits.ttl
            })
            .map(|h| h.receipt.clone())
            .unwrap_or_else(|| Receipt {
                action: action.to_owned(),
                state: ReceiptState::NotFound,
                error: None,
                before_dispatch: false,
                dialog_open: false,
                tab: None,
            });
        Ok(Reply::Receipt(receipt))
    }

    /// `action` runs in `tab`, whose traffic was at `point` just before.
    pub(crate) fn starts(&self, action: &str, tab: String, point: TrafficPoint) {
        if let Some(h) = lock(&self.held).get_mut(action) {
            h.started = Some((tab, point));
        }
    }

    /// Where `tab`'s traffic was before `action` ran there or opened it.
    pub(crate) fn started(
        &self,
        action: &str,
        tab: &str,
        limits: Limits,
    ) -> Result<TrafficPoint, ErrorBody> {
        check_id(action)?;
        let held = lock(&self.held);
        let found = held.get(action).filter(|h| {
            h.receipt.state == ReceiptState::Running || h.received.elapsed() < limits.ttl
        });
        let why = match found {
            None => "has no receipt: it never ran, or is too long ago",
            Some(h) => match &h.started {
                Some((t, point)) if t == tab => return Ok(*point),
                Some(_) => "ran in another tab",
                None => "did not run in this tab",
            },
        };
        Err(ErrorBody {
            code: ErrorCode::UnknownCursor,
            message: format!("action {action} {why}; call network without since for a cursor"),
        })
    }

    /// Points still held for a tab's recorded actions, earliest first.
    pub(crate) fn points(
        &self,
        tab: &str,
        log: u32,
        limits: Limits,
    ) -> Vec<(String, TrafficPoint)> {
        let held = lock(&self.held);
        let mut points: Vec<_> = held
            .values()
            .filter(|h| {
                h.receipt.state == ReceiptState::Running || h.received.elapsed() < limits.ttl
            })
            .filter_map(|h| {
                let (t, point) = h.started.as_ref()?;
                (t == tab && point.log == log)
                    .then(|| (h.received, h.receipt.action.clone(), *point))
            })
            .collect();
        points.sort_by_key(|(received, _, point)| (point.requests, *received));
        points
            .into_iter()
            .map(|(_, id, point)| (id, point))
            .collect()
    }
}

/// A running call's receipt. Dropped unfinished (the client hung up and
/// the call was dropped wherever it stood), it records
/// [`ReceiptState::Unknown`]: the call may have run.
pub(crate) struct Pending {
    held: Arc<Mutex<HashMap<String, Held>>>,
    action: Option<String>,
}

impl Pending {
    /// Records the call's answer, as the client got it (secrets redacted).
    /// `dispatched`: the call reached the engine. Only an error from before
    /// then is a refusal that ran nothing: an engine call can be several
    /// (a pointer's events, a fill and its check), and an error after the
    /// first never says whether it ran.
    pub(crate) fn finish(mut self, result: &Result<Reply, ErrorBody>, dispatched: bool) {
        let (state, error, dialog_open) = outcome(result);
        let before_dispatch = state == ReceiptState::Failed && !dispatched;
        // The tab an open_tab opened, so a caller that lost the reply can
        // tell it from tabs opened concurrently.
        let tab = match result {
            Ok(Reply::Tab { tab }) => Some(tab.clone()),
            _ => None,
        };
        self.record(state, error, before_dispatch, dialog_open, tab);
    }

    fn record(
        &mut self,
        state: ReceiptState,
        error: Option<ErrorBody>,
        before_dispatch: bool,
        dialog_open: bool,
        tab: Option<String>,
    ) {
        let Some(action) = self.action.take() else {
            return;
        };
        // Bounded, so 4096 receipts hold little: an error can echo a whole
        // request back.
        let error = error.map(|mut e| {
            if e.message.len() > MAX_MESSAGE {
                let mut end = MAX_MESSAGE;
                while !e.message.is_char_boundary(end) {
                    end -= 1;
                }
                e.message.truncate(end);
                e.message.push_str(" …");
            }
            e
        });
        if let Some(h) = lock(&self.held).get_mut(&action) {
            h.receipt.state = state;
            h.receipt.error = error;
            h.receipt.before_dispatch = before_dispatch;
            h.receipt.dialog_open = dialog_open;
            h.receipt.tab = tab;
        }
    }
}

impl Drop for Pending {
    fn drop(&mut self) {
        let lost = ErrorBody {
            code: ErrorCode::OutcomeUnknown,
            message: "the client hung up before the call ended; it may have run".into(),
        };
        self.record(ReceiptState::Unknown, Some(lost), false, false, None);
    }
}

/// The positions of a workflow's steps that change its page, counted from 1
/// as its report does; `None` for another call.
pub(crate) fn acting_steps(op: &Op) -> Option<Vec<u32>> {
    let Op::Workflow { steps, .. } = op else {
        return None;
    };
    let reads = |step: &Step| {
        matches!(
            step,
            Step::Sleep { .. } | Step::Extract { .. } | Step::Wait { .. } | Step::Assert { .. }
        )
    };
    let acting = (1..).zip(steps).filter(|(_, s)| !reads(&s.step));
    Some(acting.map(|(i, _)| i).collect())
}

/// Whether a call that [`takes_action`] may have changed its page, given its
/// [`acting_steps`]. A workflow may have when one of them passed, or failed
/// with an effect.
pub(crate) fn acted(result: &Result<Reply, ErrorBody>, steps: Option<&[u32]>) -> bool {
    let effect = |e: &ErrorBody| state(e) != ReceiptState::Failed;
    match (result, steps) {
        (Ok(Reply::Workflow(report)), Some(steps)) => steps.iter().any(|step| {
            let mut errors = report.failed.iter().chain(&report.skipped);
            match errors.find(|f| f.step == *step) {
                // No dialog was open when the workflow started: a step that
                // reports one opened it.
                Some(f) => effect(&f.error) || f.error.code == ErrorCode::DialogOpen,
                None => !report.not_executed.contains(step),
            }
        }),
        (Ok(_), _) => true,
        (Err(e), steps) => effect(e) && steps.is_none_or(|steps| !steps.is_empty()),
    }
}

/// The state an answer leaves, its error, and whether it opened a dialog.
pub(crate) fn outcome(
    result: &Result<Reply, ErrorBody>,
) -> (ReceiptState, Option<ErrorBody>, bool) {
    match result {
        Ok(Reply::DialogOpen { .. }) => (ReceiptState::Done, None, true),
        Ok(Reply::Workflow(report)) => {
            let dialog = report
                .failed
                .as_ref()
                .is_some_and(|f| f.error.code == ErrorCode::DialogOpen);
            // An optional step that may have run partly or wholly leaves
            // the workflow as uncertain as a failed one: its receipt says
            // so even when the rest passed.
            let uncertain = report
                .skipped
                .iter()
                .filter(|step| state(&step.error) != ReceiptState::Failed);
            let mut worst: Option<(ReceiptState, &ErrorBody)> = None;
            for step in report.failed.iter().chain(uncertain) {
                let s = state(&step.error);
                if worst.is_none_or(|(w, _)| rank(s) > rank(w)) {
                    worst = Some((s, &step.error));
                }
            }
            match worst {
                None => (ReceiptState::Done, None, dialog),
                Some((s, e)) => (s, Some(e.clone()), dialog),
            }
        }
        Ok(_) => (ReceiptState::Done, None, false),
        Err(e) => (state(e), Some(e.clone()), false),
    }
}

fn state(e: &ErrorBody) -> ReceiptState {
    match e.code {
        ErrorCode::Interrupted => ReceiptState::Interrupted,
        ErrorCode::OutcomeUnknown => ReceiptState::Unknown,
        _ => ReceiptState::Failed,
    }
}

/// How little a state says about what ran, least first.
fn rank(state: ReceiptState) -> u8 {
    match state {
        ReceiptState::Failed => 0,
        ReceiptState::Interrupted => 1,
        _ => 2,
    }
}

/// Whether `op` is a change that may carry an action id.
pub(crate) fn takes_action(op: &Op) -> bool {
    crate::lease::mutates(op)
        || matches!(
            op,
            Op::OpenTab { .. } | Op::Workflow { .. } | Op::RunSaved { .. }
        )
}

fn check_id(action: &str) -> Result<(), ErrorBody> {
    let ok = !action.is_empty()
        && action.len() <= MAX_ACTION_ID
        && action
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_');
    if ok {
        Ok(())
    } else {
        Err(bad(&format!(
            "an action id is 1 to {MAX_ACTION_ID} ASCII letters, digits, - or _"
        )))
    }
}

fn bad(message: &str) -> ErrorBody {
    ErrorBody {
        code: ErrorCode::BadRequest,
        message: message.into(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn click() -> Op {
        Op::Click {
            tab: "t1".into(),
            r#ref: "e1".into(),
        }
    }

    fn state(receipts: &Receipts, action: &str, limits: Limits) -> Receipt {
        match receipts.lookup(action, limits).unwrap() {
            Reply::Receipt(r) => r,
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn a_receipt_runs_then_records_the_answer() {
        let receipts = Receipts::default();
        let limits = Limits::default();
        let pending = receipts.begin("a1".into(), &click(), limits).unwrap();
        assert_eq!(state(&receipts, "a1", limits).state, ReceiptState::Running);
        pending.finish(&Ok(Reply::Done), true);
        assert_eq!(state(&receipts, "a1", limits).state, ReceiptState::Done);
        assert_eq!(state(&receipts, "a2", limits).state, ReceiptState::NotFound);
    }

    #[test]
    fn only_refusals_before_dispatch_are_marked_safe_to_retry() {
        let receipts = Receipts::default();
        let limits = Limits::default();
        // Whatever the code: an engine call's error may follow input that
        // ran (a pointer's first events, a fill before its check).
        for (action, code, dispatched) in [
            ("busy", ErrorCode::InputBusy, false),
            ("host", ErrorCode::HostUnavailable, false),
            ("mid-gesture", ErrorCode::HostUnavailable, true),
            ("stale", ErrorCode::StaleRef, true),
            ("geometry", ErrorCode::GeometryChanged, true),
        ] {
            let pending = receipts.begin(action.into(), &click(), limits).unwrap();
            let error = ErrorBody {
                code,
                message: String::new(),
            };
            pending.finish(&Err(error), dispatched);
            let before = !dispatched;
            let r = state(&receipts, action, limits);
            assert_eq!(r.state, ReceiptState::Failed, "{action}");
            assert_eq!(r.before_dispatch, before, "{action}");
            assert_eq!(r.error.unwrap().code, code);
        }
        let pending = receipts.begin("drag".into(), &click(), limits).unwrap();
        let interrupted = ErrorBody {
            code: ErrorCode::Interrupted,
            message: String::new(),
        };
        pending.finish(&Err(interrupted), true);
        let r = state(&receipts, "drag", limits);
        assert_eq!(
            (r.state, r.before_dispatch),
            (ReceiptState::Interrupted, false)
        );
        let pending = receipts.begin("lost".into(), &click(), limits).unwrap();
        let unknown = ErrorBody {
            code: ErrorCode::OutcomeUnknown,
            message: String::new(),
        };
        pending.finish(&Err(unknown), true);
        let r = state(&receipts, "lost", limits);
        assert_eq!((r.state, r.before_dispatch), (ReceiptState::Unknown, false));
    }

    #[test]
    fn a_dropped_call_is_unknown() {
        let receipts = Receipts::default();
        let limits = Limits::default();
        drop(receipts.begin("a1".into(), &click(), limits).unwrap());
        let r = state(&receipts, "a1", limits);
        assert_eq!(r.state, ReceiptState::Unknown);
        assert_eq!(r.error.unwrap().code, ErrorCode::OutcomeUnknown);
    }

    #[test]
    fn held_ids_are_refused_and_a_full_workspace_evicts_nothing() {
        let receipts = Receipts::default();
        let limits = Limits {
            ttl: Duration::from_secs(600),
            cap: 2,
        };
        receipts
            .begin("a1".into(), &click(), limits)
            .unwrap()
            .finish(&Ok(Reply::Done), true);
        let again = receipts.begin("a1".into(), &click(), limits).err().unwrap();
        assert_eq!(again.code, ErrorCode::DuplicateAction);
        assert_eq!(state(&receipts, "a1", limits).state, ReceiptState::Done);
        receipts
            .begin("a2".into(), &click(), limits)
            .unwrap()
            .finish(&Ok(Reply::Done), true);
        let full = receipts.begin("a3".into(), &click(), limits).err().unwrap();
        assert_eq!(full.code, ErrorCode::ReceiptsFull);
        assert_eq!(state(&receipts, "a1", limits).state, ReceiptState::Done);
        assert_eq!(state(&receipts, "a3", limits).state, ReceiptState::NotFound);
    }

    #[test]
    fn receipts_expire_but_a_running_one_stays() {
        let receipts = Receipts::default();
        let limits = Limits {
            ttl: Duration::ZERO,
            cap: 1,
        };
        let running = receipts.begin("a1".into(), &click(), limits).unwrap();
        assert_eq!(state(&receipts, "a1", limits).state, ReceiptState::Running);
        let full = receipts.begin("a2".into(), &click(), limits).err().unwrap();
        assert_eq!(full.code, ErrorCode::ReceiptsFull);
        running.finish(&Ok(Reply::Done), true);
        assert_eq!(state(&receipts, "a1", limits).state, ReceiptState::NotFound);
        // Expired, the id is free again.
        receipts.begin("a1".into(), &click(), limits).unwrap();
    }

    #[test]
    fn only_changes_with_well_formed_ids_take_one() {
        let receipts = Receipts::default();
        let limits = Limits::default();
        let read = Op::Snapshot {
            tab: "t1".into(),
            scope: Default::default(),
        };
        let refused = receipts.begin("a1".into(), &read, limits).err().unwrap();
        assert_eq!(refused.code, ErrorCode::BadRequest);
        for id in ["", "has space", &"x".repeat(MAX_ACTION_ID + 1)] {
            let refused = receipts.begin(id.into(), &click(), limits).err().unwrap();
            assert_eq!(refused.code, ErrorCode::BadRequest, "{id:?}");
        }
        assert_eq!(state(&receipts, "a1", limits).state, ReceiptState::NotFound);
        let open = Op::OpenTab { url: None };
        receipts.begin("open".into(), &open, limits).unwrap();
    }

    fn report(failed: Option<ErrorCode>, skipped: &[ErrorCode]) -> Reply {
        use clast_browser_protocol::{FailedStep, WorkflowReport};
        let step = |step, code| FailedStep {
            step,
            error: ErrorBody {
                code,
                message: format!("step {step}"),
            },
        };
        Reply::Workflow(Box::new(WorkflowReport {
            passed: 1,
            failed: failed.map(|c| step(9, c)),
            skipped: skipped.iter().map(|&c| step(2, c)).collect(),
            not_executed: Vec::new(),
            extracted: Vec::new(),
            tab: None,
            url: None,
            title: None,
            evidence: Vec::new(),
        }))
    }

    #[test]
    fn an_optional_step_of_uncertain_outcome_marks_the_workflow() {
        let receipts = Receipts::default();
        let limits = Limits::default();
        for (action, reply, want, step) in [
            (
                "ok",
                report(None, &[ErrorCode::NoMatch]),
                ReceiptState::Done,
                None,
            ),
            (
                "lost",
                report(None, &[ErrorCode::OutcomeUnknown]),
                ReceiptState::Unknown,
                Some("step 2"),
            ),
            (
                "cut",
                report(Some(ErrorCode::Timeout), &[ErrorCode::Interrupted]),
                ReceiptState::Interrupted,
                Some("step 2"),
            ),
            (
                "failed",
                report(Some(ErrorCode::Timeout), &[ErrorCode::NoMatch]),
                ReceiptState::Failed,
                Some("step 9"),
            ),
        ] {
            let pending = receipts.begin(action.into(), &click(), limits).unwrap();
            pending.finish(&Ok(reply), true);
            let r = state(&receipts, action, limits);
            assert_eq!(r.state, want, "{action}");
            assert_eq!(r.error.map(|e| e.message).as_deref(), step, "{action}");
        }
    }

    #[test]
    fn a_workflow_acted_when_a_step_that_changes_the_page_ran() {
        let steps = serde_json::json!([
            {"step": "sleep", "ms": 1},
            {"step": "click", "ref": "e1"},
            {"step": "assert", "text": "done"},
            {"step": "press", "key": "Enter"},
        ]);
        let op = serde_json::json!({"op": "workflow", "tab": "t1", "steps": steps});
        let steps = acting_steps(&serde_json::from_value(op).unwrap());
        assert_eq!(steps.as_deref(), Some(&[2, 4][..]));
        assert_eq!(acting_steps(&click()), None);

        let error = |code: &str| serde_json::json!({"code": code, "message": "m"});
        let report = |failed: Option<(u32, &str)>, skipped: &[u32], not_executed: &[u32]| {
            let skipped = skipped
                .iter()
                .map(|step| serde_json::json!({"step": step, "error": error("stale_ref")}));
            let report = serde_json::json!({
                "passed": 0,
                "failed": failed.map(|(step, code)| {
                    serde_json::json!({"step": step, "error": error(code)})
                }),
                "skipped": skipped.collect::<Vec<_>>(),
                "not_executed": not_executed,
                "evidence": [],
            });
            Ok(Reply::Workflow(serde_json::from_value(report).unwrap()))
        };
        for (result, want) in [
            (report(None, &[], &[]), true),
            // Only the sleep ran before the click was refused.
            (
                report(Some((2, "under_human_control")), &[], &[3, 4]),
                false,
            ),
            (report(Some((2, "interrupted")), &[], &[3, 4]), true),
            (report(Some((2, "dialog_open")), &[], &[3, 4]), true),
            // The click passed.
            (report(Some((3, "assertion_failed")), &[], &[4]), true),
            (report(None, &[2, 4], &[]), false),
            (report(None, &[2], &[]), true),
        ] {
            assert_eq!(acted(&result, steps.as_deref()), want, "{result:?}");
            assert!(!acted(&result, Some(&[])), "a workflow that only reads");
        }
        let failed = |code| {
            let message = "m".into();
            Err(ErrorBody { code, message })
        };
        assert!(!acted(&failed(ErrorCode::StaleRef), None));
        assert!(acted(&failed(ErrorCode::OutcomeUnknown), None));
        assert!(!acted(&failed(ErrorCode::OutcomeUnknown), Some(&[])));
        assert!(acted(&Ok(Reply::Done), None));
    }

    #[test]
    fn a_long_error_is_kept_bounded() {
        let receipts = Receipts::default();
        let limits = Limits::default();
        let pending = receipts.begin("a1".into(), &click(), limits).unwrap();
        let long = ErrorBody {
            code: ErrorCode::BadRequest,
            message: "é".repeat(MAX_MESSAGE),
        };
        pending.finish(&Err(long), false);
        let error = state(&receipts, "a1", limits).error.unwrap();
        assert_eq!(error.code, ErrorCode::BadRequest);
        assert!(
            error.message.len() <= MAX_MESSAGE + 4,
            "{}",
            error.message.len()
        );
        assert!(error.message.ends_with(" …"));
    }
}
