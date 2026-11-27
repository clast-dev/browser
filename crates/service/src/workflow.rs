//! Workflows (ADR 0034): ordered steps on one tab in one request, stopping
//! at the first failure, so an agent pays for one call and one compact
//! result instead of a call and a snapshot per action.

use std::collections::{BTreeMap, VecDeque};
use std::time::Duration;

use clast_browser_engine::{Capability, Chord, Context, EngineError, TabId};
use clast_browser_protocol::{
    Condition, ErrorBody, ErrorCode, Gesture, MAX_EXTRACT_BYTES, MAX_SECRET_BYTES, MAX_SECRETS,
    MAX_SLEEP_MS, Reply, SecretValue, Step, Target, Text, WORKFLOW_DEADLINE_MS, WorkflowStep,
};
use tokio::time::Instant;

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

/// The workflow is malformed: no step runs. Messages name secrets, never
/// their values.
pub(crate) fn check(
    steps: &[WorkflowStep],
    secrets: &BTreeMap<String, SecretValue>,
) -> Result<(), ErrorBody> {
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
    if secrets.len() > MAX_SECRETS {
        return Err(bad(format!("a workflow has at most {MAX_SECRETS} secrets")));
    }
    for (name, SecretValue(value)) in secrets {
        if value.is_empty() || value.len() > MAX_SECRET_BYTES {
            return Err(bad(format!(
                "secret {name:?}: a value has 1 to {MAX_SECRET_BYTES} bytes"
            )));
        }
    }
    for (i, WorkflowStep { step, .. }) in steps.iter().enumerate() {
        if let Step::Type { text, .. } | Step::Fill { text, .. } | Step::Paste { text, .. } = step
            && let Text::Secret(name) = text
            && !secrets.contains_key(name)
        {
            return Err(bad(format!(
                "step {}: no secret {name:?} in the workflow's secrets",
                i + 1
            )));
        }
        if let Step::Sleep { ms } = step
            && *ms > MAX_SLEEP_MS
        {
            return Err(bad(format!("step {}: ms is at most {MAX_SLEEP_MS}", i + 1)));
        }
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
type ObserveSnapshot<'a> = dyn Fn(&clast_browser_engine::PageSnapshot) + Sync + 'a;

/// What a workflow did, by step position (from 1).
#[derive(Default)]
pub(crate) struct Ran {
    pub(crate) passed: u32,
    pub(crate) failed: Option<(u32, Failure)>,
    /// Optional steps that failed.
    pub(crate) skipped: Vec<(u32, ErrorBody)>,
    pub(crate) not_executed: Vec<u32>,
    pub(crate) extracted: Vec<Read>,
}

/// What an extract step read, and the URL it read it at.
pub(crate) struct Read {
    pub(crate) step: u32,
    pub(crate) url: String,
    pub(crate) text: String,
    pub(crate) truncated: bool,
}

/// Runs `steps` in order on `tab` within [`WORKFLOW_DEADLINE_MS`], until
/// the first failure of a step that is not optional. `holds` keeps
/// `client`, the tab's id for clients: its gate, and its drags for a
/// takeover to stop. `held` is checked before each step and while a step
/// waits, so a takeover stops the workflow there. Steps that name a secret
/// send its value from `secrets`, which [`check`] has matched to them.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn run<C: Context>(
    ctx: &C,
    capabilities: &[Capability],
    tab: &TabId,
    held: &Held<'_>,
    holds: &crate::holds::Holds,
    client: &str,
    steps: Vec<WorkflowStep>,
    secrets: &BTreeMap<String, SecretValue>,
    observe_snapshot: &ObserveSnapshot<'_>,
) -> Ran {
    let gate = holds.gate(client);
    let runner = Runner {
        ctx,
        capabilities,
        tab,
        held,
        gestures: &holds.gestures,
        client,
        deadline: Instant::now() + Duration::from_millis(WORKFLOW_DEADLINE_MS),
        secrets,
        observe_snapshot,
    };
    let total = steps.len() as u32;
    let mut ran = Ran::default();
    let mut extract_budget = MAX_EXTRACT_BYTES;
    // Redacted before the budget cuts it, which could leave part of a value.
    let redactor = crate::secrets::Redactor::new(secrets);
    for (i, WorkflowStep { step, optional }) in (1..).zip(steps) {
        let done = async {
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
                    | Step::SelectOption { .. }
                    | Step::Paste { .. }
            );
            if Instant::now() >= runner.deadline {
                return Err(deadline_passed().into());
            }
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
        .await;
        match done {
            Ok(read) => {
                ran.passed += 1;
                if let Some((mut url, mut text)) = read {
                    if let Some(r) = &redactor {
                        r.str(&mut url);
                        r.str(&mut text);
                    }
                    let truncated = text.len() > extract_budget;
                    if truncated {
                        let end = (0..=extract_budget)
                            .rev()
                            .find(|&i| text.is_char_boundary(i))
                            .unwrap_or(0);
                        text.truncate(end);
                    }
                    extract_budget -= text.len();
                    ran.extracted.push(Read {
                        step: i,
                        url,
                        text,
                        truncated,
                    });
                }
            }
            Err(Failure::Error(e)) if optional && skippable(&e, runner.deadline) => {
                ran.skipped.push((i, e));
            }
            Err(failure) => {
                ran.failed = Some((i, failure));
                ran.not_executed = (i + 1..=total).collect();
                break;
            }
        }
    }
    ran
}

/// Whether an optional step's failure lets the workflow go on: not when the
/// tab is gone, a person took it, or the deadline passed.
fn skippable(e: &ErrorBody, deadline: Instant) -> bool {
    !matches!(
        e.code,
        ErrorCode::UnderHumanControl
            | ErrorCode::TabClosed
            | ErrorCode::UnknownTab
            | ErrorCode::BrowserCrashed
    ) && Instant::now() < deadline
}

fn deadline_passed() -> ErrorBody {
    ErrorBody {
        code: ErrorCode::Timeout,
        message: format!("the workflow ran out of its {WORKFLOW_DEADLINE_MS} ms"),
    }
}

struct Runner<'a, C> {
    ctx: &'a C,
    capabilities: &'a [Capability],
    tab: &'a TabId,
    held: &'a Held<'a>,
    gestures: &'a crate::holds::Gestures,
    client: &'a str,
    deadline: Instant,
    secrets: &'a BTreeMap<String, SecretValue>,
    observe_snapshot: &'a ObserveSnapshot<'a>,
}

