use serde_json::Value;
use sha2::{Digest as _, Sha256};
use url::Url;

const ENVELOPE_FIELDS: [&str; 6] = [
    "query",
    "variables",
    "extensions",
    "documentId",
    "doc_id",
    "id",
];

#[derive(Debug, PartialEq, Eq)]
pub(super) struct Operation {
    pub(super) key: [u8; 32],
    pub(super) name: Option<String>,
}

pub(super) fn from_url(url: &Url) -> Option<Operation> {
    let pairs: Vec<_> = url.query_pairs().collect();
    let field = |key: &str| {
        pairs
            .iter()
            .find(|(name, _)| name == key)
            .map(|(_, v)| v.as_ref())
    };
    let extensions: Option<Value> = field("extensions").and_then(|v| serde_json::from_str(v).ok());
    envelope(
        field("query"),
        field("operationName"),
        extensions
            .as_ref()
            .and_then(persisted_hash)
            .or_else(|| document_ids(field).next()),
        ENVELOPE_FIELDS.iter().any(|key| field(key).is_some()),
    )
}

pub(super) fn from_json(value: &Value) -> Option<Operation> {
    let single = |value: &Value| {
        let field = |key: &str| value.get(key).map(|v| v.as_str().unwrap_or_default());
        envelope(
            field("query"),
            field("operationName"),
            value
                .get("extensions")
                .and_then(persisted_hash)
                .or_else(|| document_ids(field).next()),
            ENVELOPE_FIELDS.iter().any(|key| field(key).is_some()),
        )
    };
    let Some(batch) = value.as_array() else {
        return single(value);
    };
    if batch.is_empty() {
        return None;
    }
    let mut digest = Sha256::new_with_prefix(b"batch\0");
    for item in batch {
        digest.update(single(item)?.key);
    }
    Some(Operation {
        key: digest.finalize().into(),
        name: None,
    })
}

pub(super) fn persisted_hash(extensions: &Value) -> Option<&str> {
    extensions
        .pointer("/persistedQuery/sha256Hash")?
        .as_str()
        .filter(|v| !v.is_empty())
}

pub(super) fn document_ids<'a>(
    field: impl Fn(&str) -> Option<&'a str>,
) -> impl Iterator<Item = &'a str> {
    let has_companion = field("variables").is_some() || field("extensions").is_some();
    ["documentId", "doc_id", "id"]
        .into_iter()
        .filter(move |_| has_companion)
        .filter_map(field)
        .filter(|value| hash_like(value))
}

pub(super) fn operation(source: &str, named: Option<&str>) -> Option<Operation> {
    envelope(Some(source), named, None, false)
}

pub(super) fn hash_like(query: &str) -> bool {
    let bytes = query.as_bytes();
    bytes.len() >= 32
        && (bytes.iter().all(u8::is_ascii_hexdigit)
            || (bytes
                .iter()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
                && bytes.iter().any(u8::is_ascii_uppercase)
                && bytes.iter().any(u8::is_ascii_lowercase)
                && bytes.iter().any(u8::is_ascii_digit)))
}

fn envelope(
    query: Option<&str>,
    named: Option<&str>,
    hash: Option<&str>,
    has_companion: bool,
) -> Option<Operation> {
    let hash = hash.or_else(|| query.filter(|query| has_companion && hash_like(query)));
    let document = query.and_then(document);
    let name = named
        .filter(|v| {
            (has_companion || document.is_some()) && !v.is_empty() && name_end(v) == v.len()
        })
        .or_else(|| document.as_ref().and_then(|(_, name)| *name));
    let mut digest = Sha256::new();
    if let Some(name) = name {
        digest.update(b"name\0");
        digest.update(name);
        digest.update(b"\0");
    }
    if let Some(hash) = hash {
        digest.update(b"persisted\0");
        digest.update(hash);
    } else if let Some((key, _)) = document {
        digest.update(b"structure\0");
        digest.update(key);
    } else if name.is_none() {
        return None;
    }
    Some(Operation {
        key: digest.finalize().into(),
        name: name.filter(|name| name.len() <= 40).map(str::to_owned),
    })
}

