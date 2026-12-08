use std::collections::{BTreeMap, BTreeSet, HashSet};

use clast_browser_protocol::{BriefField, BriefType as Kind, RequestBody};
use serde_json::Value;
use sha2::{Digest as _, Sha256};
use url::Url;

use crate::{decoded::View, redact, secrets::Redactor};

pub(super) const MAX_BODY: usize = 32 << 10;
pub(super) const MAX_FIELDS: usize = 16;
const MAX_NAME: usize = 40;
const MAX_FIELD_PATH: usize = 80;
const MAX_DEPTH: usize = 5;
const MAX_ARRAY: usize = 16;
const MAX_VALUES: usize = 4096;

#[derive(Default)]
pub(super) struct Values {
    plain: HashSet<String>,
    credentials: HashSet<String>,
    overflow: bool,
}

impl Values {
    pub(super) fn add(&mut self, value: &str) {
        if value.is_empty() || value.len() > MAX_NAME * 8 {
            return;
        }
        for view in View::all(value) {
            if view.text.len() <= MAX_NAME && !self.plain.contains(&view.text) {
                if self.plain.len() == MAX_VALUES {
                    self.overflow = true;
                    break;
                }
                self.plain.insert(view.text);
            }
        }
    }

    pub(super) fn header(&mut self, name: &str, value: &str) {
        for value in redact::header_values(name, value) {
            self.credential(value);
        }
    }

    fn credential(&mut self, value: &str) {
        if self.credentials.len() >= MAX_VALUES || value.len() > MAX_BODY {
            self.overflow = true;
        } else if !value.is_empty() {
            self.credentials.insert(value.to_owned());
        }
    }

    pub(super) fn redactor(&self) -> Option<std::sync::Arc<Redactor>> {
        Redactor::from_values(self.credentials.iter().map(String::as_str))
    }

    pub(super) fn url(&mut self, url: &Url) {
        for value in std::iter::once(url.username()).chain(url.password()) {
            if !value.is_empty() {
                for view in View::all(value) {
                    self.credential(&view.text);
                }
            }
        }
        for (_, value) in url.query_pairs() {
            self.add(&value);
        }
        for segment in segments(url).skip(route_prefix(url)) {
            self.add(segment);
        }
    }

    fn json(&mut self, value: &Value) {
        match value {
            Value::String(value) => self.add(value),
            Value::Array(values) => values.iter().for_each(|v| self.json(v)),
            Value::Object(values) => values.values().for_each(|v| self.json(v)),
            _ => {}
        }
    }
}

pub(super) struct Names<'a> {
    pub(super) values: &'a Values,
    pub(super) known: Option<&'a Redactor>,
}

impl Names<'_> {
    /// Only punctuation used in identifiers is eligible. Suppress values
    /// seen in the input, including names used to carry a copy of a value.
    fn label(&self, name: &str) -> bool {
        let word = name.as_bytes();
        (1..=MAX_NAME).contains(&word.len())
            && word[0].is_ascii_alphabetic()
            && word
                .iter()
                .all(|b| b.is_ascii_alphabetic() || matches!(b, b'_' | b'-'))
            && self.visible(name)
    }

    pub(super) fn visible(&self, text: &str) -> bool {
        if self.values.overflow {
            return false;
        }
        let mut shown = text.to_owned();
        if let Some(known) = self.known {
            known.str(&mut shown);
        }
        redact::text(&mut shown);
        shown == text
            && !View::all(text)
                .iter()
                .any(|view| self.values.plain.contains(&view.text))
    }

    pub(super) fn path(&self, url: &Url) -> String {
        let mut out = String::new();
        let prefix = route_prefix(url);
        for (index, segment) in segments(url).take(7).enumerate() {
            out.push('/');
            if segment.is_empty() {
                continue;
            }
            let version = index == 1 && prefix == 3 && self.visible(segment);
            if index < prefix && (self.label(segment) || version) {
                out.push_str(segment);
            } else {
                out.push_str("{id}");
            }
        }
        if segments(url).count() > 7 {
            out.push_str("/{…}");
        }
        out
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
        // The text of a raw attribute selector can be a password, a user
        // name or any other value. Only a simple structural selector can
        // be carried across documents. CSS escapes and role names stay out.
        let mut parts = selector.split(['#', '.']);
        let tag = parts.next().unwrap_or_default();
        let mut names = parts.peekable();
        (tag.is_empty() || self.label(tag))
            && (names.peek().is_some() || !tag.is_empty())
            && names.all(|name| self.label(name))
            && self.visible(selector)
    }
}

fn segments(url: &Url) -> impl Iterator<Item = &str> {
    url.path().split('/').skip(1)
}

/// After the resource name, the path can contain arbitrary slugs, even if
/// every character looks like ordinary text.
fn route_prefix(url: &Url) -> usize {
    let mut segments = segments(url);
    if segments.next() != Some("api") {
        return 1;
    }
    if segments.next().is_some_and(api_version) {
        3
    } else {
        2
    }
}

fn api_version(segment: &str) -> bool {
    segment.strip_prefix('v').is_some_and(|version| {
        (1..=2).contains(&version.len()) && version.bytes().all(|b| b.is_ascii_digit())
    })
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
    Json(Value),
    Form(Vec<(String, Kind)>),
    Graphql(String),
}

