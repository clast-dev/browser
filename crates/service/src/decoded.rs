//! Text as it reads with its escapes decoded, for finding what must not
//! show however it was written: JSON and JavaScript escapes, percent-encoding
//! and the HTML entities of `&` and quotes, one inside another. A match in a
//! [`View`] maps back to the part of the original text that wrote it.

use std::ops::Range;

/// How many encodings inside each other are decoded.
const MAX_LEVELS: usize = 8;
/// Most views of one text, however many orders there are to decode it in.
const MAX_VIEWS: usize = 12;

/// What the escapes of strings and of markup start with. Either can be
/// inside the other, so both orders are tried. Percent-encoding starts with
/// `%` and comes after them: both hold URLs, and a value's own
/// percent-encoding has to hold its delimiters until they are read.
const AROUND_URLS: &[u8; 2] = b"\\&";

/// A text after some rounds of decoding.
pub(crate) struct View {
    pub text: String,
    /// Where each byte of `text` came from in the round before, and in the
    /// original, with their ends last. Empty for the original itself.
    before: Vec<u32>,
    original: Vec<u32>,
    rounds: usize,
}

impl View {
    /// `s` itself, then what each round of decoding makes of it, the most
    /// decoded last.
    pub(crate) fn all(s: &str) -> Vec<View> {
        let mut views = vec![View {
            text: s.to_owned(),
            rounds: 0,
            before: Vec::new(),
            original: Vec::new(),
        }];
        let mut at = 0;
        while at < views.len() && views[at].rounds < MAX_LEVELS {
            let view = &views[at];
            let mut next: Vec<_> = AROUND_URLS.iter().flat_map(|&c| view.decode(c)).collect();
            if next.is_empty() {
                next.extend(view.decode(b'%'));
            }
            for view in next {
                if views.len() < MAX_VIEWS && views.iter().all(|v| v.text != view.text) {
                    views.push(view);
                }
            }
            at += 1;
        }
        views
    }

    /// The escapes that start with `start`, decoded once.
    fn decode(&self, start: u8) -> Option<View> {
        let from = self.text.as_bytes();
        // Offsets are 32 bits; no reply comes near that size.
        u32::try_from(from.len()).ok()?;
        let escape = |i: usize| (from[i] == start).then(|| unit(&from[i..])).flatten();
        (0..from.len()).find(|&i| escape(i).is_some())?;
        let mut text = Vec::with_capacity(from.len());
        let mut before = Vec::with_capacity(from.len() + 1);
        let mut i = 0;
        while i < from.len() {
            let (decoded, len) = escape(i).unwrap_or((Unit::Byte(from[i]), 1));
            match decoded {
                Unit::Byte(b) => text.push(b),
                Unit::Char(c) => text.extend(c.encode_utf8(&mut [0; 4]).bytes()),
            }
            before.resize(text.len(), i as u32);
            i += len;
        }
        before.push(from.len() as u32);
        let original = match self.original.as_slice() {
            [] => before.clone(),
            known => before.iter().map(|&at| known[at as usize]).collect(),
        };
        Some(View {
            text: valid(text),
            rounds: self.rounds + 1,
            before,
            original,
        })
    }

    /// The part of the original text that wrote `at`.
    pub(crate) fn original(&self, at: Range<usize>) -> Range<usize> {
        match self.original.as_slice() {
            [] => at,
            known => known[at.start] as usize..known[at.end] as usize,
        }
    }

    /// Whether `at` was written differently in the round before: what reads
    /// the same there was found there, with what encloses it still escaped.
    pub(crate) fn is_new(&self, at: Range<usize>) -> bool {
        match self.before.as_slice() {
            [] => true,
            // Every escape is longer than what it stands for.
            known => (known[at.end] - known[at.start]) as usize != at.len(),
        }
    }
}

enum Unit {
    /// Percent-encoding gives bytes, which may be part of a character.
    Byte(u8),
    Char(char),
}

/// The escape `b` starts with, decoded, and its length.
fn unit(b: &[u8]) -> Option<(Unit, usize)> {
    let hex = |at: usize, len: usize| {
        let digits = b.get(at..at + len)?;
        digits
            .iter()
            .try_fold(0, |n, d| Some(n * 16 + char::from(*d).to_digit(16)?))
    };
    match b {
        [b'%', ..] => Some((Unit::Byte(hex(1, 2)? as u8), 3)),
        [b'\\', b'x', ..] => Some((Unit::Char(char::from_u32(hex(2, 2)?)?), 4)),
        [b'\\', b'u', ..] => {
            let first = hex(2, 4)?;
            if let Some(c) = char::from_u32(first) {
                return Some((Unit::Char(c), 6));
            }
            let low = (b.get(6..8) == Some(b"\\u")).then(|| hex(8, 4)).flatten();
            let pair =
                low.and_then(|low| char::decode_utf16([first as u16, low as u16]).next()?.ok());
            Some(match pair {
                Some(c) => (Unit::Char(c), 12),
                None => (Unit::Char(char::REPLACEMENT_CHARACTER), 6),
            })
        }
        [b'\\', c, ..] => {
            let c = match c {
                b'n' => b'\n',
                b'r' => b'\r',
                b't' => b'\t',
                b'b' | b'f' => b' ',
                b'"' | b'\'' | b'\\' | b'/' | b'`' => *c,
                _ => return None,
            };
            Some((Unit::Byte(c), 2))
        }
        [b'&', ..] => ENTITIES
            .iter()
            .find(|(entity, _)| b.starts_with(entity))
            .map(|(entity, c)| (Unit::Byte(*c), entity.len())),
        _ => None,
    }
}

