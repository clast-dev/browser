//! What an app shows of a tab's console and traffic without what the tab's
//! password fields held.

use super::hide;
use crate::{
    BodyContent, BriefTraffic, ConsoleMessage, NetworkRequest, RequestDetails, ResponseBody,
    ScriptPosition,
};

/// How much of a body to read past what is wanted, so that a password across that
/// limit is whole: a byte of one takes up to 6 when it is escaped in JSON, and each
/// of these up to 7 when it is percent-encoded as often as [`hide`] decodes.
pub fn overlap(passwords: &[String]) -> usize {
    6 * 7 * passwords.iter().map(String::len).max().unwrap_or(0)
}

pub fn hide_message(message: &mut ConsoleMessage, passwords: &[String]) {
    message.text = hide(&message.text, passwords);
    if let Some(url) = &mut message.url {
        *url = hide(url, passwords);
    }
}

pub fn hide_request(request: &mut NetworkRequest, passwords: &[String]) {
    let answer = [&mut request.mime_type, &mut request.failure];
    let sent = [&mut request.method, &mut request.url];
    for text in sent.into_iter().chain(answer.into_iter().flatten()) {
        *text = hide(text, passwords);
    }
    hide_script(&mut request.script, passwords);
}

pub fn hide_details(details: &mut RequestDetails, passwords: &[String]) {
    if passwords.is_empty() {
        return;
    }
    for text in [&mut details.mime_type, &mut details.failure]
        .into_iter()
        .flatten()
    {
        *text = hide(text, passwords);
    }
    hide_script(&mut details.script, passwords);
    for step in &mut details.steps {
        step.url = hide(&step.url, passwords);
        step.method = hide(&step.method, passwords);
        hide_headers(&mut step.request_headers, passwords);
        hide_headers(&mut step.response_headers, passwords);
        if let Some(body) = &mut step.body
            && let Some(bytes) = body.bytes.take()
        {
            // Text may end in half a UTF-8 character at the capture limit.
            let len = match std::str::from_utf8(&bytes) {
                Ok(_) => bytes.len(),
                Err(error) if body.truncated && error.error_len().is_none() => error.valid_up_to(),
                Err(_) => continue,
            };
            if let Ok(text) = std::str::from_utf8(&bytes[..len]) {
                body.bytes = Some(hide(text, passwords).into_bytes());
            }
        }
    }
}

pub fn hide_brief(brief: &mut BriefTraffic, passwords: &[String]) {
    if passwords.is_empty() {
        return;
    }
    for entry in &mut brief.entries {
        hide_request(&mut entry.request, passwords);
        if let Some(url) = &mut entry.document_url {
            *url = hide(url, passwords);
        }
    }
    for headers in brief.credential_headers.values_mut() {
        hide_headers(headers, passwords);
    }
}

/// `body`, whole or read to [`overlap`] past `max_bytes`, as the service gets it:
/// text when it is text, binary otherwise, at most `max_bytes` of it, and neither
/// with a password. `None` for binary bytes that hold one, which cannot be hidden.
pub fn hide_body(
    body: ResponseBody,
    max_bytes: usize,
    passwords: &[String],
) -> Option<ResponseBody> {
    // The control bytes that make `traffic::plain_text` in the service call
    // valid UTF-8 binary, such as silent 16-bit PCM.
    let control = |b: &u8| b.is_ascii_control() && !b"\t\n\r\x0c".contains(b);
    let text = match body.content {
        BodyContent::Text(text) => Ok(text),
        BodyContent::Binary(bytes) if bytes.iter().any(control) => Err(bytes),
        BodyContent::Binary(mut bytes) => {
            // It can be cut off inside a character.
            if body.truncated
                && let Err(e) = std::str::from_utf8(&bytes)
                && e.error_len().is_none()
            {
                bytes.truncate(e.valid_up_to());
            }
            String::from_utf8(bytes).map_err(|e| e.into_bytes())
        }
    };
    // The end of a cut body may be a part of a password, and hiding others can
    // bring it below the limit.
    let unsure = if body.truncated {
        overlap(passwords)
    } else {
        0
    };
    let end = |len: usize| max_bytes.min(len.saturating_sub(unsure));
    let (content, cut) = match text {
        Ok(text) => {
            let mut text = hide(&text, passwords);
            let cut = text.len() > max_bytes;
            let mut end = end(text.len());
            while !text.is_char_boundary(end) {
                end -= 1;
            }
            text.truncate(end);
            (BodyContent::Text(text), cut)
        }
        Err(mut bytes) => {
            let holds = |password: &String| {
                !password.is_empty()
                    && bytes
                        .windows(password.len())
                        .any(|window| window == password.as_bytes())
            };
            if passwords.iter().any(holds) {
                return None;
            }
            let cut = bytes.len() > max_bytes;
            bytes.truncate(end(bytes.len()));
            (BodyContent::Binary(bytes), cut)
        }
    };
    Some(ResponseBody {
        url: hide(&body.url, passwords),
        content,
        truncated: body.truncated || cut,
    })
}

fn hide_headers(headers: &mut [(String, String)], passwords: &[String]) {
    for (name, value) in headers {
        *name = hide(name, passwords);
        *value = hide(value, passwords);
    }
}

