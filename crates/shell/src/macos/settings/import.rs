use std::path::{Path, PathBuf};
use std::sync::Arc;

use clast_browser_import::{Browser, BrowserProfiles, KeySource, Profile, discover, logins};
use gpui::{AnyElement, Context, Entity, SharedString, Subscription, Window, div, prelude::*};
use gpui_component::{
    Disableable as _, IndexPath, Sizable as _,
    button::{Button, ButtonVariants as _},
    select::{Select, SelectEvent, SelectItem, SelectState},
};

use super::{CONTROL_WIDTH, SettingsUi, Shell, card, setting_row, theme};
use crate::logins::ImportPlan;
use crate::macos::{Installed, import_keychain::Keychain, profile};
use crate::settings::{Section, import_summary};

#[derive(Default)]
pub(in crate::macos) struct ImportProgress {
    busy: bool,
    result: Option<Result<String, String>>,
}

impl ImportProgress {
    /// The row's hint and error.
    fn shown(&self) -> (Option<String>, Option<String>) {
        match &self.result {
            Some(Ok(summary)) => (Some(summary.clone()), None),
            Some(Err(error)) => (None, Some(error.clone())),
            None => (None, None),
        }
    }
}

#[derive(Clone)]
struct Choice {
    label: SharedString,
    index: usize,
}

impl SelectItem for Choice {
    type Value = usize;

    fn title(&self) -> SharedString {
        self.label.clone()
    }

    fn value(&self) -> &usize {
        &self.index
    }
}

type Picker = Entity<SelectState<Vec<Choice>>>;

pub(super) struct ImportUi {
    sources: Vec<BrowserProfiles>,
    browser: Picker,
    profile: Picker,
    keys: Arc<dyn KeySource + Send + Sync>,
    _browser_change: Subscription,
    _profile_change: Subscription,
}

fn profile_choices(source: &BrowserProfiles) -> Vec<Choice> {
    source
        .profiles
        .iter()
        .enumerate()
        .map(|(index, profile)| {
            let same_name = source
                .profiles
                .iter()
                .any(|other| other.directory != profile.directory && other.name == profile.name);
            let label = if same_name {
                let directory = profile.directory.file_name().unwrap_or_default();
                format!("{} ({})", profile.name, directory.to_string_lossy()).into()
            } else {
                profile.name.clone().into()
            };
            Choice { label, index }
        })
        .collect()
}

impl ImportUi {
    fn selected(&self, cx: &Context<Shell>) -> Option<(Browser, PathBuf)> {
        let source = self.sources.get(*self.browser.read(cx).selected_value()?)?;
        let profile = self.selected_profile(cx)?;
        Some((source.browser, profile.directory.clone()))
    }

    fn selected_profile(&self, cx: &Context<Shell>) -> Option<&Profile> {
        let source = self.sources.get(*self.browser.read(cx).selected_value()?)?;
        source
            .profiles
            .get(*self.profile.read(cx).selected_value()?)
    }

    /// Names the source in a result, which outlives the pickers when
    /// Settings reopens.
    fn source_label(&self, browser: Browser, directory: &Path) -> String {
        let name = self
            .sources
            .iter()
            .flat_map(|source| &source.profiles)
            .find(|profile| profile.directory == directory)
            .map_or_else(String::new, |profile| profile.name.clone());
        format!("{} · {name}", browser.label())
    }
}

impl Shell {
    pub(super) fn prepare_cookie_import(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.settings.as_ref().is_some_and(|ui| ui.import.is_none()) {
            let sources = std::env::home_dir()
                .map(|home| discover(&home.join("Library/Application Support")))
                .unwrap_or_default();
            self.set_cookie_import_sources(sources, Arc::new(Keychain), window, cx);
        }
    }

