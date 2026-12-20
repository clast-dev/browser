//! The Passwords section (#102): the saved logins in Keychain, each shown
//! after macOS confirms the person, edited or deleted in place.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};

use gpui::{AnyElement, Context, Entity, Window, div, prelude::*};
use gpui_component::{
    Disableable as _, Sizable as _,
    button::{Button, ButtonVariants as _},
    input::{Input, InputState},
};

use super::{CONTROL_WIDTH, SettingsUi, Shell, card, problem, theme};
use crate::logins::{Login, PasswordsView, Site};
use crate::macos::passwords::{Authenticate, LoginStore, system_authenticate};
use crate::settings::Section;

pub(super) struct PasswordsUi {
    store: LoginStore,
    authenticate: Authenticate,
    logins: Result<Vec<Login>, String>,
    /// The sites the app never offers to save a password for (#149).
    never: Result<Vec<Site>, String>,
    /// Passwords macOS let the person see. Leaving the section or closing
    /// Settings forgets them.
    shown: HashMap<Login, String>,
    /// The request waiting for macOS to confirm the person, and its login.
    /// A reply counts only for the request it answers, so a late one from a
    /// section that was left never shows a password.
    asking: Option<(u64, Login)>,
    editing: Option<Editing>,
    /// The login whose Delete was clicked once and waits for the second.
    deleting: Option<Login>,
    error: Option<String>,
}

struct Editing {
    login: Login,
    username: Entity<InputState>,
    password: Entity<InputState>,
}

impl PasswordsUi {
    fn new(store: LoginStore, authenticate: Authenticate) -> PasswordsUi {
        PasswordsUi {
            logins: store.list(),
            never: store.never_sites(),
            store,
            authenticate,
            shown: HashMap::new(),
            asking: None,
            editing: None,
            deleting: None,
            error: None,
        }
    }

    /// Lists the logins again after a change, or shows why it failed.
    fn changed(&mut self, result: Result<(), String>) {
        match result {
            Ok(()) => {
                self.error = None;
                self.logins = self.store.list();
                self.never = self.store.never_sites();
            }
            Err(error) => self.error = Some(error),
        }
    }
}

impl Shell {
    fn passwords(&mut self) -> Option<&mut PasswordsUi> {
        self.settings.as_mut()?.passwords.as_mut()
    }

    /// Lists the logins again after an import added some.
    pub(super) fn reload_passwords(&mut self) {
        if let Some(ui) = self.passwords() {
            ui.changed(Ok(()));
        }
    }

    pub(super) fn prepare_passwords(&mut self) {
        if let Some(ui) = &mut self.settings
            && ui.passwords.is_none()
        {
            ui.passwords = Some(PasswordsUi::new(self.logins.clone(), system_authenticate()));
        }
    }

    pub(super) fn passwords_controls(&self, ui: &SettingsUi, cx: &mut Context<Self>) -> AnyElement {
        let Some(passwords) = &ui.passwords else {
            return div().into_any_element();
        };
        let logins = match &passwords.logins {
            Ok(logins) => logins,
            Err(error) => return problem(error.clone()),
        };
        let list = if logins.is_empty() {
            card()
                .p(theme::ui(14.))
                .text_color(theme::FG_2)
                .child("No saved logins.")
        } else {
            card().children(
                logins
                    .iter()
                    .enumerate()
                    .map(|(index, login)| self.saved_login_row(passwords, index, login, cx)),
            )
        };
        div()
            .flex()
            .flex_col()
            .gap_2()
            .children(passwords.error.clone().map(problem))
            .child(list)
            .children(self.never_saved(passwords, cx))
            .into_any_element()
    }

