//! Finds the search of sites the person visits (#415). A finished page is
//! asked once for the OpenSearch description it links to; the engine it
//! names waits in Settings → Search until the person enables it. Agents'
//! tabs and isolated sessions are left out: they are not the person's
//! visits, or must leave no trace.

use std::collections::HashMap;

use clast_browser_view::personal::SearchLink;
use gpui::Context;

use super::sessions::unix_ms;
use super::{Installed, Shell, Tab};
use crate::search_engines;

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
                    let _ = shell.update(cx, |shell, cx| shell.add_search_of(&link, cx));
                }
            })
            .detach();
        }
    }

    pub(super) fn personal_search_link(
        &self,
        tab: &Tab,
        link: &SearchLink,
        cx: &mut Context<Self>,
    ) {
        let mut pages = self.personal.tabs.iter();
        if pages.any(|page| page.tab == *tab && !page.isolated) {
            self.add_search_of(link, cx);
        }
    }

    fn add_search_of(&self, link: &SearchLink, cx: &mut Context<Self>) {
        let Some(dir) = self.preferences.clone() else {
            return;
        };
        let Some(runtime) = cx.try_global::<Installed>() else {
            return;
        };
        let Ok(engines) = search_engines::load(&dir) else {
            return;
        };
        if let Some(url) = search_engines::description_url(&engines, &link.page, &link.href) {
            // A site without a usable description is simply not listed. An
            // open Settings view notices the changed file.
            runtime
                .0
                .spawn_blocking(move || search_engines::discover(&dir, &url, unix_ms()));
        }
    }
}