    fn set_cookie_import_sources(
        &mut self,
        sources: Vec<BrowserProfiles>,
        keys: Arc<dyn KeySource + Send + Sync>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(ui) = &mut self.settings else { return };
        let profiles = sources.first().map(profile_choices).unwrap_or_default();
        let browsers: Vec<_> = sources
            .iter()
            .enumerate()
            .map(|(index, source)| Choice {
                label: source.browser.label().into(),
                index,
            })
            .collect();
        let browser = cx.new(|cx| {
            let selected = (!browsers.is_empty()).then_some(IndexPath::default());
            SelectState::new(browsers, selected, window, cx)
        });
        let profile = cx.new(|cx| {
            let selected = (!profiles.is_empty()).then_some(IndexPath::default());
            SelectState::new(profiles, selected, window, cx)
        });
        let browser_change = cx.subscribe_in(
            &browser,
            window,
            |shell, _, event: &SelectEvent<Vec<Choice>>, window, cx| {
                let SelectEvent::Confirm(index) = event;
                let Some(import) = shell.settings.as_ref().and_then(|ui| ui.import.as_ref()) else {
                    return;
                };
                let choices = index
                    .and_then(|index| import.sources.get(index))
                    .map(profile_choices)
                    .unwrap_or_default();
                let selected = (!choices.is_empty()).then_some(IndexPath::default());
                import.profile.update(cx, |select, cx| {
                    select.set_items(choices, window, cx);
                    select.set_selected_index(selected, window, cx);
                });
                shell.cookie_import.result = None;
                shell.password_import.result = None;
                cx.notify();
            },
        );
        let profile_change =
            cx.subscribe(&profile, |shell, _, _: &SelectEvent<Vec<Choice>>, cx| {
                shell.cookie_import.result = None;
                shell.password_import.result = None;
                cx.notify();
            });
        ui.import = Some(ImportUi {
            sources,
            browser,
            profile,
            keys,
            _browser_change: browser_change,
            _profile_change: profile_change,
        });
    }

    pub(super) fn cookie_import_controls(
        &self,
        ui: &SettingsUi,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let Some(import) = &ui.import else {
            return div().into_any_element();
        };
        if import.sources.is_empty() {
            return card()
                .p(theme::ui(14.))
                .text_color(theme::FG_2)
                .child("No Chrome, Arc, Brave or Edge profiles with cookies or saved passwords were found.")
                .into_any_element();
        }
        let busy = self.cookie_import.busy || self.password_import.busy;
        // Cookies need the profile's persistent store; passwords only Keychain.
        let store = profile::import_store();
        let (mut hint, error) = self.cookie_import.shown();
        if let Err(message) = store {
            hint = Some(message.into());
        }
        let (password_hint, password_error) = self.password_import.shown();
        let selected = import.selected_profile(cx);
        let cookies = store.is_ok() && selected.is_some_and(|profile| profile.cookies);
        let logins = selected.is_some_and(|profile| profile.logins);
        card()
            .child(setting_row(
                "Browser",
                None,
                None,
                None,
                Select::new(&import.browser)
                    .small()
                    .w(theme::ui(CONTROL_WIDTH))
                    .accessibility_label("Browser")
                    .disabled(busy)
                    .into_any_element(),
            ))
            .child(setting_row(
                "Profile",
                None,
                None,
                None,
                Select::new(&import.profile)
                    .small()
                    .w(theme::ui(CONTROL_WIDTH))
                    .accessibility_label("Profile")
                    .disabled(busy)
                    .into_any_element(),
            ))
            .child(setting_row(
                "Cookies",
                hint,
                None,
                error,
                Button::new("import-cookies")
                    .small()
                    .primary()
                    .label(if self.cookie_import.busy {
                        "Importing…"
                    } else {
                        "Import cookies"
                    })
                    .disabled(busy || !cookies)
                    .on_click(cx.listener(|shell, _, _, cx| shell.start_cookie_import(cx)))
                    .into_any_element(),
            ))
            .child(setting_row(
                "Passwords",
                password_hint,
                None,
                password_error,
                Button::new("import-passwords")
                    .small()
                    .primary()
                    .label(if self.password_import.busy {
                        "Importing…"
                    } else {
                        "Import passwords"
                    })
                    .disabled(busy || !logins)
                    .on_click(cx.listener(|shell, _, _, cx| shell.start_password_import(cx)))
                    .into_any_element(),
            ))
            .into_any_element()
    }