fn name_start(c: char) -> bool {
    c.is_ascii_alphabetic() || c == '_'
}

fn name_part(c: char) -> bool {
    name_start(c) || c.is_ascii_digit()
}

fn name_end(source: &str) -> usize {
    if source.starts_with(name_start) {
        source.find(|c| !name_part(c)).unwrap_or(source.len())
    } else {
        0
    }
}

fn significant(mut source: &str) -> &str {
    loop {
        source =
            source.trim_start_matches(|c: char| c.is_whitespace() || c == ',' || c == '\u{feff}');
        if !source.starts_with('#') {
            return source;
        }
        source = source.find(['\n', '\r']).map_or("", |end| &source[end..]);
    }
}

enum Definition<'a> {
    Operation(Option<&'a str>),
    Fragment,
}

fn definition(source: &str) -> Option<Definition<'_>> {
    if source.starts_with('{') {
        return Some(Definition::Operation(None));
    }
    let keyword = name_end(source);
    let tail = significant(&source[keyword..]);
    let end = name_end(tail);
    let rest = significant(&tail[end..]);
    match &source[..keyword] {
        "query" | "mutation" | "subscription" if rest.starts_with(['(', '@', '{']) => {
            Some(Definition::Operation((end != 0).then_some(&tail[..end])))
        }
        "fragment" if end != 0 && rest.get(..name_end(rest)) == Some("on") => {
            let type_name = significant(&rest[2..]);
            let end = name_end(type_name);
            (end != 0 && significant(&type_name[end..]).starts_with(['@', '{']))
                .then_some(Definition::Fragment)
        }
        _ => None,
    }
}

/// Check for balanced selections and hash the tokens with literals removed.
fn document(source: &str) -> Option<([u8; 32], Option<&str>)> {
    let mut digest = Sha256::new_with_prefix(b"document\0");
    let mut chars = source.char_indices().peekable();
    let mut delimiters = Vec::new();
    let mut head = None;
    let mut first_operation = None;
    let mut field = false;
    while let Some((at, c)) = chars.next() {
        if head.is_none() && !c.is_whitespace() && !matches!(c, '#' | ',' | '\u{feff}') {
            head = Some(definition(&source[at..])?);
        }
        match c {
            '#' => while chars.next_if(|(_, c)| !matches!(c, '\n' | '\r')).is_some() {},
            '"' => {
                let block = chars.next_if(|(_, c)| *c == '"').is_some();
                if !block || chars.next_if(|(_, c)| *c == '"').is_some() {
                    let mut quotes = 0;
                    loop {
                        match chars.next()?.1 {
                            '\\' => {
                                chars.next()?;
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
            ',' | '\u{feff}' => {}
            c if c.is_whitespace() => {}
            c if c.is_ascii_digit() || c == '-' => {
                while chars
                    .next_if(|(_, c)| c.is_ascii_digit() || ".eE+-".contains(*c))
                    .is_some()
                {}
                digest.update(b"0");
            }
            c => {
                match c {
                    '{' => delimiters.push('}'),
                    '(' => delimiters.push(')'),
                    '[' => delimiters.push(']'),
                    '}' | ')' | ']' => {
                        if delimiters.pop() != Some(c) {
                            return None;
                        }
                        if c == '}' && delimiters.is_empty() {
                            if !field {
                                return None;
                            }
                            if let Some(Definition::Operation(name)) = head.take() {
                                first_operation.get_or_insert(name);
                            }
                            field = false;
                        }
                    }
                    _ => {}
                }
                digest.update(c.encode_utf8(&mut [0; 4]));
                if name_start(c) {
                    field |= delimiters.as_slice() == ['}'];
                    while let Some((_, c)) = chars.next_if(|(_, c)| name_part(*c)) {
                        digest.update([c as u8]);
                    }
                    digest.update(b" ");
                }
            }
        }
    }
    if head.is_some() || !delimiters.is_empty() {
        return None;
    }
    first_operation.map(|name| (digest.finalize().into(), name))
}
