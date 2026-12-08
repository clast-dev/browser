//! Replies about a page's scripts: the list, places that match a search, and
//! part of one script's source.
//!
//! Bundles are megabytes on one line, so credentials are looked for only
//! around what a reply shows. A match that touches a hidden value is neither
//! shown nor counted: a search cannot be used to guess one. Positions are
//! those of the source as it is, like the one `request` names.

use std::ops::Range;
use std::time::{Duration, Instant};

use clast_browser_engine as engine;
use clast_browser_protocol::{
    PageScripts, SECRET_MARK, Script, ScriptMatch, ScriptSource, ScriptsQuery,
};

use crate::redact::{self, Span};
use crate::secrets::Redactor;

/// Longest the engine reads, and longest a search then takes.
pub(crate) const READ_TIME: Duration = Duration::from_secs(5);
const SEARCH_TIME: Duration = Duration::from_secs(3);

/// Longest text to search for, in bytes.
const MAX_SEARCH: usize = 256;
/// Bytes shown on each side of a match.
const CONTEXT: usize = 80;
/// Longest URL shown, in bytes.
const MAX_URL: usize = 1 << 10;
/// Scripts listed and matches shown when the client names no limit, and the
/// most it may ask for.
const SCRIPTS: (u32, u32) = (100, 1000);
const MATCHES: (u32, u32) = (20, 100);
/// The same for the bytes of source.
const SOURCE: (u64, u64) = (16 << 10, 1 << 20);

/// Source searched between two looks at the clock.
const BLOCK: usize = 256 << 10;
/// Source around a part that decides what is hidden in it: the name before a
/// value, the rest of a token.
const MARGIN: usize = 64 << 10;

/// What was asked, or why it makes no sense.
pub(crate) fn check(q: &ScriptsQuery) -> Result<engine::ScriptQuery, String> {
    let range = q.line.is_some() || q.column.is_some() || q.max_bytes.is_some();
    if range && (q.script.is_none() || q.search.is_some()) {
        return Err("line, column and max_bytes read one script: name it, without search".into());
    }
    if q.column.is_some() && q.line.is_none() {
        return Err("column needs a line".into());
    }
    if q.limit.is_some() && q.script.is_some() && q.search.is_none() {
        return Err("limit is for the list and for search; max_bytes cuts a source".into());
    }
    if let Some(text) = &q.search
        && !(1..=MAX_SEARCH).contains(&text.len())
    {
        return Err(format!("search takes 1 to {MAX_SEARCH} bytes of text"));
    }
    Ok(engine::ScriptQuery {
        id: q.script.clone(),
        contains: q.search.clone(),
    })
}

/// The reply to a checked query. `known` are the values the tab must not
/// show. Takes up to [`SEARCH_TIME`] of computing.
pub(crate) fn reply(
    q: &ScriptsQuery,
    found: engine::PageScripts,
    nonce: String,
    known: Option<&Redactor>,
) -> Result<PageScripts, String> {
    let mut reply = PageScripts {
        origin: crate::origin(&found.url),
        nonce,
        scripts: Vec::new(),
        matches: Vec::new(),
        source: None,
        omitted: 0,
        unread: found.unread as u64,
    };
    let limit = |(default, max): (u32, u32)| q.limit.unwrap_or(default).min(max) as usize;
    if let Some(text) = &q.search {
        let until = Instant::now() + SEARCH_TIME;
        search(
            &mut reply,
            found.scripts,
            text,
            limit(MATCHES),
            until,
            known,
        );
    } else if let Some(id) = &q.script {
        let script = found.scripts.into_iter().next();
        let script = script.ok_or_else(|| format!("the page has no script {id} now; list them"))?;
        let source = script.source.as_deref();
        let source = source.ok_or_else(|| {
            format!("the source of {id} could not be read in time, or is no longer kept")
        })?;
        reply.source = Some(part(q, &script, source, known)?);
        reply.scripts.push(listed(script, known));
    } else {
        let limit = limit(SCRIPTS);
        reply.omitted = found.scripts.len().saturating_sub(limit) as u64;
        let shown = found.scripts.into_iter().take(limit);
        reply.scripts = shown.map(|s| listed(s, known)).collect();
    }
    Ok(reply)
}

