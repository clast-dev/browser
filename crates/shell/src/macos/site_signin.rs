//! The app answers an agent's request for the person's sign-in to one site
//! as the service's profile host (#161). A request the person has not
//! approved waits in [`requests`] for a window's prompt; one an earlier
//! approval covers is answered at once. An approval exports the site's
//! cookies from the profile's WebKit store.

use std::sync::{LazyLock, Mutex};
use std::time::UNIX_EPOCH;

use clast_browser_sdk::{CookieSameSite, Event, LoginField, ProfileHost, SigninScope, SiteCookie};
use clast_browser_view::{SameSite, StoreCookie, StoreId, read_cookies};
use tokio::sync::{mpsc, watch};

/// A request waiting for the person.
#[derive(Debug, Clone, PartialEq)]
pub(super) struct SigninRequest {
    pub request: u64,
    pub workspace: String,
    pub site: String,
    /// What the agent reported; untrusted.
    pub project: Option<String>,
    /// Set for an agent's request to fill a saved login rather than to
    /// copy the site's cookies.
    pub fill: Option<LoginFillAsk>,
}

/// What a login fill request adds to a [`SigninRequest`].
#[derive(Debug, Clone, PartialEq)]
pub(super) struct LoginFillAsk {
    /// The agent's name, as it joined.
    pub name: String,
    /// The saved logins for the page's origin: the person picks one.
    pub usernames: Vec<String>,
    /// An earlier approval covers the fill; only the pick is open.
    pub approved: Option<SigninScope>,
    /// What is filled: a password, or only the username of a first step.
    pub field: LoginField,
}

struct Answer {
    request: u64,
    /// Absent denies.
    scope: Option<SigninScope>,
    /// The login a person picked for a fill.
    username: Option<String>,
}

/// Outlives each registration, so a window subscribes once.
static PENDING: LazyLock<watch::Sender<Vec<SigninRequest>>> =
    LazyLock::new(|| watch::channel(Vec::new()).0);

/// The answers' way to the task that holds the host connection.
static ANSWERS: Mutex<Option<mpsc::UnboundedSender<Answer>>> = Mutex::new(None);

/// The requests waiting for the person, now and as they change.
pub(super) fn requests() -> watch::Receiver<Vec<SigninRequest>> {
    PENDING.subscribe()
}

/// Answers `request` with `scope`, or denies it with none; a login fill
/// also names the `username` picked. `false` when this app is no longer the
/// profile host.
pub(super) fn answer(request: u64, scope: Option<SigninScope>, username: Option<String>) -> bool {
    ANSWERS
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .as_ref()
        .is_some_and(|answers| {
            answers
                .send(Answer {
                    request,
                    scope,
                    username,
                })
                .is_ok()
        })
}

/// Serves the profile host's requests until the service closes it.
pub(super) async fn serve(mut host: ProfileHost, store: StoreId) {
    let (answers, mut answered) = mpsc::unbounded_channel();
    *ANSWERS.lock().unwrap_or_else(|e| e.into_inner()) = Some(answers);
    loop {
        tokio::select! {
            event = host.next() => match event {
                Ok(Some(Event::SiteSigninRequested { request, workspace, site, project, approved })) => {
                    if approved.is_some() {
                        reply(&mut host, store, request, &site, approved).await;
                    } else {
                        let waiting = SigninRequest { request, workspace, site, project, fill: None };
                        PENDING.send_modify(|pending| pending.push(waiting));
                    }
                }
                Ok(Some(Event::LoginFillRequested {
                    request, workspace, name, site, project, approved, usernames, field, ..
                })) => {
                    // An approval covers a fill of the one saved login; the
                    // person picks only among several.
                    if let (Some(scope), [only]) = (approved, usernames.as_slice()) {
                        let only = only.clone();
                        reply_fill(&mut host, request, Some(scope), Some(only)).await;
                    } else {
                        let fill = LoginFillAsk { name, usernames, approved, field };
                        let waiting = SigninRequest {
                            request, workspace, site, project, fill: Some(fill),
                        };
                        PENDING.send_modify(|pending| pending.push(waiting));
                    }
                }
                Ok(Some(Event::SiteSigninEnded { request, .. } | Event::LoginFillEnded { request, .. })) => {
                    PENDING.send_modify(|pending| pending.retain(|r| r.request != request));
                }
                Ok(Some(_)) => {}
                Ok(None) | Err(_) => break,
            },
            Some(Answer { request, scope, username }) = answered.recv() => {
                // Another window may have answered first.
                let mut taken = None;
                PENDING.send_if_modified(|pending| {
                    let at = pending.iter().position(|r| r.request == request);
                    taken = at.map(|at| pending.remove(at));
                    at.is_some()
                });
                match taken {
                    Some(SigninRequest { fill: Some(fill), .. }) => {
                        // An approved fill keeps its scope, which the service ignores.
                        let scope = scope.map(|scope| fill.approved.unwrap_or(scope));
                        reply_fill(&mut host, request, scope, username).await;
                    }
                    Some(SigninRequest { site, .. }) => {
                        reply(&mut host, store, request, &site, scope).await;
                    }
                    None => {}
                }
            }
        }
    }
    *ANSWERS.lock().unwrap_or_else(|e| e.into_inner()) = None;
    PENDING.send_replace(Vec::new());
}