    /// The sites the app never offers to save on, each with Remove; nothing
    /// while there are none.
    fn never_saved(&self, passwords: &PasswordsUi, cx: &mut Context<Self>) -> Option<AnyElement> {
        let sites = match &passwords.never {
            Ok(sites) if sites.is_empty() => return None,
            Ok(sites) => sites,
            Err(error) => return Some(problem(error.clone())),
        };
        let rows = sites.iter().enumerate().map(|(index, site)| {
            let remove = {
                let site = site.clone();
                Button::new(("allow-saving", index))
                    .small()
                    .ghost()
                    .label("Remove")
                    .on_click(cx.listener(move |shell, _, _, cx| shell.allow_saving(&site, cx)))
            };
            div()
                .flex()
                .items_center()
                .gap_4()
                .px(theme::ui(14.))
                .py(theme::ui(10.))
                .border_b_1()
                .border_color(theme::LINE)
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .text_color(theme::FG)
                        .child(site.to_string()),
                )
                .child(remove)
        });
        Some(
            div()
                .flex()
                .flex_col()
                .gap_2()
                .pt_4()
                .child(div().text_color(theme::FG).child("Never saved"))
                .child(
                    div()
                        .text_size(theme::ui(theme::TEXT_XS))
                        .text_color(theme::FG_2)
                        .child("The browser does not offer to save passwords on these sites."),
                )
                .child(card().children(rows))
                .into_any_element(),
        )
    }

    /// Lets the browser offer to save passwords on `site` again. Also used
    /// by the native checks.
    #[doc(hidden)]
    pub fn allow_saving(&mut self, site: &Site, cx: &mut Context<Self>) {
        let Some(passwords) = self.passwords() else {
            return;
        };
        let result = passwords.store.allow_saving(site);
        passwords.changed(result);
        cx.notify();
    }

    fn saved_login_row(
        &self,
        passwords: &PasswordsUi,
        index: usize,
        login: &Login,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        if let Some(editing) = passwords.editing.as_ref().filter(|e| &e.login == login) {
            return edit_row(index, editing, cx);
        }
        let shown = passwords.shown.get(login);
        let asking = passwords.asking.is_some();
        let deleting = passwords.deleting.as_ref() == Some(login);
        let show = {
            let login = login.clone();
            Button::new(("show-login", index))
                .small()
                .ghost()
                .label(if shown.is_some() { "Hide" } else { "Show" })
                .disabled(asking)
                .on_click(cx.listener(move |shell, _, _, cx| shell.show_password(&login, cx)))
        };
        let edit = {
            let login = login.clone();
            Button::new(("edit-login", index))
                .small()
                .ghost()
                .label("Edit")
                .on_click(
                    cx.listener(move |shell, _, window, cx| shell.edit_login(&login, window, cx)),
                )
        };
        let delete = {
            let login = login.clone();
            Button::new(("delete-login", index))
                .small()
                .danger()
                .label(if deleting { "Confirm delete" } else { "Delete" })
                .on_click(cx.listener(move |shell, _, _, cx| shell.delete_login(&login, cx)))
        };
        div()
            .flex()
            .items_center()
            .gap_4()
            .px(theme::ui(14.))
            .py(theme::ui(10.))
            .border_b_1()
            .border_color(theme::LINE)
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .flex()
                    .flex_col()
                    .gap(theme::ui(2.))
                    .child(div().text_color(theme::FG).child(login.site.to_string()))
                    .child(
                        div()
                            .text_size(theme::ui(theme::TEXT_XS))
                            .text_color(theme::FG_2)
                            .child(login.username.clone()),
                    )
                    .children(shown.map(|password| {
                        div()
                            .text_size(theme::ui(theme::TEXT_SM))
                            .text_color(theme::FG)
                            .child(password.clone())
                    })),
            )
            .child(
                div()
                    .flex_shrink_0()
                    .flex()
                    .gap_1()
                    .child(show)
                    .child(edit)
                    .child(delete),
            )
            .into_any_element()
    }

    /// Shows `login`'s password once macOS confirms the person, or hides a
    /// shown one. Also used by the native checks.
    #[doc(hidden)]
    pub fn show_password(&mut self, login: &Login, cx: &mut Context<Self>) {
        let Some(passwords) = self.passwords() else {
            return;
        };
        if passwords.shown.remove(login).is_some() {
            cx.notify();
            return;
        }
        if passwords.asking.is_some() {
            return;
        }
        static REQUESTS: AtomicU64 = AtomicU64::new(0);
        let request = REQUESTS.fetch_add(1, Ordering::Relaxed);
        passwords.asking = Some((request, login.clone()));
        passwords.error = None;
        let answer = (passwords.authenticate)("show a saved password");
        cx.spawn(async move |shell, cx| {
            let confirmed = answer.await.unwrap_or(false);
            let _ = shell.update(cx, |shell, cx| {
                let Some(passwords) = shell.passwords() else {
                    return;
                };
                let Some((_, login)) = passwords.asking.take_if(|(asked, _)| *asked == request)
                else {
                    return;
                };
                if !confirmed {
                    passwords.error = Some("macOS did not confirm it's you.".into());
                } else {
                    match passwords.store.password(&login) {
                        Ok(password) => {
                            passwords.shown.insert(login, password);
                        }
                        Err(error) => passwords.error = Some(error),
                    }
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    /// Opens `login`'s row for editing. Also used by the native checks.
    #[doc(hidden)]
    pub fn edit_login(&mut self, login: &Login, window: &mut Window, cx: &mut Context<Self>) {
        let username = cx.new(|cx| {
            let mut input = InputState::new(window, cx).placeholder("Username");
            input.set_value(login.username.clone(), window, cx);
            input
        });
        let password = cx.new(|cx| {
            InputState::new(window, cx)
                .masked(true)
                .placeholder("New password (blank keeps it)")
        });
        let Some(passwords) = self.passwords() else {
            return;
        };
        passwords.deleting = None;
        passwords.editing = Some(Editing {
            login: login.clone(),
            username,
            password,
        });
        cx.notify();
    }

    /// Types into the open edit row, for native checks.
    #[doc(hidden)]
    pub fn fill_login_edit(
        &mut self,
        username: &str,
        password: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(editing) = self.passwords().and_then(|p| p.editing.as_ref()) else {
            return;
        };
        let (user, pass) = (editing.username.clone(), editing.password.clone());
        user.update(cx, |input, cx| {
            input.set_value(username.to_owned(), window, cx)
        });
        pass.update(cx, |input, cx| {
            input.set_value(password.to_owned(), window, cx)
        });
    }

    /// Saves the open edit row. Also used by the native checks.
    #[doc(hidden)]
    pub fn save_login_edit(&mut self, cx: &mut Context<Self>) {
        let Some(editing) = self.passwords().and_then(|p| p.editing.as_ref()) else {
            return;
        };
        // Kept as typed: a site may count spaces around a username.
        let username = editing.username.read(cx).value().to_string();
        let password = editing.password.read(cx).value().to_string();
        let login = editing.login.clone();
        let Some(passwords) = self.passwords() else {
            return;
        };
        if username.trim().is_empty() {
            passwords.error = Some("Enter a username.".into());
            cx.notify();
            return;
        }
        let password = (!password.is_empty()).then_some(password);
        let result = passwords
            .store
            .change(&login, &username, password.as_deref());
        if result.is_ok() {
            passwords.editing = None;
            passwords.shown.remove(&login);
        }
        passwords.changed(result);
        cx.notify();
    }

    fn cancel_login_edit(&mut self, cx: &mut Context<Self>) {
        if let Some(passwords) = self.passwords() {
            passwords.editing = None;
            passwords.error = None;
            cx.notify();
        }
    }

    /// Deletes `login` on the second click. Also used by the native checks.
    #[doc(hidden)]
    pub fn delete_login(&mut self, login: &Login, cx: &mut Context<Self>) {
        let Some(passwords) = self.passwords() else {
            return;
        };
        if passwords.deleting.as_ref() != Some(login) {
            passwords.deleting = Some(login.clone());
            cx.notify();
            return;
        }
        passwords.deleting = None;
        passwords.shown.remove(login);
        let result = passwords.store.delete(login);
        passwords.changed(result);
        cx.notify();
    }

    /// Opens Passwords over `store`, confirming the person with
    /// `authenticate`, in native checks.
    #[doc(hidden)]
    pub fn show_passwords_fixture(
        &mut self,
        store: LoginStore,
        authenticate: Authenticate,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.show_settings(window, cx);
        self.select_settings_section(Section::Passwords, cx);
        if let Some(ui) = &mut self.settings {
            ui.passwords = Some(PasswordsUi::new(store, authenticate));
        }
    }

    /// The listed logins, the shown passwords and the section's error, for
    /// native checks.
    #[doc(hidden)]
    pub fn passwords_view(&self) -> Option<PasswordsView> {
        let passwords = self.settings.as_ref()?.passwords.as_ref()?;
        Some(PasswordsView {
            logins: passwords.logins.clone().unwrap_or_default(),
            shown: passwords.shown.clone(),
            never: passwords.never.clone().unwrap_or_default(),
            error: passwords.error.clone(),
        })
    }
}

fn edit_row(index: usize, editing: &Editing, cx: &mut Context<Shell>) -> AnyElement {
    let field = |input: &Entity<InputState>| {
        Input::new(input)
            .small()
            .w(theme::ui(CONTROL_WIDTH))
            .bg(theme::BG)
            .border_color(theme::LINE)
            .rounded(theme::RADIUS_SM)
    };
    div()
        .flex()
        .flex_col()
        .gap_2()
        .px(theme::ui(14.))
        .py(theme::ui(10.))
        .border_b_1()
        .border_color(theme::LINE)
        .child(
            div()
                .text_color(theme::FG)
                .child(editing.login.site.to_string()),
        )
        .child(
            div()
                .flex()
                .items_center()
                .gap_2()
                .child(field(&editing.username))
                .child(field(&editing.password).mask_toggle())
                .child(
                    Button::new(("save-login", index))
                        .small()
                        .primary()
                        .label("Save")
                        .on_click(cx.listener(|shell, _, _, cx| shell.save_login_edit(cx))),
                )
                .child(
                    Button::new(("cancel-login", index))
                        .small()
                        .ghost()
                        .label("Cancel")
                        .on_click(cx.listener(|shell, _, _, cx| shell.cancel_login_edit(cx))),
                ),
        )
        .into_any_element()
}

/// #102, #149: the section over a marked Keychain store, with the person's
/// confirmation answered by the test.
#[cfg(test)]
mod tests {
    use std::sync::atomic::AtomicBool;
    use std::sync::{Arc, Mutex};

    use gpui::{TestAppContext, WindowHandle};
    use tokio::sync::{mpsc, oneshot};

    use super::*;
    use crate::macos::passwords::marked::{Marked, login};

    fn view(cx: &mut TestAppContext, window: WindowHandle<Shell>) -> Option<PasswordsView> {
        window
            .update(cx, |shell, _, _| shell.passwords_view())
            .unwrap()
    }

    fn open(
        cx: &mut TestAppContext,
        window: WindowHandle<Shell>,
        store: &LoginStore,
        authenticate: Authenticate,
    ) {
        window
            .update(cx, |shell, window, cx| {
                shell.show_passwords_fixture(store.clone(), authenticate, window, cx);
            })
            .unwrap();
    }

    fn act(
        cx: &mut TestAppContext,
        window: WindowHandle<Shell>,
        act: impl FnOnce(&mut Shell, &mut Window, &mut Context<Shell>),
    ) {
        window.update(cx, act).unwrap();
        cx.run_until_parked();
    }

    #[gpui::test]
    fn passwords_show_after_confirmation_and_change_only_their_login(cx: &mut TestAppContext) {
        cx.update(gpui_component::init);
        let marked = Marked::new("settings");
        let store = &marked.0;
        let first = login("https://shop.clast.test/", "ada");
        let second = login("https://shop.clast.test/", "grace");
        let shop = Site::parse("https://shop.clast.test/").unwrap();
        store.save(&first, "first-secret").unwrap();
        store.save(&second, "second-secret").unwrap();
        store.never_save(&shop).unwrap();
        let state = tempfile::tempdir().unwrap();
        let preferences = Some(state.path().to_owned());
        let window = cx.add_window(move |window, cx| {
            let (actions, _) = mpsc::channel(8);
            let (_, updates) = mpsc::channel(1);
            Shell::new(window, cx, actions, updates, preferences)
        });
        // The section never reads the person's own logins. Only the shell's
        // store: what agents' fills read is the whole process's.
        act(cx, window, |shell, _, _| shell.logins = store.clone());

        let allow = Arc::new(AtomicBool::new(false));
        let asked = Arc::new(Mutex::new(Vec::new()));
        let authenticate: Authenticate = {
            let (allow, asked) = (allow.clone(), asked.clone());
            Arc::new(move |reason: &str| {
                asked.lock().unwrap().push(reason.to_owned());
                let (tx, rx) = oneshot::channel();
                let _ = tx.send(allow.load(Ordering::SeqCst));
                rx
            })
        };
        open(cx, window, store, authenticate);
        assert_eq!(
            view(cx, window).unwrap().logins,
            vec![first.clone(), second.clone()],
            "the section lists the saved logins"
        );

        // Refused: nothing shows.
        act(cx, window, |shell, _, cx| shell.show_password(&first, cx));
        assert_eq!(
            *asked.lock().unwrap(),
            ["show a saved password"],
            "Show asks macOS first"
        );
        let refused = view(cx, window).unwrap();
        assert!(
            refused
                .error
                .as_deref()
                .is_some_and(|e| e.contains("did not confirm")),
            "{:?}",
            refused.error
        );
        assert!(refused.shown.is_empty());

        // Confirmed: exactly that password shows; a second click hides it.
        allow.store(true, Ordering::SeqCst);
        act(cx, window, |shell, _, cx| shell.show_password(&first, cx));
        let confirmed = view(cx, window).unwrap();
        assert_eq!(
            confirmed.shown,
            HashMap::from([(first.clone(), "first-secret".to_owned())])
        );
        assert_eq!(confirmed.error, None);
        act(cx, window, |shell, _, cx| shell.show_password(&first, cx));
        assert!(view(cx, window).unwrap().shown.is_empty());

        // Leaving the section forgets a shown password, and returning does
        // not bring it back.
        act(cx, window, |shell, _, cx| shell.show_password(&first, cx));
        assert!(view(cx, window).unwrap().shown.contains_key(&first));
        act(cx, window, |shell, _, cx| {
            shell.select_settings_section(Section::Search, cx);
        });
        assert!(view(cx, window).is_none());
        act(cx, window, |shell, _, cx| {
            shell.select_settings_section(Section::Passwords, cx);
        });
        assert!(view(cx, window).unwrap().shown.is_empty());

        // A reply to a request from before leaving shows nothing; only the
        // current request's reply does.
        let pending: Arc<Mutex<Vec<oneshot::Sender<bool>>>> = Arc::default();
        let held: Authenticate = {
            let pending = pending.clone();
            Arc::new(move |_: &str| {
                let (tx, rx) = oneshot::channel();
                pending.lock().unwrap().push(tx);
                rx
            })
        };
        open(cx, window, store, held.clone());
        act(cx, window, |shell, _, cx| shell.show_password(&first, cx));
        open(cx, window, store, held);
        assert!(
            view(cx, window).unwrap().shown.is_empty(),
            "returning forgets it"
        );
        act(cx, window, |shell, _, cx| shell.show_password(&first, cx));
        let (stale, current) = {
            let mut pending = pending.lock().unwrap();
            assert_eq!(pending.len(), 2);
            let current = pending.pop().unwrap();
            (pending.pop().unwrap(), current)
        };
        stale.send(true).unwrap();
        cx.run_until_parked();
        assert!(
            view(cx, window).unwrap().shown.is_empty(),
            "a stale reply shows nothing"
        );
        current.send(true).unwrap();
        cx.run_until_parked();
        assert_eq!(
            view(cx, window)
                .unwrap()
                .shown
                .get(&first)
                .map(String::as_str),
            Some("first-secret")
        );
        act(cx, window, |shell, _, cx| shell.show_password(&first, cx));

        // Edit: a new username keeps the password when the field stays blank.
        let renamed = login("https://shop.clast.test/", "lovelace");
        act(cx, window, |shell, window, cx| {
            shell.edit_login(&first, window, cx);
            shell.fill_login_edit("lovelace", "", window, cx);
            shell.save_login_edit(cx);
        });
        assert_eq!(
            view(cx, window).unwrap().logins,
            vec![second.clone(), renamed.clone()]
        );
        assert_eq!(store.list().unwrap(), vec![second.clone(), renamed.clone()]);
        assert_eq!(store.password(&renamed).unwrap(), "first-secret");
        assert_eq!(store.password(&second).unwrap(), "second-secret");

        // Edit: a typed password replaces it.
        act(cx, window, |shell, window, cx| {
            shell.edit_login(&renamed, window, cx);
            shell.fill_login_edit("lovelace", "edited-secret", window, cx);
            shell.save_login_edit(cx);
        });
        assert_eq!(store.password(&renamed).unwrap(), "edited-secret");
        assert_eq!(store.password(&second).unwrap(), "second-secret");

        // Delete takes a second click and removes only that login.
        act(cx, window, |shell, _, cx| shell.delete_login(&second, cx));
        assert_eq!(
            view(cx, window).unwrap().logins.len(),
            2,
            "the first click only asks"
        );
        assert_eq!(store.password(&second).unwrap(), "second-secret");
        act(cx, window, |shell, _, cx| shell.delete_login(&second, cx));
        assert_eq!(view(cx, window).unwrap().logins, vec![renamed.clone()]);
        assert!(store.password(&second).is_err());
        assert_eq!(store.password(&renamed).unwrap(), "edited-secret");

        // A username with spaces around it stays exact when only the password
        // changes.
        let padded = login("https://shop.clast.test/", " pad ");
        store.save(&padded, "padded-secret").unwrap();
        open(cx, window, store, Arc::new(|_: &str| oneshot::channel().1));
        act(cx, window, |shell, window, cx| {
            shell.edit_login(&padded, window, cx);
            shell.fill_login_edit(" pad ", "padded-edited", window, cx);
            shell.save_login_edit(cx);
        });
        assert_eq!(view(cx, window).unwrap().error, None);
        assert_eq!(store.password(&padded).unwrap(), "padded-edited");
        assert_eq!(store.list().unwrap(), vec![padded.clone(), renamed.clone()]);

        // The never-saved site lists apart from the logins, opened as the
        // section's button does; Remove lets the browser offer to save there
        // again.
        act(cx, window, |shell, _, cx| {
            shell.select_settings_section(Section::Search, cx);
            shell.select_settings_section(Section::Passwords, cx);
        });
        assert_eq!(view(cx, window).unwrap().never, vec![shop.clone()]);
        act(cx, window, |shell, _, cx| shell.allow_saving(&shop, cx));
        let allowed = view(cx, window).unwrap();
        assert_eq!(allowed.never, Vec::new());
        assert_eq!(allowed.error, None);
        assert!(!store.never_saves(&shop).unwrap());
        assert_eq!(store.list().unwrap(), vec![padded, renamed]);
        assert_eq!(
            crate::macos::passwords::filled_from(),
            None,
            "agents' fills still read the shell's own store"
        );
        marked.close();
    }
}