fn listed(s: engine::Script, known: Option<&Redactor>) -> Script {
    let shown = |text: String| {
        let hidden = hidden(&text, 0..text.len(), known);
        let end = text.floor_char_boundary(MAX_URL);
        let mut out = show(&text, 0..end, &hidden);
        if end < text.len() {
            out += " …";
        }
        out
    };
    Script {
        id: s.id,
        url: shown(s.url),
        inline: s.inline,
        module: s.module,
        line: s.line,
        column: s.column,
        size: s.size,
        source_map: s.source_map.map(shown),
    }
}

fn search(
    reply: &mut PageScripts,
    scripts: Vec<engine::Script>,
    text: &str,
    limit: usize,
    until: Instant,
    known: Option<&Redactor>,
) {
    for script in scripts {
        let Some(source) = script.source.as_deref() else {
            continue;
        };
        let mut place = Place::start(&script);
        let mut block = 0..0;
        let mut marks = Vec::new();
        let shown = reply.matches.len();
        for (at, _) in source.match_indices(text) {
            if at >= block.end {
                if Instant::now() >= until {
                    reply.unread += 1;
                    break;
                }
                block = at..source.ceil_char_boundary(at + BLOCK);
                marks = hidden(source, block.clone(), known);
            }
            let end = at + text.len();
            let next = marks.partition_point(|m: &Span| m.at.end <= at);
            if marks.get(next).is_some_and(|m| m.at.start < end) {
                continue;
            }
            if reply.matches.len() == limit {
                reply.omitted += 1;
                continue;
            }
            place.advance(source, at);
            let around = source.floor_char_boundary(at.saturating_sub(CONTEXT))
                ..source.ceil_char_boundary(end + CONTEXT);
            reply.matches.push(ScriptMatch {
                script: script.id.clone(),
                line: place.line,
                column: place.column,
                excerpt: show(source, around, &marks),
            });
        }
        if reply.matches.len() > shown {
            reply.scripts.push(listed(script, known));
        }
    }
}

fn part(
    q: &ScriptsQuery,
    script: &engine::Script,
    source: &str,
    known: Option<&Redactor>,
) -> Result<ScriptSource, String> {
    let mut place = Place::start(script);
    if let Some(line) = q.line {
        place.find(source, (line, q.column.unwrap_or(1)));
        if place.at == source.len() && !source.is_empty() {
            let Place { line, column, .. } = place;
            return Err(format!("the script ends at {line}:{column}"));
        }
    }
    let (line, column) = (place.line, place.column);
    let max = q.max_bytes.unwrap_or(SOURCE.0).min(SOURCE.1) as usize;
    let start = place.at;
    let end = source.floor_char_boundary(start.saturating_add(max));
    let marks = hidden(source, start..end, known);
    let text = show(source, start..end, &marks);
    place.advance(source, end);
    Ok(ScriptSource {
        line,
        column,
        text,
        next_line: (end < source.len()).then_some(place.line),
        next_column: (end < source.len()).then_some(place.column),
    })
}

/// What must not show in `part` of `source` and near it, in order and
/// without overlaps.
fn hidden(source: &str, part: Range<usize>, known: Option<&Redactor>) -> Vec<Span> {
    let start = source.floor_char_boundary(part.start.saturating_sub(MARGIN));
    let end = source.ceil_char_boundary(part.end + MARGIN);
    let text = &source[start..end];
    let mut spans = redact::spans(text);
    if let Some(known) = known {
        let secret = |at| Span {
            at,
            with: SECRET_MARK.to_owned(),
        };
        // Too many near matches to tell them apart: none of it shows.
        let found = known.spans(text).unwrap_or_else(|| vec![0..text.len()]);
        spans.extend(found.into_iter().map(secret));
    }
    spans.sort_by_key(|s| s.at.start);
    let mut merged: Vec<Span> = Vec::new();
    for mut span in spans {
        span.at = span.at.start + start..span.at.end + start;
        match merged.last_mut() {
            Some(last) if span.at.start < last.at.end => {
                last.at.end = last.at.end.max(span.at.end);
            }
            _ => merged.push(span),
        }
    }
    merged
}