    /// Imports the selected profile's saved logins into the login store
    /// (#103).
    fn start_password_import(&mut self, cx: &mut Context<Self>) {
        if self.cookie_import.busy || self.password_import.busy {
            return;
        }
        let Some(import) = self.settings.as_ref().and_then(|ui| ui.import.as_ref()) else {
            return;
        };
        // As the button: only a profile with a saved-login database.
        if !import
            .selected_profile(cx)
            .is_some_and(|profile| profile.logins)
        {
            return;
        }
        let Some((browser, directory)) = import.selected(cx) else {
            return;
        };
        let source = import.source_label(browser, &directory);
        let keys = import.keys.clone();
        let store = self.logins.clone();
        let task = cx.background_spawn(async move {
            let read = logins(browser, &directory, &*keys, None).map_err(|e| e.to_string())?;
            let plan = ImportPlan::new(read.items);
            let count = store.import(&plan.logins);
            Ok::<_, String>(import_summary(
                count.imported,
                Some(count.kept),
                &read.skipped,
                &[
                    (plan.not_web, "not a website"),
                    (plan.duplicates, "duplicate"),
                    (count.refused, "Keychain refused"),
                ],
            ))
        });
        self.password_import = ImportProgress {
            busy: true,
            result: None,
        };
        cx.spawn(async move |shell, cx| {
            let result = task
                .await
                .map(|summary| format!("{source}: {summary}"))
                .map_err(|error| format!("{source}: {error}"));
            let _ = shell.update(cx, |shell, cx| {
                shell.password_import = ImportProgress {
                    busy: false,
                    result: Some(result),
                };
                shell.reload_passwords();
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    /// Starts the selected import. Also used by the native shell check.
    #[doc(hidden)]
    pub fn start_cookie_import(&mut self, cx: &mut Context<Self>) {
        if self.cookie_import.busy {
            return;
        }
        let Ok(store) = profile::import_store() else {
            return;
        };
        let Some(import) = self.settings.as_ref().and_then(|ui| ui.import.as_ref()) else {
            return;
        };
        let Some((browser, directory)) = import.selected(cx) else {
            return;
        };
        let source = import.source_label(browser, &directory);
        let runtime = &cx.global::<Installed>().0;
        let task = runtime.spawn(profile::import_cookies(
            store,
            browser,
            directory,
            import.keys.clone(),
            None,
        ));
        self.cookie_import = ImportProgress {
            busy: true,
            result: None,
        };
        cx.spawn(async move |shell, cx| {
            let result = task
                .await
                .unwrap_or_else(|_| Err("Cookie import stopped.".into()));
            let result = result
                .map(|summary| format!("{source}: {summary}"))
                .map_err(|error| format!("{source}: {error}"));
            let _ = shell.update(cx, |shell, cx| {
                shell.cookie_import = ImportProgress {
                    busy: false,
                    result: Some(result),
                };
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    /// Opens Import with a synthetic profile and key source in native checks.
    #[doc(hidden)]
    pub fn show_cookie_import_fixture(
        &mut self,
        support: &Path,
        keys: Arc<dyn KeySource + Send + Sync>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.show_settings(window, cx);
        self.set_cookie_import_sources(discover(support), keys, window, cx);
        self.select_settings_section(Section::Import, cx);
    }

    /// Reports the result displayed by Settings, for native checks.
    #[doc(hidden)]
    pub fn cookie_import_result(&self) -> Option<&Result<String, String>> {
        self.cookie_import.result.as_ref()
    }
}

#[cfg(test)]
mod tests {
    use std::time::{SystemTime, UNIX_EPOCH};

    use gpui::TestAppContext;
    use rusqlite::Connection;
    use tokio::sync::mpsc;

    use super::*;
    use crate::logins::{Login, Site};
    use crate::macos::passwords::marked::Marked;

    struct FixtureKey;

    impl KeySource for FixtureKey {
        fn password(&self, browser: Browser) -> Result<Vec<u8>, String> {
            assert_eq!(browser, Browser::Chrome);
            Ok(b"fixture-safe-storage-password".to_vec())
        }
    }

    /// A Chrome profile with one website login, one app login and one
    /// never-saved site.
    fn chrome_logins(support: &Path) -> Connection {
        let chrome = support.join("Google/Chrome");
        std::fs::create_dir_all(chrome.join("Default")).unwrap();
        std::fs::write(
            chrome.join("Local State"),
            r#"{"profile":{"info_cache":{"Default":{"name":"Personal"}}}}"#,
        )
        .unwrap();
        let db = Connection::open(chrome.join("Default/Login Data")).unwrap();
        // v10 fixture passwords under FixtureKey: `chrome-ada`.
        db.execute_batch(
            "CREATE TABLE logins(origin_url VARCHAR NOT NULL, action_url VARCHAR,
               username_element VARCHAR, username_value VARCHAR, password_element VARCHAR,
               password_value BLOB, signon_realm VARCHAR NOT NULL, date_created INTEGER NOT NULL,
               blacklisted_by_user INTEGER NOT NULL, date_password_modified INTEGER NOT NULL DEFAULT 0);
             INSERT INTO logins VALUES
               ('https://shop.clast.test/login', '', 'u', 'ada', 'p',
                x'763130528b472cabea7a542dce92e47d940342', 'https://shop.clast.test/',
                13300000000000000, 0, 13300000000000000),
               ('android://hash@com.clast.app/', '', 'u', 'ada', 'p',
                x'763130528b472cabea7a542dce92e47d940342', 'android://hash@com.clast.app/',
                13300000000000000, 0, 0),
               ('https://never.clast.test/', '', 'u', '', 'p', x'', 'https://never.clast.test/',
                13300000000000000, 1, 0);",
        )
        .unwrap();
        db
    }

    /// #103: Settings imports the profile's saved logins into the Keychain
    /// store. A login edited here after the source's last change survives a
    /// re-import; a later change in the source replaces it.
    #[gpui::test]
    fn password_import_keeps_a_newer_local_edit_and_takes_a_newer_source(cx: &mut TestAppContext) {
        cx.update(gpui_component::init);
        let support = tempfile::tempdir().unwrap();
        let db = chrome_logins(support.path());
        let marked = Marked::new("import");
        let store = &marked.0;
        let state = tempfile::tempdir().unwrap();
        let preferences = Some(state.path().to_owned());
        let window = cx.add_window(move |window, cx| {
            let (actions, _) = mpsc::channel(8);
            let (_, updates) = mpsc::channel(1);
            Shell::new(window, cx, actions, updates, preferences)
        });
        window
            .update(cx, |shell, window, cx| {
                shell.logins = store.clone();
                shell.show_cookie_import_fixture(support.path(), Arc::new(FixtureKey), window, cx);
            })
            .unwrap();
        let import = |cx: &mut TestAppContext| {
            window
                .update(cx, |shell, _, cx| shell.start_password_import(cx))
                .unwrap();
            cx.run_until_parked();
            window
                .update(cx, |shell, _, _| shell.password_import.result.clone())
                .unwrap()
                .expect("the import finished")
                .unwrap()
        };
        let summary = |imported, kept| {
            format!(
                "Google Chrome · Personal: Imported {imported}. Kept {kept}. \
                 Skipped 2 (1 never saved, 1 not a website)."
            )
        };
        let ada = Login {
            site: Site::parse("https://shop.clast.test").unwrap(),
            username: "ada".into(),
        };

        assert_eq!(import(cx), summary(1, 0));
        assert_eq!(store.list().unwrap(), vec![ada.clone()]);
        assert_eq!(store.password(&ada).unwrap(), "chrome-ada");

        // Edited here after the source's last change (2022): kept.
        store.change(&ada, "ada", Some("edited-here")).unwrap();
        assert_eq!(import(cx), summary(0, 1));
        assert_eq!(store.password(&ada).unwrap(), "edited-here");

        // Changed in the source after that edit: replaced.
        let later = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_secs()
            + 3600;
        db.execute(
            "UPDATE logins SET date_password_modified = ?1,
               password_value = x'76313071dd060df1a8f18d81e5e93550b7cc8e8c4ab66fb466d3973cc69f222211729d'
             WHERE origin_url = 'https://shop.clast.test/login'",
            [((later + 11_644_473_600) * 1_000_000) as i64],
        )
        .unwrap();
        assert_eq!(import(cx), summary(1, 0));
        assert_eq!(store.password(&ada).unwrap(), "chrome-ada-newer");
        assert_eq!(store.list().unwrap().len(), 1);
        marked.close();
    }
}
