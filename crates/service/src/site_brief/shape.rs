use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::hash::{DefaultHasher, Hash, Hasher};
use std::time::Instant;

use clast_browser_protocol::{BriefField, BriefType as Kind, RequestBody};
use serde_json::Value;
use url::Url;

use super::graphql::{self, Operation};
use crate::{
    decoded::View,
    redact,
    secrets::{MIN_CREDENTIAL_BYTES, Redactor},
};

pub(super) const MAX_BODY: usize = 256 << 10;
pub(super) const MAX_FIELDS: usize = 64;
const MAX_NAME: usize = 40;
pub(super) const MAX_SEGMENTS: usize = 7;
// The longest single string a credential could be copied into is a route.
pub(super) const MAX_CREDENTIAL_TEXT: usize = MAX_SEGMENTS * (MAX_NAME + 1);
const MAX_FIELD_PATH: usize = 80;
const MAX_DEPTH: usize = 5;
const MAX_ARRAY: usize = 16;
const MAX_VISITS: usize = 512;
const MAX_VALUES: usize = 4096;
const MAX_SEEN_CREDENTIAL_BYTES: usize = 512 << 10;
// Chromium retains 1,000 requests per tab, each with several cookies.
const MAX_CREDENTIALS: usize = 16_384;
const MAX_CREDENTIAL_BYTES: usize = 1 << 20;

#[derive(Default)]
pub(super) struct Values {
    plain: HashSet<String>,
    response_strings: HashSet<String>,
    path_values: HashSet<String>,
    credentials: HashSet<String>,
    credential_bytes: usize,
    seen_credentials: [HashSet<String>; 2],
    seen_credential_bytes: usize,
    pub(super) plain_omitted: bool,
    pub(super) credentials_overflow: bool,
    pub(super) redaction_incomplete: bool,
}

impl Values {
    pub(super) fn add(&mut self, value: &str) {
        self.add_value(value, false);
    }

    fn add_value(&mut self, value: &str, response_string: bool) {
        if value.is_empty() || value.len() > MAX_NAME * 8 {
            return;
        }
        let seen = if response_string {
            &self.response_strings
        } else {
            &self.plain
        };
        if seen.contains(value) {
            return;
        }
        for view in View::all(value)
            .into_iter()
            .filter(|v| v.text.len() <= MAX_NAME)
        {
            if response_string {
                self.response_strings.insert(view.text);
            } else if let Some(probe) = self.path_values.take(&view.text) {
                // Reserve space for known route candidates even after the
                // general value sample fills.
                self.plain.insert(probe);
            } else if self.plain.len() < MAX_VALUES {
                self.plain.insert(view.text);
            } else if !self.plain.contains(&view.text) {
                self.plain_omitted = true;
            }
        }
    }

    pub(super) fn header(&mut self, name: &str, value: &str) {
        for (value, explicitly_named) in redact::header_values(name, value) {
            self.learn(&value, explicitly_named);
        }
    }

    pub(super) fn learn(&mut self, value: &str, named: bool) {
        if self.credentials_overflow || !redact::hides(value) {
            return;
        }
        if !may_decode(value) {
            if !self.credentials.contains(value) && credential_candidate(value, named) {
                self.keep_credential(value.into());
            }
            return;
        }
        let seen = &mut self.seen_credentials[usize::from(named)];
        if seen.contains(value) {
            return;
        }
        // Memoization is optional. Only distinct usable forms count toward
        // the fail-closed redaction limit.
        if seen.len() < MAX_VALUES
            && self.seen_credential_bytes + value.len() <= MAX_SEEN_CREDENTIAL_BYTES
        {
            seen.insert(value.into());
            self.seen_credential_bytes += value.len();
        }
        for view in View::all(value) {
            let value = view.text;
            if !credential_candidate(&value, named) || self.credentials.contains(&value) {
                continue;
            }
            self.keep_credential(value);
            if self.credentials_overflow {
                break;
            }
        }
    }

    fn keep_credential(&mut self, value: String) {
        if self.credentials.len() >= MAX_CREDENTIALS
            || self.credential_bytes + value.len() > MAX_CREDENTIAL_BYTES
        {
            self.credentials_overflow = true;
        } else {
            self.credential_bytes += value.len();
            self.credentials.insert(value);
        }
    }