impl<C: Context> Runner<'_, C> {
    /// The text a step sends.
    fn text<'t>(&'t self, text: &'t Text) -> &'t str {
        match text {
            Text::Plain(t) => t,
            Text::Secret(name) => self.secrets.get(name).map_or("", |v| v.0.as_str()),
        }
    }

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

    /// Runs one step: for an extract step, the URL and text it read.
    async fn step(&self, step: Step) -> Result<Option<(String, String)>, Failure> {
        match step {
            Step::Extract { target } => {
                self.needs(Capability::SnapshotRoot)?;
                let r = self.element(&target).await?;
                let snap = self
                    .ctx
                    .snapshot_root(self.tab, &r)
                    .await
                    .map_err(crate::fail)?;
                let text: Vec<String> = quoted(&snap.text).collect();
                Ok(Some((snap.url, text.join("\n"))))
            }
            step => self.act(step).await.map(|()| None),
        }
    }

    async fn act(&self, step: Step) -> Result<(), Failure> {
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
                    .type_text(self.tab, &r, self.text(&text))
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
                    .fill(self.tab, &r, self.text(&text))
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
            Step::SelectOption { target, option } => {
                self.needs(Capability::SelectOption)?;
                let r = self.element(&target).await?;
                self.ctx
                    .select_option(self.tab, &r, &option)
                    .await
                    .map(drop)
                    .map_err(crate::fail)
            }
            Step::Paste { target, text } => {
                self.needs(Capability::Paste)?;
                let r = match &target {
                    Some(target) => Some(self.element(target).await?),
                    None => None,
                };
                self.ctx
                    .paste(self.tab, r.as_deref(), self.text(&text))
                    .await
                    .map_err(crate::fail)
            }
            Step::Sleep { ms } => {
                let until = Instant::now() + Duration::from_millis(ms);
                tokio::select! {
                    () = tokio::time::sleep_until(until.min(self.deadline)) => {}
                    taken = self.taken() => return Err(taken.into()),
                }
                if until > self.deadline {
                    return Err(deadline_passed().into());
                }
                // Nothing above notices the tab closing meanwhile.
                self.ctx
                    .tab_info(self.tab)
                    .await
                    .map(drop)
                    .map_err(crate::fail)
            }
            Step::Extract { .. } => unreachable!("run by step"),
            Step::Wait { until, timeout_ms } => {
                let limit = timeout_ms.map_or(DEFAULT_WAIT, Duration::from_millis);
                let asked = Instant::now() + limit;
                let deadline = asked.min(self.deadline);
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
                        if asked > self.deadline {
                            return Err(deadline_passed().into());
                        }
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

    /// The ref of the element a step acts on. A selector must match exactly
    /// one element: acting on the first of several could hit the wrong one.
    async fn element(&self, target: &Target) -> Result<String, Failure> {
        let s = match target {
            Target::Ref(r) => return Ok(r.clone()),
            Target::Selector(s) => s,
        };
        self.needs(Capability::Locate)?;
        let found = self.ctx.locate(self.tab, s).await.map_err(crate::fail)?;
        match found {
            Some(found) if !found.more => Ok(found.r#ref),
            Some(_) => Err(ErrorBody {
                code: ErrorCode::AmbiguousMatch,
                message: format!("more than one element matches the selector {s}"),
            }
            .into()),
            None => Err(ErrorBody {
                code: ErrorCode::NoMatch,
                message: format!("no element matches the selector {s}"),
            }
            .into()),
        }
    }

    /// The first element matching `selector`, which is what a condition
    /// checks.
    async fn locate(&self, selector: &str) -> Result<Option<String>, Failure> {
        self.needs(Capability::Locate)?;
        let found = self.ctx.locate(self.tab, selector).await;
        Ok(found.map_err(crate::fail)?.map(|found| found.r#ref))
    }

    /// Whether the condition holds now. A missing element is not visible;
    /// a stale ref or a broken selector is an error, not a false.
    async fn holds(&self, condition: &Condition) -> Result<bool, Failure> {
        match condition {
            Condition::Text(text) => {
                self.needs(Capability::Snapshot)?;
                let snap = self.ctx.snapshot(self.tab).await.map_err(crate::fail)?;
                (self.observe_snapshot)(&snap);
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
            Condition::Url(part) => {
                let info = self.ctx.tab_info(self.tab).await.map_err(crate::fail)?;
                Ok(info.url.contains(part.as_str()))
            }
            Condition::Gone(target) => {
                self.needs(Capability::Locate)?;
                let (r, given) = match target {
                    Target::Ref(r) => (r.clone(), true),
                    Target::Selector(s) => match self.locate(s).await? {
                        Some(r) => (r, false),
                        None => return Ok(true),
                    },
                };
                // A given ref of an older document names nothing on this
                // one. A selector's fresh ref going stale means the page
                // navigated mid-check: the selector must be resolved again.
                match self.ctx.is_visible(self.tab, &r).await {
                    Ok(visible) => Ok(!visible),
                    Err(EngineError::StaleRef(_)) if given => Ok(true),
                    Err(e) => Err(crate::fail(e)),
                }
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
        (
            ErrorCode::StaleRef,
            Condition::Visible(Target::Selector(_)) | Condition::Gone(Target::Selector(_)),
        ) => true,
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
        Condition::Url(u) => format!("the URL to contain {u:?}"),
        Condition::Gone(Target::Ref(r)) => format!("element {r} to be gone"),
        Condition::Gone(Target::Selector(s)) => {
            format!("no visible element to match {s}")
        }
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

    fn wait(ms: u64) -> WorkflowStep {
        WorkflowStep {
            step: Step::Wait {
                until: Condition::Text("never".into()),
                timeout_ms: Some(ms),
            },
            optional: true,
        }
    }

    /// #819: optional waits that time out are skipped, until the one the
    /// 120 s deadline cuts short, which ends the workflow.
    #[tokio::test(start_paused = true)]
    async fn the_deadline_ends_a_workflow_even_at_an_optional_step() {
        use clast_browser_engine::Engine as _;
        use clast_browser_engine::fake::FakeEngine;
        let engine = FakeEngine;
        let ctx = engine.create_context().await.unwrap();
        let tab = ctx.open_tab(Some("http://fixture.test/a")).await.unwrap();
        let holds = crate::holds::Holds::default();
        let start = Instant::now();
        let steps = vec![
            wait(60_000),
            wait(50_000),
            wait(60_000),
            Step::Sleep { ms: 1 }.into(),
        ];
        let ran = run(
            &ctx,
            engine.capabilities(),
            &tab,
            &|_, _| Ok(()),
            &holds,
            "t1",
            steps,
            &BTreeMap::new(),
            &|_| {},
        )
        .await;
        let skipped: Vec<u32> = ran.skipped.iter().map(|(i, _)| *i).collect();
        assert_eq!(skipped, [1, 2]);
        let Some((3, Failure::Error(e))) = &ran.failed else {
            panic!("step 3 should fail")
        };
        assert_eq!(e.code, ErrorCode::Timeout);
        assert!(e.message.contains("120000 ms"), "{}", e.message);
        assert_eq!(ran.not_executed, [4]);
        assert_eq!(ran.passed, 0);
        let took = start.elapsed();
        assert!(
            took >= Duration::from_secs(120) && took < Duration::from_secs(121),
            "{took:?}"
        );
    }

    /// A tab closed by another connection during a sleep fails that step.
    #[tokio::test(start_paused = true)]
    async fn a_sleep_notices_its_tab_closing() {
        use clast_browser_engine::Engine as _;
        use clast_browser_engine::fake::FakeEngine;
        let engine = FakeEngine;
        let ctx = engine.create_context().await.unwrap();
        let tab = ctx.open_tab(Some("http://fixture.test/a")).await.unwrap();
        let holds = crate::holds::Holds::default();
        let steps = vec![
            Step::Sleep { ms: 1000 }.into(),
            Step::Sleep { ms: 1 }.into(),
        ];
        let close = async {
            tokio::time::sleep(Duration::from_millis(100)).await;
            ctx.close_tab(&tab).await.unwrap();
        };
        let held = |_: bool, _: Option<&Chord>| Ok(());
        let caps = engine.capabilities();
        let none = BTreeMap::new();
        let run = run(&ctx, caps, &tab, &held, &holds, "t1", steps, &none, &|_| {});
        let (ran, ()) = tokio::join!(run, close);
        let Some((1, Failure::Error(e))) = &ran.failed else {
            panic!("the first sleep should fail")
        };
        assert!(
            matches!(e.code, ErrorCode::TabClosed | ErrorCode::UnknownTab),
            "{e:?}"
        );
        assert_eq!(ran.not_executed, [2]);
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
