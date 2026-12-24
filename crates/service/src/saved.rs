//! Saved workflows: a passing part of a journaled run, written as a file
//! the service replays without an agent. [`convert`] turns retained
//! journal events into the file; [`plan`] turns a loaded file and a
//! replay's variables into the steps [`crate::workflow`] runs.
//!
//! A step keeps today's workflow fields, except that an element target
//! becomes `candidates` (tried in order, see [`Candidate`]) and a step may
//! carry a `post` condition. Nothing but what the journal already holds is
//! written: typed values are `{value_N}` variables and secrets are
//! `secret_N` references.

use clast_browser_os::files::{self, Private as _};
use std::collections::{BTreeMap, HashSet};
use std::fs::{self, OpenOptions};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};

use clast_browser_protocol::{
    Condition, ErrorBody, ErrorCode, Gesture, JournalCondition, JournalEvent, JournalStep,
    JournalTarget, MAX_SECRETS, Origin, SAVED_WORKFLOW_VERSION, SECRET_MARK, SecretValue, Step,
    Target, Text, Unit, WorkflowStep,
};
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use serde_json::{Value, json};

use crate::workflow::MAX_STEPS;

/// The directory below the service's state directory.
const DIR: &str = "workflows";
/// Most bytes of a saved file the service reads.
const MAX_FILE_BYTES: u64 = 4 << 20;

/// One way to find the element a step acts on. A candidate counts only
/// when it matches exactly one element.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Candidate {
    /// The page's `data-testid`, `data-test` or `data-cy`: the attributes
    /// the engine reads a test id from.
    TestId(String),
    Css(String),
    /// The role and exact name a snapshot of the tab shows.
    Role {
        role: String,
        name: String,
    },
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawCandidate {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    test_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    css: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    role: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    name: Option<String>,
}

impl TryFrom<RawCandidate> for Candidate {
    type Error = &'static str;

    fn try_from(raw: RawCandidate) -> Result<Self, Self::Error> {
        match raw {
            RawCandidate {
                test_id: Some(id),
                css: None,
                role: None,
                name: None,
            } => Ok(Self::TestId(id)),
            RawCandidate {
                test_id: None,
                css: Some(css),
                role: None,
                name: None,
            } => Ok(Self::Css(css)),
            RawCandidate {
                test_id: None,
                css: None,
                role: Some(role),
                name: Some(name),
            } => Ok(Self::Role { role, name }),
            _ => Err("a candidate is a test_id, a css selector, or a role with its name"),
        }
    }
}

impl From<&Candidate> for RawCandidate {
    fn from(candidate: &Candidate) -> Self {
        let mut raw = Self {
            test_id: None,
            css: None,
            role: None,
            name: None,
        };
        match candidate {
            Candidate::TestId(id) => raw.test_id = Some(id.clone()),
            Candidate::Css(css) => raw.css = Some(css.clone()),
            Candidate::Role { role, name } => {
                raw.role = Some(role.clone());
                raw.name = Some(name.clone());
            }
        }
        raw
    }
}

impl Serialize for Candidate {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        RawCandidate::from(self).serialize(s)
    }
}

impl<'de> Deserialize<'de> for Candidate {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        RawCandidate::deserialize(d)?
            .try_into()
            .map_err(serde::de::Error::custom)
    }
}

/// What must hold after a step before the next one runs.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Post {
    /// The tab's URL contains this text.
    Url(String),
    /// An element the candidates name is visible.
    Visible(Vec<Candidate>),
    /// As `Visible`, but not the element the step acted on: the recording's
    /// next step acted on another one, so the step's own target matching
    /// still is the page before the step's effect.
    Another(Vec<Candidate>),
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawPost {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    visible: Option<Vec<Candidate>>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    another: bool,
}

impl Serialize for Post {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        match self {
            Self::Url(url) => RawPost {
                url: Some(url.clone()),
                visible: None,
                another: false,
            },
            Self::Visible(candidates) | Self::Another(candidates) => RawPost {
                url: None,
                visible: Some(candidates.clone()),
                another: matches!(self, Self::Another(_)),
            },
        }
        .serialize(s)
    }
}

impl<'de> Deserialize<'de> for Post {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        match RawPost::deserialize(d)? {
            RawPost {
                url: Some(url),
                visible: None,
                another: false,
            } => Ok(Self::Url(url)),
            RawPost {
                url: None,
                visible: Some(c),
                another,
            } if !c.is_empty() => Ok(if another {
                Self::Another(c)
            } else {
                Self::Visible(c)
            }),
            _ => Err(serde::de::Error::custom(
                "a post is a url, or visible with at least one candidate",
            )),
        }
    }
}

/// A history step a workflow does not have: saved files do.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum History {
    Back,
    Forward,
    Reload,
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Action {
    Step(WorkflowStep),
    History(History),
}

/// One step as the runner takes it: what to do, how to find its element,
/// what must hold afterwards, and the variable it needs and was not given
/// (the run stops at the step, not up front).
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Planned {
    pub(crate) action: Action,
    /// When not empty, the step's target is the placeholder `*` and these
    /// find the element, or for a `visible` or `gone` condition, the one the
    /// condition looks at.
    pub(crate) candidates: Vec<Candidate>,
    pub(crate) post: Option<Post>,
    pub(crate) missing: Option<String>,
}

impl From<Step> for Planned {
    fn from(step: Step) -> Self {
        WorkflowStep::from(step).into()
    }
}

impl From<WorkflowStep> for Planned {
    fn from(step: WorkflowStep) -> Self {
        Self {
            action: Action::Step(step),
            candidates: Vec::new(),
            post: None,
            missing: None,
        }
    }
}

/// The element target of a step, where it has one.
pub(crate) fn target_mut(step: &mut Step) -> Option<&mut Target> {
    match step {
        Step::Click { target }
        | Step::Type { target, .. }
        | Step::Fill { target, .. }
        | Step::Pointer { target, .. }
        | Step::SelectOption { target, .. }
        | Step::Extract { target } => Some(target),
        Step::Press { target, .. } | Step::Paste { target, .. } => target.as_mut(),
        Step::Wait { until: c, .. } | Step::Assert { that: c } => match c {
            Condition::Visible(target) | Condition::Gone(target) => Some(target),
            _ => None,
        },
        Step::Navigate { .. } | Step::SetViewport { .. } | Step::Sleep { .. } => None,
    }
}

