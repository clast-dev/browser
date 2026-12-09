use tokio::io::{AsyncReadExt, AsyncWriteExt};

/// Serves the fixture page and the API it calls.
pub async fn api() -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            tokio::spawn(async move {
                let (head, body) = read_request(&mut stream).await;
                let target = head.split_whitespace().nth(1).unwrap_or("/").to_owned();
                let response = answer(&target, &body);
                let _ = stream.write_all(response.as_bytes()).await;
            });
        }
    });
    base
}

async fn read_request(stream: &mut tokio::net::TcpStream) -> (String, Vec<u8>) {
    let mut bytes = Vec::new();
    let mut buf = vec![0; 1 << 16];
    loop {
        let n = stream.read(&mut buf).await.unwrap_or(0);
        bytes.extend_from_slice(&buf[..n]);
        let end = bytes.windows(4).position(|w| w == b"\r\n\r\n");
        if let Some(end) = end {
            let head = String::from_utf8_lossy(&bytes[..end]).into_owned();
            let length = head
                .lines()
                .filter_map(|l| l.split_once(": "))
                .find(|(name, _)| name.eq_ignore_ascii_case("content-length"))
                .map_or(0, |(_, n)| n.parse().unwrap());
            if n == 0 || bytes.len() >= end + 4 + length {
                return (head, bytes.split_off(end + 4));
            }
        } else if n == 0 {
            return Default::default();
        }
    }
}

fn answer(target: &str, body: &[u8]) -> String {
    let (status, headers, body) = match target.split('?').next().unwrap() {
        "/" => (
            "200 OK",
            "content-type: text/html; charset=utf-8\r\nset-cookie: sid=fixture-cookie-1; HttpOnly",
            include_str!("../../fixtures/request-details.html").into(),
        ),
        "/api/old" => (
            "302 Found",
            "location: /api/new?token=fixture-redirect-token&page=3\r\nset-cookie: hop=fixture-cookie-2",
            String::new(),
        ),
        "/api/form" => ("303 See Other", "location: /api/done", String::new()),
        // The fields back as a server may escape them, under names that say
        // nothing, and as a type that Chromium does not take for text.
        "/api/echo" => {
            let sent: serde_json::Value = serde_json::from_slice(body).unwrap();
            let ascii = |v: &serde_json::Value| {
                let quoted = v.to_string().replace('/', "\\/");
                let escape = |c: char| match c {
                    ' '..='~' => c.to_string(),
                    c => format!("\\u{:04x}", c as u32),
                };
                quoted.chars().map(escape).collect::<String>()
            };
            let (word, note) = (ascii(&sent["word"]), ascii(&sent["note"]));
            (
                "200 OK",
                "content-type: application/octet-stream",
                format!(r#"{{"a":{word},"b":{note},"c":"{target}","d":{sent},"kept":"kept-echo"}}"#),
            )
        }
        _ => (
            "200 OK",
            "content-type: application/json",
            r#"{"items":[{"id":7,"refresh_token":"fixture-response-token"}],"next":"/api?sig=fixture-response-sig"}"#.into(),
        ),
    };
    format!(
        "HTTP/1.1 {status}\r\n{headers}\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
        body.len()
    )
}
