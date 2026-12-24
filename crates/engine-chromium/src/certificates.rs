//! Self-signed certificates of the local hosts a context accepts (#621).
//!
//! While there are hosts, Chromium asks about every certificate error of the
//! context's pages, each hop of a redirect, frames and dedicated workers
//! included, instead of failing the request itself. Only an unknown issuer
//! on an accepted host goes on; nothing else in the browser changes.

use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use clast_browser_engine::certificate_hosts::{CertificateHostChange, canonical, is_local};
use clast_browser_engine::{CertificateHosts, MAX_CERTIFICATE_HOSTS};
use futures_util::future::join_all;
use serde_json::{Value, json};

use super::cdp::{Cdp, CdpError};
use super::evidence::Log;

/// What a session is sent so that Chromium asks about its certificate
/// errors.
pub(super) fn ask() -> [(&'static str, Value); 2] {
    [
        ("Security.enable", json!({})),
        (
            "Security.setOverrideCertificateErrors",
            json!({ "override": true }),
        ),
    ]
}

fn commands(asks: bool) -> Vec<(&'static str, Value)> {
    if asks {
        ask().to_vec()
    } else {
        vec![("Security.disable", json!({}))]
    }
}

/// `hosts` with `host` added or removed, or without any; the error says why
/// not.
fn changed(
    mut hosts: Vec<String>,
    host: Option<String>,
    adds: bool,
) -> Result<Vec<String>, String> {
    let Some(host) = host else {
        return Ok(Vec::new());
    };
    let at = hosts.iter().position(|h| *h == host);
    match (adds, at) {
        (true, Some(_)) => {}
        (true, None) if hosts.len() == MAX_CERTIFICATE_HOSTS => {
            return Err(format!(
                "a workspace has at most {MAX_CERTIFICATE_HOSTS} certificate hosts"
            ));
        }
        (true, None) => hosts.push(host),
        (false, Some(at)) => drop(hosts.remove(at)),
        (false, None) => return Err(format!("{host} is not one of the certificate hosts")),
    }
    Ok(hosts)
}

/// Sends one command to `session`, again while a navigation swaps the page's
/// renderer: Chromium answers "Not attached to an active page" meanwhile, on
/// a loaded machine for more than half a second.
async fn tell(cdp: &Cdp, session: &str, method: &str, params: &Value) -> Result<(), CdpError> {
    let mut tries = 0;
    loop {
        match cdp.call(Some(session), method, params.clone()).await {
            Err(e) if e.message.contains("Not attached") && tries < 200 => {
                tries += 1;
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
            reply => return reply.map(drop),
        }
    }
}

/// A context's accepted hosts and the sessions of its loaded tabs.
#[derive(Default)]
pub struct Certificates {
    state: Mutex<State>,
    /// Changes take turns, so every tab hears them in the same order.
    turn: tokio::sync::Mutex<()>,
}

#[derive(Default)]
struct State {
    hosts: Vec<String>,
    /// Whether tabs are sent [`ask`]: before the first host counts, until
    /// the last one is gone.
    asks: bool,
    sessions: Vec<String>,
}

impl Certificates {
    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub(super) fn hosts(&self) -> Vec<String> {
        self.state().hosts.clone()
    }

    pub(super) fn restore(&self, hosts: Vec<String>) {
        let mut state = self.state();
        state.asks = !hosts.is_empty();
        state.hosts = hosts;
    }

    /// Whether Chromium may go on with the request to `url` that failed
    /// with `error`.
    async fn accepts(&self, url: &str, error: &str) -> bool {
        // An expired, revoked or misissued certificate of a known issuer,
        // and one Chromium cannot read, stay errors.
        if error != "ERR_CERT_AUTHORITY_INVALID" {
            return false;
        }
        let Ok(url) = url::Url::parse(url) else {
            return false;
        };
        let Some(host) = url.host_str() else {
            return false;
        };
        let accepted = || self.state().hosts.iter().any(|h| h == host);
        // Looked up again each time: a name can move. It can also have been
        // removed during the lookup.
        accepted() && is_local(host).await && accepted()
    }

    /// Makes `change` in the context and its loaded tabs. A refused change
    /// changes nothing: the error says why. Not to be dropped half done:
    /// some tabs would not hear of it.
    pub(super) async fn change(
        &self,
        cdp: &Cdp,
        change: CertificateHostChange,
    ) -> Result<Result<CertificateHosts, String>, CdpError> {
        let (host, adds) = match change {
            CertificateHostChange::List => return Ok(Ok(self.listed())),
            CertificateHostChange::Add(given) => (Some(given), true),
            CertificateHostChange::Remove(given) => (given, false),
        };
        let host = match host.as_deref().map(canonical).transpose() {
            Ok(host) => host,
            Err(why) => return Ok(Err(why)),
        };
        if adds
            && let Some(host) = &host
            && !is_local(host).await
        {
            return Ok(Err(format!(
                "{host} is not this machine: only loopback addresses, localhost and names that resolve to loopback alone can be added"
            )));
        }
        let _turn = self.turn.lock().await;
        let next = match changed(self.hosts(), host, adds) {
            Ok(next) => next,
            Err(why) => return Ok(Err(why)),
        };
        {
            let mut state = self.state();
            state.asks = !next.is_empty();
            // A removal counts at once, an add once every tab took it.
            if !adds {
                state.hosts.clone_from(&next);
            }
        }
        let told = self.tell_all(cdp).await;
        let mut state = self.state();
        match told {
            Ok(()) => state.hosts = next,
            Err(_) => state.asks = !state.hosts.is_empty(),
        }
        drop(state);
        told.map(|()| Ok(self.listed()))
    }

    /// Sends every loaded tab whether to ask. Each time, so that a change
    /// that failed can be made again.
    async fn tell_all(&self, cdp: &Cdp) -> Result<(), CdpError> {
        let (commands, sessions) = {
            let state = self.state();
            (commands(state.asks), state.sessions.clone())
        };
        let told = sessions.iter().map(async |session| {
            for (method, params) in &commands {
                if let Err(e) = tell(cdp, session, method, params).await {
                    // A tab that closed meanwhile has nothing to hear.
                    let open = !e.detached && self.state().sessions.contains(session);
                    return if open { Err(e) } else { Ok(()) };
                }
            }
            Ok(())
        });
        join_all(told).await.into_iter().collect()
    }

    fn listed(&self) -> CertificateHosts {
        CertificateHosts {
            hosts: self.hosts(),
        }
    }
}

fn lock(log: &Mutex<Log>) -> MutexGuard<'_, Log> {
    log.lock().unwrap_or_else(|e| e.into_inner())
}

/// Answers a session's certificate errors until it is dropped.
pub(super) struct Answering {
    certificates: Arc<Certificates>,
    session: String,
    task: tokio::task::AbortHandle,
}

impl Answering {
    /// Also says whether the session must be sent [`ask`] now. A later
    /// change tells it, however it falls between this and that.
    pub(super) fn start(
        cdp: &Arc<Cdp>,
        certificates: &Arc<Certificates>,
        session: &str,
        log: &Arc<Mutex<Log>>,
    ) -> (Self, bool) {
        let mut errors = cdp.route(session, "Security.certificateError");
        let (cdp, log) = (cdp.clone(), log.clone());
        let (hosts, to) = (certificates.clone(), session.to_owned());
        let task = tokio::spawn(async move {
            while let Some(error) = errors.rx.recv().await {
                // On its own: a name that is slow to look up holds back no
                // other request.
                let (cdp, log) = (cdp.clone(), log.clone());
                let (hosts, to) = (hosts.clone(), to.clone());
                tokio::spawn(async move {
                    let text = |key: &str| error[key].as_str().unwrap_or_default();
                    let (url, kind) = (text("requestURL"), text("errorType"));
                    let accepted = hosts.accepts(url, kind).await;
                    if !accepted {
                        // Before Chromium hears it, so the failure that
                        // follows finds its reason.
                        lock(&log).refuse_certificate(&error, kind);
                    }
                    let action = if accepted { "continue" } else { "cancel" };
                    let answer = json!({ "eventId": error["eventId"], "action": action });
                    let method = "Security.handleCertificateError";
                    let answered = cdp.call(Some(&to), method, answer).await;
                    // Chromium drops what it asked, and aborts the requests,
                    // whenever a page or a frame finishes a navigation.
                    if accepted {
                        let dropped =
                            answered.is_err_and(|e| e.message.contains("Unknown event id"));
                        let mut log = lock(&log);
                        if dropped {
                            log.drop_certificate(&error);
                        } else {
                            log.accept_certificate(&error);
                        }
                    }
                });
            }
        })
        .abort_handle();
        let mut state = certificates.state();
        state.sessions.push(session.to_owned());
        let ask = state.asks;
        drop(state);
        let answering = Self {
            certificates: certificates.clone(),
            session: session.to_owned(),
            task,
        };
        (answering, ask)
    }
}

impl Answering {
    /// Takes [`ask`] back if the last host went while the session was sent
    /// it. In turn with the changes: the next one tells the session itself.
    pub(super) async fn settle(&self, cdp: &Cdp) -> Result<(), CdpError> {
        let _turn = self.certificates.turn.lock().await;
        let asks = self.certificates.state().asks;
        if !asks {
            tell(cdp, &self.session, "Security.disable", &json!({})).await?;
        }
        Ok(())
    }
}

impl Drop for Answering {
    fn drop(&mut self) {
        self.task.abort();
        let mut state = self.certificates.state();
        state.sessions.retain(|s| *s != self.session);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_change_keeps_the_order_and_the_limit() {
        let on = |hosts: &[&str]| hosts.iter().map(|h| h.to_string()).collect::<Vec<_>>();
        let add = |hosts, host: &str| changed(hosts, Some(host.to_owned()), true);
        let remove = |hosts, host: &str| changed(hosts, Some(host.to_owned()), false);
        assert_eq!(add(on(&["b"]), "a"), Ok(on(&["b", "a"])));
        assert_eq!(add(on(&["b", "a"]), "b"), Ok(on(&["b", "a"])));
        assert_eq!(remove(on(&["b", "a"]), "b"), Ok(on(&["a"])));
        assert!(remove(on(&["b"]), "a").is_err());
        assert_eq!(changed(on(&["b", "a"]), None, false), Ok(on(&[])));
        let full: Vec<_> = (0..MAX_CERTIFICATE_HOSTS).map(|n| n.to_string()).collect();
        assert!(add(full.clone(), "a").is_err());
        assert_eq!(add(full.clone(), "0"), Ok(full));
    }

    #[tokio::test]
    async fn only_an_unknown_issuer_on_an_accepted_host_goes_on() {
        const UNKNOWN: &str = "ERR_CERT_AUTHORITY_INVALID";
        let certificates = Certificates::default();
        assert!(!certificates.accepts("https://localhost/", UNKNOWN).await);
        // A LAN address cannot be added; were it here, it is still refused.
        certificates.restore(vec!["localhost".into(), "[::1]".into(), "10.0.0.5".into()]);
        for (url, error, accepted) in [
            ("https://localhost:8443/a?b=c", UNKNOWN, true),
            ("wss://localhost/", UNKNOWN, true),
            ("https://[::1]:8443/", UNKNOWN, true),
            ("https://127.0.0.1/", UNKNOWN, false),
            ("https://app.localhost/", UNKNOWN, false),
            ("https://localhost./", UNKNOWN, false),
            ("https://localhost@evil.example/", UNKNOWN, false),
            ("https://10.0.0.5/", UNKNOWN, false),
            ("https://localhost/", "ERR_CERT_COMMON_NAME_INVALID", false),
            ("https://localhost/", "ERR_CERT_DATE_INVALID", false),
            ("https://localhost/", "ERR_CERT_REVOKED", false),
            ("https://localhost/", "", false),
            ("localhost", UNKNOWN, false),
            ("", UNKNOWN, false),
        ] {
            let got = certificates.accepts(url, error).await;
            assert_eq!(got, accepted, "{url} {error}");
        }
    }
}
