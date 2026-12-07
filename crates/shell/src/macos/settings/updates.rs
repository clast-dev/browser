//! The update check and install: its button beside the settings gear and
//! the Updates section (`crate::update`, `crate::install`). The state is
//! the app's, shared by its windows, so a download outlives the window
//! that started it and a closed window reopens on Restart.

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime};

use gpui::{AnyElement, App, AppContext as _, Context, Entity, Window, div, prelude::*, px};
use gpui_component::{
    Disableable as _, Icon, Placement, Sizable as _,
    button::{Button, ButtonVariants as _},
    progress::ProgressCircle,
};
use gpui_kit_assets::IconName;

use super::{Shell, card, setting_row};
use crate::Action;
use crate::install;
use crate::macos::theme;
use crate::settings::Section;
use crate::update::{self, Build, Install, Release, Target, UpdateButton, Updates};

/// How often the button redraws a download's progress.
const PROGRESS_EVERY: Duration = Duration::from_millis(250);

/// The app's one update state.
struct AppUpdates(Entity<Updates>);

impl gpui::Global for AppUpdates {}

/// The app's update state. The first window creates it, for the installed
/// build and the bundle the app runs from, and starts its checks: now,
/// then every [`update::CHECK_EVERY`].
pub(in crate::macos) fn app_updates(cx: &mut App) -> Entity<Updates> {
    if let Some(updates) = cx.try_global::<AppUpdates>() {
        return updates.0.clone();
    }
    let updates = cx.new(|_| {
        let mut updates = Updates::new(Build::installed(clast_browser_sdk::BUILD_ID));
        updates.target = install::running_bundle()
            .zip(install::cache_dir())
            .map(|(bundle, cache)| Target { bundle, cache });
        updates
    });
    cx.set_global(AppUpdates(updates.clone()));
    let schedule = updates.downgrade();
    cx.spawn(async move |cx| {
        loop {
            if schedule.update(cx, check).is_err() {
                break;
            }
            cx.background_executor().timer(update::CHECK_EVERY).await;
        }
    })
    .detach();
    updates
}

/// Reads the release list on the background executor, unless a check runs
/// already or this is a local build.
fn check(updates: &mut Updates, cx: &mut Context<Updates>) {
    let Some(build) = updates.start() else {
        return;
    };
    cx.notify();
    let url = update::feed_url();
    cx.spawn(async move |updates, cx| {
        let result = cx
            .background_executor()
            .spawn(async move { update::check(&build, &url) })
            .await;
        let _ = updates.update(cx, |updates, cx| {
            updates.finish(result, SystemTime::now());
            cx.notify();
        });
    })
    .detach();
}

/// Downloads, checks and unpacks the available release on the background
/// executor, reporting progress, unless the app cannot install it or an
/// install is under way or done.
fn install(updates: &mut Updates, cx: &mut Context<Updates>) {
    let (Some((release, download)), Some(target)) =
        (updates.start_install(), updates.target.clone())
    else {
        return;
    };
    cx.notify();
    // Bytes so far, and the total or `u64::MAX` while unknown.
    let progress = Arc::new([AtomicU64::new(0), AtomicU64::new(u64::MAX)]);
    let reported = progress.clone();
    let build = release.build.clone();
    let task = cx.background_executor().spawn(async move {
        install::can_replace(&target.bundle)?;
        install::remove_stale_downloads(&target.cache);
        let dir = install::download_dir(&target.cache, &release.build.label);
        let zip = update::fetch_app(&download, &dir, &|done, total| {
            reported[0].store(done, Ordering::Relaxed);
            reported[1].store(total.unwrap_or(u64::MAX), Ordering::Relaxed);
        })?;
        install::unpack(&zip, &release.build)
    });
    cx.spawn(async move |updates, cx| {
        loop {
            cx.background_executor().timer(PROGRESS_EVERY).await;
            let done = progress[0].load(Ordering::Relaxed);
            let total = progress[1].load(Ordering::Relaxed);
            let downloading = updates.update(cx, |updates, cx| {
                updates.downloaded(done, (total != u64::MAX).then_some(total));
                cx.notify();
                matches!(updates.install(), Some(Install::Downloading(..)))
            });
            if !downloading.unwrap_or(false) {
                break;
            }
        }
    })
    .detach();
    cx.spawn(async move |updates, cx| {
        let result = task.await;
        let _ = updates.update(cx, |updates, cx| {
            updates.finish_install(&build, result);
            cx.notify();
        });
    })
    .detach();
}

