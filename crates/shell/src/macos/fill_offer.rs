//! Offering saved logins on a login form (#102). The page only says that a
//! form shows; the bar names the site's saved usernames, and only the
//! person's pick reads a password from the Keychain and puts it in the page.

use std::sync::atomic::{AtomicU64, Ordering};

use clast_browser_sdk::Tab;
use clast_browser_view::LoginForm;
use gpui::{AnyElement, ClickEvent, Context, FontWeight, SharedString, div, prelude::*};
use gpui_component::{
    ActiveTheme as _, Sizable as _,
    button::{Button, ButtonVariants as _},
};
use objc2::Message as _;
use objc2_foundation::NSPoint;
use tokio::sync::oneshot;

use super::page_slot::chrome_view;
use super::theme;
use super::{Shell, popup};
use crate::logins::FillOffer;

/// A tab's offer, shown while the tab is the window's and stays on the page
/// the form showed on.
pub(super) struct PendingFill {
    /// Unique per offer, so a pick answers only the offer it was shown for.
    serial: u64,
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
                serial: next_serial(),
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

    /// The serial of the offer the window shows.
    pub(super) fn shown_fill_serial(&self) -> Option<u64> {
        self.shown_fill().map(|pending| pending.serial)
    }

    /// Fill `username`'s saved login into the form of offer `serial`, or
    /// with `None`, drop the offer, while the window shows that offer: a
    /// click that ends on another tab's bar, or on an offer that replaced
    /// it, does nothing. The page must still be on the offer's site.
    pub(super) fn answer_fill_offer(
        &mut self,
        serial: u64,
        username: Option<&str>,
        cx: &mut Context<Self>,
    ) {
        if self.shown_fill_serial() != Some(serial) {
            return;
        }
        let index = self
            .fill_offers
            .iter()
            .position(|pending| pending.serial == serial)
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

    /// The bar offering saved logins: a button for each of the first
    /// usernames, and the rest in a "More…" menu so the bar keeps its width.
    pub(super) fn fill_offer_bar(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let pending = self.shown_fill()?;
        let offer = &pending.offer;
        // Each offer has its own buttons, which answer only that offer.
        let serial = pending.serial;
        let id = SharedString::from(format!("fill-login-{serial}"));
        let theme = cx.theme();
        let single = offer.usernames.len() == 1;
        let (buttons, rest) = split_picks(&offer.usernames);
        let picks = buttons.iter().enumerate().map(|(index, username)| {
            let label: SharedString = if single {
                "Fill".into()
            } else {
                username.clone().into()
            };
            let username = username.clone();
            Button::new((id.clone(), index))
                .primary()
                .xsmall()
                .max_w(theme::ui(PICK_MAX_WIDTH))
                .label(label)
                .on_click(cx.listener(move |shell, _, _, cx| {
                    shell.answer_fill_offer(serial, Some(&username), cx);
                }))
        });
        let more = (!rest.is_empty()).then(|| {
            let rest = rest.to_vec();
            Button::new(SharedString::from(format!("{id}-more")))
                .primary()
                .xsmall()
                .label("More…")
                .on_click(cx.listener(move |_, click: &ClickEvent, window, cx| {
                    // A native menu, as a GPUI one would draw under the page.
                    let Some(view) = chrome_view(window) else {
                        return;
                    };
                    // Below the click, ending at the bar's trailing edge:
                    // its `px_4` is one rem.
                    let right = view.bounds().size.width - f64::from(window.rem_size());
                    let at = NSPoint::new(right, f64::from(click.position().y));
                    let (picked, chosen) = oneshot::channel();
                    let items = rest.iter().map(|name| (name.clone(), true)).collect();
                    popup::show_list(items, view.retain(), at, popup::Corner::TopRight, picked);
                    let rest = rest.clone();
                    cx.spawn(async move |shell, cx| {
                        let Ok(index) = chosen.await else {
                            return;
                        };
                        let _ = shell.update(cx, |shell, cx| {
                            shell.answer_fill_offer(serial, Some(&rest[index]), cx);
                        });
                    })
                    .detach();
                }))
        });
        Some(
            div()
                .id("fill-login")
                .debug_selector(|| "fill-bar".to_owned())
                .flex()
                .flex_wrap()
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
                        .min_w(theme::ui(QUESTION_MIN_WIDTH))
                        .gap_1()
                        .child(
                            div()
                                .flex_shrink_0()
                                .font_weight(FontWeight::SEMIBOLD)
                                .child(offer.site.to_string()),
                        )
                        .child(div().min_w_0().truncate().child(offer.prompt())),
                )
                // Under the site, the buttons still end where the More… menu
                // opens.
                .child(
                    div()
                        .debug_selector(|| "fill-picks".to_owned())
                        .flex()
                        .flex_shrink_0()
                        .flex_wrap()
                        .justify_end()
                        .max_w_full()
                        .ml_auto()
                        .gap_1()
                        .child(
                            Button::new(SharedString::from(format!("{id}-not-now")))
                                .ghost()
                                .xsmall()
                                .label("Not now")
                                .on_click(cx.listener(move |shell, _, _, cx| {
                                    shell.answer_fill_offer(serial, None, cx);
                                })),
                        )
                        .children(picks)
                        .children(more),
                )
                .into_any_element(),
        )
    }
}

