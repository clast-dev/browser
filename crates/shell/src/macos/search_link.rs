//! Finds the search of sites the person visits (#415). A finished page is
//! asked once for the OpenSearch description it links to; the engine it
//! names waits in Settings → Search until the person enables it. Agents'
//! tabs and isolated sessions are left out: they are not the person's
//! visits, or must leave no trace.

use std::collections::HashMap;
use std::time::Duration;

use clast_browser_view::personal::SearchLink;
use gpui::{AsyncApp, Context};
use tokio::sync::{mpsc, oneshot};

use super::history::HistoryReply;
use super::sessions::unix_ms;
use super::{Command, Installed, Shell, Tab};
use crate::history::Change;
use crate::search_engines;

/// How often the history is asked for the visit: the service stores one
/// only after the call that opened its tab is answered.
const VISIT_TRIES: usize = 5;
const VISIT_RETRY: Duration = Duration::from_secs(1);

/// The address each settled tab, by id, was last asked at.
#[derive(Default)]
pub(super) struct Asked(HashMap<String, String>);

impl Shell {
    pub(super) fn look_for_search_links(&mut self, cx: &mut Context<Self>) {
        let tabs = self.frame.tabs();
        self.search_links
            .0
            .retain(|asked, _| tabs.iter().any(|tab| tab.tab.0 == *asked && !tab.loading));
        let Some(host) = self.page.host.as_ref() else {
            return;
        };
        for tab in tabs
            .iter()
            .filter(|tab| !tab.loading && tab.agent.is_none() && tab.url.starts_with("http"))
        {
            if self.search_links.0.get(&tab.tab.0) == Some(&tab.url) {
                continue;
            }
            self.search_links
                .0
                .insert(tab.tab.0.clone(), tab.url.clone());
            // A tab that sleeps or closed meanwhile has no page to ask.
            let Ok(link) = host.search_link(&tab.tab) else {
                continue;
            };
            cx.spawn(async move |shell, cx| {
                if let Some(link) = link.await {
                    let _ = shell.update(cx, |shell, cx| shell.add_search_of(&link, None, cx));
                }
            })
            .detach();
        }
    }

    /// A personal Chromium page is always the person's, and not in the
    /// service's history.
    pub(super) fn personal_search_link(
        &self,
        tab: &Tab,
        link: &SearchLink,
        cx: &mut Context<Self>,
    ) {
        let mut pages = self.personal.tabs.iter();
        if pages.any(|page| page.tab == *tab && !page.isolated) {
            self.add_search_of(link, Some(unix_ms()), cx);
        }
    }

    /// Without `visited_at` the site counts only once the history has a
    /// visit of the person's to it: an agent's tab is marked as such only
    /// after its page loaded.
    fn add_search_of(&self, link: &SearchLink, visited_at: Option<u64>, cx: &mut Context<Self>) {
        let Some(dir) = self.preferences.clone() else {
            return;
        };
        let Some(runtime) = cx
            .try_global::<Installed>()
            .map(|runtime| runtime.0.clone())
        else {
            return;
        };
        let Ok(engines) = search_engines::load(&dir) else {
            return;
        };
        let Some(url) = search_engines::description_url(&engines, &link.page, &link.href) else {
            return;
        };
        let actions = self.actions.clone();
        cx.spawn(async move |_, cx| {
            let visited_at = match visited_at {
                Some(at) => at,
                None => match person_visit(&actions, &url.origin(), cx).await {
                    Some(at) => at,
                    None => return,
                },
            };
            // A site without a usable description is simply not listed. An
            // open Settings view notices the changed file.
            runtime.spawn_blocking(move || search_engines::discover(&dir, &url, visited_at));
        })
        .detach();
    }
}

async fn person_visit(
    actions: &mpsc::Sender<Command>,
    origin: &url::Origin,
    cx: &mut AsyncApp,
) -> Option<u64> {
    for _ in 0..VISIT_TRIES {
        let (reply, entries) = oneshot::channel();
        let ask = Command::History {
            change: Change::None,
            text: Some(origin.ascii_serialization()),
            reply: HistoryReply::Suggestions(reply),
        };
        actions.send(ask).await.ok()?;
        if let Some(at) = search_engines::last_visit(&entries.await.ok()?, origin) {
            return Some(at);
        }
        cx.background_executor().timer(VISIT_RETRY).await;
    }
    None
}
