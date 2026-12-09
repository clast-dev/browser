//! Offering to save the login the person just used (#102). The page's
//! report of the sign-in stays in this process; the bar asks, and only
//! Save or Update writes the password to the Keychain.

use std::time::{Duration, Instant};

use clast_browser_sdk::Tab;
use clast_browser_view::{LoginForm, SignIn};
use gpui::{AnyElement, Context, div, prelude::*};
use gpui_component::{
    ActiveTheme as _, Sizable as _,
    button::{Button, ButtonVariants as _},
};

use super::Shell;
use crate::logins::{SaveOffer, Site};

/// The person's answer to an offer.
pub(super) enum Answer {
    Save,
    NotNow,
    Never,
}

/// An offer, held until its tab leaves the page the person signed in on.
pub(super) struct PendingOffer {
    tab: Tab,
    /// The page's address at the sign-in. A rejected password usually
    /// leaves the tab there, so the bar waits for the tab to move on, or
    /// for the page there to show no password field any more (#149).
    page: String,
    /// Since when the page at `page` has shown no password field.
    form_gone: Option<Instant>,
    offer: SaveOffer,
}

/// How long a page that keeps its address must show no password field
/// before the bar asks: a page that hides its form while it checks the
/// password, then shows it again to reject it, must not offer it.
const FORM_GONE_SETTLES: Duration = Duration::from_secs(2);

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
        // A password an agent typed is the agent's to keep, not the person's
        // to save (#149). It still replaces an earlier offer.
        if sign_in.by_agent {
            self.save_offer = None;
            return;
        }
        let store = &self.logins;
        let mut withheld = false;
        let offer = SaveOffer::new(
            &sign_in.origin,
            &sign_in.username,
            &sign_in.password.0,
            |login| {
                // Nothing for a site the person never saves on (#149),
                // checked first so its saved login is never read, or when
                // Keychain cannot say: a login it cannot read may exist,
                // and Save would overwrite it.
                if store.never_saves(&login.site).unwrap_or(true) {
                    withheld = true;
                    return None;
                }
                let saved = store.saved(login);
                withheld = saved.is_err();
                saved.unwrap_or(None)
            },
        );
        self.save_offer = offer.filter(|_| !withheld).map(|offer| PendingOffer {
            tab,
            page: sign_in.page.clone(),
            form_gone: None,
            offer,
        });
    }

    /// A sign-in that keeps its address, as a form posted back to its own
    /// URL or a single-page app that swaps its login view, has finished
    /// once the page there shows no password field for a while. One that
    /// shows it again, as after a rejected password, has not.
    pub(super) fn note_login_form(&mut self, tab: &Tab, form: &LoginForm, cx: &mut Context<Self>) {
        let Some(pending) = &mut self.save_offer else {
            return;
        };
        if pending.tab != *tab || pending.page != form.page {
            return;
        }
        if form.password_field {
            pending.form_gone = None;
        } else if pending.form_gone.is_none() {
            pending.form_gone = Some(Instant::now());
            // Draw the bar once the page has settled.
            cx.spawn(async move |shell, cx| {
                cx.background_executor().timer(FORM_GONE_SETTLES).await;
                let _ = shell.update(cx, |_, cx| cx.notify());
            })
            .detach();
        }
    }

    /// The offer the window shows: on its tab, once the tab left the page
    /// the person signed in on or that page's password field went away, and
    /// only while the tab stays on that site,
    /// so "Never for this site" names the site the person sees.
    pub(super) fn shown_save_offer(&self) -> Option<&SaveOffer> {
        let pending = self.save_offer.as_ref()?;
        let active = self.frame.active()?;
        (self.watching.is_none()
            && self.showing.is_none()
            && active.tab == pending.tab
            && (active.url != pending.page
                || pending
                    .form_gone
                    .is_some_and(|since| since.elapsed() >= FORM_GONE_SETTLES))
            && Site::parse(&active.url).as_ref() == Some(&pending.offer.login.site))
        .then_some(&pending.offer)
    }

    /// Forget the offer once its tab closed, with the password it held.
    pub(super) fn drop_save_offer_of_closed_tab(&mut self) {
        if let Some(pending) = &self.save_offer
            && !self.frame.tabs().iter().any(|open| open.tab == pending.tab)
        {
            self.save_offer = None;
        }
    }

    /// Answers the offer. Not now only drops it, so the next sign-in asks
    /// again; Never also keeps the site from asking. A failed write keeps
    /// the offer, so the person can try again.
    pub(super) fn answer_save_offer(&mut self, answer: Answer, cx: &mut Context<Self>) {
        let Some(pending) = self.save_offer.take() else {
            return;
        };
        let store = &self.logins;
        let written = match answer {
            Answer::Save => store.save(&pending.offer.login, &pending.offer.password),
            Answer::NotNow => Ok(()),
            Answer::Never => store.never_save(&pending.offer.login.site),
        };
        if let Err(error) = written {
            self.error = Some(error);
            self.save_offer = Some(pending);
        }
        cx.notify();
    }

    /// The bar asking to save.
    pub(super) fn save_offer_bar(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let offer = self.shown_save_offer()?;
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
                            Button::new("save-login-never")
                                .ghost()
                                .xsmall()
                                .label("Never for this site")
                                .on_click(cx.listener(|shell, _, _, cx| {
                                    shell.answer_save_offer(Answer::Never, cx);
                                })),
                        )
                        .child(
                            Button::new("save-login-not-now")
                                .ghost()
                                .xsmall()
                                .label("Not now")
                                .on_click(cx.listener(|shell, _, _, cx| {
                                    shell.answer_save_offer(Answer::NotNow, cx);
                                })),
                        )
                        .child(
                            Button::new("save-login-save")
                                .primary()
                                .xsmall()
                                .label(if offer.update { "Update" } else { "Save" })
                                .on_click(cx.listener(|shell, _, _, cx| {
                                    shell.answer_save_offer(Answer::Save, cx);
                                })),
                        ),
                )
                .into_any_element(),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Frame;
    use crate::macos::Update;
    use clast_browser_sdk::Event;
    use gpui::TestAppContext;
    use tokio::sync::mpsc;

    #[gpui::test]
    fn an_offer_follows_its_tab_on_the_sign_ins_site(cx: &mut TestAppContext) {
        cx.update(gpui_component::init);
        let window = cx.add_window(|window, cx| {
            let (actions, _) = mpsc::channel(1);
            let (_, updates) = mpsc::channel(1);
            Shell::new(window, cx, actions, updates, None)
        });
        window
            .update(cx, |shell, window, cx| {
                let tab = Tab("t1".into());
                let page = "https://shop.example/login";
                let origin = "https://shop.example";
                shell.save_offer = Some(PendingOffer {
                    tab: tab.clone(),
                    page: page.into(),
                    form_gone: None,
                    offer: SaveOffer::new(origin, "ada", "fixture", |_| None).unwrap(),
                });
                let mut frame = Frame::default();
                frame.opened(tab.clone());
                for (url, shown) in [
                    (page, false),
                    ("https://shop.example/account", true),
                    ("https://elsewhere.example/", false),
                    ("https://shop.example/settings", true),
                ] {
                    frame.apply(&Event::NavigationCommitted {
                        tab: tab.0.clone(),
                        url: url.into(),
                    });
                    shell.update(Update::Changed(frame.clone()), window, cx);
                    assert_eq!(shell.save_offer().is_some(), shown, "{url}");
                }

                frame.apply(&Event::NavigationCommitted {
                    tab: tab.0.clone(),
                    url: page.into(),
                });
                shell.update(Update::Changed(frame), window, cx);
                let form = |shown| LoginForm {
                    origin: origin.into(),
                    page: page.into(),
                    shown,
                    password_field: shown,
                };
                shell.update(Update::LoginForm(tab.clone(), form(false)), window, cx);
                assert!(
                    shell.save_offer().is_none(),
                    "transient absence is too early"
                );
                assert!(shell.save_offer.as_ref().unwrap().form_gone.is_some());
                shell.update(Update::LoginForm(tab, form(true)), window, cx);
                assert!(
                    shell.save_offer.as_ref().unwrap().form_gone.is_none(),
                    "rejection cancels the timer"
                );
                assert!(shell.save_offer().is_none());
            })
            .unwrap();
    }
}