    pub(super) fn take_credentials(&mut self) -> impl Iterator<Item = String> + '_ {
        (!self.hide_names())
            .then(|| self.credentials.drain())
            .into_iter()
            .flatten()
    }

    fn hide_names(&self) -> bool {
        self.credentials_overflow || self.redaction_incomplete
    }

    pub(super) fn watch_path(&mut self, url: &Url) {
        self.path_values.extend(
            segments(url)
                .take(MAX_SEGMENTS)
                .filter(|s| route_word(s))
                .map(str::to_owned),
        );
    }

    pub(super) fn url(&mut self, url: &Url) {
        self.url_credentials(url);
        for (_, value) in url.query_pairs() {
            self.add(&value);
        }
    }

    pub(super) fn url_credentials(&mut self, url: &Url) {
        for value in std::iter::once(url.username()).chain(url.password()) {
            self.learn(value, true);
        }
        let pairs: Vec<_> = url.query_pairs().collect();
        let field = |key: &str| {
            pairs
                .iter()
                .find(|(name, _)| name == key)
                .map(|(_, v)| v.as_ref())
        };
        for id in graphql::document_ids(field) {
            self.learn(id, true);
        }
        let oauth = redact::is_oauth(pairs.iter().map(|(name, _)| name.as_ref()));
        for (name, value) in pairs {
            self.parameter_credential(&name, &value, oauth);
            if name == "extensions"
                && let Ok(extension) = serde_json::from_str(&value)
                && let Some(hash) = graphql::persisted_hash(&extension)
            {
                self.learn(hash, true);
            }
            if name == "query" && graphql::hash_like(&value) {
                self.learn(&value, true);
            }
        }
        if let Some(fragment) = url.fragment() {
            fragment_credentials(fragment, |value| self.learn(value, true));
        }
    }

    fn parameter_credential(&mut self, name: &str, value: &str, oauth: bool) {
        if redact::is_secret_parameter(name, oauth) {
            self.learn(value, true);
        }
    }

    /// `credential`: the value is under a credential name, and whether that
    /// is its own name or one of an object around it.
    fn json(&mut self, value: &Value, response: bool, credential: Option<bool>) {
        match value {
            Value::String(value) => {
                self.add_value(value, response);
                if let Some(named) = credential {
                    self.learn(value, named);
                }
            }
            Value::Number(value) => {
                let value = value.to_string();
                self.add(&value);
                let digits = value.bytes().filter(u8::is_ascii_digit).count();
                if let Some(named) = credential.filter(|_| digits >= 4) {
                    self.learn(&value, named);
                }
            }
            Value::Array(values) => {
                for value in values {
                    self.json(value, response, credential);
                }
            }
            Value::Object(values) => {
                if !response {
                    for id in graphql::document_ids(|key| {
                        values.get(key).map(|v| v.as_str().unwrap_or_default())
                    }) {
                        self.learn(id, true);
                    }
                }
                let oauth =
                    values.contains_key("grant_type") || values.contains_key("code_verifier");
                for (key, value) in values {
                    let named = match value {
                        Value::Number(_) => redact::is_secret_parameter(key, oauth),
                        Value::String(value) if key == "query" && graphql::hash_like(value) => true,
                        _ => redact::is_secret(key) || (oauth && key == "code"),
                    };
                    if key == "extensions"
                        && let Some(hash) = graphql::persisted_hash(value)
                    {
                        self.learn(hash, true);
                    }
                    let credential = named.then_some(true).or(credential.map(|_| false));
                    self.json(value, response, credential);
                }
            }
            _ => {}
        }
    }
}

fn credential_candidate(value: &str, named: bool) -> bool {
    if value.len() > MAX_CREDENTIAL_TEXT
        || !redact::hides(value)
        || value.starts_with(['/', '\\'])
        || value.starts_with("./")
        || value.starts_with("../")
        || value.contains("://")
    {
        return false;
    }
    let bytes = value.as_bytes();
    if named {
        return bytes.len() >= MIN_CREDENTIAL_BYTES || !bytes.iter().all(u8::is_ascii_lowercase);
    }
    if bytes.len() < MIN_CREDENTIAL_BYTES {
        return false;
    }
    let lower = bytes.iter().any(u8::is_ascii_lowercase);
    let upper = bytes.iter().any(u8::is_ascii_uppercase);
    ((lower || upper) && bytes.iter().any(u8::is_ascii_digit))
        || (lower
            && upper
            && bytes.iter().any(u8::is_ascii_punctuation)
            && bytes.iter().collect::<HashSet<_>>().len() >= MIN_CREDENTIAL_BYTES)
}