/// `range` of `source` with the marks in place of what they hide, whole ones
/// where the range cuts them.
fn show(source: &str, range: Range<usize>, marks: &[Span]) -> String {
    let mut out = String::new();
    let mut at = range.start;
    let first = marks.partition_point(|m| m.at.end <= range.start);
    for mark in &marks[first..] {
        if mark.at.start >= range.end {
            break;
        }
        out += &source[at..mark.at.start.max(at)];
        out += &mark.with;
        at = mark.at.end.min(range.end);
    }
    out + &source[at..range.end]
}

/// An offset in a source and its line and column, counted as V8 does: in
/// UTF-16 units, from where the script starts in its document.
struct Place {
    at: usize,
    line: u32,
    column: u32,
}

impl Place {
    fn start(script: &engine::Script) -> Self {
        Self {
            at: 0,
            line: script.line,
            column: script.column,
        }
    }

    fn step(&mut self, source: &str, c: char) {
        self.at += c.len_utf8();
        let ends_line = match c {
            '\r' => source.as_bytes().get(self.at) != Some(&b'\n'),
            c => matches!(c, '\n' | '\u{2028}' | '\u{2029}'),
        };
        if ends_line {
            (self.line, self.column) = (self.line + 1, 1);
        } else {
            self.column += c.len_utf16() as u32;
        }
    }

    fn advance(&mut self, source: &str, to: usize) {
        for c in source[self.at..to].chars() {
            self.step(source, c);
        }
    }

