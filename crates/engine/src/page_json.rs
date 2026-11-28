//! JSON a page wrote. JavaScript strings may hold a lone UTF-16 surrogate
//! (page text, or a slice cut through an emoji), and `JSON.stringify` and
//! Chromium both write it as an escape such as `\uD800`, which `serde_json`
//! refuses. These helpers read such JSON with each lone surrogate as `�`.

use serde::de::DeserializeOwned;

/// Rewrites each unpaired surrogate escape in `json` to `\uFFFD` in place;
/// returns whether it changed any.
pub fn replace_lone_surrogates(json: &mut [u8]) -> bool {
    let unit = |json: &[u8], at: usize| -> Option<u16> {
        let escape = json.get(at..at + 6)?;
        let hex = escape.strip_prefix(b"\\u")?;
        if !hex.iter().all(u8::is_ascii_hexdigit) {
            return None;
        }
        u16::from_str_radix(std::str::from_utf8(hex).ok()?, 16).ok()
    };
    let mut changed = false;
    let mut i = 0;
    while i < json.len() {
        if json[i] != b'\\' {
            i += 1;
            continue;
        }
        i += match unit(json, i) {
            // Any other escape, `\\` included, is two bytes.
            None => 2,
            Some(0xD800..=0xDBFF)
                if unit(json, i + 6).is_some_and(|low| (0xDC00..=0xDFFF).contains(&low)) =>
            {
                12
            }
            Some(0xD800..=0xDFFF) => {
                json[i + 2..i + 6].copy_from_slice(b"FFFD");
                changed = true;
                6
            }
            Some(_) => 6,
        };
    }
    changed
}

/// Parses JSON a page script returned. Well-formed JSON takes the single
/// parse; JSON that fails is parsed again with its lone surrogates as `�`.
pub fn from_page_json<T: DeserializeOwned>(json: &str) -> serde_json::Result<T> {
    serde_json::from_str(json).or_else(|e| {
        let mut bytes = json.as_bytes().to_vec();
        if replace_lone_surrogates(&mut bytes) {
            serde_json::from_slice(&bytes)
        } else {
            Err(e)
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::Value;

    #[test]
    fn lone_surrogate_escapes_become_replacement_characters() {
        let fixed = |raw: &str| {
            let mut json = raw.as_bytes().to_vec();
            let changed = replace_lone_surrogates(&mut json);
            (String::from_utf8(json).unwrap(), changed)
        };
        let (json, changed) = fixed(r#"{"a":"x\ud800y","b":"\uDC00","c":"z\uDBFF"}"#);
        assert!(changed);
        let value: Value = serde_json::from_str(&json).unwrap();
        assert_eq!(value["a"], "x\u{FFFD}y");
        assert_eq!(value["b"], "\u{FFFD}");
        assert_eq!(value["c"], "z\u{FFFD}");
        // A pair, an escaped backslash before `u` and other escapes stay.
        let kept = r#"{"a":"\ud83d\ude00","b":"\\ud800","c":"\n\u00e9"}"#;
        assert_eq!(fixed(kept), (kept.to_owned(), false));
        // A high surrogate before a non-low escape is still lone.
        let (json, _) = fixed(r#""\ud800\u0041""#);
        assert_eq!(serde_json::from_str::<String>(&json).unwrap(), "\u{FFFD}A");
    }

    #[test]
    fn page_json_reads_lone_surrogates_and_keeps_other_errors() {
        let v: Value = from_page_json(r#"{"label":"a\ud83d","ok":"\ud83d\ude00"}"#).unwrap();
        assert_eq!(v["label"], "a\u{FFFD}");
        assert_eq!(v["ok"], "\u{1F600}");
        assert!(from_page_json::<Value>(r#"{"label":"#).is_err());
    }
}
