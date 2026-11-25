//! Workflows (ADR 0034): ordered steps on one tab in one request, stopping
//! at the first failure, so an agent pays for one call and one compact
//! result instead of a call and a snapshot per action.

use std::collections::VecDeque;
use std::time::Duration;

use clast_browser_engine::{Capability, Chord, Context, EngineError, TabId};
use clast_browser_protocol::{Condition, ErrorBody, ErrorCode, Gesture, Reply, Step, Target};

use crate::Failure;

/// Most steps in one workflow.
pub(crate) const MAX_STEPS: usize = 64;
/// Wait of a `wait` step that names none, and the longest one may ask for.
const DEFAULT_WAIT: Duration = Duration::from_secs(5);
const MAX_WAIT: Duration = Duration::from_secs(60);
/// Pause between two checks of a `wait` step's condition.
const POLL: Duration = Duration::from_millis(100);

/// Evidence a workspace keeps, in items and in bytes of reply text; newer
/// items push out the oldest. An item over the byte budget is not kept.
const KEPT_EVIDENCE: usize = 16;
const KEPT_EVIDENCE_BYTES: usize = 32 << 20;

/// The workflow is malformed: no step runs.
pub(crate) fn check(steps: &[Step]) -> Result<(), ErrorBody> {
    let bad = |message: String| ErrorBody {
        code: ErrorCode::BadRequest,
        message,
    };
    if steps.is_empty() {
        return Err(bad("a workflow needs at least one step".into()));
    }
    if steps.len() > MAX_STEPS {
        return Err(bad(format!("a workflow has at most {MAX_STEPS} steps")));
    }
    for (i, step) in steps.iter().enumerate() {
        // A button left down would outlive the workflow with no hold to
        // own it or end it, so workflows leave held gestures to direct calls.
        if let Step::Pointer {
            gesture: Gesture::Down { .. } | Gesture::Move { .. } | Gesture::Up { .. },
            ..
        } = step
        {
            return Err(bad(format!(
                "step {}: down, move and up hold the pointer across calls; use the pointer \
                 operation, or a drag step inside a workflow",
                i + 1
            )));
        }
        if let Step::Wait {
            timeout_ms: Some(ms),
            ..
        } = step
            && Duration::from_millis(*ms) > MAX_WAIT
        {
            return Err(bad(format!(
                "step {}: timeout_ms is at most {}",
                i + 1,
                MAX_WAIT.as_millis()
            )));
        }
    }
    Ok(())
}

/// Fails while a person controls the tab, or, for an input step (its first
/// argument), while another connection holds its input or a picker runs,
/// or, for a press step (its second), when the chord is refused with the
/// keys this connection holds.
pub(crate) type Held<'a> = dyn Fn(bool, Option<&Chord>) -> Result<(), ErrorBody> + Sync + 'a;

/// Runs `steps` in order on `tab`: how many passed, and the first failure.
/// `holds` keeps `client`, the tab's id for clients: its gate, and its drags
/// for a takeover to stop. `held` is checked before each step and while a
/// step waits, so a takeover stops the workflow there.
pub(crate) async fn run<C: Context>(
    ctx: &C,
    capabilities: &[Capability],
    tab: &TabId,
    held: &Held<'_>,
    holds: &crate::holds::Holds,
    client: &str,
    steps: Vec<Step>,
) -> (u32, Option<(u32, Failure)>) {
    let gate = holds.gate(client);
    let runner = Runner {
        ctx,
        capabilities,
        tab,
        held,
        gestures: &holds.gestures,
        client,
    };
    let total = steps.len() as u32;
    for (i, step) in (1..).zip(steps) {
        if let Err(failure) = async {
            // A key that does not parse fails in its step, as it always did.
            let chord = match &step {
                Step::Press { key, .. } => crate::chord(key).ok(),
                _ => None,
            };
            let input = matches!(
                step,
                Step::Click { .. }
                    | Step::Type { .. }
                    | Step::Press { .. }
                    | Step::Fill { .. }
                    | Step::Pointer { .. }
            );
            // An input step checks and dispatches, its target's resolution
            // included, under the tab's gate: no hold is claimed between.
            let _gate = if input { Some(gate.lock().await) } else { None };
            held(input, chord.as_ref())?;
            // A click, hover or drag would press or move the button the
            // caller holds down from a direct `down`.
            if matches!(
                step,
                Step::Click { .. }
                    | Step::Pointer {
                        gesture: Gesture::Click { .. }
                            | Gesture::Hover { .. }
                            | Gesture::Drag { .. },
                        ..
                    }
            ) {
                holds.check_button_up(client)?;
            }
            runner.step(step).await
        }
        .await
        {
            return (i - 1, Some((i, failure)));
        }
    }
    (total, None)
}