fn may_decode(value: &str) -> bool {
    value.contains(['%', '\\', '&'])
}

pub(super) fn fragment_credentials(fragment: &str, mut learn: impl FnMut(&str)) {
    let pairs: Vec<_> = std::iter::once(fragment)
        .chain(fragment.split_once('?').map(|(_, tail)| tail))
        .flat_map(|params| url::form_urlencoded::parse(params.as_bytes()))
        .collect();
    let params = pairs.iter().map(|(name, value)| {
        (
            name.rsplit(['/', '?', '!']).next().unwrap_or_default(),
            value,
        )
    });
    let oauth = redact::is_oauth(params.clone().map(|(name, _)| name));
    for (name, value) in params {
        if redact::is_secret_parameter(name, oauth)
            && (may_decode(value) || credential_candidate(value, true))
        {
            learn(value);
        }
    }
}

pub(super) struct Names<'a> {
    pub(super) values: &'a Values,
    pub(super) known: Option<&'a Redactor>,
}

impl Names<'_> {
    fn label(&self, name: &str) -> bool {
        identifier(name) && !id_shape(name) && self.safe(name)
    }

    pub(super) fn visible(&self, text: &str) -> bool {
        self.safe(text) && !self.value(text)
    }

    pub(super) fn safe(&self, text: &str) -> bool {
        self.safe_with(text, self.known)
    }

    pub(super) fn safe_with(&self, text: &str, known: Option<&Redactor>) -> bool {
        !self.values.hide_names()
            && known
                .is_none_or(|redactor| redactor.spans(text).is_some_and(|spans| spans.is_empty()))
            && redact::spans(text).is_empty()
    }

    fn value(&self, text: &str) -> bool {
        let seen = |text: &str| {
            self.values.plain.contains(text) || self.values.response_strings.contains(text)
        };
        seen(text) || (may_decode(text) && View::all(text).iter().any(|view| seen(&view.text)))
    }

    fn body_value(&self, text: &str) -> bool {
        self.values.response_strings.contains(text)
            || (may_decode(text)
                && View::all(text)
                    .iter()
                    .any(|view| self.values.response_strings.contains(&view.text)))
    }

    pub(super) fn path(&self, url: &Url, inferred: u8) -> String {
        let protected = self
            .known
            .map_or_else(|| Some(Vec::new()), |known| known.spans(url.path()));
        let mut out = String::new();
        let mut offset = 1;
        for (index, segment) in segments(url).take(MAX_SEGMENTS).enumerate() {
            out.push('/');
            let end = offset + segment.len();
            let unprotected = protected.as_ref().is_some_and(|spans| {
                !spans
                    .iter()
                    .any(|span| span.start < end && span.end > offset)
            });
            offset = end + 1;
            if segment.is_empty() {
                continue;
            }
            if unprotected && inferred & (1 << index) == 0 && self.route_word(segment) {
                out.push_str(segment);
            } else {
                out.push_str("{id}");
            }
        }
        if segments(url).count() > MAX_SEGMENTS {
            out.push_str("/{…}");
        }
        out
    }

    pub(super) fn route_word(&self, part: &str) -> bool {
        route_word(part) && !id_shape(part) && self.visible(part)
    }

    pub(super) fn parameters(&self, url: &Url, fields: &mut BTreeSet<String>, withheld: &mut u64) {
        for (name, _) in url.query_pairs() {
            let name = self.field(&name, withheld);
            fields.insert(name.to_owned());
        }
    }

    fn field<'a>(&self, name: &'a str, withheld: &mut u64) -> &'a str {
        if self.label(name) {
            name
        } else {
            *withheld += 1;
            "{key}"
        }
    }

    pub(super) fn selector(&self, selector: &str) -> bool {
        if !self.safe(selector) {
            return false;
        }
        let mut rest = selector;
        while !rest.is_empty() {
            // These have already parsed and matched in the browser. Restrict
            // the tokens that can carry values, including CSS escapes.
            if let Some(next) = rest.strip_prefix([' ', '>', '+', '~', ',', '*']) {
                rest = next;
            } else if let Some(attr) = rest.strip_prefix('[') {
                let Some((attr, next)) = attr.split_once(']') else {
                    return false;
                };
                let (name, value) = attr
                    .split_once('=')
                    .map_or((attr, None), |(name, value)| (name, Some(value.trim())));
                if !self.label(name.trim())
                    || value.is_some_and(|value| {
                        let value = unquote(value);
                        !matches!(
                            name.trim(),
                            "data-testid" | "data-test-id" | "data-test" | "data-qa" | "data-cy"
                        ) || !identifier(value)
                            || id_shape(value)
                            || !self.visible(value)
                    })
                {
                    return false;
                }
                rest = next;
            } else if let Some(position) = rest.strip_prefix(":nth-of-type(") {
                let Some((position, next)) = position.split_once(')') else {
                    return false;
                };
                if !nth_position(position.trim()) {
                    return false;
                }
                rest = next;
            } else {
                let name = rest.strip_prefix(['#', '.']);
                let word = name.unwrap_or(rest);
                let end = word
                    .find(|c: char| !c.is_ascii_alphanumeric() && !matches!(c, '_' | '-'))
                    .unwrap_or(word.len());
                let token = &word[..end];
                if !self.label(token) || (name.is_some() && self.value(token)) {
                    return false;
                }
                rest = &word[end..];
            }
        }
        true
    }
}

