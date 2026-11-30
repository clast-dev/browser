//! Offering to save the login the person just used (#102). The page's
//! report of the sign-in stays in this process; the bar asks, and only
//! Save or Update writes the password to the Keychain.

use clast_browser_sdk::Tab;
use clast_browser_view::SignIn;
use gpui::{AnyElement, Context, div, prelude::*};
use gpui_component::{
    ActiveTheme as _, Sizable as _,
    button::{Button, ButtonVariants as _},
};

use super::{LoginStore, Shell};
use crate::logins::SaveOffer;

impl Shell {
    /// Offer to save a sign-in on the window's own tab. A sign-in in a tab
    /// the window does not show offers nothing. The latest sign-in replaces
    /// any earlier offer, and one already saved withdraws it: a mistyped
    /// password followed by the right one must not leave Update pending.
    pub(super) fn offer_to_save(&mut self, tab: Tab, sign_in: &SignIn) {
        if self.watching.is_some()
            || self.showing.is_some()
            || self.frame.active().is_none_or(|active| active.tab != tab)
        {
            return;
        }
        let store = LoginStore::shell();
        self.save_offer = SaveOffer::new(
            &sign_in.origin,
            &sign_in.username,
            &sign_in.password.0,
            // A login Keychain cannot read is offered as new; saving it
            // reports the Keychain's error.
            |login| store.saved(login).ok().flatten(),
        )
        .map(|offer| (tab, offer));
    }

    /// Forget the offer once its tab closed, with the password it held.
    pub(super) fn drop_save_offer_of_closed_tab(&mut self) {
        if let Some((tab, _)) = &self.save_offer
            && !self.frame.tabs().iter().any(|open| open.tab == *tab)
        {
            self.save_offer = None;
        }
    }

    /// Save the offered login, or with `save` false, drop the offer. A
    /// failed save keeps the offer, so the person can try again.
    pub(super) fn answer_save_offer(&mut self, save: bool, cx: &mut Context<Self>) {
        let Some((tab, offer)) = self.save_offer.take() else {
            return;
        };
        if save && let Err(error) = LoginStore::shell().save(&offer.login, &offer.password) {
            self.error = Some(error);
            self.save_offer = Some((tab, offer));
        }
        cx.notify();
    }

    /// The bar asking to save, while the window shows the offer's tab.
    pub(super) fn save_offer_bar(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let (tab, offer) = self.save_offer.as_ref()?;
        if self.watching.is_some()
            || self.showing.is_some()
            || self.frame.active().is_none_or(|active| active.tab != *tab)
        {
            return None;
        }
        let theme = cx.theme();
        Some(
            div()
                .id("save-login")
                .flex()
                .items_center()
                .justify_between()
                .gap_2()
                .px_4()
                .py_1()
                .text_sm()
                .text_color(theme.foreground)
                .bg(theme.muted)
                .child(div().flex_1().min_w_0().truncate().child(offer.question()))
                .child(
                    div()
                        .flex()
                        .flex_shrink_0()
                        .gap_1()
                        .child(
                            Button::new("save-login-not-now")
                                .ghost()
                                .xsmall()
                                .label("Not now")
                                .on_click(cx.listener(|shell, _, _, cx| {
                                    shell.answer_save_offer(false, cx);
                                })),
                        )
                        .child(
                            Button::new("save-login-save")
                                .primary()
                                .xsmall()
                                .label(if offer.update { "Update" } else { "Save" })
                                .on_click(cx.listener(|shell, _, _, cx| {
                                    shell.answer_save_offer(true, cx);
                                })),
                        ),
                )
                .into_any_element(),
        )
    }
}