struct Runner<'a, C> {
    ctx: &'a C,
    capabilities: &'a [Capability],
    tab: &'a TabId,
    held: &'a Held<'a>,
    gestures: &'a crate::holds::Gestures,
    client: &'a str,
}

impl<C: Context> Runner<'_, C> {
    /// Resolves with the lease error once a person takes the tab.
    async fn taken(&self) -> ErrorBody {
        loop {
            tokio::time::sleep(POLL).await;
            if let Err(e) = (self.held)(false, None) {
                return e;
            }
        }
    }

    fn needs(&self, capability: Capability) -> Result<(), ErrorBody> {
        if self.capabilities.contains(&capability) {
            Ok(())
        } else {
            Err(crate::error(EngineError::Unsupported(capability)))
        }
    }

    async fn step(&self, step: Step) -> Result<(), Failure> {
        match step {
            Step::Navigate { url } => {
                self.needs(Capability::Navigate)?;
                self.ctx.navigate(self.tab, &url).await.map_err(crate::fail)
            }
            Step::Click { target } => {
                self.needs(Capability::Input)?;
                let r = self.element(&target).await?;
                self.ctx.click(self.tab, &r).await.map_err(crate::fail)
            }
            Step::Type { target, text } => {
                self.needs(Capability::Input)?;
                let r = self.element(&target).await?;
                self.ctx
                    .type_text(self.tab, &r, &text)
                    .await
                    .map_err(crate::fail)
            }
            Step::Press { target, key } => {
                self.needs(Capability::Press)?;
                let key = crate::chord(&key)?;
                let r = match &target {
                    Some(target) => Some(self.element(target).await?),
                    None => None,
                };
                self.ctx
                    .press(self.tab, r.as_deref(), &key)
                    .await
                    .map_err(crate::fail)
            }
            Step::Fill { target, text } => {
                self.needs(Capability::Fill)?;
                let r = self.element(&target).await?;
                self.ctx
                    .fill(self.tab, &r, &text)
                    .await
                    .map(drop)
                    .map_err(crate::fail)
            }
            Step::Pointer {
                target,
                gesture,
                origin,
                unit,
            } => {
                self.needs(Capability::Pointer)?;
                let pointer = crate::pointer(&gesture)?;
                let r = self.element(&target).await?;
                let frame = crate::point_frame(origin, unit);
                crate::point(
                    self.ctx,
                    self.gestures,
                    self.client,
                    self.tab,
                    &r,
                    &pointer,
                    frame,
                )
                .await
            }
            Step::Wait { until, timeout_ms } => {
                let limit = timeout_ms.map_or(DEFAULT_WAIT, Duration::from_millis);
                let deadline = tokio::time::Instant::now() + limit;
                // The last check that failed only because the page was
                // navigating, reported if the wait runs out.
                let mut last = None;
                loop {
                    let left = deadline.saturating_duration_since(tokio::time::Instant::now());
                    // A check can sit behind a navigation; a takeover
                    // meanwhile still ends the wait.
                    let check = tokio::time::timeout(left, self.holds(&until));
                    let checked = tokio::select! {
                        checked = check => checked,
                        taken = self.taken() => return Err(taken.into()),
                    };
                    match checked {
                        Ok(Ok(true)) => return Ok(()),
                        Ok(Ok(false)) | Err(_) => {}
                        Ok(Err(Failure::Error(e))) if navigating(&e, &until) => last = Some(e),
                        Ok(Err(e)) => return Err(e),
                    }
                    let left = deadline.saturating_duration_since(tokio::time::Instant::now());
                    if left.is_zero() {
                        let during = last
                            .map(|e| format!(" (last check: {})", e.message))
                            .unwrap_or_default();
                        return Err(ErrorBody {
                            code: ErrorCode::Timeout,
                            message: format!(
                                "waited {} ms for {}{during}",
                                limit.as_millis(),
                                describe(&until)
                            ),
                        }
                        .into());
                    }
                    tokio::time::sleep(left.min(POLL)).await;
                    (self.held)(false, None)?;
                }
            }
            Step::Assert { that } => {
                if self.holds(&that).await? {
                    Ok(())
                } else {
                    Err(ErrorBody {
                        code: ErrorCode::AssertionFailed,
                        message: format!("expected {}", describe(&that)),
                    }
                    .into())
                }
            }
        }
    }

    /// The ref of the element a step acts on.
    async fn element(&self, target: &Target) -> Result<String, Failure> {
        match target {
            Target::Ref(r) => Ok(r.clone()),
            Target::Selector(s) => self.locate(s).await?.ok_or_else(|| {
                ErrorBody {
                    code: ErrorCode::NoMatch,
                    message: format!("no element matches the selector {s}"),
                }
                .into()
            }),
        }
    }

    async fn locate(&self, selector: &str) -> Result<Option<String>, Failure> {
        self.needs(Capability::Locate)?;
        self.ctx
            .locate(self.tab, selector)
            .await
            .map_err(crate::fail)
    }

    /// Whether the condition holds now. A missing element is not visible;
    /// a stale ref or a broken selector is an error, not a false.
    async fn holds(&self, condition: &Condition) -> Result<bool, Failure> {
        match condition {
            Condition::Text(text) => {
                self.needs(Capability::Snapshot)?;
                let snap = self.ctx.snapshot(self.tab).await.map_err(crate::fail)?;
                Ok(quoted(&snap.text).any(|s| s.contains(text.as_str())))
            }
            Condition::Visible(target) => {
                self.needs(Capability::Locate)?;
                let r = match target {
                    Target::Ref(r) => r.clone(),
                    Target::Selector(s) => match self.locate(s).await? {
                        Some(r) => r,
                        None => return Ok(false),
                    },
                };
                self.ctx.is_visible(self.tab, &r).await.map_err(crate::fail)
            }
        }
    }
}

