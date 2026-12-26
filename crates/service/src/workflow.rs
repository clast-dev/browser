//! Workflows (ADR 0034): ordered steps on one tab in one request, stopping
//! at the first failure, so an agent pays for one call and one compact
//! result instead of a call and a snapshot per action.

use std::collections::{BTreeMap, VecDeque};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use clast_browser_engine::{Capability, Chord, Context, EngineError, TabId};
use clast_browser_protocol::{
    Condition, ErrorBody, ErrorCode, Gesture, MAX_EXTRACT_BYTES, MAX_SECRET_BYTES, MAX_SECRETS,
    MAX_SLEEP_MS, Reply, SECRET_MARK, SecretValue, Step, Target, Text, WORKFLOW_DEADLINE_MS,
    WorkflowStep,
};
use tokio::time::Instant;

use crate::Failure;
use crate::saved::{Action, Candidate, History, Planned, Post, target_mut};
use crate::secrets::{self, Redactor};

/// Most steps in one workflow.
pub(crate) const MAX_STEPS: usize = 64;
/// Wait of a `wait` step that names none, and the longest one may ask for.
const DEFAULT_WAIT: Duration = Duration::from_secs(5);
const MAX_WAIT: Duration = Duration::from_secs(60);
/// Pause between two checks of a `wait` step's condition.
const POLL: Duration = Duration::from_millis(100);
const SELECTOR_URL_TIMEOUT: Duration = Duration::from_millis(300);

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
/// Takes a snapshot, the passwords the engine hid in it, and whether it shows
/// what the step looked for.
type ObserveSnapshot<'a> = dyn Fn(&clast_browser_engine::PageSnapshot, &[String], bool) + Sync + 'a;
/// For a session that shows revealed passwords: takes the text of a condition
/// that only its own snapshot shows, which the journal must hide.
type ObserveRevealed<'a> = dyn Fn(&str) + Sync + 'a;

/// What a workflow did, by step position (from 1).
#[derive(Default)]
pub(crate) struct Ran {
    pub(crate) passed: u32,
    pub(crate) failed: Option<(u32, Failure)>,
    /// Optional steps that failed.
    pub(crate) skipped: Vec<(u32, ErrorBody)>,
    pub(crate) not_executed: Vec<u32>,
    pub(crate) extracted: Vec<Read>,
    pub(crate) selectors: Vec<SelectorUse>,
}

pub(crate) struct SelectorUse {
    pub(crate) css: String,
    pub(crate) url: Option<String>,
}

/// What an extract step read, and the URL it read it at: for an element in
/// a frame, the origin of that frame.
pub(crate) struct Read {
    pub(crate) step: u32,
    pub(crate) url: String,
    pub(crate) text: String,
    pub(crate) truncated: bool,
}

/// [`run_planned`] for plain workflow steps.
#[cfg(test)]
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
    let items = steps.into_iter().map(Planned::from).collect();
    run_planned(
        ctx,
        capabilities,
        tab,
        held,
        holds,
        client,
        items,
        secrets,
        Redactor::new(secrets),
        true,
        observe_snapshot,
        false,
        None,
    )
    .await
}