impl Planned {
    fn from_json(value: Value) -> Result<Self, String> {
        let Value::Object(mut object) = value else {
            return Err("a step is an object".into());
        };
        let candidates = object.remove("candidates");
        let post = match object.remove("post") {
            Some(post) => Some(serde_json::from_value(post).map_err(|e| format!("post: {e}"))?),
            None => None,
        };
        let history = match object.get("step").and_then(Value::as_str) {
            Some("back") => Some(History::Back),
            Some("forward") => Some(History::Forward),
            Some("reload") => Some(History::Reload),
            _ => None,
        };
        if let Some(history) = history {
            if object.len() > 1 || candidates.is_some() {
                return Err("a history step takes no other field".into());
            }
            return Ok(Self {
                action: Action::History(history),
                candidates: Vec::new(),
                post,
                missing: None,
            });
        }
        // A condition's target holds the candidates: `"visible":{"candidates":[..]}`.
        let mut found = candidates;
        let mut inner_found = false;
        for key in ["visible", "gone"] {
            if let Some(Value::Object(inner)) = object.get_mut(key)
                && let Some(c) = inner.remove("candidates")
            {
                if found.is_some() || !inner.is_empty() {
                    return Err(format!("{key} takes only candidates"));
                }
                inner.insert("selector".into(), json!("*"));
                found = Some(c);
                inner_found = true;
            }
        }
        let candidates: Vec<Candidate> = match found {
            Some(c) => serde_json::from_value(c).map_err(|e| format!("candidates: {e}"))?,
            None => Vec::new(),
        };
        if !candidates.is_empty() && (object.contains_key("selector") || object.contains_key("ref"))
        {
            return Err(
                "a step names its element by candidates, not also by ref or selector".into(),
            );
        }
        if !candidates.is_empty() && !inner_found {
            object.insert("selector".into(), json!("*"));
        }
        let mut step: WorkflowStep =
            serde_json::from_value(Value::Object(object)).map_err(|e| e.to_string())?;
        let has_target = target_mut(&mut step.step).is_some();
        if has_target && candidates.is_empty() {
            return Err("a step that acts on an element needs candidates".into());
        }
        if !has_target && !candidates.is_empty() {
            return Err("this step takes no candidates".into());
        }
        Ok(Self {
            action: Action::Step(step),
            candidates,
            post,
            missing: None,
        })
    }

    fn to_json(&self) -> Value {
        let mut value = match &self.action {
            Action::History(h) => json!({"step": match h {
                History::Back => "back",
                History::Forward => "forward",
                History::Reload => "reload",
            }}),
            Action::Step(step) => {
                let mut value = serde_json::to_value(step).expect("a step serializes");
                if !self.candidates.is_empty() {
                    let found = json!({ "candidates": self.candidates });
                    let object = value.as_object_mut().expect("a step is an object");
                    match ["visible", "gone"]
                        .iter()
                        .find(|k| object.contains_key(**k))
                    {
                        Some(key) => {
                            object.insert((*key).into(), found);
                        }
                        None => {
                            object.remove("selector");
                            object.remove("ref");
                            object.insert("candidates".into(), found["candidates"].clone());
                        }
                    }
                }
                value
            }
        };
        if let Some(post) = &self.post {
            value["post"] = serde_json::to_value(post).expect("a post serializes");
        }
        value
    }
}

impl Serialize for Planned {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        self.to_json().serialize(s)
    }
}

impl<'de> Deserialize<'de> for Planned {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        Self::from_json(Strict::deserialize(d)?.0).map_err(serde::de::Error::custom)
    }
}

/// A JSON value that refuses a repeated key at any depth, which a
/// [`Value`] would resolve to the last one without a word.
struct Strict(Value);

impl<'de> Deserialize<'de> for Strict {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        use serde::de::{MapAccess, SeqAccess, Visitor};
        struct Walk;
        impl<'de> Visitor<'de> for Walk {
            type Value = Value;

            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("a JSON value")
            }

            fn visit_bool<E>(self, v: bool) -> Result<Value, E> {
                Ok(Value::Bool(v))
            }

            fn visit_i64<E>(self, v: i64) -> Result<Value, E> {
                Ok(v.into())
            }

            fn visit_u64<E>(self, v: u64) -> Result<Value, E> {
                Ok(v.into())
            }

            fn visit_f64<E: serde::de::Error>(self, v: f64) -> Result<Value, E> {
                serde_json::Number::from_f64(v)
                    .map(Value::Number)
                    .ok_or_else(|| E::custom("a number JSON cannot hold"))
            }

            fn visit_str<E>(self, v: &str) -> Result<Value, E> {
                Ok(Value::String(v.to_owned()))
            }

            fn visit_unit<E>(self) -> Result<Value, E> {
                Ok(Value::Null)
            }

            fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Value, A::Error> {
                let mut items = Vec::new();
                while let Some(Strict(item)) = seq.next_element()? {
                    items.push(item);
                }
                Ok(Value::Array(items))
            }

            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Value, A::Error> {
                let mut object = serde_json::Map::new();
                while let Some(key) = map.next_key::<String>()? {
                    let Strict(value) = map.next_value()?;
                    if object.insert(key.clone(), value).is_some() {
                        return Err(serde::de::Error::custom(format!("duplicate field `{key}`")));
                    }
                }
                Ok(Value::Object(object))
            }
        }
        d.deserialize_any(Walk).map(Strict)
    }
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Saved {
    version: u32,
    name: String,
    source: Source,
    variables: Vec<String>,
    secrets: Vec<String>,
    steps: Vec<Planned>,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Source {
    session: String,
    from: String,
    to: String,
}

impl Saved {
    pub(crate) fn variables(&self) -> &[String] {
        &self.variables
    }

    pub(crate) fn secrets(&self) -> &[String] {
        &self.secrets
    }

    pub(crate) fn len(&self) -> usize {
        self.steps.len()
    }
}

/// 1 to 64 of `a-z`, `0-9`, `_` and `-`, starting with a letter or digit.
pub(crate) fn valid_name(name: &str) -> bool {
    name.len() <= 64
        && name
            .bytes()
            .next()
            .is_some_and(|b| b.is_ascii_lowercase() || b.is_ascii_digit())
        && name
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_' || b == b'-')
}

fn bad(message: impl Into<String>) -> ErrorBody {
    ErrorBody {
        code: ErrorCode::BadRequest,
        message: message.into(),
    }
}

/// The variable a placeholder such as `{value_N}` at the start of `tail`
/// names.
fn name_at(tail: &str) -> Option<&str> {
    let rest = tail.strip_prefix('{')?;
    let end = rest.find('}')?;
    let name = &rest[..end];
    is_variable(name).then_some(name)
}

/// Whether `name` is one a saved workflow gives its variables: `value_N`
/// for a typed value, `url_N` and `text_N` for what the journal hid or cut.
fn is_variable(name: &str) -> bool {
    ["value_", "url_", "text_"]
        .iter()
        .any(|prefix| numbered(name, prefix))
}

/// Whether `name` is `prefix` and digits.
fn numbered(name: &str, prefix: &str) -> bool {
    name.strip_prefix(prefix)
        .is_some_and(|d| !d.is_empty() && d.bytes().all(|b| b.is_ascii_digit()))
}

/// The variables whose placeholders are in `text`.
fn variables_in(text: &str) -> impl Iterator<Item = &str> {
    text.match_indices('{')
        .filter_map(|(at, _)| name_at(&text[at..]))
}

/// The `{value_N}` placeholders in `text`, as `value_N`. The journal writes
/// no other kind: a `{text_1}` is the page's own.
fn placeholders(text: &str) -> impl Iterator<Item = &str> {
    variables_in(text).filter(|name| numbered(name, "value_"))
}

/// Whether a recorded URL is a full URL: an origin serializes without a
/// path, a full URL always has one.
fn is_full_url(raw: &str) -> bool {
    raw.split_once("://")
        .is_some_and(|(_, rest)| rest.contains('/'))
}

/// A recorded string that may stand in a locator: one that holds a
/// variable or a secret mark was a typed value, not the page's.
fn locator(text: &str) -> bool {
    !text.contains("{value_") && !text.contains(SECRET_MARK)
}

/// Whether a recorded test id is what the page holds. The engine collapses
/// whitespace and cuts a value at 64 UTF-16 units (`describe.js`), so one
/// with a space or past the cut may name another element than the page's
/// own, such as a twin that differs only in its spacing.
fn exact_test_id(id: &str) -> bool {
    id.len() < 64 && id.bytes().all(|b| b.is_ascii_graphic())
}

fn candidates(target: &JournalTarget) -> Vec<Candidate> {
    let mut found = Vec::new();
    if let Some(id) = target
        .test_id
        .as_deref()
        .filter(|t| locator(t) && exact_test_id(t))
    {
        found.push(Candidate::TestId(id.to_owned()));
    }
    if let Some(css) = target.css.as_deref().filter(|c| locator(c)) {
        found.push(Candidate::Css(css.to_owned()));
    }
    if let (Some(role), Some(name)) = (&target.role, &target.name)
        && locator(role)
        && locator(name)
    {
        found.push(Candidate::Role {
            role: role.clone(),
            name: name.clone(),
        });
    }
    found
}

/// What a journal event or a workflow event's step says, for [`one`].
struct Parts<'a> {
    op: &'a str,
    target: Option<&'a JournalTarget>,
    url: Option<&'a str>,
    value: Option<&'a str>,
    key: Option<&'a str>,
    option: Option<&'a str>,
    gesture: Option<&'a Gesture>,
    origin: Option<Origin>,
    unit: Option<Unit>,
    ms: Option<u64>,
    timeout_ms: Option<u64>,
    until: Option<&'a JournalCondition>,
    viewport: Option<&'a str>,
    /// The page the event acted on, from the event's own URL.
    page: Option<&'a str>,
    /// The element it acted on: its document revision and ref.
    element: Option<(u64, &'a str)>,
}

impl<'a> Parts<'a> {
    fn of_event(e: &'a JournalEvent) -> Self {
        let acts = matches!(
            e.op.as_str(),
            "click" | "type" | "fill" | "paste" | "press" | "select_option" | "pointer"
        );
        Self {
            op: &e.op,
            target: e.target.as_ref(),
            url: e.url.as_deref(),
            value: e.value.as_deref(),
            key: e.key.as_deref(),
            option: e.option.as_deref(),
            gesture: e.gesture.as_ref(),
            origin: e.origin,
            unit: e.unit,
            ms: None,
            timeout_ms: None,
            until: None,
            viewport: e.viewport.as_deref(),
            page: e.url.as_deref().filter(|_| acts),
            element: e
                .revision
                .zip(e.target.as_ref().and_then(|t| t.r#ref.as_deref())),
        }
    }

    fn owned_element(&self) -> Option<(u64, String)> {
        self.element.map(|(revision, r)| (revision, r.to_owned()))
    }

    /// A step of a workflow event recorded at `revision`.
    fn of_step(s: &'a JournalStep, revision: Option<u64>) -> Self {
        Self {
            op: &s.step,
            target: s.target.as_ref(),
            url: s.url.as_deref(),
            value: s.value.as_deref(),
            key: s.key.as_deref(),
            option: s.option.as_deref(),
            gesture: s.gesture.as_ref(),
            origin: s.origin,
            unit: s.unit,
            ms: s.ms,
            timeout_ms: s.timeout_ms,
            until: s.until.as_ref(),
            viewport: s.viewport.as_deref(),
            page: None,
            element: revision.zip(s.target.as_ref().and_then(|t| t.r#ref.as_deref())),
        }
    }
}

struct Draft {
    planned: Planned,
    /// A full URL of the page the step acted on.
    page: Option<String>,
    /// Whether its candidates name an element a later step can wait for.
    waitable: bool,
}

#[derive(Default)]
struct Builder {
    /// The names of variables that recorded texts show.
    shown: HashSet<String>,
    variables: Vec<String>,
    /// The origins `{url_N}` stand for, with their variables.
    origins: Vec<(String, String)>,
    secrets: Vec<String>,
}

impl Builder {
    fn scan(&mut self, text: &str) {
        for name in placeholders(text) {
            if !self.variables.iter().any(|v| v == name) {
                self.variables.push(name.to_owned());
            }
        }
    }

    fn text(&mut self, raw: &str) -> Text {
        if raw == SECRET_MARK {
            self.secrets
                .push(format!("secret_{}", self.secrets.len() + 1));
            return Text::Secret(self.secrets.last().expect("just pushed").clone());
        }
        self.scan(raw);
        Text::Plain(raw.to_owned())
    }

    /// A new variable: the first `prefix` and number that no other one has
    /// and no recorded text shows, which a replay would replace too.
    fn variable(&mut self, prefix: &str) -> String {
        let name = (1..)
            .map(|n| format!("{prefix}{n}"))
            .find(|name| !self.variables.contains(name) && !self.shown.contains(name))
            .expect("a number is free");
        self.variables.push(name.clone());
        name
    }

    /// The `{url_N}` variable standing for a URL recorded as an origin only,
    /// the same one for the same origin. Hidden ones can differ.
    fn origin(&mut self, origin: &str) -> String {
        let same = |(o, _): &&(String, String)| o == origin && !origin.contains(SECRET_MARK);
        let name = match self.origins.iter().find(same) {
            Some((_, name)) => name.clone(),
            None => {
                let name = self.variable("url_");
                self.origins.push((origin.to_owned(), name.clone()));
                name
            }
        };
        format!("{{{name}}}")
    }

    /// The `{text_N}` variable standing for a text the journal hid. Each is
    /// its own, as two hidden ones can differ.
    fn hidden_text(&mut self) -> String {
        format!("{{{}}}", self.variable("text_"))
    }

    fn plain(&mut self, raw: &str) -> String {
        self.scan(raw);
        raw.to_owned()
    }

    /// The step `parts` replays, or `None` for an event that needs none.
    fn one(&mut self, parts: &Parts<'_>) -> Result<Option<Draft>, String> {
        let placeholder = || Target::Selector("*".into());
        let need = |what: &'static str, v: Option<&str>| {
            v.map(str::to_owned)
                .ok_or(format!("its {what} was not recorded"))
        };
        let found = match parts.target {
            Some(t) if t.frame.is_some() => {
                return Err(
                    "its target is inside a frame, where a saved step finds nothing".into(),
                );
            }
            Some(t) => {
                let found = candidates(t);
                if found.is_empty() {
                    return Err(
                        "no test id, selector or role and name was recorded for its target".into(),
                    );
                }
                found
            }
            None => Vec::new(),
        };
        let element = |step: Step, waitable: bool| -> Result<Draft, String> {
            if found.is_empty() {
                return Err("its target was not recorded".into());
            }
            Ok(Draft {
                planned: Planned {
                    candidates: found.clone(),
                    ..Planned::from(step)
                },
                page: parts.page.map(str::to_owned),
                waitable,
            })
        };
        let optional = |step: Step| Draft {
            planned: Planned {
                candidates: found.clone(),
                ..Planned::from(step)
            },
            page: parts.page.map(str::to_owned),
            waitable: !found.is_empty(),
        };
        let draft = match parts.op {
            "navigate" | "open_tab" => {
                let Some(url) = parts.url else {
                    if parts.op == "open_tab" {
                        return Ok(None);
                    }
                    return Err("its URL was not recorded".into());
                };
                // An origin only (`journal.full_urls` was off) has no path to
                // replay: the replay supplies the whole URL.
                let url = if is_full_url(url) {
                    self.plain(url)
                } else {
                    self.origin(url)
                };
                Draft {
                    planned: Step::Navigate { url }.into(),
                    page: None,
                    waitable: false,
                }
            }
            "click" => element(
                Step::Click {
                    target: placeholder(),
                },
                true,
            )?,
            "type" | "fill" => {
                let text = self.text(&need("value", parts.value)?);
                let target = placeholder();
                let step = if parts.op == "type" {
                    Step::Type { target, text }
                } else {
                    Step::Fill { target, text }
                };
                element(step, true)?
            }
            "paste" => {
                let text = self.text(&need("value", parts.value)?);
                let target = (!found.is_empty()).then(placeholder);
                optional(Step::Paste { target, text })
            }
            "press" => {
                let key = need(
                    "key (only named keys and Control, Alt or Meta chords are recorded)",
                    parts.key,
                )?;
                let target = (!found.is_empty()).then(placeholder);
                optional(Step::Press { target, key })
            }
            "select_option" => {
                let option = self.plain(&need("option", parts.option)?);
                element(
                    Step::SelectOption {
                        target: placeholder(),
                        option,
                    },
                    true,
                )?
            }
            "pointer" => {
                let gesture = parts
                    .gesture
                    .cloned()
                    .ok_or("its gesture was not recorded")?;
                if matches!(
                    gesture,
                    Gesture::Down { .. } | Gesture::Move { .. } | Gesture::Up { .. }
                ) {
                    return Err("down, move and up hold the pointer across calls, which a \
                         workflow cannot"
                        .into());
                }
                element(
                    Step::Pointer {
                        target: placeholder(),
                        gesture,
                        origin: parts.origin.unwrap_or_default(),
                        unit: parts.unit.unwrap_or_default(),
                    },
                    true,
                )?
            }
            "extract" => element(
                Step::Extract {
                    target: placeholder(),
                },
                true,
            )?,
            "set_viewport" => {
                let size = parts.viewport.ok_or("its viewport was not recorded")?;
                let size = clast_browser_protocol::parse_viewport(size)?;
                Draft {
                    planned: Step::SetViewport {
                        reset: size.is_none(),
                        size,
                    }
                    .into(),
                    page: None,
                    waitable: false,
                }
            }
            "sleep" => Draft {
                planned: Step::Sleep {
                    ms: parts.ms.ok_or("its ms was not recorded")?,
                }
                .into(),
                page: None,
                waitable: false,
            },
            "wait" | "assert" => {
                let until = parts.until.ok_or("its condition was not recorded")?;
                let text = || {
                    until
                        .text
                        .clone()
                        .ok_or(format!("its {} text was not recorded", until.kind))
                };
                let condition = match until.kind.as_str() {
                    "text" => {
                        let text = text()?;
                        // Any hidden value in a snapshot reads as the mark.
                        Condition::Text(if text.contains(SECRET_MARK) {
                            self.hidden_text()
                        } else {
                            self.plain(&text)
                        })
                    }
                    "url" => {
                        let url = text()?;
                        // The page's address never holds the mark: a replay
                        // gives it, like one recorded as an origin only.
                        Condition::Url(if url.contains(SECRET_MARK) {
                            self.origin(&url)
                        } else {
                            self.plain(&url)
                        })
                    }
                    "visible" => Condition::Visible(placeholder()),
                    "gone" => Condition::Gone(placeholder()),
                    other => return Err(format!("its condition {other:?} is unknown")),
                };
                let step = if parts.op == "wait" {
                    Step::Wait {
                        until: condition,
                        timeout_ms: parts.timeout_ms,
                    }
                } else {
                    Step::Assert { that: condition }
                };
                let element_condition = matches!(
                    &step,
                    Step::Wait {
                        until: Condition::Visible(_) | Condition::Gone(_),
                        ..
                    } | Step::Assert {
                        that: Condition::Visible(_) | Condition::Gone(_)
                    }
                );
                if element_condition && found.is_empty() {
                    return Err("its target was not recorded".into());
                }
                Draft {
                    planned: Planned {
                        candidates: if element_condition {
                            found.clone()
                        } else {
                            Vec::new()
                        },
                        ..Planned::from(step)
                    },
                    page: None,
                    waitable: false,
                }
            }
            "back" | "forward" | "reload" => Draft {
                planned: Planned {
                    action: Action::History(match parts.op {
                        "back" => History::Back,
                        "forward" => History::Forward,
                        _ => History::Reload,
                    }),
                    candidates: Vec::new(),
                    post: None,
                    missing: None,
                },
                page: None,
                waitable: false,
            },
            "upload" => return Err("a file upload sends file bytes the journal never keeps".into()),
            "answer_dialog" => return Err("a dialog's answer has no workflow step".into()),
            "key_down" | "key_up" => {
                return Err("a held key crosses calls, which a workflow cannot".into());
            }
            "pick_start" | "pick_cancel" => return Err("a pick is the person's, not a step".into()),
            "close_tab" | "stop" => return Err("it has no workflow step".into()),
            other => return Err(format!("{other} has no workflow step")),
        };
        Ok(Some(draft))
    }
}

/// The saved workflow `name` for `events`, the retained events of one run in
/// order, or why one of them cannot be replayed.
pub(crate) fn convert(
    events: &[JournalEvent],
    following: &[JournalEvent],
    name: &str,
    session: &str,
) -> Result<Saved, String> {
    let (first, last) = (events.first().ok_or("no events")?, events.last().ok_or("")?);
    let mut tabs: Vec<&str> = Vec::new();
    for tab in events.iter().filter_map(|e| e.tab.as_deref()) {
        if !tabs.contains(&tab) {
            tabs.push(tab);
        }
    }
    if tabs.len() > 1 {
        return Err(format!(
            "the events span tabs {}; a saved workflow runs on one tab",
            tabs.join(", ")
        ));
    }
    // The first later event of the tab, when the journal kept one.
    let next = tabs
        .first()
        .and_then(|tab| following.iter().find(|e| e.tab.as_deref() == Some(tab)));
    let mut builder = Builder {
        shown: variables_in(&json!([events, next]).to_string())
            .map(str::to_owned)
            .collect(),
        ..Builder::default()
    };
    let mut drafts = Vec::new();
    for event in events {
        let mut add = |parts: Parts<'_>, what: String| {
            match builder.one(&parts) {
                Ok(Some(draft)) => drafts.push((draft, parts.owned_element())),
                Ok(None) => {}
                Err(why) => return Err(format!("event {what}: {why}")),
            }
            Ok(())
        };
        if event.op == "workflow" {
            for (i, step) in event.steps.iter().flatten().enumerate() {
                let what = format!("{} (workflow step {}, {})", event.id, i + 1, step.step);
                add(Parts::of_step(step, event.revision), what)?;
            }
        } else {
            add(
                Parts::of_event(event),
                format!("{} ({})", event.id, event.op),
            )?;
        }
    }
    // The last step ends where the next event acts.
    let after = next.and_then(|event| {
        let step = event.steps.iter().flatten().next();
        let parts = match (event.op.as_str(), step) {
            ("workflow", Some(step)) => Parts::of_step(step, event.revision),
            ("workflow", None) => return None,
            _ => Parts::of_event(event),
        };
        let draft = Builder::default().one(&parts).ok().flatten()?;
        Some((draft, parts.owned_element()))
    });
    // A step ends when the next one can act: on its page, or on an element
    // it needs. A navigation's URL is where it goes, not where the step before
    // ends, so it is not used.
    for i in 0..drafts.len() {
        let Some((next, next_element)) = drafts.get(i + 1).or(after.as_ref()) else {
            continue;
        };
        // When the recording shows the next step acting on another element
        // than this one, this step's own target is no sign of its effect: a
        // wizard's pages can share a test id at one URL.
        let another = matches!((&drafts[i].1, next_element), (Some(a), Some(b)) if a != b);
        // Nor is the URL the step was already on.
        let url = next.page.as_deref().filter(|url| {
            is_full_url(url) && !(another && drafts[i].0.page.as_deref() == Some(*url))
        });
        let post = match (url, next.waitable) {
            (Some(url), _) => Some(Post::Url(builder.plain(url))),
            (None, true) if another => Some(Post::Another(next.planned.candidates.clone())),
            (None, true) => Some(Post::Visible(next.planned.candidates.clone())),
            _ => None,
        };
        drafts[i].0.planned.post = post;
    }
    let steps: Vec<Planned> = drafts.into_iter().map(|(d, _)| d.planned).collect();
    if steps.is_empty() {
        return Err("the events hold no step to replay".into());
    }
    if steps.len() > MAX_STEPS {
        return Err(format!(
            "{} steps; a workflow has at most {MAX_STEPS}",
            steps.len()
        ));
    }
    if builder.secrets.len() > MAX_SECRETS {
        return Err(format!(
            "{} secrets; a workflow has at most {MAX_SECRETS}",
            builder.secrets.len()
        ));
    }
    let checked: Vec<WorkflowStep> = steps.iter().map(as_step).collect();
    let dummy = builder
        .secrets
        .iter()
        .map(|s| (s.clone(), SecretValue("x".into())))
        .collect();
    crate::workflow::check(&checked, &dummy).map_err(|e| e.message)?;
    Ok(Saved {
        version: SAVED_WORKFLOW_VERSION,
        name: name.to_owned(),
        source: Source {
            session: session.to_owned(),
            from: first.id.clone(),
            to: last.id.clone(),
        },
        variables: builder.variables,
        secrets: builder.secrets,
        steps,
    })
}

/// A step for [`crate::workflow::check`], which looks at kinds and limits:
/// a history step is a sleep of nothing, so positions stay the file's.
fn as_step(planned: &Planned) -> WorkflowStep {
    match &planned.action {
        Action::Step(step) => step.clone(),
        Action::History(_) => Step::Sleep { ms: 0 }.into(),
    }
}

fn dir(state: &Path) -> PathBuf {
    state.join(DIR)
}

/// Writes `saved` as `<state>/workflows/<name>.json`, 0600 in a 0700
/// directory, replacing an existing file only with `force`.
pub(crate) fn write(state: &Path, saved: &Saved, force: bool) -> io::Result<PathBuf> {
    let dir = dir(state);
    files::create_private_dir(&dir)?;
    // A symlink there is not caught by `open_no_follow` below, which checks
    // the last name of a path only.
    if !files::is_own_dir(&dir)? {
        return Err(io::Error::other(
            "the workflows path is not a directory of this user, or is a symlink",
        ));
    }
    let path = dir.join(format!("{}.json", saved.name));
    let temp = dir.join(format!(".{}.tmp", crate::random_hex()));
    let mut text = serde_json::to_vec_pretty(saved).map_err(io::Error::other)?;
    text.push(b'\n');
    let result = (|| {
        OpenOptions::new()
            .write(true)
            .create_new(true)
            .private()
            .open_no_follow(&temp)?
            .write_all(&text)?;
        if force {
            fs::rename(&temp, &path)
        } else {
            // Fails if the name is taken, with no gap to race in.
            fs::hard_link(&temp, &path)
        }
    })();
    if !force || result.is_err() {
        let _ = fs::remove_file(&temp);
    }
    result.map(|()| path)
}

/// The saved workflow `name`, strictly decoded.
pub(crate) fn load(state: &Path, name: &str) -> Result<Saved, ErrorBody> {
    if !valid_name(name) {
        return Err(bad(
            "a workflow name is 1 to 64 of a-z, 0-9, _ and -, not starting with _ or -",
        ));
    }
    let dir = dir(state);
    match files::is_own_dir(&dir) {
        Ok(true) => {}
        Ok(false) => {
            return Err(bad(
                "the workflows path is not a directory of the service's user, or is a symlink",
            ));
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            return Err(bad(format!("no saved workflow named {name}")));
        }
        Err(e) => return Err(bad(format!("saved workflows cannot be read: {e}"))),
    }
    let path = dir.join(format!("{name}.json"));
    let mut bytes = Vec::new();
    let read = OpenOptions::new()
        .read(true)
        .open_no_follow(&path)
        .and_then(|f| f.take(MAX_FILE_BYTES + 1).read_to_end(&mut bytes));
    match read {
        Ok(_) if bytes.len() as u64 > MAX_FILE_BYTES => {
            return Err(bad(format!(
                "saved workflow {name} is over {MAX_FILE_BYTES} bytes"
            )));
        }
        Ok(_) => {}
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            return Err(bad(format!("no saved workflow named {name}")));
        }
        Err(e) => return Err(bad(format!("saved workflow {name} cannot be read: {e}"))),
    }
    let saved: Saved = serde_json::from_slice(&bytes)
        .map_err(|e| bad(format!("saved workflow {name} is invalid: {e}")))?;
    if saved.version != SAVED_WORKFLOW_VERSION {
        return Err(bad(format!(
            "saved workflow {name} is version {}; this service replays version {SAVED_WORKFLOW_VERSION}",
            saved.version
        )));
    }
    if let Some(n) = saved.variables.iter().find(|n| !is_variable(n)) {
        return Err(bad(format!(
            "saved workflow {name}: {n:?} is not a value_N, url_N or text_N variable"
        )));
    }
    if let Some(n) = saved.secrets.iter().find(|n| !numbered(n, "secret_")) {
        return Err(bad(format!(
            "saved workflow {name}: {n:?} is not a secret_N reference"
        )));
    }
    Ok(saved)
}

/// What a replay's `vars` and `secrets` make of the saved steps: variables
/// substituted, a step that needs one the replay lacks marked so the run
/// stops there. A check for the text `[secret]` is refused: any hidden value
/// would pass it.
pub(crate) fn plan(
    saved: Saved,
    vars: &BTreeMap<String, String>,
    secrets: &BTreeMap<String, SecretValue>,
) -> Result<Vec<Planned>, ErrorBody> {
    let name = &saved.name;
    if let Some(n) = vars.keys().find(|n| !saved.variables.contains(n)) {
        return Err(bad(format!("saved workflow {name} has no variable {n}")));
    }
    if let Some(n) = secrets.keys().find(|n| !saved.secrets.contains(n)) {
        return Err(bad(format!("saved workflow {name} has no secret {n}")));
    }
    if let Some((n, _)) = (vars.iter()).find(|(n, v)| n.starts_with("text_") && v.trim().is_empty())
    {
        return Err(bad(format!(
            "saved workflow {name}: {n} is empty, which any page would pass"
        )));
    }
    let known = &saved.variables;
    let mut steps = saved.steps;
    for (i, planned) in steps.iter_mut().enumerate() {
        let mut missing = None;
        if let Action::Step(ws) = &mut planned.action {
            match &mut ws.step {
                Step::Navigate { url } => missing = fill(url, known, vars),
                Step::SelectOption { option, .. } => missing = fill(option, known, vars),
                Step::Wait {
                    until: Condition::Text(t) | Condition::Url(t),
                    ..
                }
                | Step::Assert {
                    that: Condition::Text(t) | Condition::Url(t),
                } => missing = fill(t, known, vars),
                Step::Type { text, .. } | Step::Fill { text, .. } | Step::Paste { text, .. } => {
                    match text {
                        Text::Plain(t) => missing = fill(t, known, vars),
                        Text::Secret(s) if !secrets.contains_key(s) => {
                            missing = Some(s.clone());
                            // The run stops before this step; the check of a
                            // workflow's secrets still needs it to name none.
                            *text = Text::Plain(String::new());
                        }
                        Text::Secret(_) => {}
                    }
                }
                _ => {}
            }
        }
        if let Some(Post::Url(url)) = &mut planned.post {
            missing = missing.or_else(|| fill(url, known, vars));
        }
        planned.missing = missing;
        if let Action::Step(ws) = &planned.action
            && let Step::Wait {
                until: Condition::Text(t),
                ..
            }
            | Step::Assert {
                that: Condition::Text(t),
            } = &ws.step
            && t.contains(SECRET_MARK)
        {
            return Err(bad(format!(
                "saved workflow {name}: step {} checks for the text {SECRET_MARK}, which any \
                 hidden value shows as; save it again or give a text the page shows",
                i + 1
            )));
        }
    }
    let checked: Vec<WorkflowStep> = steps.iter().map(as_step).collect();
    crate::workflow::check(&checked, secrets)?;
    Ok(steps)
}

/// Replaces each `{value_N}` of `known` in `text` with its value in `vars`;
/// the first one `vars` lacks is returned and left in place. A placeholder
/// the workflow does not list is page text and stays.
fn fill(text: &mut String, known: &[String], vars: &BTreeMap<String, String>) -> Option<String> {
    let mut missing = None;
    let mut out = String::new();
    let mut rest = text.as_str();
    while let Some(at) = rest.find('{') {
        out.push_str(&rest[..at]);
        let tail = &rest[at..];
        match name_at(tail).filter(|n| known.iter().any(|k| k == n)) {
            Some(name) => {
                match vars.get(name) {
                    Some(value) => out.push_str(value),
                    None => {
                        missing = missing.or_else(|| Some(name.to_owned()));
                        out.push_str(&tail[..name.len() + 2]);
                    }
                }
                rest = &tail[name.len() + 2..];
            }
            None => {
                out.push('{');
                rest = &tail[1..];
            }
        }
    }
    out.push_str(rest);
    *text = out;
    missing
}

/// A reply for a successful save.
pub(crate) fn saved_reply(saved: &Saved, path: &Path) -> clast_browser_protocol::Reply {
    clast_browser_protocol::Reply::JournalSaved {
        path: path.display().to_string(),
        steps: saved.len() as u32,
        variables: saved.variables().to_vec(),
        secrets: saved.secrets().to_vec(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn vars(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
        pairs
            .iter()
            .map(|(k, v)| ((*k).into(), (*v).into()))
            .collect()
    }

    #[test]
    fn only_listed_variables_are_replaced_and_the_first_missing_one_is_named() {
        let known = ["value_1".to_owned(), "value_2".to_owned()];
        let mut text = "a {value_1} {value_3} {value_2}{ {value_x}".to_owned();
        let missing = fill(&mut text, &known, &vars(&[("value_1", "{value_2}")]));
        assert_eq!(missing.as_deref(), Some("value_2"));
        assert_eq!(text, "a {value_2} {value_3} {value_2}{ {value_x}");
        let mut text = "{value_1}-{value_2}".to_owned();
        let all = vars(&[("value_1", "x"), ("value_2", "{value_1}")]);
        assert_eq!(fill(&mut text, &known, &all), None);
        assert_eq!(
            text, "x-{value_1}",
            "a value is never read as a placeholder"
        );
    }

    #[test]
    fn a_step_keeps_its_candidates_and_condition_targets_through_the_file() {
        let steps = json!([
            {"step": "click", "candidates": [{"css": "#go"}, {"role": "button", "name": "Go"}],
             "post": {"visible": [{"test_id": "done"}]}},
            {"step": "wait", "visible": {"candidates": [{"css": "#ok"}]}, "timeout_ms": 10},
            {"step": "assert", "gone": {"candidates": [{"css": "#spin"}]}},
            {"step": "press", "key": "Enter"},
            {"step": "back"},
            {"step": "wait", "url": "/done"}
        ]);
        let planned: Vec<Planned> = serde_json::from_value(steps.clone()).unwrap();
        assert_eq!(planned[0].candidates.len(), 2);
        assert_eq!(planned[1].candidates, [Candidate::Css("#ok".into())]);
        assert!(planned[3].candidates.is_empty());
        assert_eq!(serde_json::to_value(&planned).unwrap(), steps);
    }

    #[test]
    fn a_step_and_its_candidates_must_agree() {
        for bad in [
            json!({"step": "click"}),
            json!({"step": "click", "candidates": []}),
            json!({"step": "sleep", "ms": 1, "candidates": [{"css": "a"}]}),
            json!({"step": "click", "selector": "a", "candidates": [{"css": "a"}]}),
            json!({"step": "wait", "visible": {"selector": "a"}}),
            json!({"step": "back", "ms": 1}),
            json!({"step": "click", "candidates": [{"role": "button"}]}),
            json!({"step": "click", "candidates": [{"css": "a"}], "post": {}}),
        ] {
            assert!(
                serde_json::from_value::<Planned>(bad.clone()).is_err(),
                "{bad}"
            );
        }
    }

    /// A step whose next step acted on another element with the same
    /// locator, at the same URL, waits for that other element; one that
    /// acted on the same element again (a counter's button) waits as before.
    #[test]
    fn a_post_skips_the_acted_element_when_the_recording_moved_on() {
        let click = |r: &str| {
            JournalEvent {
            revision: Some(1),
            url: Some("https://fixture.test/wizard".into()),
            target: Some(JournalTarget {
                test_id: Some("next".into()),
                r#ref: Some(r.into()),
                ..JournalTarget::default()
            }),
            ..serde_json::from_str(
                r#"{"id":"e","at":0,"session":"w1","tab":"t1","op":"click","outcome":"done","duration_ms":0}"#,
            )
            .unwrap()
        }
        };
        let events = [click("e1"), click("e2"), click("e2")];
        let saved = convert(&events, &[], "wizard", "w1").unwrap();
        let next = vec![Candidate::TestId("next".into())];
        let posts: Vec<_> = saved.steps.iter().map(|s| s.post.clone()).collect();
        assert_eq!(
            posts,
            [
                Some(Post::Another(next)),
                Some(Post::Url("https://fixture.test/wizard".into())),
                None
            ]
        );
        let file = serde_json::to_value(&saved.steps[0]).unwrap();
        assert_eq!(
            file["post"],
            json!({"visible": [{"test_id": "next"}], "another": true})
        );
        let back: Planned = serde_json::from_value(file).unwrap();
        assert_eq!(back, saved.steps[0]);
    }

    /// #612: a viewport set by a call or a workflow step saves as a
    /// set_viewport step of the size it had, and a reset as a reset.
    #[test]
    fn a_recorded_viewport_saves_as_its_size_or_a_reset() {
        let events: Vec<JournalEvent> = serde_json::from_value(json!([
            {"id":"e1","at":0,"session":"w1","tab":"t1","op":"set_viewport","viewport":"412x915@2.625","outcome":"done","duration_ms":0},
            {"id":"e2","at":1,"session":"w1","tab":"t1","op":"workflow","steps":[{"step":"set_viewport","viewport":"reset"}],"outcome":"done","duration_ms":0},
        ]))
        .unwrap();
        let saved = convert(&events, &[], "sizes", "w1").unwrap();
        let steps: Vec<_> = saved.steps.iter().map(|s| s.action.clone()).collect();
        let step = |size, reset| Action::Step(Step::SetViewport { size, reset }.into());
        assert_eq!(
            steps,
            [
                step(
                    Some(clast_browser_protocol::Viewport::new(412, 915, 2.625)),
                    false
                ),
                step(None, true)
            ]
        );
        let unrecorded: Vec<JournalEvent> = serde_json::from_value(json!([
            {"id":"e1","at":0,"session":"w1","tab":"t1","op":"set_viewport","outcome":"done","duration_ms":0},
        ]))
        .unwrap();
        assert!(convert(&unrecorded, &[], "old", "w1").is_err());
    }

    /// #675: a file saved before hidden texts became variables holds the
    /// mark itself.
    #[test]
    fn a_text_check_for_the_secret_mark_is_refused() {
        for step in ["wait", "assert"] {
            let plan = |text: &str| {
                let saved = json!({
                    "version": SAVED_WORKFLOW_VERSION, "name": "old",
                    "source": {"session": "w1", "from": "a", "to": "b"},
                    "variables": [], "secrets": [],
                    "steps": [{"step": "back"}, {"step": step, "text": text}],
                });
                let saved = serde_json::from_value(saved).unwrap();
                plan(saved, &BTreeMap::new(), &BTreeMap::new())
            };
            assert!(plan("Signed in").is_ok());
            let refused = plan("Signed in as [secret]").unwrap_err();
            assert!(refused.message.contains("step 2"), "{refused:?}");
        }
    }

    /// A text that looks like a variable stays as recorded, and no hidden
    /// one takes its name.
    #[test]
    fn a_recorded_text_like_a_variable_is_none() {
        let events: Vec<JournalEvent> = serde_json::from_value(json!([
            {"id":"e1","at":0,"session":"w1","tab":"t1","op":"workflow","outcome":"done","duration_ms":0,"steps":[
                {"step":"assert","until":{"kind":"text","text":"[secret]"}},
                {"step":"assert","until":{"kind":"url","text":"[secret]"}},
                {"step":"assert","until":{"kind":"text","text":"{value_1} {text_1} {url_1}"}},
            ]},
        ]))
        .unwrap();
        let saved = || convert(&events, &[], "literal", "w1").unwrap();
        assert_eq!(saved().variables, ["text_2", "url_2", "value_1"]);
        let given = |text| vars(&[("text_2", text), ("url_2", "b"), ("value_1", "c")]);
        let empty = plan(saved(), &given(" "), &BTreeMap::new()).unwrap_err();
        assert!(empty.message.contains("text_2 is empty"), "{empty:?}");
        let steps = plan(saved(), &given("a"), &BTreeMap::new()).unwrap();
        let steps = serde_json::to_value(steps).unwrap();
        assert_eq!(steps[0]["text"], "a");
        assert_eq!(steps[1]["url"], "b");
        assert_eq!(steps[2]["text"], "c {text_1} {url_1}");
    }

    #[test]
    fn a_test_id_the_engine_may_have_rewritten_is_no_candidate() {
        let target = |id: &str| JournalTarget {
            test_id: Some(id.into()),
            ..JournalTarget::default()
        };
        // Whitespace is collapsed and long values cut by the engine.
        for rewritten in ["item  id", " item", "a\tb", &"x".repeat(64)] {
            assert!(candidates(&target(rewritten)).is_empty(), "{rewritten:?}");
        }
        for exact in ["item-id", "item_id.1", &"x".repeat(63)] {
            assert_eq!(
                candidates(&target(exact)),
                [Candidate::TestId(exact.to_owned())]
            );
        }
    }

    #[test]
    fn names_are_one_safe_path_component() {
        for ok in ["a", "0x", "flow_1-b", &"a".repeat(64)] {
            assert!(valid_name(ok), "{ok}");
        }
        for bad in [
            "",
            "_a",
            "-a",
            "A",
            "a/b",
            "..",
            "a.json",
            "é",
            &"a".repeat(65),
        ] {
            assert!(!valid_name(bad), "{bad}");
        }
    }

    #[test]
    fn a_test_id_selector_quotes_what_it_holds() {
        let selector = crate::workflow::test_id_selector("a\"b\\c");
        assert_eq!(
            selector,
            r#"[data-testid="a\"b\\c"],[data-test="a\"b\\c"],[data-cy="a\"b\\c"]"#
        );
    }
}