fn nth_position(position: &str) -> bool {
    if matches!(position, "odd" | "even") || position.parse::<i32>().is_ok() {
        return true;
    }
    let Some((a, b)) = position.split_once(['n', 'N']) else {
        return false;
    };
    (matches!(a, "" | "+" | "-") || a.parse::<i32>().is_ok())
        && (b.trim().is_empty()
            || b.trim_start()
                .strip_prefix(['+', '-'])
                .is_some_and(|offset| offset.trim_start().parse::<u32>().is_ok()))
}

fn unquote(text: &str) -> &str {
    text.strip_prefix('"')
        .and_then(|s| s.strip_suffix('"'))
        .or_else(|| text.strip_prefix('\'').and_then(|s| s.strip_suffix('\'')))
        .unwrap_or(text)
}

pub(super) fn segments(url: &Url) -> impl Iterator<Item = &str> {
    url.path().split('/').skip(1)
}

fn identifier(text: &str) -> bool {
    let bytes = text.as_bytes();
    (1..=MAX_NAME).contains(&bytes.len())
        && (bytes[0].is_ascii_alphabetic() || bytes[0] == b'_')
        && bytes
            .iter()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
}

fn route_word(text: &str) -> bool {
    (1..=MAX_NAME).contains(&text.len())
        && text
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.'))
}

fn id_shape(text: &str) -> bool {
    let digits = text.bytes().filter(u8::is_ascii_digit).count();
    digits == text.len()
        || (text.len() >= 8
            && text
                .bytes()
                .filter(|b| *b != b'-')
                .all(|b| b.is_ascii_hexdigit()))
        || (text.len() >= 12 && digits >= 4)
        || (text.len() >= 20
            && text.bytes().all(|b| b.is_ascii_alphanumeric())
            && text
                .as_bytes()
                .windows(2)
                .filter(|w| w[0].is_ascii_uppercase() != w[1].is_ascii_uppercase())
                .count()
                >= 5)
}

pub(super) fn method(method: &str) -> Option<&str> {
    match method {
        "GET" | "POST" | "PUT" | "PATCH" | "DELETE" | "HEAD" | "OPTIONS" | "CONNECT" | "TRACE"
        | "COPY" | "LOCK" | "MKCOL" | "MOVE" | "PROPFIND" | "PROPPATCH" | "REPORT" | "SEARCH"
        | "UNLOCK" => Some(method),
        _ => None,
    }
}

pub(super) enum Payload {
    Json(JsonShape),
    Form(Vec<(String, Kind)>),
    Graphql(Option<Operation>),
}

pub(super) struct JsonShape {
    root: Node,
    omitted: u64,
    operation: Option<Operation>,
    fingerprint: Option<u64>,
}

enum Node {
    Scalar(Kind),
    Array(Vec<Node>),
    Object {
        fields: Vec<(String, Node)>,
        extra_keys: Vec<String>,
        homogeneous: bool,
        id_map: bool,
    },
}