/// Whether a check failed only because the page changed documents under
/// it: the snapshot or locate saw two documents (`engine`), or the ref a
/// selector just resolved to belongs to the old one. A ref the client gave
/// going stale is a real failure.
fn navigating(e: &ErrorBody, condition: &Condition) -> bool {
    match (e.code, condition) {
        (ErrorCode::Engine, _) => e.message.contains("navigated"),
        (ErrorCode::StaleRef, Condition::Visible(Target::Selector(_))) => true,
        _ => false,
    }
}

/// The names and values in snapshot text: its JSON string literals, decoded.
fn quoted(snapshot: &str) -> impl Iterator<Item = String> + '_ {
    snapshot.lines().flat_map(|line| {
        let mut found = Vec::new();
        let mut rest = line;
        while let Some(i) = rest.find('"') {
            let mut strings = serde_json::Deserializer::from_str(&rest[i..]).into_iter::<String>();
            match strings.next() {
                Some(Ok(s)) => {
                    rest = &rest[i + strings.byte_offset()..];
                    found.push(s);
                }
                _ => break,
            }
        }
        found
    })
}

fn describe(condition: &Condition) -> String {
    match condition {
        Condition::Text(t) => format!("text {t:?} in the snapshot"),
        Condition::Visible(Target::Ref(r)) => format!("element {r} to be visible"),
        Condition::Visible(Target::Selector(s)) => format!("an element matching {s} to be visible"),
    }
}

