//! The update check: its button beside the settings gear and the Updates
//! section (`crate::update`).

use std::time::SystemTime;

use gpui::{AnyElement, Context, Window, div, prelude::*, px};
use gpui_component::{
    Disableable as _, Icon, Placement, Sizable as _,
    button::{Button, ButtonVariants as _},
};
use gpui_kit_assets::IconName;

use super::{Shell, card, setting_row};
use crate::Action;
use crate::macos::theme;
use crate::settings::Section;
use crate::update::{self, Build, Release, UpdateButton, Updates};

impl Shell {
    /// Checks now, then every [`update::CHECK_EVERY`] while the window lives.
    pub(in crate::macos) fn schedule_update_checks(cx: &mut Context<Self>) {
        cx.spawn(async move |shell, cx| {
            loop {
                if shell
                    .update(cx, |shell, cx| shell.check_for_updates(cx))
                    .is_err()
                {
                    break;
                }
                cx.background_executor().timer(update::CHECK_EVERY).await;
            }
        })
        .detach();
    }

    /// Reads the release list on the background executor, unless a check
    /// runs already or this is a local build.
    pub(in crate::macos) fn check_for_updates(&mut self, cx: &mut Context<Self>) {
        let Some(build) = self.updates.start() else {
            return;
        };
        cx.notify();
        let url = update::feed_url();
        cx.spawn(async move |shell, cx| {
            let result = cx
                .background_executor()
                .spawn(async move { update::check(&build, &url) })
                .await;
            let _ = shell.update(cx, |shell, cx| {
                shell.updates.finish(result, SystemTime::now());
                cx.notify();
            });
        })
        .detach();
    }

    /// Shows the release's page in a new tab, leaving the settings.
    fn open_release(&mut self, release: &Release, cx: &mut Context<Self>) {
        if self.send(Action::OpenUrl(release.page.clone()), cx) {
            self.settings = None;
        }
    }

    /// Checks as though `build` were installed, for native checks: a test
    /// build names no channel.
    #[doc(hidden)]
    pub fn check_for_updates_as(&mut self, build: &str, cx: &mut Context<Self>) {
        self.updates = Updates::new(Build::installed(build));
        self.check_for_updates(cx);
    }

    /// What the update button beside the gear shows, for native checks.
    #[doc(hidden)]
    pub fn update_button_state(&self) -> Option<UpdateButton> {
        self.updates.button()
    }

    /// The button beside the settings gear; none for a local build.
    pub(in crate::macos) fn update_button(&self, cx: &mut Context<Self>) -> Option<Button> {
        let button = Button::new("check-updates")
            .ghost()
            .small()
            .tooltip_placement(Placement::Right);
        Some(match self.updates.button()? {
            UpdateButton::Checking => button
                .icon(IconName::RefreshCw)
                .loading(true)
                .tooltip("Checking for updates…")
                .accessibility_label("Checking for updates"),
            UpdateButton::Check { tooltip } => button
                .icon(IconName::RefreshCw)
                .tooltip(tooltip)
                .accessibility_label("Check for updates")
                .on_click(cx.listener(|shell, _, _, cx| shell.check_for_updates(cx))),
            UpdateButton::Update { tooltip, release } => button
                .icon(Icon::new(IconName::CircleArrowDown).text_color(theme::INFO))
                .tooltip(tooltip.clone())
                .accessibility_label(tooltip)
                .on_click(cx.listener(move |shell, _, _, cx| shell.open_release(&release, cx))),
        })
    }

    /// The Updates section: the installed build, the last check, and the
    /// newer release it found.
    pub(super) fn updates_controls(&self, cx: &mut Context<Self>) -> AnyElement {
        let updates = &self.updates;
        let Some(installed) = &updates.installed else {
            return card()
                .child(setting_row(
                    "Installed",
                    Some(format!(
                        "Local build {}. Only nightly, alpha and release builds check for updates.",
                        clast_browser_sdk::BUILD_ID
                    )),
                    None,
                    None,
                    div().into_any_element(),
                ))
                .into_any_element();
        };
        let now = SystemTime::now();
        let (status, error) = match &updates.last {
            _ if updates.checking => ("Checking…".to_owned(), None),
            None => ("Not checked yet".to_owned(), None),
            Some((at, None)) if updates.available.is_some() => (
                format!("Update available · {}", update::ago(*at, now)),
                None,
            ),
            Some((at, None)) => (format!("Up to date · {}", update::ago(*at, now)), None),
            Some((at, Some(error))) => (
                update::ago(*at, now),
                Some(format!("Couldn't check: {error}")),
            ),
        };
        let check = Button::new("check-now")
            .small()
            .icon(IconName::RefreshCw)
            .label("Check now")
            .loading(updates.checking)
            .on_click(cx.listener(|shell, _, _, cx| shell.check_for_updates(cx)));
        let available = updates.available.clone().map(|release| {
            let title = format!("{} is available", release.build.label);
            let notes = release.clone();
            let controls = div()
                .flex()
                .gap_2()
                .child(
                    Button::new("release-notes")
                        .small()
                        .ghost()
                        .label("Release notes")
                        .on_click(cx.listener(move |shell, _, _, cx| {
                            shell.open_release(&notes, cx);
                        })),
                )
                .child(
                    Button::new("update-now")
                        .small()
                        .primary()
                        .icon(IconName::CircleArrowDown)
                        .label("Update")
                        .disabled(!self.can_act())
                        .on_click(cx.listener(move |shell, _, _, cx| {
                            shell.open_release(&release, cx);
                        })),
                );
            setting_row(
                title,
                Some("Update opens its release page in a new tab.".to_owned()),
                None,
                None,
                controls.into_any_element(),
            )
        });
        card()
            .child(setting_row(
                "Installed",
                Some(format!(
                    "{} · {} channel",
                    installed.label,
                    installed.channel.label()
                )),
                None,
                None,
                div().into_any_element(),
            ))
            .child(setting_row(
                "Last checked",
                Some(status),
                None,
                error,
                check.into_any_element(),
            ))
            .children(available)
            .child(
                div()
                    .px(px(14.))
                    .py(px(10.))
                    .text_size(theme::TEXT_XS)
                    .text_color(theme::FG_3)
                    .child(format!(
                        "Checks the {} channel when the window opens and every 6 hours.",
                        installed.channel.label()
                    )),
            )
            .into_any_element()
    }

    /// Opens the Updates section, for native checks.
    #[doc(hidden)]
    pub fn show_updates(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.show_settings(window, cx) {
            self.select_settings_section(Section::Updates, cx);
        }
    }
}