impl Node {
    fn project(value: Value, depth: usize, remaining: &mut usize, omitted: &mut u64) -> Self {
        *remaining -= 1;
        match value {
            Value::Null => Self::Scalar(Kind::Null),
            Value::Bool(_) => Self::Scalar(Kind::Boolean),
            Value::Number(_) => Self::Scalar(Kind::Number),
            Value::String(_) => Self::Scalar(Kind::String),
            Value::Array(values) => {
                let len = values.len();
                let mut items = Vec::new();
                for value in values.into_iter().take(MAX_ARRAY) {
                    if depth == MAX_DEPTH || *remaining == 0 {
                        break;
                    }
                    items.push(Self::project(value, depth + 1, remaining, omitted));
                }
                *omitted += (len - items.len()) as u64;
                Self::Array(items)
            }
            Value::Object(values) => {
                let first = values.values().next().map(std::mem::discriminant);
                let homogeneous = values
                    .values()
                    .all(|v| first == Some(std::mem::discriminant(v)));
                let id_map = id_key_map(&values, homogeneous);
                let mut fields = Vec::new();
                let mut values = values.into_iter();
                while depth < MAX_DEPTH
                    && *remaining != 0
                    && let Some((key, value)) = values.next()
                {
                    fields.push((key, Self::project(value, depth + 1, remaining, omitted)));
                }
                *omitted += values.len() as u64;
                Self::Object {
                    fields,
                    extra_keys: values.map(|(key, _)| key).collect(),
                    homogeneous,
                    id_map,
                }
            }
        }
    }

    fn kind(&self) -> Kind {
        match self {
            Self::Scalar(kind) => *kind,
            Self::Array(_) => Kind::Array,
            Self::Object { .. } => Kind::Object,
        }
    }
}

impl Payload {
    pub(super) fn sent(body: RequestBody, values: &mut Values) -> Option<Self> {
        if body.truncated {
            return None;
        }
        if let Some(fields) = body.fields {
            let oauth = redact::is_oauth(fields.iter().map(|field| field.name.as_str()));
            let fields = fields
                .into_iter()
                .map(|field| {
                    values.parameter_credential(&field.name, &field.value, oauth);
                    values.add(&field.value);
                    let kind = if field.file.is_some() {
                        Kind::File
                    } else {
                        Kind::String
                    };
                    (field.name, kind)
                })
                .collect();
            return Some(Self::Form(fields));
        }
        let text = body.text?;
        if text.len() > MAX_BODY {
            return None;
        }
        if body
            .content_type
            .is_some_and(|kind| kind.starts_with("application/graphql"))
        {
            return Some(Self::Graphql(graphql::operation(&text, None)));
        }
        Self::json(text.as_bytes(), values, false)
    }

    pub(super) fn json(bytes: &[u8], values: &mut Values, response: bool) -> Option<Self> {
        if bytes.len() > MAX_BODY {
            return None;
        }
        let value = serde_json::from_slice(bytes).ok()?;
        values.json(&value, response, None);
        let operation = (!response).then(|| graphql::from_json(&value)).flatten();
        let fingerprint = response.then(|| response_fingerprint(&value)).flatten();
        let mut omitted = 0;
        let mut remaining = MAX_VISITS;
        let root = Node::project(value, 0, &mut remaining, &mut omitted);
        Some(Self::Json(JsonShape {
            root,
            omitted,
            operation,
            fingerprint,
        }))
    }

    pub(super) fn operation(&self) -> Option<&Operation> {
        match self {
            Self::Json(shape) => shape.operation.as_ref(),
            Self::Graphql(operation) => operation.as_ref(),
            Self::Form(_) => None,
        }
    }

    pub(super) fn response_shape(&self) -> Option<u64> {
        let Self::Json(shape) = self else {
            return None;
        };
        shape.fingerprint
    }
}

#[derive(Default)]
pub(super) struct Fields {
    types: BTreeMap<String, BTreeSet<Kind>>,
    pub(super) omitted: u64,
}

impl Fields {
    pub(super) fn add_before(
        &mut self,
        payload: &Payload,
        names: &Names,
        withheld: &mut u64,
        until: Instant,
    ) {
        match payload {
            Payload::Json(shape) => {
                self.omitted += shape.omitted;
                self.node(&shape.root, "", names, withheld, until);
            }
            Payload::Form(fields) => {
                let mut added = 0;
                for (field, kind) in fields.iter().take(MAX_VISITS) {
                    if Instant::now() >= until {
                        break;
                    }
                    self.field(names.field(field, withheld).to_owned(), *kind);
                    added += 1;
                }
                self.omitted += (fields.len() - added) as u64;
            }
            Payload::Graphql(_) => self.field("$".into(), Kind::String),
        }
    }