/// How many usernames get their own button; more go behind "More…".
const SHOWN_PICKS: usize = 2;

/// The room the site and question keep before the buttons go under them. Two
/// usernames and More… stay beside it in a 740-point window at 100%.
const QUESTION_MIN_WIDTH: f32 = 200.;

/// The widest a username button gets; a longer name ends in an ellipsis.
const PICK_MAX_WIDTH: f32 = 180.;

/// The usernames shown as buttons, and the ones the "More…" menu lists.
fn split_picks(usernames: &[String]) -> (&[String], &[String]) {
    usernames.split_at(usernames.len().min(SHOWN_PICKS))
}

fn next_serial() -> u64 {
    static NEXT: AtomicU64 = AtomicU64::new(1);
    NEXT.fetch_add(1, Ordering::Relaxed)
}

#[cfg(test)]
mod tests {
    use clast_browser_sdk::Event;
    use tokio::sync::mpsc;

    use gpui::px;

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
            serial: next_serial(),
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
    /// after another tab's bar, or a newer offer, replaced it does nothing.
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
                let (first, other) = (pending("t1"), pending("t2"));
                let (stale, background) = (first.serial, other.serial);
                shell.fill_offers = vec![first, other];
                assert_eq!(shell.shown_fill_serial(), Some(stale));

                shell.answer_fill_offer(background, None, cx);
                assert_eq!(tabs(shell), ["t1", "t2"]);
                // The page offers again, replacing the offer on t1.
                let newer = pending("t1");
                let fresh = newer.serial;
                shell.fill_offers[0] = newer;
                shell.answer_fill_offer(stale, None, cx);
                assert_eq!(tabs(shell), ["t1", "t2"]);
                shell.answer_fill_offer(fresh, None, cx);
                assert_eq!(tabs(shell), ["t2"]);
            })
            .unwrap();
    }

    /// The first two usernames get buttons and the rest go in the menu, so
    /// the bar keeps its width however many logins the site has.
    #[test]
    fn many_usernames_go_behind_more() {
        let names = |count: usize| -> Vec<String> { (0..count).map(|i| format!("u{i}")).collect() };
        for (count, shown) in [(1, 1), (2, 2), (3, 2), (12, 2)] {
            let usernames = names(count);
            let (buttons, rest) = split_picks(&usernames);
            assert_eq!(buttons, &usernames[..shown]);
            assert_eq!(rest, &usernames[shown..]);
        }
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

    /// The buttons share the site's line while they fit, and end at the
    /// trailing edge, where the More… menu opens, when they go under it.
    #[gpui::test]
    fn the_picks_end_at_the_bars_trailing_edge(cx: &mut gpui::TestAppContext) {
        cx.update(gpui_component::init);
        cx.update(theme::install);
        let (shell, cx) = cx.add_window_view(|window, cx| {
            let (actions, _) = mpsc::channel(8);
            let (_, updates) = mpsc::channel(1);
            Shell::new(window, cx, actions, updates, None)
        });
        cx.simulate_resize(gpui::size(px(740.), px(520.)));
        cx.update(|window, cx| {
            shell.update(cx, |shell, cx| {
                shell.connected = true;
                let mut frame = Frame::default();
                frame.apply(&Event::TabOpened {
                    tab: "t1".into(),
                    identity: None,
                });
                shell.update(Update::Changed(frame), window, cx);
                let mut offer = pending("t1");
                offer.offer.usernames = ["ada", "grace", "lemon"]
                    .map(|name| format!("{name}@example.com"))
                    .to_vec();
                shell.fill_offers = vec![offer];
            });
        });
        let mut heights = Vec::new();
        for size in [100, 150] {
            cx.update(|window, cx| {
                theme::set_interface_size(size, cx);
                window.set_rem_size(cx.theme().font_size);
                window.refresh();
            });
            cx.run_until_parked();
            let picks = cx.debug_bounds("fill-picks").expect("the offer shows");
            let bar = cx.debug_bounds("fill-bar").expect("the offer shows");
            let edge = bar.right() - cx.update(|window, _| window.rem_size());
            assert!((picks.right() - edge).abs() < px(1.), "{size}%: {picks:?}");
            heights.push((bar.size.height / picks.size.height, bar, picks));
        }
        cx.update(|_, cx| theme::set_interface_size(100, cx));
        assert!(heights[0].0 < 2., "one line at 100%: {heights:?}");
        assert!(heights[1].0 > 2., "two lines at 150%: {heights:?}");
    }
}
