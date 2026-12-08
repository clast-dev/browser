//! Replies about a page's scripts: the list, places that match a search, and
//! part of one script's source.
//!
//! Bundles are megabytes on one line, so credentials are looked for in the
//! [`BLOCK`]s a reply shows something of, not in all of them. Only the text
//! between hidden values is searched: a search cannot be used to guess one.
//! Positions are those of the source as it is, so that the one `request`
//! names can be read. They tell how long a hidden value is, as a response's
//! `content-length` does.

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

/// Source that credentials are looked for in together: as much as a response
/// body shows. A search looks at the clock once per block.
const BLOCK: usize = 1 << 20;
/// Source before a block that can decide what is hidden in it, such as the
/// name of a long list, and after it, such as the rest of a token.
const BEFORE: usize = BLOCK;
const AFTER: usize = 64 << 10;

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
        origin: shown(crate::origin(&found.url), known),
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

/// A short text of the page's, such as a URL.
fn shown(text: String, known: Option<&Redactor>) -> String {
    let mut marks = Marks::new(&text, known);
    marks.cover(0..text.len());
    let end = floor(&text, MAX_URL);
    let mut out = marks.show(0..end);
    if end < text.len() {
        out += " …";
    }
    out
}

fn listed(s: engine::Script, known: Option<&Redactor>) -> Script {
    Script {
        id: s.id,
        url: shown(s.url, known),
        inline: s.inline,
        module: s.module,
        line: s.line,
        column: s.column,
        size: s.size,
        source_map: s.source_map.map(|map| shown(map, known)),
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
    for mut script in scripts {
        let Some(source) = script.source.take() else {
            continue;
        };
        let mut place = Place::start(&script);
        let mut marks = Marks::new(&source, known);
        let before = reply.matches.len();
        let mut from = 0;
        while let Some(at) = source[from..].find(text).map(|at| from + at) {
            let end = at + text.len();
            let around = floor(&source, at.saturating_sub(CONTEXT))..ceil(&source, end + CONTEXT);
            if !marks.covers(&around) {
                if Instant::now() >= until {
                    reply.unread += 1;
                    break;
                }
                marks.cover(around.clone());
            }
            if let Some(mark) = marks.touching(&(at..end)) {
                // On with the text after it: what it hides decides nothing.
                from = mark.at.end;
                continue;
            }
            from = end;
            if reply.matches.len() == limit {
                reply.omitted += 1;
                continue;
            }
            place.advance(&source, at);
            reply.matches.push(ScriptMatch {
                script: script.id.clone(),
                line: place.line,
                column: place.column,
                excerpt: marks.show(around),
            });
        }
        if reply.matches.len() > before {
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
    let (line, column, start) = (place.line, place.column, place.at);
    let max = q.max_bytes.unwrap_or(SOURCE.0).min(SOURCE.1) as usize;
    // At least a character, so that reading on always gets further.
    let end = floor(source, start + max).max(ceil(source, start + 1));
    let mut marks = Marks::new(source, known);
    marks.cover(start..end);
    let text = marks.show(start..end);
    let cut = marks.touching(&(end.saturating_sub(1)..end));
    place.advance(source, cut.map_or(end, |mark| mark.at.end));
    let more = place.at < source.len();
    Ok(ScriptSource {
        line,
        column,
        text,
        next_line: more.then_some(place.line),
        next_column: more.then_some(place.column),
    })
}

/// The next character boundary at or before `at`, and at or after it.
fn floor(s: &str, at: usize) -> usize {
    let at = at.min(s.len());
    (0..=at).rev().find(|&i| s.is_char_boundary(i)).unwrap_or(0)
}

fn ceil(s: &str, at: usize) -> usize {
    (at..s.len())
        .find(|&i| s.is_char_boundary(i))
        .unwrap_or(s.len())
}

/// What must not show in a source, found block by block.
struct Marks<'a> {
    source: &'a str,
    known: Option<&'a Redactor>,
    /// In order, without overlaps.
    spans: Vec<Span>,
    covered: Range<usize>,
}

impl<'a> Marks<'a> {
    fn new(source: &'a str, known: Option<&'a Redactor>) -> Self {
        Self {
            source,
            known,
            spans: Vec::new(),
            covered: 0..0,
        }
    }

    fn covers(&self, range: &Range<usize>) -> bool {
        self.covered.start <= range.start && range.end <= self.covered.end
    }

    /// Finds what is hidden in the blocks of `range`. Blocks start at fixed
    /// places, so what shows does not depend on what was asked.
    fn cover(&mut self, range: Range<usize>) {
        if !self.covered.contains(&range.start) {
            let start = range.start - range.start % BLOCK;
            self.covered = start..start;
            self.spans.clear();
        }
        while self.covered.end < range.end {
            let end = (self.covered.end + BLOCK).min(self.source.len());
            let found = hidden(self.source, self.covered.end..end, self.known);
            merge(&mut self.spans, found);
            self.covered.end = end;
        }
    }

    /// The first hidden part that has any of `range`.
    fn touching(&self, range: &Range<usize>) -> Option<&Span> {
        let next = self.spans.partition_point(|m| m.at.end <= range.start);
        self.spans.get(next).filter(|m| m.at.start < range.end)
    }

    fn show(&self, range: Range<usize>) -> String {
        show(self.source, range, &self.spans)
    }
}

/// Adds `spans` to `to`, in order; overlapping ones become one, with the mark
/// of the one that starts first.
fn merge(to: &mut Vec<Span>, spans: Vec<Span>) {
    let mut all = std::mem::take(to);
    all.extend(spans);
    all.sort_by_key(|s| (s.at.start, std::cmp::Reverse(s.at.end)));
    for span in all {
        match to.last_mut() {
            Some(last) if span.at.start < last.at.end => {
                last.at.end = last.at.end.max(span.at.end);
            }
            _ => to.push(span),
        }
    }
}

/// What must not show in `block` of `source`. As in every reply about the
/// tab's traffic, known values are replaced first and the rules look at the
/// result.
fn hidden(source: &str, block: Range<usize>, known: Option<&Redactor>) -> Vec<Span> {
    let start = floor(source, block.start.saturating_sub(BEFORE));
    let text = &source[start..ceil(source, block.end + AFTER)];
    let mut secret = Vec::new();
    if let Some(known) = known {
        // Too many near matches to tell them apart: none of it shows.
        let found = known.spans(text).unwrap_or_else(|| {
            let all = 0..text.len();
            std::iter::once(all).collect()
        });
        let with = || SECRET_MARK.to_owned();
        let found = found.into_iter().map(|at| Span { at, with: with() });
        merge(&mut secret, found.collect());
    }
    let replaced = show(text, 0..text.len(), &secret);
    // Where each mark is in `replaced`, and the part of `text` it hides.
    let (mut from, mut to) = (0, 0);
    let mut marks = Vec::new();
    for Span { at, with } in &secret {
        let start = to + (at.start - from);
        (from, to) = (at.end, start + with.len());
        marks.push((start..to, at.clone()));
    }
    let original = |at: usize, end: bool| {
        let next = marks.partition_point(|(mark, _)| mark.end <= at);
        match (marks.get(next), next.checked_sub(1).map(|i| &marks[i])) {
            (Some((mark, hides)), _) if mark.start < at && end => hides.end,
            (Some((mark, hides)), _) if mark.start < at => hides.start,
            (_, Some((mark, hides))) => hides.end + (at - mark.end),
            _ => at,
        }
    };
    let rules: Vec<_> = redact::spans(&replaced)
        .into_iter()
        .map(|s| Span {
            at: original(s.at.start, false)..original(s.at.end, true),
            with: s.with,
        })
        .collect();
    secret.extend(rules);
    let mut all = Vec::new();
    merge(&mut all, secret);
    for span in &mut all {
        span.at = span.at.start + start..span.at.end + start;
    }
    all.retain(|s| s.at.end > block.start && s.at.start < block.end);
    all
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
            document: "https://shop.test/".into(),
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
                max_bytes: Some(1),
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
        assert_eq!(places[..3], [(5, 9), (5, 10), (5, 11)]);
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

    /// Context far from a value, a known value beside a token, and a login
    /// in the page's own URL, as in a response body's reply.
    #[test]
    fn credentials_hide_as_they_do_in_a_response_body() {
        let filler = "a();".repeat(90_000);
        let source = format!(
            "r={{code:\"fixture-code\"}};{filler}b={{\"grant_type\":\"authorization_code\"}};\
             id=\"hunter2hunter2{TOKEN}\";end()"
        );
        assert!(find("fixture-code", &source).matches.is_empty());
        assert_eq!(
            find("r={", &source).matches[0].excerpt[..25],
            *"r={code:\"[redacted]\"};a()"
        );
        let excerpt = &find("end()", &source).matches[0].excerpt;
        assert!(excerpt.ends_with("[secret][redacted]\";end()"), "{excerpt}");

        let found = engine::PageScripts {
            url: "https://user:fixture-password@shop.test/".into(),
            scripts: Vec::new(),
            unread: 0,
        };
        let reply = reply(&ScriptsQuery::default(), found, "n".into(), None).unwrap();
        assert_eq!(reply.origin, "https://[redacted]@shop.test");
    }

    /// The same values in a block's margin and in the next block.
    #[test]
    fn a_value_at_the_edge_of_a_block_is_hidden() {
        for before in [BLOCK - 20, BLOCK] {
            let source = format!("{}t='{TOKEN}';go()", " ".repeat(before));
            let found = find("go()", &source);
            let excerpt = found.matches[0].excerpt.trim_start();
            assert_eq!(excerpt, "t='[redacted]';go()", "{before}");
        }
    }

    #[test]
    fn a_list_that_starts_in_the_block_before_is_hidden() {
        let list = "'fixture-item',".repeat(20_000);
        let source = format!(
            "{}x={{auth:[{list}]}};end()",
            " ".repeat(BLOCK - (128 << 10))
        );
        assert!(source.len() > BLOCK + (100 << 10));
        assert!(find("fixture-item", &source).matches.is_empty());
    }

    #[test]
    fn a_later_span_that_starts_earlier_hides_all_of_both() {
        let span = |at| Span {
            at,
            with: "*".into(),
        };
        let mut spans = vec![span(0..2), span(6..9)];
        merge(&mut spans, vec![span(4..12)]);
        assert_eq!(show("abcdefghijklmn", 0..14, &spans), "*cd*mn");
    }

    /// Whatever a hidden value is, the same visible text is found.
    #[test]
    fn a_hidden_match_takes_nothing_from_a_visible_one() {
        for hidden in ["a", "b"] {
            let source = format!("// password:\"fixture\\\"{hidden}\"a\"");
            assert_eq!(find("\"a\"", &source).matches.len(), 1, "{source}");
        }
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