    fn node(&mut self, node: &Node, path: &str, names: &Names, withheld: &mut u64, until: Instant) {
        if path.len() > MAX_FIELD_PATH || Instant::now() >= until {
            self.omitted += 1;
            return;
        }
        let kind = node.kind();
        if !(path.is_empty() && kind == Kind::Object) {
            self.field(if path.is_empty() { "$" } else { path }.to_owned(), kind);
        }
        match node {
            Node::Object {
                fields,
                extra_keys,
                homogeneous,
                id_map,
            } => {
                let map = *id_map || dynamic_map(fields, extra_keys, *homogeneous, names);
                for (index, (key, value)) in fields.iter().enumerate() {
                    if Instant::now() >= until {
                        self.omitted += (fields.len() - index) as u64;
                        break;
                    }
                    let key = if map {
                        *withheld += 1;
                        "{key}"
                    } else {
                        names.field(key, withheld)
                    };
                    let path = if path.is_empty() {
                        key.to_owned()
                    } else {
                        format!("{path}.{key}")
                    };
                    if names.safe(&path) {
                        self.node(value, &path, names, withheld, until);
                    } else {
                        *withheld += 1;
                    }
                }
            }
            Node::Array(items) => {
                let array = if path.is_empty() { "$" } else { path };
                let child = format!("{array}[]");
                for item in items {
                    self.node(item, &child, names, withheld, until);
                }
            }
            _ => {}
        }
    }

    fn field(&mut self, field: String, kind: Kind) {
        if self.types.len() < MAX_FIELDS || self.types.contains_key(&field) {
            self.types.entry(field).or_default().insert(kind);
        } else {
            self.omitted += 1;
        }
    }

    pub(super) fn finish(self) -> Vec<BriefField> {
        self.types
            .into_iter()
            .map(|(field, types)| BriefField {
                field,
                types: types.into_iter().collect(),
            })
            .collect()
    }

    pub(super) fn limit_bytes(&mut self, remaining: &mut usize) -> u64 {
        let before = self.types.len();
        self.types.retain(|field, types| {
            super::take_bytes(remaining, field.len() + types.len() * 10 + 24)
        });
        (before - self.types.len()) as u64
    }
}

fn id_key_map(fields: &serde_json::Map<String, Value>, homogeneous: bool) -> bool {
    let value_key = |key: &str| id_shape(key) || key.contains('@');
    fields.keys().any(|key| value_key(key))
        && (homogeneous || fields.keys().all(|key| value_key(key)))
}

fn dynamic_map(
    fields: &[(String, Node)],
    extra_keys: &[String],
    homogeneous: bool,
    names: &Names,
) -> bool {
    if fields.is_empty() {
        return false;
    }
    let all_keys = fields.iter().map(|(key, _)| key).chain(extra_keys);
    if all_keys.clone().all(|key| names.body_value(key))
        || (homogeneous
            && all_keys
                .filter(|key| names.body_value(key))
                .nth(1)
                .is_some())
        || (!extra_keys.is_empty() && fields.iter().all(|(key, _)| names.body_value(key)))
    {
        return true;
    }
    let mut matching = fields
        .iter()
        .filter(|(key, _)| names.body_value(key))
        .filter_map(|(_, node)| match node {
            Node::Object {
                fields, extra_keys, ..
            } if extra_keys.is_empty() => Some(fields),
            _ => None,
        });
    let Some(first) = matching.next().filter(|fields| !fields.is_empty()) else {
        return false;
    };
    matching.any(|other| {
        other
            .iter()
            .map(|(key, node)| (key, node.kind()))
            .eq(first.iter().map(|(key, node)| (key, node.kind())))
    })
}

fn response_fingerprint(value: &Value) -> Option<u64> {
    match value {
        Value::Object(fields) if !fields.is_empty() => {}
        Value::Array(values) if !values.is_empty() => {}
        _ => return None,
    }
    let mut digest = DefaultHasher::new();
    shape(value, &mut digest, &mut 128)?;
    Some(digest.finish())
}

fn shape(value: &Value, digest: &mut DefaultHasher, remaining: &mut usize) -> Option<()> {
    *remaining = remaining.checked_sub(1)?;
    std::mem::discriminant(value).hash(digest);
    match value {
        Value::Array(values) => {
            if let Some(first) = values.first() {
                shape(first, digest, remaining)?;
            }
        }
        Value::Object(fields) => {
            fields.len().hash(digest);
            for (key, value) in fields {
                key.hash(digest);
                shape(value, digest, remaining)?;
            }
        }
        _ => {}
    }
    Some(())
}