/// Evidence captured by a workspace's workflows, in its current browser
/// context only: `epoch` names that context, and a newer epoch drops it all.
#[derive(Default)]
pub(crate) struct Evidence {
    epoch: u32,
    items: VecDeque<(String, Reply)>,
}

impl Evidence {
    /// Keeps `reply` under a new unguessable handle. `None` when it is over
    /// the byte budget, or from a context older than the kept evidence (a
    /// workflow that outlived its context must not clear the new one's).
    pub(crate) fn keep(&mut self, epoch: u32, reply: Reply) -> Option<String> {
        if epoch < self.epoch || size(&reply) > KEPT_EVIDENCE_BYTES {
            return None;
        }
        self.at(epoch);
        let handle = format!("ev-{}", &crate::random_hex()[..24]);
        self.items.push_back((handle.clone(), reply));
        while self.items.len() > KEPT_EVIDENCE
            || self.items.iter().map(|(_, r)| size(r)).sum::<usize>() > KEPT_EVIDENCE_BYTES
        {
            self.items.pop_front();
        }
        Some(handle)
    }

    /// Whether `handle` is still kept.
    pub(crate) fn holds(&self, handle: &str) -> bool {
        self.items.iter().any(|(h, _)| h == handle)
    }

    pub(crate) fn get(&mut self, epoch: u32, handle: &str) -> Result<Reply, ErrorBody> {
        self.at(epoch);
        self.items
            .iter()
            .find(|(h, _)| h == handle)
            .map(|(_, reply)| reply.clone())
            .ok_or_else(|| ErrorBody {
                code: ErrorCode::UnknownEvidence,
                message: format!(
                    "no evidence {handle} in this workspace: it expired with the browser context, was pushed out by newer evidence, or is another workspace's"
                ),
            })
    }

    fn at(&mut self, epoch: u32) {
        if self.epoch != epoch {
            self.epoch = epoch;
            self.items.clear();
        }
    }
}

/// Bytes of an evidence reply's payload.
fn size(reply: &Reply) -> usize {
    match reply {
        Reply::Snapshot(s) => s.content.text.len(),
        Reply::Screenshot { png_base64, .. } => png_base64.len(),
        _ => 0,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn shot(bytes: usize) -> Reply {
        Reply::Screenshot {
            png_base64: "a".repeat(bytes),
            revision: 1,
            element: None,
        }
    }

    #[test]
    fn evidence_is_kept_within_its_byte_budget() {
        let mut ev = Evidence::default();
        assert_eq!(ev.keep(0, shot(KEPT_EVIDENCE_BYTES + 1)), None);
        let first = ev.keep(0, shot(KEPT_EVIDENCE_BYTES / 2)).unwrap();
        let second = ev.keep(0, shot(KEPT_EVIDENCE_BYTES / 2)).unwrap();
        let third = ev.keep(0, shot(1)).unwrap();
        assert!(ev.get(0, &first).is_err(), "the oldest made room");
        assert!(ev.get(0, &second).is_ok() && ev.get(0, &third).is_ok());
        assert!(!ev.holds(&first) && ev.holds(&third));
    }

    #[test]
    fn text_matches_names_and_values_not_roles() {
        let snap = "- document \"Shop\"\n  - button \"Save \\\"all\\\"\" [ref=e1]\n  - textbox \"Name\" [ref=e2]: \"Ada\"\n";
        let all: Vec<String> = quoted(snap).collect();
        assert_eq!(all, ["Shop", "Save \"all\"", "Name", "Ada"]);
        assert!(!quoted(snap).any(|s| s.contains("button") || s.contains("ref=")));
    }

    #[test]
    fn an_older_context_never_clears_a_newer_ones_evidence() {
        let mut ev = Evidence::default();
        let new = ev.keep(2, shot(1)).unwrap();
        assert_eq!(ev.keep(1, shot(1)), None);
        assert!(ev.get(2, &new).is_ok());
    }
}