impl Payload {
    pub(super) fn sent(body: RequestBody, values: &mut Values) -> Option<Self> {
        if body.truncated {
            return None;
        }
        if let Some(fields) = body.fields {
            let fields = fields
                .into_iter()
                .map(|field| {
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
            return Some(Self::Graphql(text));
        }
        Self::json(text.as_bytes(), values)
    }

    pub(super) fn json(bytes: &[u8], values: &mut Values) -> Option<Self> {
        let value = serde_json::from_slice(bytes).ok()?;
        values.json(&value);
        Some(Self::Json(value))
    }

    pub(super) fn operation(&self) -> Option<[u8; 32]> {
        match self {
            Self::Json(value) => operation(
                value.get("query")?.as_str()?,
                value.get("operationName").and_then(Value::as_str),
            ),
            Self::Graphql(document) => operation(document, None),
            Self::Form(_) => None,
        }
    }
}

/// Name a GraphQL operation without carrying the document, name or literals
/// into the reply. Anonymous documents are grouped by their token structure.
pub(super) fn operation(document: &str, named: Option<&str>) -> Option<[u8; 32]> {
    let tokens = document.trim_start();
    let first = tokens.split(|c: char| !c.is_ascii_alphabetic()).next()?;
    if !tokens.starts_with('{') && !matches!(first, "query" | "mutation" | "subscription") {
        return None;
    }
    if let Some(name) = named.filter(|name| !name.is_empty()) {
        return Some(Sha256::digest(name).into());
    }
    if !first.is_empty() {
        let name = tokens[first.len()..]
            .trim_start()
            .split(|c: char| !c.is_ascii_alphanumeric() && c != '_')
            .next()?;
        if !name.is_empty() {
            return Some(Sha256::digest(name).into());
        }
    }
    let mut digest = Sha256::new();
    let mut chars = tokens.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '#' => while chars.next_if(|&c| c != '\n').is_some() {},
            '"' => {
                let block = chars.next_if_eq(&'"').is_some();
                if !block || chars.next_if_eq(&'"').is_some() {
                    let mut quotes = 0;
                    while let Some(c) = chars.next() {
                        match c {
                            '\\' => {
                                chars.next();
                                quotes = 0;
                            }
                            '"' if !block || quotes == 2 => break,
                            '"' => quotes += 1,
                            _ => quotes = 0,
                        }
                    }
                }
                digest.update(b"\"");
            }
            ',' => {}
            c if c.is_whitespace() => {}
            c if c.is_ascii_digit() || c == '-' => {
                while chars
                    .next_if(|c| c.is_ascii_digit() || ".eE+-".contains(*c))
                    .is_some()
                {}
                digest.update(b"0");
            }
            c => {
                digest.update(c.encode_utf8(&mut [0; 4]));
                if c.is_ascii_alphabetic() || c == '_' {
                    while let Some(c) = chars.next_if(|c| c.is_ascii_alphanumeric() || *c == '_') {
                        digest.update([c as u8]);
                    }
                    digest.update(b" ");
                }
            }
        }
    }
    Some(digest.finalize().into())
}

#[derive(Default)]
pub(super) struct Fields {
    types: BTreeMap<String, BTreeSet<Kind>>,
    pub(super) omitted: u64,
}

impl Fields {
    pub(super) fn add(&mut self, payload: &Payload, names: &Names, withheld: &mut u64) {
        match payload {
            Payload::Json(value) => self.node(value, "", 0, names, withheld),
            Payload::Form(fields) => {
                for (field, kind) in fields {
                    self.field(names.field(field, withheld).to_owned(), *kind);
                }
            }
            Payload::Graphql(_) => self.field("$".into(), Kind::String),
        }
    }

    fn node(&mut self, value: &Value, path: &str, depth: usize, names: &Names, withheld: &mut u64) {
        if depth > MAX_DEPTH || path.len() > MAX_FIELD_PATH {
            self.omitted += 1;
            return;
        }
        let kind = match value {
            Value::Null => Kind::Null,
            Value::Bool(_) => Kind::Boolean,
            Value::Number(_) => Kind::Number,
            Value::String(_) => Kind::String,
            Value::Array(_) => Kind::Array,
            Value::Object(_) => Kind::Object,
        };
        if !(path.is_empty() && kind == Kind::Object) {
            self.field(if path.is_empty() { "$" } else { path }.to_owned(), kind);
        }
        match value {
            Value::Object(fields) => {
                // A homogeneous object with a value-like key is evidence of
                // a map. Its other keys may be values with ordinary spelling.
                let first = fields.values().next().map(std::mem::discriminant);
                let map = fields.len() > 1
                    && fields
                        .values()
                        .all(|v| first == Some(std::mem::discriminant(v)))
                    && fields.keys().any(|key| !names.label(key));
                for (key, value) in fields {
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
                    self.node(value, &path, depth + 1, names, withheld);
                }
            }
            Value::Array(items) => {
                let array = if path.is_empty() { "$" } else { path };
                let child = format!("{array}[]");
                self.omitted += items.len().saturating_sub(MAX_ARRAY) as u64;
                for item in items.iter().take(MAX_ARRAY) {
                    self.node(item, &child, depth + 1, names, withheld);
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
}