const ENTITIES: &[(&[u8], u8)] = &[
    (b"&amp;", b'&'),
    (b"&#38;", b'&'),
    (b"&#x26;", b'&'),
    (b"&quot;", b'"'),
    (b"&#34;", b'"'),
    (b"&#x22;", b'"'),
    (b"&apos;", b'\''),
    (b"&#39;", b'\''),
    (b"&#x27;", b'\''),
    (b"&#x3D;", b'='),
    (b"&#61;", b'='),
    (b"&#x2F;", b'/'),
    (b"&#47;", b'/'),
];

/// `bytes` as text of the same length, with `?` for each invalid byte.
fn valid(mut bytes: Vec<u8>) -> String {
    loop {
        match String::from_utf8(bytes) {
            Ok(text) => return text,
            Err(e) => {
                let mut start = 0;
                let mut fixed = Vec::with_capacity(e.as_bytes().len());
                for chunk in e.as_bytes().utf8_chunks() {
                    fixed.extend(chunk.valid().bytes());
                    start += chunk.valid().len() + chunk.invalid().len();
                    fixed.resize(start, b'?');
                }
                bytes = fixed;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Where `needle` reads in `s`, by rounds of decoding.
    fn find<'a>(s: &'a str, needle: &str) -> Vec<(usize, &'a str)> {
        let views = View::all(s);
        let found = views.iter().enumerate().filter_map(|(round, v)| {
            let at = v.text.find(needle)?;
            Some((round, &s[v.original(at..at + needle.len())]))
        });
        found.collect()
    }

    #[test]
    fn a_match_maps_back_to_what_wrote_it() {
        assert_eq!(find("a b", "a b"), [(0, "a b")]);
        assert_eq!(find("xK%C3%A4se/Brot", "Käse/B"), [(1, "K%C3%A4se/B")]);
        assert_eq!(find("s3cr%2540t&", "s3cr@t"), [(2, "s3cr%2540t")]);
        // `~` stands for a backslash.
        let written = "~ud83d~ude00~/~u00e4~x26".replace('~', "\\");
        assert_eq!(
            find(&format!("{{\"a\":\"{written}\"}}"), "😀/ä&"),
            [(1, written.as_str())]
        );
        assert_eq!(find(r#"{\\\"k\\\":1}"#, "\"k\":"), [(2, r#"\\\"k\\\":"#)]);
        assert_eq!(find("a=1&amp;b=2", "&b"), [(1, "&amp;b")]);
    }

    /// Two strings around a URL are read before the URL's values are.
    #[test]
    fn percent_encoding_is_decoded_last() {
        let s = "~~u0026a=1%262~~u0026b".replace('~', "\\");
        let views = View::all(&s);
        let texts: Vec<_> = views.iter().skip(2).map(|v| v.text.as_str()).collect();
        assert_eq!(texts, ["&a=1%262&b", "&a=1&2&b"]);
    }

    /// JSON in an attribute, and an attribute in JSON.
    #[test]
    fn strings_and_markup_are_decoded_in_both_orders() {
        for s in [
            "~&quot;a~~~&quot;b~&quot;",
            "~~&quot;a~~~~~~&quot;b~~&quot;",
        ] {
            let views = View::all(&s.replace('~', "\\"));
            let expected = "\"a\\\"b\"";
            assert!(views.iter().any(|v| v.text == expected), "{s}");
        }
        assert!(View::all(&"~&amp;quot;%25".repeat(9).replace('~', "\\\\")).len() <= MAX_VIEWS);
    }

    #[test]
    fn text_that_is_no_escape_stays_and_bad_bytes_keep_their_place() {
        assert_eq!(View::all(r"100% \d \u12 & \").len(), 1);
        let views = View::all("%C3é%FFz%C3");
        assert_eq!(views[1].text, "?é?z?");
        assert_eq!(views[1].original(1..3), 3..5);
        assert_eq!(views[1].original(3..5), 5..9);
        assert_eq!(View::all(r"\ud83dx")[1].text, "\u{FFFD}x");
    }

    #[test]
    fn only_what_an_escape_wrote_is_new() {
        let views = View::all(r#""a":"x\"b""#);
        assert!(views[0].is_new(0..3));
        assert!(!views[1].is_new(0..4));
        assert!(views[1].is_new(5..8));
        assert_eq!(View::all(&"%25".repeat(40)).len(), 2);
        let deep = format!("%{}41", "25".repeat(40));
        assert_eq!(View::all(&deep).len(), MAX_LEVELS + 1);
    }
}