/// Answers a login fill request: allowed for `scope` with the login
/// `username`, or denied with no scope.
async fn reply_fill(
    host: &mut ProfileHost,
    request: u64,
    scope: Option<SigninScope>,
    username: Option<String>,
) {
    let answered = match scope {
        Some(scope) => {
            host.allow_login_fill(request, scope, username.as_deref())
                .await
        }
        None => host.deny_login_fill(request).await,
    };
    // The request may have ended while the person decided.
    if let Err(error) = answered {
        eprintln!("clast-browser-shell: cannot answer the login fill request: {error}");
    }
}

async fn reply(
    host: &mut ProfileHost,
    store: StoreId,
    request: u64,
    site: &str,
    scope: Option<SigninScope>,
) {
    let answered = match scope {
        Some(scope) => match export(store, site).await {
            Ok(cookies) => host.allow_site_signin(request, scope, cookies).await,
            Err(error) => {
                eprintln!("clast-browser-shell: cannot export the cookies for {site}: {error}");
                host.deny_site_signin(request).await
            }
        },
        None => host.deny_site_signin(request).await,
    };
    // The request may have ended while the person decided.
    if let Err(error) = answered {
        eprintln!("clast-browser-shell: cannot answer the site sign-in request: {error}");
    }
}

/// The cookies of `site`, a registrable domain, in the persistent store
/// `store`: its subdomains' too, and no other site's.
#[doc(hidden)]
pub async fn export(store: StoreId, site: &str) -> Result<Vec<SiteCookie>, String> {
    let site = site.to_owned();
    let cookies = read_cookies(store, move |domain| in_site(domain, &site))
        .await
        .map_err(|error| error.to_string())?;
    Ok(cookies.into_iter().map(site_cookie).collect())
}

/// Whether a cookie for `domain` (a leading dot allowed) belongs to `site`:
/// `site` itself, or a subdomain in it. The service applies the same rule
/// to what it receives.
fn in_site(domain: &str, site: &str) -> bool {
    let domain = domain
        .strip_prefix('.')
        .unwrap_or(domain)
        .to_ascii_lowercase();
    domain == site
        || domain.ends_with(&format!(".{site}")) && psl::domain_str(&domain) == Some(site)
}

fn site_cookie(cookie: StoreCookie) -> SiteCookie {
    SiteCookie {
        name: cookie.name,
        value: cookie.value,
        domain: cookie.domain,
        path: cookie.path,
        expires: cookie
            .expires
            .and_then(|at| at.duration_since(UNIX_EPOCH).ok())
            .and_then(|since| i64::try_from(since.as_secs()).ok()),
        secure: cookie.secure,
        http_only: cookie.http_only,
        same_site: cookie.same_site.map(|policy| match policy {
            SameSite::None => CookieSameSite::None,
            SameSite::Lax => CookieSameSite::Lax,
            SameSite::Strict => CookieSameSite::Strict,
        }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_site_owns_itself_and_its_subdomains_only() {
        for domain in [
            "example.com",
            ".example.com",
            "www.example.com",
            ".A.Example.com",
        ] {
            assert!(in_site(domain, "example.com"), "{domain}");
        }
        for domain in [
            "notexample.com",
            "example.com.evil.test",
            ".com",
            "example.org",
        ] {
            assert!(!in_site(domain, "example.com"), "{domain}");
        }
        // A subdomain on a public suffix is its own site.
        assert!(!in_site("alice.github.io", "github.io"));
    }

    #[test]
    fn a_cookie_keeps_its_scope_and_lifetime() {
        let at = UNIX_EPOCH + std::time::Duration::from_secs(1_900_000_000);
        let exported = site_cookie(StoreCookie {
            name: "sid".into(),
            value: "v".into(),
            domain: ".example.com".into(),
            path: "/a".into(),
            expires: Some(at),
            secure: true,
            http_only: true,
            same_site: Some(SameSite::Strict),
        });
        assert_eq!(exported.expires, Some(1_900_000_000));
        assert_eq!(exported.same_site, Some(CookieSameSite::Strict));
        let session = site_cookie(StoreCookie {
            name: "s".into(),
            value: String::new(),
            domain: "example.com".into(),
            path: "/".into(),
            expires: None,
            secure: false,
            http_only: false,
            same_site: None,
        });
        assert_eq!((session.expires, session.same_site), (None, None));
        assert_eq!(session.domain, "example.com");
    }
}
