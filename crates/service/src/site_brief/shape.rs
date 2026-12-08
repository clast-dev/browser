use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::hash::{DefaultHasher, Hash, Hasher};

use clast_browser_protocol::{BriefField, BriefType as Kind, RequestBody};
use serde_json::Value;
use sha2::{Digest as _, Sha256};
use url::Url;

use crate::{decoded::View, redact, secrets::Redactor};

pub(super) const MAX_BODY: usize = 256 << 10;
pub(super) const MAX_FIELDS: usize = 64;
const MAX_NAME: usize = 40;
pub(super) const MAX_SEGMENTS: usize = 7;
const MAX_FIELD_PATH: usize = 80;
const MAX_DEPTH: usize = 5;
const MAX_ARRAY: usize = 16;
const MAX_VISITS: usize = 512;
const MAX_VALUES: usize = 4096;
const MAX_CREDENTIAL_BYTES: usize = 512 << 10;

#[derive(Default)]
pub(super) struct Values {
    plain: HashSet<String>,
    path_values: HashSet<String>,
    credentials: HashSet<String>,
    credential_bytes: usize,
    pub(super) plain_omitted: bool,
    pub(super) credentials_overflow: bool,
}

impl Values {
    pub(super) fn add(&mut self, value: &str) {
        if value.is_empty() || value.len() > MAX_NAME * 8 {
            return;
        }
        for view in View::all(value)
            .into_iter()
            .filter(|v| v.text.len() <= MAX_NAME)
        {
            if let Some(probe) = self.path_values.take(&view.text) {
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
        for value in redact::header_values(name, value) {
            self.credential(value);
        }
    }

    fn credential(&mut self, value: &str) {
        if self.credentials_overflow || value.is_empty() || self.credentials.contains(value) {
            return;
        }
        if self.credentials.len() >= MAX_VALUES
            || self.credential_bytes + value.len() > MAX_CREDENTIAL_BYTES
        {
            self.credentials_overflow = true;
        } else {
            self.credential_bytes += value.len();
            self.credentials.insert(value.to_owned());
        }
    }

    pub(super) fn redactor(&self) -> Option<std::sync::Arc<Redactor>> {
        if self.credentials_overflow {
            return None;
        }
        Redactor::from_values(self.credentials.iter().map(String::as_str))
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
            if !value.is_empty() {
                for view in View::all(value) {
                    self.credential(&view.text);
                }
            }
        }
        let pairs: Vec<_> = url.query_pairs().collect();
        let oauth = redact::is_oauth(pairs.iter().map(|(name, _)| name.as_ref()));
        for (name, value) in pairs {
            self.parameter_credential(&name, &value, oauth);
        }
    }

    fn parameter_credential(&mut self, name: &str, value: &str, oauth: bool) {
        if redact::is_secret_parameter(name, oauth) {
            self.header(name, value);
            self.credential(value);
        }
    }

    fn json(&mut self, value: &Value) {
        match value {
            Value::String(value) => self.add(value),
            Value::Number(value) => self.add(&value.to_string()),
            Value::Array(values) => values.iter().for_each(|v| self.json(v)),
            Value::Object(values) => {
                let oauth =
                    values.contains_key("grant_type") || values.contains_key("code_verifier");
                for (key, value) in values {
                    if let Some(value) = value.as_str()
                        && (redact::is_secret(key) || (oauth && key == "code"))
                    {
                        self.header(key, value);
                        self.credential(value);
                    }
                    self.json(value);
                }
            }
            _ => {}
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
        if self.values.credentials_overflow {
            return false;
        }
        let mut shown = text.to_owned();
        if let Some(known) = self.known {
            known.str(&mut shown);
        }
        redact::text(&mut shown);
        shown == text
    }

    fn value(&self, text: &str) -> bool {
        self.values.plain.contains(text)
            || View::all(text)
                .iter()
                .any(|view| self.values.plain.contains(&view.text))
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
            return Some(Self::Graphql(text));
        }
        Self::json(text.as_bytes(), values)
    }

    pub(super) fn json(bytes: &[u8], values: &mut Values) -> Option<Self> {
        if bytes.len() > MAX_BODY {
            return None;
        }
        let value = serde_json::from_slice(bytes).ok()?;
        values.json(&value);
        Some(Self::Json(value))
    }

    pub(super) fn operation(&self) -> Option<Operation> {
        match self {
            Self::Json(value) => {
                let named = value.get("operationName").and_then(Value::as_str);
                if let Some(query) = value.get("query").and_then(Value::as_str) {
                    operation(query, named)
                } else {
                    value
                        .pointer("/extensions/persistedQuery/sha256Hash")?
                        .as_str()?;
                    Some(named_operation(named.filter(|name| !name.is_empty())?))
                }
            }
            Self::Graphql(document) => operation(document, None),
            Self::Form(_) => None,
        }
    }

    pub(super) fn response_shape(&self) -> Option<u64> {
        let Self::Json(value) = self else {
            return None;
        };
        match value {
            Value::Object(fields) if !fields.is_empty() => {}
            Value::Array(values) if !values.is_empty() => {}
            _ => return None,
        }
        let mut digest = DefaultHasher::new();
        shape(value, &mut digest, &mut 128)?;
        Some(digest.finish())
    }
}

#[derive(Debug, PartialEq, Eq)]
pub(super) struct Operation {
    pub(super) key: [u8; 32],
    pub(super) name: Option<String>,
}

/// Anonymous documents are grouped by token structure, with literals removed.
pub(super) fn operation(document: &str, named: Option<&str>) -> Option<Operation> {
    let tokens = graphql_tokens(document);
    let first = tokens.split(|c: char| !c.is_ascii_alphabetic()).next()?;
    let named = named.filter(|name| !name.is_empty());
    if first == "fragment" {
        return named.map(named_operation);
    }
    if !tokens.starts_with('{') && !matches!(first, "query" | "mutation" | "subscription") {
        return None;
    }
    let document_name = (!first.is_empty()).then(|| {
        graphql_tokens(&tokens[first.len()..])
            .split(|c: char| !c.is_ascii_alphanumeric() && c != '_')
            .next()
            .unwrap_or_default()
    });
    if let Some(name) = named.or(document_name).filter(|name| !name.is_empty()) {
        return Some(named_operation(name));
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
    Some(Operation {
        key: digest.finalize().into(),
        name: None,
    })
}

fn graphql_tokens(mut source: &str) -> &str {
    loop {
        source =
            source.trim_start_matches(|c: char| c.is_whitespace() || c == ',' || c == '\u{feff}');
        if !source.starts_with('#') {
            return source;
        }
        source = source.find(['\n', '\r']).map_or("", |end| &source[end..]);
    }
}

fn named_operation(name: &str) -> Operation {
    Operation {
        key: Sha256::digest(name).into(),
        name: (identifier(name) && !name.contains('-')).then(|| name.to_owned()),
    }
}

#[derive(Default)]
pub(super) struct Fields {
    types: BTreeMap<String, BTreeSet<Kind>>,
    pub(super) omitted: u64,
}

impl Fields {
    pub(super) fn add(&mut self, payload: &Payload, names: &Names, withheld: &mut u64) {
        match payload {
            Payload::Json(value) => {
                let mut remaining = MAX_VISITS;
                self.node(value, "", 0, names, withheld, &mut remaining);
            }
            Payload::Form(fields) => {
                self.omitted += fields.len().saturating_sub(MAX_VISITS) as u64;
                for (field, kind) in fields.iter().take(MAX_VISITS) {
                    self.field(names.field(field, withheld).to_owned(), *kind);
                }
            }
            Payload::Graphql(_) => self.field("$".into(), Kind::String),
        }
    }

    fn node(
        &mut self,
        value: &Value,
        path: &str,
        depth: usize,
        names: &Names,
        withheld: &mut u64,
        remaining: &mut usize,
    ) {
        if depth > MAX_DEPTH || path.len() > MAX_FIELD_PATH {
            self.omitted += 1;
            return;
        }
        *remaining = remaining.saturating_sub(1);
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
                let map = dynamic_map(fields, names);
                for (index, (key, value)) in fields.iter().enumerate() {
                    if *remaining == 0 {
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
                        self.node(value, &path, depth + 1, names, withheld, remaining);
                    } else {
                        *withheld += 1;
                    }
                }
            }
            Value::Array(items) => {
                let array = if path.is_empty() { "$" } else { path };
                let child = format!("{array}[]");
                self.omitted += items.len().saturating_sub(MAX_ARRAY) as u64;
                for (index, item) in items.iter().take(MAX_ARRAY).enumerate() {
                    if *remaining == 0 {
                        self.omitted += (items.len().min(MAX_ARRAY) - index) as u64;
                        break;
                    }
                    self.node(item, &child, depth + 1, names, withheld, remaining);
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

fn dynamic_map(fields: &serde_json::Map<String, Value>, names: &Names) -> bool {
    let value_key = |key: &str| id_shape(key) || key.contains('@');
    let first = fields.values().next().map(std::mem::discriminant);
    if fields.keys().any(|key| value_key(key))
        && (fields.keys().all(|key| value_key(key))
            || fields
                .values()
                .all(|v| first == Some(std::mem::discriminant(v))))
    {
        return true;
    }
    let mut matching = fields
        .iter()
        .filter(|(key, _)| names.value(key))
        .filter_map(|(_, value)| value.as_object());
    let Some(first) = matching.next().filter(|fields| !fields.is_empty()) else {
        return false;
    };
    matching.any(|other| {
        other.keys().eq(first.keys())
            && other
                .values()
                .map(std::mem::discriminant)
                .eq(first.values().map(std::mem::discriminant))
    })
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
