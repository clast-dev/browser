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

    /// Forget the offers of closed tabs.
    pub(super) fn drop_fill_offers_of_closed_tabs(&mut self) {
        let open = self.frame.tabs();
        self.fill_offers
            .retain(|pending| open.iter().any(|tab| tab.tab == pending.tab));
    }

    /// Fill `username`'s saved login into the shown offer's form, or with
    /// `None`, drop the offer. The page must still be on the offer's site.
    pub(super) fn answer_fill_offer(&mut self, username: Option<&str>, cx: &mut Context<Self>) {
        let Some(tab) = self.shown_fill().map(|pending| pending.tab.clone()) else {
            return;
        };
        let index = self
            .fill_offers
            .iter()
            .position(|pending| pending.tab == tab)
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
        let offer = self.shown_fill_offer()?;
        let theme = cx.theme();
        let single = offer.usernames.len() == 1;
        let picks = offer.usernames.iter().enumerate().map(|(index, username)| {
            let label: SharedString = if single {
                "Fill".into()
            } else {
                username.clone().into()
            };
            let username = username.clone();
            Button::new(("fill-login", index))
                .primary()
                .xsmall()
                .label(label)
                .on_click(cx.listener(move |shell, _, _, cx| {
                    shell.answer_fill_offer(Some(&username), cx);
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
                            Button::new("fill-login-not-now")
                                .ghost()
                                .xsmall()
                                .label("Not now")
                                .on_click(cx.listener(|shell, _, _, cx| {
                                    shell.answer_fill_offer(None, cx);
                                })),
                        )
                        .children(picks),
                )
                .into_any_element(),
        )
    }
}
