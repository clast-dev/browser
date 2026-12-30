//! Local HTTPS servers with a self-signed certificate. Every answer closes
//! its connection, so each request is a new handshake.

use std::sync::Arc;

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio_rustls::TlsAcceptor;
use tokio_rustls::rustls::pki_types::PrivatePkcs8KeyDer;
use tokio_rustls::rustls::{ServerConfig, crypto::ring};

/// Serves on 127.0.0.1 and returns the port. The certificate names
/// `localhost` and `127.0.0.1`.
///
/// `/` is titled `Secure`. After `?`, `/to` redirects to a URL, `/link` has
/// a link that opens it in a new tab, `/frame` frames it and `/fetch`
/// fetches it: its title and text then say whether that was `allowed` or
/// `blocked`.
pub async fn serve() -> u16 {
    let names = ["localhost".to_owned(), "127.0.0.1".to_owned()];
    let made = rcgen::generate_simple_self_signed(names).unwrap();
    let key = PrivatePkcs8KeyDer::from(made.signing_key.serialize_der());
    let config = ServerConfig::builder_with_provider(Arc::new(ring::default_provider()))
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_no_client_auth()
        .with_single_cert(vec![made.cert.der().clone()], key.into())
        .unwrap();
    let tls = TlsAcceptor::from(Arc::new(config));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            let tls = tls.clone();
            tokio::spawn(async move {
                // Fails when the browser refuses the certificate.
                let Ok(mut stream) = tls.accept(stream).await else {
                    return;
                };
                let mut head = [0; 4096];
                let n = stream.read(&mut head).await.unwrap_or(0);
                let head = String::from_utf8_lossy(&head[..n]);
                let target = head.split(' ').nth(1).unwrap_or("/");
                let (path, url) = target.split_once('?').unwrap_or((target, ""));
                let (status, body) = match path {
                    "/to" => (format!("302 Found\r\nlocation: {url}"), String::new()),
                    "/link" => (
                        "200 OK".into(),
                        format!("<title>Link</title><a href='{url}' target=_blank>Open</a>"),
                    ),
                    "/frame" => (
                        "200 OK".into(),
                        format!("<title>Frame</title><iframe src='{url}'></iframe>"),
                    ),
                    // `<body>` comes first: on a busy machine the fetch can end
                    // before the parser reaches the end of the page, which is
                    // where it would make a body of its own.
                    "/fetch" => (
                        "200 OK".into(),
                        format!(
                            "<title>waits</title><body><script>const say = (what) => {{ document.title = what; document.body.append('fetch ' + what); }}; fetch('{url}').then(() => say('allowed'), () => say('blocked'))</script>"
                        ),
                    ),
                    _ => (
                        "200 OK".into(),
                        "<title>Secure</title><p>Secure page".into(),
                    ),
                };
                let answer = format!(
                    "HTTP/1.1 {status}\r\ncontent-type: text/html\r\naccess-control-allow-origin: *\r\ncache-control: no-store\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(answer.as_bytes()).await;
                let _ = stream.shutdown().await;
            });
        }
    });
    port
}