    /// On to `(line, column)`, or the next place after it that exists.
    fn find(&mut self, source: &str, to: (u32, u32)) {
        for c in source[self.at..].chars() {
            if (self.line, self.column) >= to {
                break;
            }
            self.step(source, c);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const TOKEN: &str = "ghp_0123456789abcdefghij0123456789abcdef";

    fn script(source: &str) -> engine::Script {
        engine::Script {
            id: "s1".into(),
            url: "https://shop.test/app.js?token=fixture-url-token".into(),
            inline: false,
            module: false,
            line: 1,
            column: 1,
            size: Some(source.len() as u64),
            source_map: None,
            source: Some(source.into()),
        }
    }

    fn ask(q: ScriptsQuery, scripts: Vec<engine::Script>) -> Result<PageScripts, String> {
        check(&q)?;
        let found = engine::PageScripts {
            url: "https://shop.test/".into(),
            scripts,
            unread: 0,
        };
        let known = Redactor::from_values(["hunter2hunter2"].into_iter());
        reply(&q, found, "n".into(), known.as_deref())
    }

    fn find(text: &str, source: &str) -> PageScripts {
        let q = ScriptsQuery {
            search: Some(text.into()),
            ..Default::default()
        };
        ask(q, vec![script(source)]).unwrap()
    }

    #[test]
    fn a_match_in_a_bundle_shows_only_what_is_around_it() {
        let filler = "a();".repeat(200_000);
        let source = format!("{filler}fetch('/api/search?q='+q);{filler}");
        let found = find("/api/search", &source);
        let [m] = &found.matches[..] else {
            panic!("{:?}", found.matches);
        };
        assert_eq!((m.line, m.column), (1, filler.len() as u32 + 8));
        assert!(m.excerpt.contains("fetch('/api/search?q='+q)"));
        assert_eq!(m.excerpt.len(), 2 * CONTEXT + "/api/search".len());
        assert_eq!(found.scripts[0].url.split('=').nth(1), Some("[redacted]"));
    }

    #[test]
    fn a_hidden_value_is_neither_shown_nor_found() {
        let source = format!("k={{apiKey:'fixture-key-1'}};t='{TOKEN}';p='hunter2hunter2';go()");
        for guess in ["fixture-key", "ghp_0", "hunter2", "'fixture", "f"] {
            let found = find(guess, &source);
            assert!(found.matches.is_empty(), "{guess}: {:?}", found.matches);
            assert_eq!((found.omitted, found.scripts.len()), (0, 0), "{guess}");
        }
        let shown = &find("};t=", &source).matches[0].excerpt;
        assert_eq!(
            shown,
            "k={apiKey:'[redacted]'};t='[redacted]';p='[secret]';go()"
        );
    }

    /// The end of a value must not show where a range starts inside it.
    #[test]
    fn a_range_that_cuts_a_hidden_value_shows_its_mark() {
        let source = format!("t='{TOKEN}';go()");
        for (column, max_bytes, shown) in [
            (20, None, "[redacted]';go()"),
            (1, Some(10), "t='[redacted]"),
            (20, Some(5), "[redacted]"),
        ] {
            let q = ScriptsQuery {
                script: Some("s1".into()),
                line: Some(1),
                column: Some(column),
                max_bytes,
                ..Default::default()
            };
            let source = ask(q, vec![script(&source)]).unwrap().source.unwrap();
            assert_eq!(source.text, shown, "{column} {max_bytes:?}");
        }
    }

    /// Reading on from `next` gives the whole source, and positions count
    /// from the document, in UTF-16 units.
    #[test]
    fn a_source_is_read_in_parts() {
        let text = "let a = '😀ü';\r\nb();\rc();\u{2028}d()";
        let inline = engine::Script {
            line: 5,
            column: 9,
            ..script(text)
        };
        let (mut read, mut places) = (String::new(), Vec::new());
        let mut next = None;
        loop {
            let q = ScriptsQuery {
                script: Some("s1".into()),
                line: next.map(|(line, _)| line),
                column: next.map(|(_, column)| column),
                max_bytes: Some(4),
                ..Default::default()
            };
            let part = ask(q, vec![inline.clone()]).unwrap().source.unwrap();
            read += &part.text;
            places.push((part.line, part.column));
            next = part.next_line.zip(part.next_column);
            if next.is_none() {
                break;
            }
        }
        assert_eq!(read, text);
        assert_eq!(places[..3], [(5, 9), (5, 13), (5, 17)]);
        let found = ask(
            ScriptsQuery {
                search: Some("()".into()),
                ..Default::default()
            },
            vec![inline.clone()],
        );
        let places = found.unwrap().matches.into_iter();
        assert_eq!(
            places.map(|m| (m.line, m.column)).collect::<Vec<_>>(),
            [(6, 2), (7, 2), (8, 2)]
        );
        let past = ScriptsQuery {
            script: Some("s1".into()),
            line: Some(99),
            ..Default::default()
        };
        assert_eq!(
            ask(past, vec![inline]).unwrap_err(),
            "the script ends at 8:4"
        );
    }

    #[test]
    fn what_a_limit_leaves_out_is_counted() {
        let found = find("a()", &"a();".repeat(50));
        assert_eq!((found.matches.len(), found.omitted), (20, 30));
        let q = ScriptsQuery {
            limit: Some(2),
            ..Default::default()
        };
        let listed = ask(q, vec![script("a"), script("b"), script("c")]).unwrap();
        assert_eq!((listed.scripts.len(), listed.omitted), (2, 1));
    }

    #[test]
    fn a_search_without_time_left_says_so() {
        let mut reply = ask(ScriptsQuery::default(), Vec::new()).unwrap();
        let scripts = vec![script("a()"), script("a()")];
        search(&mut reply, scripts, "a()", 20, Instant::now(), None);
        assert_eq!((reply.matches.len(), reply.unread), (0, 2));
    }

    #[test]
    fn queries_that_mix_modes_are_refused() {
        let id = || Some("s1".to_owned());
        let text = || Some("x".to_owned());
        let none = ScriptsQuery::default;
        for q in [
            ScriptsQuery {
                line: Some(1),
                ..none()
            },
            ScriptsQuery {
                script: id(),
                column: Some(1),
                ..none()
            },
            ScriptsQuery {
                script: id(),
                search: text(),
                max_bytes: Some(1),
                ..none()
            },
            ScriptsQuery {
                script: id(),
                limit: Some(1),
                ..none()
            },
            ScriptsQuery {
                search: Some(String::new()),
                ..none()
            },
            ScriptsQuery {
                search: Some("x".repeat(257)),
                ..none()
            },
        ] {
            assert!(check(&q).is_err(), "{q:?}");
        }
    }
}