/// Hands the checked app to a helper that replaces this one once it quits
/// and opens it again, then quits.
fn restart(updates: &mut Updates, cx: &mut Context<Updates>) {
    let (Some(Install::Ready(app)), Some(target), Some(release)) =
        (updates.install(), &updates.target, &updates.available)
    else {
        return;
    };
    let build = release.build.clone();
    // Beside the app: `<download folder>/<zip name>/Clast Browser.app`.
    let log = app
        .parent()
        .map_or_else(|| target.cache.clone(), |dir| dir.to_owned())
        .join("swap.log");
    let result = if app.join("Contents/MacOS/clast-browser").is_file() {
        install::can_replace(&target.bundle).and_then(|()| {
            install::swap_after_exit(std::process::id(), app, &target.bundle, true, &log)
        })
    } else {
        Err("The downloaded update is gone. Update again.".to_owned())
    };
    match result {
        Ok(()) => cx.quit(),
        Err(error) => {
            updates.finish_install(&build, Err(error));
            cx.notify();
        }
    }
}

impl Shell {
    pub(in crate::macos) fn check_for_updates(&mut self, cx: &mut Context<Self>) {
        self.updates.update(cx, check);
    }

    /// Shows the release's page in a new tab, leaving the settings.
    fn open_release(&mut self, release: &Release, cx: &mut Context<Self>) {
        if self.send(Action::OpenUrl(release.page.clone()), cx) {
            self.settings = None;
        }
    }

    /// Installs the release; an app not run from its bundle, or a release
    /// without a Mac app, opens the release page instead.
    fn update_to(&mut self, release: &Release, cx: &mut Context<Self>) {
        if self.updates.read(cx).target.is_none() || release.download.is_none() {
            self.open_release(release, cx);
            return;
        }
        self.updates.update(cx, install);
    }

    fn restart_to_update(&mut self, cx: &mut Context<Self>) {
        self.updates.update(cx, restart);
    }

    /// Checks as though `build` were installed, for native checks: a test
    /// build names no channel.
    #[doc(hidden)]
    pub fn check_for_updates_as(&mut self, build: &str, cx: &mut Context<Self>) {
        self.updates.update(cx, |updates, cx| {
            let target = updates.target.take();
            *updates = Updates::new(Build::installed(build));
            updates.target = target;
            check(updates, cx);
        });
    }

    /// Installs updates over `bundle`, downloading into `cache`, for native
    /// checks: a test build does not run from its bundle.
    #[doc(hidden)]
    pub fn install_updates_into(&mut self, bundle: PathBuf, cache: PathBuf, cx: &mut App) {
        self.updates.update(cx, |updates, _| {
            updates.target = Some(Target { bundle, cache });
        });
    }

    /// What the update button beside the gear shows, for native checks.
    #[doc(hidden)]
    pub fn update_button_state(&self, cx: &App) -> Option<UpdateButton> {
        self.updates.read(cx).button()
    }