fn hide_script(script: &mut Option<ScriptPosition>, passwords: &[String]) {
    if let Some(script) = script {
        script.url = hide(&script.url, passwords);
        script.function = hide(&script.function, passwords);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{BriefRequest, TrafficPoint};

    fn body(
        url: &str,
        bytes: &[u8],
        max_bytes: usize,
        passwords: &[String],
    ) -> Option<ResponseBody> {
        let body = ResponseBody {
            url: url.into(),
            content: BodyContent::Binary(bytes.to_vec()),
            truncated: false,
        };
        hide_body(body, max_bytes, passwords)
    }

    fn text(body: ResponseBody) -> String {
        match body.content {
            BodyContent::Text(text) => text,
            BodyContent::Binary(_) => panic!("binary"),
        }
    }

    #[test]
    fn a_request_shows_a_typed_password_nowhere() {
        let typed = "hunter22".to_owned();
        let mut request = NetworkRequest {
            id: "1".into(),
            method: typed.clone(),
            url: format!("http://a/{typed}"),
            resource_type: "Fetch".into(),
            status: None,
            mime_type: Some(format!("text/{typed}")),
            failure: Some(format!("cannot load http://a/{typed}")),
            script: Some(ScriptPosition {
                url: format!("http://a/?p={typed}"),
                function: typed.clone(),
                line: 1,
                column: 1,
            }),
            messages: None,
        };
        let passwords = [typed.clone()];
        let mut brief = BriefTraffic {
            entries: vec![BriefRequest {
                request: request.clone(),
                number: 1,
                document_url: Some(format!("http://a/#{typed}")),
                main_frame: false,
            }],
            credential_headers: [("1".into(), vec![("x-code".into(), typed.clone())])].into(),
            now: TrafficPoint {
                log: 1,
                documents: 1,
                requests: 1,
                messages: 0,
            },
            dropped: 0,
            missed_events: false,
        };
        hide_request(&mut request, &passwords);
        let shown = format!("{request:?}");
        assert!(!shown.contains(&typed), "{shown}");
        assert_eq!(shown.matches("[secret]").count(), 6, "{shown}");

        hide_brief(&mut brief, &passwords);
        let entry = &brief.entries[0];
        assert_eq!(format!("{:?}", entry.request), shown);
        assert_eq!(entry.document_url.as_deref(), Some("http://a/#[secret]"));
        assert_eq!(brief.credential_headers["1"][0].1, "[secret]");
    }

    #[test]
    fn a_typed_password_is_hidden_from_the_text_and_the_url() {
        let passwords = ["hunter2-secret".to_owned()];
        let echo = br#"{"echo":"hunter2-secret"}"#;
        let shown = body("http://a/?p=hunter2-secret", echo, 1 << 10, &passwords).unwrap();
        assert_eq!(shown.url, "http://a/?p=[secret]");
        assert_eq!(text(shown), r#"{"echo":"[secret]"}"#);
        // One across the limit is found before the text is cut.
        let cut = body("http://a/", b"a hunter2-secret", 4, &passwords).unwrap();
        assert!(cut.truncated);
        assert_eq!(text(cut), "a [s");
        // Nor does the end of a longer body show a part of one.
        let filler = "x".repeat(overlap(&passwords));
        for content in [
            BodyContent::Text(format!("a hunter2-secret {filler} hunter2-s%")),
            BodyContent::Binary(
                [
                    format!("a hunter2-secret {filler} hunter2-s%").as_bytes(),
                    b"\xc3",
                ]
                .concat(),
            ),
        ] {
            let cut = ResponseBody {
                url: "http://a/".into(),
                content,
                truncated: true,
            };
            let shown = hide_body(cut, 1 << 10, &passwords).unwrap();
            assert!(shown.truncated);
            let shown = text(shown);
            assert!(shown.starts_with("a [secret] x"), "{}", &shown[..20]);
            assert!(!shown.contains("hunter2"), "{}", shown.len());
        }
        let cut = ResponseBody {
            url: "http://a/".into(),
            content: BodyContent::Binary([b"\0", filler.as_bytes(), b"hunter2-s"].concat()),
            truncated: true,
        };
        let BodyContent::Binary(shown) = hide_body(cut, 1 << 10, &passwords).unwrap().content
        else {
            panic!("text")
        };
        assert!(!shown.ends_with(b"hunter2-s"), "{}", shown.len());
        // Binary bytes cannot be hidden, so they are not returned.
        let bytes = b"\0\0hunter2-secret\0";
        assert!(body("http://a/", bytes, 1 << 10, &passwords).is_none());
    }

    #[test]
    fn valid_utf8_with_control_bytes_is_binary() {
        // Silent 16-bit PCM is a run of NULs: valid UTF-8, not text.
        let silence = [0u8; 64];
        let wav = body("http://a/s.wav", &silence, 1 << 10, &[]).unwrap();
        assert!(matches!(wav.content, BodyContent::Binary(ref b) if *b == silence));
        let page = body("http://a/", b"a\tb\r\n\x0c", 1 << 10, &[]).unwrap();
        assert_eq!(text(page), "a\tb\r\n\x0c");
        let cut = body("http://a/", "héllo".as_bytes(), 2, &[]).unwrap();
        assert!(cut.truncated);
        assert_eq!(text(cut), "h");
    }
}
