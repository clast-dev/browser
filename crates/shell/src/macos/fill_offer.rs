//! Offering saved logins on a login form (#102). The page only says that a
//! form shows; the bar names the site's saved usernames, and only the
//! person's pick reads a password from the Keychain and puts it in the page.

use clast_browser_sdk::Tab;
use clast_browser_view::LoginForm;
use gpui::{AnyElement, Context, FontWeight, SharedString, div, prelude::*};
use gpui_component::{
    ActiveTheme as _, Sizable as _,
    button::{Button, ButtonVariants as _},
};

use super::Shell;
use crate::logins::FillOffer;

/// A tab's offer, shown while the tab is the window's and stays on the page
/// the form showed on.
pub(super) struct PendingFill {
    tab: Tab,
    page: String,
    offer: FillOffer,
}

impl Shell {
    /// Keep the saved logins for a login form on `tab`, replacing its
    /// earlier offer; a form that went away drops it. The form may show
    /// before the tab becomes the window's, so each tab keeps its own.
    pub(super) fn offer_to_fill(&mut self, tab: Tab, form: &LoginForm) {
        self.fill_offers.retain(|pending| pending.tab != tab);
        if !form.shown {
            return;
        }
        // An unreadable Keychain offers nothing; the form still works.
        let saved = self.logins.list().unwrap_or_default();
        if let Some(offer) = FillOffer::new(&form.origin, &saved) {
            self.fill_offers.push(PendingFill {
                tab,
                page: form.page.clone(),
                offer,
            });
        }
    }

    /// The offer the window shows: for its tab, while the tab is on the page
    /// the form showed on, and not while it asks to save a login.
    pub(super) fn shown_fill_offer(&self) -> Option<&FillOffer> {
        self.shown_fill().map(|pending| &pending.offer)
    }

    fn shown_fill(&self) -> Option<&PendingFill> {
        let active = self.frame.active()?;
        if self.watching.is_some() || self.showing.is_some() || self.shown_save_offer().is_some() {
            return None;
        }
        self.fill_offers
            .iter()
            .find(|pending| active.tab == pending.tab && active.url == pending.page)
    }

    /// Forget the offers of tabs that `before` listed and the frame no
    /// longer does. A new tab's form can be offered before the frame lists
    /// the tab, so a tab the frame never listed keeps its offer.
    pub(super) fn drop_fill_offers_of_closed_tabs(&mut self, before: &[Tab]) {
        let open = self.frame.tabs();
        self.fill_offers.retain(|pending| {
            !before.contains(&pending.tab) || open.iter().any(|tab| tab.tab == pending.tab)
        });
    }

    /// The tab whose offer the window shows.
    pub(super) fn shown_fill_tab(&self) -> Option<Tab> {
        self.shown_fill().map(|pending| pending.tab.clone())
    }

    /// Fill `username`'s saved login into `tab`'s form, or with `None`, drop
    /// its offer, while the window shows that offer: a click that ends on
    /// another tab's bar does nothing. The page must still be on the
    /// offer's site.
    pub(super) fn answer_fill_offer(
        &mut self,
        tab: &Tab,
        username: Option<&str>,
        cx: &mut Context<Self>,
    ) {
        if self.shown_fill_tab().as_ref() != Some(tab) {
            return;
        }
        let index = self
            .fill_offers
            .iter()
            .position(|pending| &pending.tab == tab)
            .expect("the shown offer is held");
        let pending = self.fill_offers.remove(index);
        let Some(login) = username.and_then(|username| pending.offer.login(username)) else {
            cx.notify();
            return;
        };
        let filled = self.logins.password(&login).and_then(|password| {
            let host = self.page.host.as_ref().ok_or("The tab is gone.")?;
            host.fill_login(
                &pending.tab,
                &login.site.to_string(),
                &login.username,
                &password,
            )
            .map_err(|error| error.to_string())
        });
        if let Err(error) = filled {
            self.error = Some(error);
        }
        cx.notify();
    }