/// Runs `items` in order on `tab` within [`WORKFLOW_DEADLINE_MS`], until
/// the first failure of a step that is not optional. `holds` keeps
/// `client`, the tab's id for clients: its gate, and its drags for a
/// takeover to stop. `held` is checked before each step and while a step
/// waits, so a takeover stops the workflow there. Steps that name a secret
/// send its value from `secrets`, which [`check`] has matched to them. What the
/// steps read hides those and any earlier ones, `known`. `hides` is whether the
/// errors of skipped steps hide what the tab's password fields held.
///
/// A saved step finds its element by its candidates, then its post-condition
/// must hold; one that needs a variable the replay lacks stops the run
/// before it does anything.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn run_planned<C: Context>(
    ctx: &C,
    capabilities: &[Capability],
    tab: &TabId,
    held: &Held<'_>,
    holds: &crate::holds::Holds,
    client: &str,
    items: Vec<Planned>,
    secrets: &BTreeMap<String, SecretValue>,
    known: Option<Arc<Redactor>>,
    hides: bool,
    observe_snapshot: &ObserveSnapshot<'_>,
    observe_selectors: bool,
    observe_revealed: Option<&ObserveRevealed<'_>>,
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
        known,
        observe_snapshot,
        observe_revealed,
        selector: (observe_selectors && capabilities.contains(&Capability::Traffic))
            .then(Mutex::default),
    };
    let total = items.len() as u32;
    let mut ran = Ran::default();
    let mut extract_budget = MAX_EXTRACT_BYTES;
    for (i, item) in (1..).zip(items) {
        if let Some(selector) = &runner.selector {
            crate::lock(selector).take();
        }
        let optional = matches!(&item.action, Action::Step(s) if s.optional);
        let done = async {
            let step = match &item.action {
                Action::Step(WorkflowStep { step, .. }) => Some(step),
                Action::History(_) => None,
            };
            // A ref the client gave names one document; only a selector or a
            // saved candidate can be resolved in another.
            let resolves = !item.candidates.is_empty()
                || step.is_some_and(|s| {
                    matches!(target_mut(&mut s.clone()), Some(Target::Selector(_)))
                });
            // A key that does not parse fails in its step, as it always did.
            let chord = match step {
                Some(Step::Press { key, .. }) => crate::chord(key).ok(),
                _ => None,
            };
            let input = step.is_some_and(|s| {
                matches!(
                    s,
                    Step::Click { .. }
                        | Step::Type { .. }
                        | Step::Press { .. }
                        | Step::Fill { .. }
                        | Step::Pointer { .. }
                        | Step::SelectOption { .. }
                        | Step::Paste { .. }
                )
            });
            if Instant::now() >= runner.deadline {
                return Err(deadline_passed().into());
            }
            if let Some(name) = &item.missing {
                return Err(ErrorBody {
                    code: ErrorCode::BadRequest,
                    message: format!("no value for {name}: pass it when running the workflow"),
                }
                .into());
            }
            // When to stop looking for the step's element in a new document;
            // set once the page changed documents before any input was sent.
            let mut retry_until = None;
            let (read, acted) = loop {
                // An input step checks and dispatches, its target's resolution
                // included, under the tab's gate: no hold is claimed between.
                let gate_guard = if input { Some(gate.lock().await) } else { None };
                held(input, chord.as_ref())?;
                // A click, hover or drag would press or move the button the
                // caller holds down from a direct `down`.
                if matches!(
                    step,
                    Some(
                        Step::Click { .. }
                            | Step::Pointer {
                                gesture: Gesture::Click { .. }
                                    | Gesture::Hover { .. }
                                    | Gesture::Drag { .. },
                                ..
                            }
                    )
                ) {
                    holds.check_button_up(client)?;
                }
                let ran = runner.planned(item.action.clone(), &item.candidates).await;
                drop(gate_guard);
                let e = match ran {
                    Err(Failure::Moved(e)) if resolves => {
                        retry_until.get_or_insert_with(|| {
                            runner.deadline.min(Instant::now() + DEFAULT_WAIT)
                        });
                        e
                    }
                    // The new document may not have the element yet.
                    Err(Failure::Error(e))
                        if retry_until.is_some() && e.code == ErrorCode::NoMatch =>
                    {
                        e
                    }
                    Err(Failure::Moved(e)) => return Err(e.into()),
                    ran => break ran?,
                };
                if retry_until.is_some_and(|until| Instant::now() + POLL >= until) {
                    return Err(e.into());
                }
                tokio::time::sleep(POLL).await;
            };
            if let Some(post) = &item.post {
                runner.post(post, acted.as_deref()).await?;
            }
            Ok(read)
        }
        .await;
        match done {
            Ok(read) => {
                ran.passed += 1;
                if let Some(selector) = &runner.selector
                    && let Some(used) = crate::lock(selector).take()
                {
                    ran.selectors.push(used);
                }
                if let Some((url, mut text)) = read {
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
                // Now, as the tab can close before the workflow ends.
                let e = if hides {
                    let passwords = ctx.typed_passwords(tab).await;
                    crate::hidden_error(e, passwords, runner.known.as_deref())
                } else {
                    e
                };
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
    known: Option<Arc<Redactor>>,
    observe_snapshot: &'a ObserveSnapshot<'a>,
    observe_revealed: Option<&'a ObserveRevealed<'a>>,
    selector: Option<Mutex<Option<SelectorUse>>>,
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

    /// Runs one step: for an extract step, the URL and text it read, without
    /// the values to hide: a later cut could leave part of one.
    async fn step(&self, step: Step) -> Result<Option<(String, String)>, Failure> {
        match step {
            Step::Extract { target } => {
                self.needs(Capability::SnapshotRoot)?;
                let r = self.element(&target).await?;
                let (snap, hidden) = self
                    .ctx
                    .snapshot_and_hidden(self.tab, Some(&r))
                    .await
                    .map_err(|e| crate::fail(e.before_input()))?;
                // Now, as the tab can close before the workflow ends.
                let passwords = self.ctx.typed_passwords(self.tab).await;
                let passwords = passwords.map_err(crate::fail)?;
                let known = self.known.as_ref();
                let known = known.and_then(|r| r.over([&hidden[..]]));
                let (frame, mut own) = crate::scope::own_text(&snap.text);
                let mut url = frame.unwrap_or(snap.shown_url()).to_owned();
                if known.is_some() && snap.held.is_some() {
                    own = crate::scope::hide_marked(&own);
                    url = crate::scope::hide_marked_address(&url);
                }
                secrets::hide_address(&passwords, known.as_deref(), &mut url);
                let text: Vec<String> = quoted(&own).collect();
                let mut text = text.join("\n");
                if let Some(known) = known {
                    known.str(&mut text);
                }
                Ok(Some((url, text)))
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
            Step::SetViewport { size, .. } => {
                self.needs(Capability::SetViewport)?;
                let set = self.ctx.set_viewport(self.tab, size);
                set.await.map_err(crate::fail)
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
                self.poll(limit, describe(&until), Check::Condition(&until))
                    .await
            }
            Step::Assert { that } => {
                if self.holds(&that, self.deadline).await? {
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

    /// Runs a saved step: the element it acts on is found by `candidates`
    /// first, and a step none of them settles on does nothing.
    async fn planned(
        &self,
        action: Action,
        candidates: &[Candidate],
    ) -> Result<(Option<(String, String)>, Option<String>), Failure> {
        let step = match action {
            Action::History(history) => return self.history(history).await.map(|()| (None, None)),
            Action::Step(WorkflowStep { step, .. }) => step,
        };
        if candidates.is_empty() {
            return Ok((self.step(step).await?, None));
        }
        match step {
            // A saved condition with candidates is a visible or gone one.
            Step::Wait { until, timeout_ms } => {
                let visible = matches!(until, Condition::Visible(_));
                let limit = timeout_ms.map_or(DEFAULT_WAIT, Duration::from_millis);
                self.poll(
                    limit,
                    describe_candidates(visible),
                    Check::Candidates(candidates, visible),
                )
                .await
                .map(|()| (None, None))
            }
            Step::Assert { that } => {
                let visible = matches!(that, Condition::Visible(_));
                if self.holds_candidates(candidates, visible).await? {
                    return Ok((None, None));
                }
                Err(ErrorBody {
                    code: ErrorCode::AssertionFailed,
                    message: format!("expected {}", describe_candidates(visible)),
                }
                .into())
            }
            mut step => {
                let r = self.resolve(candidates).await.map_err(moved)?;
                *target_mut(&mut step).expect("candidates belong to a step with a target") =
                    Target::Ref(r.clone());
                Ok((self.step(step).await?, Some(r)))
            }
        }
    }

    async fn history(&self, history: History) -> Result<(), Failure> {
        self.needs(Capability::History)?;
        match history {
            History::Back => self.ctx.back(self.tab).await,
            History::Forward => self.ctx.forward(self.tab).await,
            History::Reload => self.ctx.reload(self.tab).await,
        }
        .map_err(crate::fail)
    }

    async fn check(&self, check: &Check<'_>, deadline: Instant) -> Result<bool, Failure> {
        match check {
            Check::Condition(condition) => self.holds(condition, deadline).await,
            Check::Candidates(candidates, visible) => {
                self.holds_candidates(candidates, *visible).await
            }
            Check::Exists(candidates, besides) => self.exists(candidates, *besides).await,
        }
    }

    /// Waits up to `limit` for `check` to hold, as a `wait` step does.
    async fn poll(&self, limit: Duration, what: String, check: Check<'_>) -> Result<(), Failure> {
        let asked = Instant::now() + limit;
        let deadline = asked.min(self.deadline);
        // The last check that failed only because the page was
        // navigating, reported if the wait runs out.
        let mut last = None;
        loop {
            let left = deadline.saturating_duration_since(tokio::time::Instant::now());
            // A check can sit behind a navigation; a takeover
            // meanwhile still ends the wait.
            let checking = tokio::time::timeout(left, self.check(&check, deadline));
            let checked = tokio::select! {
                checked = checking => checked,
                taken = self.taken() => return Err(taken.into()),
            };
            match checked {
                Ok(Ok(true)) => return Ok(()),
                Ok(Ok(false)) | Err(_) => {}
                Ok(Err(Failure::Error(e))) if check.navigating(&e) => last = Some(e),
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
                    message: format!("waited {} ms for {what}{during}", limit.as_millis()),
                }
                .into());
            }
            tokio::time::sleep(left.min(POLL)).await;
            (self.held)(false, None)?;
        }
    }

    /// A saved step's post-condition, which must hold within the default
    /// wait. `acted` is the ref of the element the step acted on.
    async fn post(&self, post: &Post, acted: Option<&str>) -> Result<(), Failure> {
        let waited = match post {
            Post::Url(part) => {
                let until = Condition::Url(part.clone());
                self.poll(DEFAULT_WAIT, describe(&until), Check::Condition(&until))
                    .await
            }
            Post::Visible(candidates) => {
                self.poll(
                    DEFAULT_WAIT,
                    describe_candidates(true),
                    Check::Exists(candidates, None),
                )
                .await
            }
            Post::Another(candidates) => {
                self.poll(
                    DEFAULT_WAIT,
                    "an element matching a saved candidate, other than the one the step acted \
                     on, to be visible"
                        .into(),
                    Check::Exists(candidates, acted),
                )
                .await
            }
        };
        waited.map_err(|failure| match failure {
            Failure::Error(mut e) if e.code == ErrorCode::Timeout => {
                e.message = format!("the step's saved post-condition failed: {}", e.message);
                e.into()
            }
            other => other,
        })
    }

    /// What one saved candidate matches now: its first element's ref, and
    /// whether it matches others too.
    async fn find(&self, candidate: &Candidate) -> Result<Option<(String, bool)>, Failure> {
        let selector = match candidate {
            Candidate::TestId(id) => test_id_selector(id),
            Candidate::Css(css) => css.clone(),
            Candidate::Role { role, name } => {
                self.needs(Capability::Snapshot)?;
                let read = self.ctx.snapshot_and_hidden(self.tab, None).await;
                let (snap, hidden) = read.map_err(crate::fail)?;
                // The page's own elements only: a saved step names no frame, and
                // another site's could have a control that looks the same.
                let mut named = crate::scope::refs(&snap.text)
                    .filter(|r| {
                        r.frame.is_none() && r.role == role && r.name.as_ref() == Some(name)
                    })
                    .map(|r| r.reference.to_owned());
                let found = named.next().map(|first| (first, named.next().is_some()));
                (self.observe_snapshot)(&snap, &hidden, found.is_some());
                return Ok(found);
            }
        };
        self.needs(Capability::Locate)?;
        let found = self.ctx.locate(self.tab, &selector).await;
        Ok(found.map_err(crate::fail)?.map(|f| (f.r#ref, f.more)))
    }

    /// The ref of the one element the saved candidates agree on. Every
    /// candidate is tried, so two that each match one element, but different
    /// ones, stop the step: neither is known to be the right one.
    async fn resolve(&self, candidates: &[Candidate]) -> Result<String, Failure> {
        let mut refs: Vec<String> = Vec::new();
        // The positions of the first candidate that matched one element and
        // of the first that matched several.
        let (mut unique, mut several) = (None, None);
        for (i, candidate) in candidates.iter().enumerate() {
            match self.find(candidate).await? {
                Some((r, false)) => {
                    refs.push(r);
                    unique.get_or_insert(i);
                }
                Some((_, true)) => {
                    several.get_or_insert(i);
                }
                None => {}
            }
        }
        refs.sort_unstable();
        refs.dedup();
        let several_first = several.is_some_and(|s| unique.is_none_or(|u| s < u));
        match refs.as_slice() {
            // A weaker candidate that still matches one element is not
            // enough when a stronger one stopped: the page changed.
            [_] if several_first && unique.is_some() => Err(ErrorBody {
                code: ErrorCode::AmbiguousMatch,
                message: "a stronger saved locator became ambiguous: it now matches more than \
                          one element, though a weaker one still matches one"
                    .into(),
            }
            .into()),
            [one] => Ok(one.clone()),
            [] if several.is_some() => Err(ErrorBody {
                code: ErrorCode::AmbiguousMatch,
                message: "more than one element matches each saved candidate that matches at all"
                    .into(),
            }
            .into()),
            [] => Err(ErrorBody {
                code: ErrorCode::NoMatch,
                message: "no element matches any saved candidate".into(),
            }
            .into()),
            _ => Err(ErrorBody {
                code: ErrorCode::AmbiguousMatch,
                message: format!(
                    "the saved candidates disagree: they match different elements ({})",
                    refs.join(", ")
                ),
            }
            .into()),
        }
    }

    /// Whether some candidate matches a visible element, `besides` aside. A
    /// post-condition only asks that the next step's target exists; whether
    /// it is the one element is for that step to judge. A candidate whose
    /// first match is `besides` does not count, even if it matches more.
    async fn exists(
        &self,
        candidates: &[Candidate],
        besides: Option<&str>,
    ) -> Result<bool, Failure> {
        for candidate in candidates {
            if let Some((r, _)) = self.find(candidate).await?
                && besides != Some(r.as_str())
                && self
                    .ctx
                    .is_visible(self.tab, &r)
                    .await
                    .map_err(crate::fail)?
            {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// Whether the element the candidates name is visible (`visible`) or
    /// gone. A missing element is not visible; several are an error.
    async fn holds_candidates(
        &self,
        candidates: &[Candidate],
        visible: bool,
    ) -> Result<bool, Failure> {
        let r = match self.resolve(candidates).await {
            Ok(r) => r,
            Err(Failure::Error(e)) if e.code == ErrorCode::NoMatch => return Ok(!visible),
            Err(e) => return Err(e),
        };
        match self.ctx.is_visible(self.tab, &r).await {
            Ok(shown) => Ok(shown == visible),
            Err(EngineError::StaleRef(_)) if !visible => Ok(true),
            Err(e) => Err(crate::fail(e)),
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
        let found = self.ctx.locate(self.tab, s).await;
        match found.map_err(|e| moved(crate::fail(e)))? {
            Some(found) if !found.more => {
                self.observe_selector(s, self.deadline).await;
                Ok(found.r#ref)
            }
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

    async fn observe_selector(&self, css: &str, deadline: Instant) {
        let Some(selector) = &self.selector else {
            return;
        };
        let css = if css.len() <= crate::site_brief::MAX_SELECTOR_BYTES {
            css.to_owned()
        } else {
            String::new()
        };
        // Leave time for the visibility check when a wait is near its deadline.
        let timeout =
            SELECTOR_URL_TIMEOUT.min(deadline.saturating_duration_since(Instant::now()) / 2);
        let url = if css.is_empty() || timeout.is_zero() {
            None
        } else {
            tokio::time::timeout(timeout, self.ctx.tab_info(self.tab))
                .await
                .ok()
                .and_then(Result::ok)
                .map(|info| info.url)
        };
        *crate::lock(selector) = Some(SelectorUse { css, url });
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
    async fn holds(&self, condition: &Condition, deadline: Instant) -> Result<bool, Failure> {
        match condition {
            Condition::Text(text) => {
                self.needs(Capability::Snapshot)?;
                let found = |snap: &clast_browser_engine::PageSnapshot| {
                    quoted(&snap.text).any(|s| shows(&s, text))
                };
                if self.observe_revealed.is_some() {
                    let shown = self.ctx.snapshot_with_revealed_passwords(self.tab, None);
                    if !found(&shown.await.map_err(crate::fail)?) {
                        return Ok(false);
                    }
                }
                let read = self.ctx.snapshot_and_hidden(self.tab, None).await;
                let read = read.map(|(snap, hidden)| {
                    let found = found(&snap);
                    (self.observe_snapshot)(&snap, &hidden, found);
                    found
                });
                if let Some(observe) = self.observe_revealed {
                    // The session's own snapshot had it. This one only tells
                    // the journal whether it may keep the text.
                    if !read.unwrap_or_default() {
                        observe(text);
                    }
                    return Ok(true);
                }
                read.map_err(crate::fail)
            }
            Condition::Url(part) => {
                let info = self.ctx.tab_info(self.tab).await.map_err(crate::fail)?;
                if info.url.contains(part.as_str()) {
                    return Ok(true);
                }
                // The other conditions read the page, which says so itself.
                if self.ctx.crashed(self.tab).await.map_err(crate::fail)? {
                    return Err(crate::fail(EngineError::PageCrashed));
                }
                Ok(false)
            }
            Condition::Visible(target) | Condition::Gone(target) => {
                let gone = matches!(condition, Condition::Gone(_));
                self.needs(Capability::Locate)?;
                let (r, given) = match target {
                    Target::Ref(r) => (r.clone(), true),
                    Target::Selector(s) => {
                        let found = self.locate(s).await?;
                        if found.is_some() || gone {
                            self.observe_selector(s, deadline).await;
                        }
                        let Some(r) = found else { return Ok(gone) };
                        (r, false)
                    }
                };
                // A given ref of an older document names nothing on this
                // one. A selector's fresh ref going stale means the page
                // navigated mid-check: the selector must be resolved again.
                match self.ctx.is_visible(self.tab, &r).await {
                    Ok(visible) => Ok(visible != gone),
                    Err(EngineError::StaleRef(_)) if given && gone => Ok(true),
                    Err(e) => Err(crate::fail(e)),
                }
            }
        }
    }
}

/// A failed lookup of the element a step acts on, before the step sent
/// anything: one that saw two documents can be repeated.
fn moved(failure: Failure) -> Failure {
    match failure {
        Failure::Error(e) if e.code == ErrorCode::Engine && e.message.contains("navigated") => {
            Failure::Moved(e)
        }
        other => other,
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

/// What a poll waits for: a workflow condition, or the visibility of the
/// element a step's saved candidates name.
enum Check<'a> {
    Condition(&'a Condition),
    Candidates(&'a [Candidate], bool),
    /// Some candidate matches a visible element, other than the one with
    /// this ref when there is one.
    Exists(&'a [Candidate], Option<&'a str>),
}

impl Check<'_> {
    /// Whether an error means the page was changing documents under the
    /// check, worth another try. The ref the candidates just resolved to
    /// going stale is that.
    fn navigating(&self, e: &ErrorBody) -> bool {
        match self {
            Check::Condition(condition) => navigating(e, condition),
            Check::Candidates(..) | Check::Exists(..) => match e.code {
                ErrorCode::Engine => e.message.contains("navigated"),
                ErrorCode::StaleRef => true,
                _ => false,
            },
        }
    }
}

fn describe_candidates(visible: bool) -> String {
    if visible {
        "an element matching a saved candidate to be visible".into()
    } else {
        "no visible element to match the saved candidates".into()
    }
}

/// The CSS selector for a test id: the attributes the engine reads one from.
pub(crate) fn test_id_selector(id: &str) -> String {
    let quoted = id
        .replace('\\', "\\\\")
        .replace('"', "\\\"")
        .replace('\n', "\\a ");
    ["data-testid", "data-test", "data-cy"]
        .map(|attribute| format!("[{attribute}=\"{quoted}\"]"))
        .join(",")
}

/// Whether a snapshot string shows `text`. A part of the mark is no text of
/// the page, so each mark counts as one character, which no page can hold.
fn shows(shown: &str, text: &str) -> bool {
    let whole = |s: &str| s.replace(SECRET_MARK, "\0");
    !text.contains('\0') && whole(shown).contains(&whole(text))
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
            note_capture: None,
        }
    }

    #[test]
    fn a_text_check_finds_the_whole_secret_mark_or_none_of_it() {
        let shown = "Typed [secret] today";
        for text in ["Typed", "Typed ", " today", "[secret]", "Typed [secret] t"] {
            assert!(shows(shown, text), "{text}");
        }
        for text in ["Typed [secr", "cret] today", "secret", "Typed  today", "\0"] {
            assert!(!shows(shown, text), "{text}");
        }
        assert!(!shows("[secret] [secret]", "[secret] [sec"));
        assert!(shows("The secret garden", "secret"));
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
        use clast_browser_engine_fake::FakeEngine;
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
            &|_, _, _| {},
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
        use clast_browser_engine_fake::FakeEngine;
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
        let run = run(
            &ctx,
            caps,
            &tab,
            &held,
            &holds,
            "t1",
            steps,
            &none,
            &|_, _, _| {},
        );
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

    /// A saved step's post-condition must hold before the run goes on.
    #[tokio::test(start_paused = true)]
    async fn a_failed_post_condition_stops_the_run_at_its_step() {
        use clast_browser_engine::Engine as _;
        use clast_browser_engine_fake::FakeEngine;
        let engine = FakeEngine;
        let ctx = engine.create_context().await.unwrap();
        let tab = ctx.open_tab(Some("http://fixture.test/a")).await.unwrap();
        let holds = crate::holds::Holds::default();
        let planned = |post: Post| Planned {
            post: Some(post),
            ..Planned::from(Step::Sleep { ms: 1 })
        };
        let items = vec![
            planned(Post::Url("fixture.test/a".into())),
            planned(Post::Visible(vec![Candidate::Css("button".into())])),
            planned(Post::Visible(vec![Candidate::Css("nothing".into())])),
            Planned::from(Step::Sleep { ms: 1 }),
        ];
        let ran = run_planned(
            &ctx,
            engine.capabilities(),
            &tab,
            &|_, _| Ok(()),
            &holds,
            "t1",
            items,
            &BTreeMap::new(),
            None,
            true,
            &|_, _, _| {},
            false,
            None,
        )
        .await;
        let Some((3, Failure::Error(e))) = &ran.failed else {
            panic!("step 3 should fail its post-condition")
        };
        assert_eq!(e.code, ErrorCode::Timeout);
        assert!(e.message.contains("post-condition"), "{}", e.message);
        assert_eq!((ran.passed, ran.not_executed.as_slice()), (2, &[4][..]));
    }

    /// A post-condition asks only that the next target exists: several
    /// matches are for the step that acts on it to refuse.
    #[tokio::test(start_paused = true)]
    async fn a_post_condition_holds_when_its_target_matches_more_than_once() {
        use clast_browser_engine::Engine as _;
        use clast_browser_engine_fake::FakeEngine;
        let engine = FakeEngine;
        let ctx = engine.create_context().await.unwrap();
        let tab = ctx.open_tab(Some("http://fixture.test/a")).await.unwrap();
        let holds = crate::holds::Holds::default();
        let items = vec![
            Planned {
                post: Some(Post::Visible(vec![Candidate::Css("twins".into())])),
                ..Planned::from(Step::Sleep { ms: 1 })
            },
            Planned::from(Step::Sleep { ms: 1 }),
        ];
        let ran = run_planned(
            &ctx,
            engine.capabilities(),
            &tab,
            &|_, _| Ok(()),
            &holds,
            "t1",
            items,
            &BTreeMap::new(),
            None,
            true,
            &|_, _, _| {},
            false,
            None,
        )
        .await;
        assert!(ran.failed.is_none());
        assert_eq!(ran.passed, 2);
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