    /// The button beside the settings gear; none for a local build.
    pub(in crate::macos) fn update_button(&self, cx: &mut Context<Self>) -> Option<Button> {
        let button = Button::new("check-updates")
            .ghost()
            .small()
            .tooltip_placement(Placement::Right);
        Some(match self.updates.read(cx).button()? {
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
                .on_click(cx.listener(move |shell, _, _, cx| shell.update_to(&release, cx))),
            UpdateButton::Downloading { tooltip, percent } => button
                .icon(
                    ProgressCircle::new("update-progress")
                        .color(theme::INFO)
                        .loading(percent.is_none())
                        .value(f32::from(percent.unwrap_or(0))),
                )
                .tooltip(tooltip.clone())
                .accessibility_label(tooltip),
            UpdateButton::Restart { tooltip } => button
                .icon(Icon::new(IconName::RotateCw).text_color(theme::INFO))
                .tooltip(tooltip.clone())
                .accessibility_label(tooltip)
                .on_click(cx.listener(|shell, _, _, cx| shell.restart_to_update(cx))),
        })
    }

    /// The Updates section: the installed build, the last check, and the
    /// newer release it found with its install.
    pub(super) fn updates_controls(&self, cx: &mut Context<Self>) -> AnyElement {
        let updates = self.updates.read(cx).clone();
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
        let available = updates
            .available
            .clone()
            .map(|release| self.available_row(&updates, release, cx));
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
                        "Checks the {} channel when the browser opens and every 6 hours.",
                        installed.channel.label()
                    )),
            )
            .into_any_element()
    }

    /// The newer release: its notes, and Update, its progress or Restart.
    fn available_row(
        &self,
        updates: &Updates,
        release: Release,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let title = format!("{} is available", release.build.label);
        let hint = if updates.target.is_none() {
            "Update opens its release page: this browser does not run from Clast Browser.app."
        } else if release.download.is_none() {
            "It has no Mac app yet; Update opens its release page."
        } else {
            "Update downloads and checks it; Restart installs it and opens the browser again."
        };
        let error = match updates.install() {
            Some(Install::Failed(error)) => Some(format!("Couldn't update: {error}")),
            _ => None,
        };
        let notes = release.clone();
        let action = match updates.install() {
            Some(Install::Downloading(done, total)) => Button::new("update-now")
                .small()
                .primary()
                .loading(true)
                .label(match update::percent(*done, *total) {
                    Some(percent) => format!("Downloading… {percent}%"),
                    None => "Downloading…".to_owned(),
                }),
            Some(Install::Ready(_)) => Button::new("update-now")
                .small()
                .primary()
                .icon(IconName::RotateCw)
                .label("Restart to update")
                .on_click(cx.listener(|shell, _, _, cx| shell.restart_to_update(cx))),
            _ => Button::new("update-now")
                .small()
                .primary()
                .icon(IconName::CircleArrowDown)
                .label("Update")
                .disabled(updates.target.is_none() && !self.can_act())
                .on_click(cx.listener(move |shell, _, _, cx| shell.update_to(&release, cx))),
        };
        let controls = div()
            .flex()
            .gap_2()
            .child(
                Button::new("release-notes")
                    .small()
                    .ghost()
                    .label("Release notes")
                    .disabled(!self.can_act())
                    .on_click(cx.listener(move |shell, _, _, cx| {
                        shell.open_release(&notes, cx);
                    })),
            )
            .child(action);
        setting_row(
            title,
            Some(hint.to_owned()),
            None,
            error,
            controls.into_any_element(),
        )
    }

    /// Opens the Updates section, for native checks.
    #[doc(hidden)]
    pub fn show_updates(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.show_settings(window, cx) {
            self.select_settings_section(Section::Updates, cx);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A window opened again finds the update the closed one downloaded.
    #[gpui::test]
    fn every_window_shares_the_apps_update_state(cx: &mut gpui::TestAppContext) {
        let first = cx.update(app_updates);
        cx.update(|cx| {
            first.update(cx, |updates, _| {
                *updates = Updates::new(Build::installed("0.1.0-alpha.1+633078a"));
            });
        });
        let again = cx.update(app_updates);
        assert_eq!(first.entity_id(), again.entity_id());
        cx.read(|cx| {
            assert_eq!(
                again.read(cx).installed.as_ref().map(|b| b.label.as_str()),
                Some("0.1.0-alpha.1")
            );
        });
    }
}