    /// The bar offering saved logins: one button per username.
    pub(super) fn fill_offer_bar(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let pending = self.shown_fill()?;
        let offer = &pending.offer;
        // Each tab's bar has its own buttons and answers only its own offer.
        let tab = pending.tab.clone();
        let id = SharedString::from(format!("fill-login-{}", tab.0));
        let theme = cx.theme();
        let single = offer.usernames.len() == 1;
        let picks = offer.usernames.iter().enumerate().map(|(index, username)| {
            let label: SharedString = if single {
                "Fill".into()
            } else {
                username.clone().into()
            };
            let username = username.clone();
            let tab = tab.clone();
            Button::new((id.clone(), index))
                .primary()
                .xsmall()
                .label(label)
                .on_click(cx.listener(move |shell, _, _, cx| {
                    shell.answer_fill_offer(&tab, Some(&username), cx);
                }))
        });
        Some(
            div()
                .id("fill-login")
                .flex()
                .items_center()
                .justify_between()
                .gap_2()
                .px_4()
                .py_1()
                .text_sm()
                .text_color(theme.foreground)
                .bg(theme.muted)
                // The site comes first and never shrinks: it is what the
                // person checks before letting a password into the page.
                .child(
                    div()
                        .flex()
                        .flex_1()
                        .min_w_0()
                        .gap_1()
                        .child(
                            div()
                                .flex_shrink_0()
                                .font_weight(FontWeight::SEMIBOLD)
                                .child(offer.site.to_string()),
                        )
                        .child(div().min_w_0().truncate().child(offer.prompt())),
                )
                .child(
                    div()
                        .flex()
                        .flex_shrink_0()
                        .gap_1()
                        .child(
                            Button::new(SharedString::from(format!("{id}-not-now")))
                                .ghost()
                                .xsmall()
                                .label("Not now")
                                .on_click({
                                    let tab = tab.clone();
                                    cx.listener(move |shell, _, _, cx| {
                                        shell.answer_fill_offer(&tab, None, cx);
                                    })
                                }),
                        )
                        .children(picks),
                )
                .into_any_element(),
        )
    }
}

#[cfg(test)]
mod tests {
    use clast_browser_sdk::Event;
    use tokio::sync::mpsc;

    use super::*;
    use crate::Frame;
    use crate::logins::{Login, Site};
    use crate::macos::Update;

    fn pending(tab: &str) -> PendingFill {
        let saved = [Login {
            site: Site::parse("https://example.com").unwrap(),
            username: "ada@example.com".into(),
        }];
        PendingFill {
            tab: Tab(tab.into()),
            page: "about:blank".into(),
            offer: FillOffer::new("https://example.com", &saved).unwrap(),
        }
    }

    fn tabs(shell: &Shell) -> Vec<String> {
        let tabs = shell
            .fill_offers
            .iter()
            .map(|pending| pending.tab.0.clone());
        tabs.collect()
    }

    /// A pick answers only the offer it was shown for: a click that ends
    /// after another tab's bar replaced it does nothing.
    #[gpui::test]
    fn a_pick_answers_only_its_own_tabs_offer(cx: &mut gpui::TestAppContext) {
        cx.update(gpui_component::init);
        let window = cx.add_window(|window, cx| {
            let (actions, _) = mpsc::channel(8);
            let (_, updates) = mpsc::channel(1);
            Shell::new(window, cx, actions, updates, None)
        });
        window
            .update(cx, |shell, window, cx| {
                shell.connected = true;
                let mut frame = Frame::default();
                for tab in ["t1", "t2"] {
                    frame.apply(&Event::TabOpened {
                        tab: tab.into(),
                        identity: None,
                    });
                }
                shell.update(Update::Changed(frame), window, cx);
                shell.fill_offers = vec![pending("t1"), pending("t2")];
                assert_eq!(shell.shown_fill_tab(), Some(Tab("t1".into())));

                shell.answer_fill_offer(&Tab("t2".into()), None, cx);
                assert_eq!(tabs(shell), ["t1", "t2"]);
                shell.answer_fill_offer(&Tab("t1".into()), None, cx);
                assert_eq!(tabs(shell), ["t2"]);
            })
            .unwrap();
    }

    /// A new tab's form may be offered before the frame lists the tab; the
    /// offer stays until the tab closes.
    #[gpui::test]
    fn an_offer_waits_for_its_tab_and_goes_with_it(cx: &mut gpui::TestAppContext) {
        cx.update(gpui_component::init);
        let window = cx.add_window(|window, cx| {
            let (actions, _) = mpsc::channel(8);
            let (_, updates) = mpsc::channel(1);
            Shell::new(window, cx, actions, updates, None)
        });
        window
            .update(cx, |shell, window, cx| {
                shell.connected = true;
                let mut frame = Frame::default();
                frame.apply(&Event::TabOpened {
                    tab: "t1".into(),
                    identity: None,
                });
                shell.update(Update::Changed(frame.clone()), window, cx);
                shell.fill_offers = vec![pending("t2")];

                shell.update(Update::Changed(frame.clone()), window, cx);
                assert_eq!(tabs(shell), ["t2"]);
                frame.apply(&Event::TabOpened {
                    tab: "t2".into(),
                    identity: None,
                });
                shell.update(Update::Changed(frame.clone()), window, cx);
                assert_eq!(tabs(shell), ["t2"]);
                frame.apply(&Event::TabClosed { tab: "t2".into() });
                shell.update(Update::Changed(frame), window, cx);
                assert!(tabs(shell).is_empty());
            })
            .unwrap();
    }
}
