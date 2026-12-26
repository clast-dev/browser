use std::path::PathBuf;
use std::sync::Arc;

use clast_browser_import::{Browser, KeySource, discover};
use clast_browser_view::StoreId;
use gpui::Context;
use url::{Host, Url};

use super::{Action, Installed, Shell, import_keychain::Keychain, profile};
use crate::{Load, TabCommand};

#[derive(Clone)]
pub(super) struct Source {
    support: PathBuf,
    keys: Arc<dyn KeySource + Send + Sync>,
}

fn site_for_page(page: &str) -> Option<String> {
    let url = Url::parse(page).ok()?;
    if !matches!(url.scheme(), "https" | "http") {
        return None;
    }
    match url.host()? {
        Host::Domain("localhost") | Host::Ipv4(_) | Host::Ipv6(_) => {
            url.host_str().map(str::to_owned)
        }
        // Chrome keys `example.com.` apart from `example.com`; keep the dot.
        Host::Domain(domain) => {
            let dot = if domain.ends_with('.') { "." } else { "" };
            psl::domain_str(domain.trim_end_matches('.')).map(|site| format!("{site}{dot}"))
        }
    }
}

async fn import_site(
    store: StoreId,
    site: String,
    source: Option<Source>,
) -> Result<String, String> {
    let Source { support, keys } = source
        .or_else(|| {
            Some(Source {
                support: std::env::home_dir()?.join("Library/Application Support"),
                keys: Arc::new(Keychain),
            })
        })
        .ok_or("No Google Chrome profile with cookies was found.")?;
    let chrome = tokio::task::spawn_blocking(move || {
        discover(&support)
            .into_iter()
            .find(|source| source.browser == Browser::Chrome)
    })
    .await
    .map_err(|_| "Could not read the browser profile.")?
    .ok_or("No Google Chrome profile with cookies was found.")?;
    let selected = chrome
        .preferred_profile()
        .ok_or("No Google Chrome profile with cookies was found.")?;
    let label = format!("{} · {}", chrome.browser.label(), selected.name);
    let result = profile::import_cookies(
        store,
        chrome.browser,
        selected.directory.clone(),
        keys,
        Some(site),
    )
    .await;
    result
        .map(|summary| format!("{label}: {summary}"))
        .map_err(|error| format!("{label}: {error}"))
}

impl Shell {
    pub(super) fn import_site_sign_in(&mut self, cx: &mut Context<Self>) {
        if self.watching.is_some() || self.showing.is_some() {
            self.notice = Some("Open this site in a browser tab to import its sign-in.".into());
            cx.notify();
            return;
        }
        let Some((tab, url, site)) = self
            .frame
            .active()
            .and_then(|tab| Some((tab.tab.clone(), tab.url.clone(), site_for_page(&tab.url)?)))
        else {
            self.notice = Some("There is no site to import sign-in for on this page.".into());
            cx.notify();
            return;
        };
        let (store, host) = match profile::import_store().and_then(|store| {
            self.page
                .host
                .as_ref()
                .filter(|host| host.store_id() == Some(store))
                .map(|host| (store, Arc::downgrade(host)))
                .ok_or("This tab does not use your browser profile.")
        }) {
            Ok(target) => target,
            Err(error) => {
                self.notice = Some(error.into());
                cx.notify();
                return;
            }
        };
        let task = cx.global::<Installed>().0.spawn(import_site(
            store,
            site,
            self.site_import_fixture.clone(),
        ));
        cx.spawn(async move |shell, cx| {
            let result = task
                .await
                .unwrap_or_else(|_| Err("Cookie import stopped.".into()));
            let _ = shell.update(cx, |shell, cx| {
                // The person may change tabs or navigate while Keychain asks.
                if result.is_ok()
                    && shell.watching.is_none()
                    && shell.showing.is_none()
                    && shell
                        .frame
                        .active()
                        // A load in flight still shows the old URL; a reload would stop it.
                        .is_some_and(|active| {
                            active.tab == tab && active.url == url && !active.loading
                        })
                    && shell
                        .page
                        .host
                        .as_ref()
                        .is_some_and(|live| host.ptr_eq(&Arc::downgrade(live)))
                {
                    shell.send(Action::Tab(TabCommand::Load(tab, Load::Reload)), cx);
                }
                shell.notice = Some(result.unwrap_or_else(|error| error));
                cx.notify();
            });
        })
        .detach();
    }

    /// Uses a synthetic Chrome profile and key source in native checks.
    #[doc(hidden)]
    pub fn set_site_import_fixture(
        &mut self,
        support: PathBuf,
        keys: Arc<dyn KeySource + Send + Sync>,
    ) {
        self.site_import_fixture = Some(Source { support, keys });
    }
}

#[cfg(test)]
mod tests {
    use super::site_for_page;

    #[test]
    fn scopes_http_pages_to_their_registrable_domain() {
        for (page, site) in [
            ("https://login.shop.example.co.uk:8443/", "example.co.uk"),
            ("https://login.example.com./", "example.com."),
            ("https://login.account.github.io/", "account.github.io"),
            ("https://WWW.BÜCHER.DE/", "xn--bcher-kva.de"),
            ("http://127.0.0.1:3000/", "127.0.0.1"),
            ("http://[::1]:3000/", "[::1]"),
            ("http://localhost:3000/", "localhost"),
        ] {
            assert_eq!(site_for_page(page).as_deref(), Some(site), "{page}");
        }
        for page in [
            "about:blank",
            "file:///tmp/page",
            "ftp://example.com",
            "https://co.uk",
            "invalid",
        ] {
            assert_eq!(site_for_page(page), None, "{page}");
        }
    }
}
