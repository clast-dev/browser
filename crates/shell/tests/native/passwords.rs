//! #102: saved logins round-trip through the login Keychain, and the
//! Passwords section shows a password only after macOS confirms the person,
//! then edits and deletes logins in place.
//!
//! The checks use items with their own description, so they never list or
//! change the person's saved logins, and delete them all at the end.

use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use clast_browser_shell::logins::{Login, PasswordsView, Site};
use clast_browser_shell::settings::Section;
use clast_browser_shell::{Authenticate, LoginStore, Shell, open_shell};
use gpui::{AppContext as _, AsyncApp, Entity, WindowHandle};
use gpui_component::Root;
use objc2_app_kit::NSView;
use raw_window_handle::{HasWindowHandle as _, RawWindowHandle};
use tokio::sync::oneshot;

async fn wait_for<T>(
    cx: &mut AsyncApp,
    label: &str,
    mut check: impl FnMut(&mut AsyncApp) -> Option<T>,
) -> T {
    for _ in 0..800 {
        if let Some(result) = check(cx) {
            return result;
        }
        cx.background_executor()
            .timer(Duration::from_millis(25))
            .await;
    }
    panic!("timed out waiting for {label}");
}

/// Saves the window to `$CLAST_SHELL_CAPTURE_DIR/<name>.png` for PR evidence.
async fn capture(cx: &mut AsyncApp, window: WindowHandle<Root>, name: &str) {
    let Some(dir) = std::env::var_os("CLAST_SHELL_CAPTURE_DIR") else {
        return;
    };
    cx.background_executor()
        .timer(Duration::from_millis(500))
        .await;
    let number = window
        .update(cx, |_, window, _| {
            let RawWindowHandle::AppKit(handle) = window.window_handle().unwrap().as_raw() else {
                panic!("the native harness needs an AppKit window");
            };
            // SAFETY: GPUI keeps its AppKit view alive while the window is open.
            let view = unsafe { handle.ns_view.cast::<NSView>().as_ref() };
            view.window().unwrap().windowNumber()
        })
        .unwrap();
    let path = std::path::PathBuf::from(dir).join(format!("{name}.png"));
    let status = std::process::Command::new("screencapture")
        .args(["-x", "-o", "-l", &number.to_string()])
        .arg(&path)
        .status()
        .unwrap();
    assert!(status.success(), "screencapture {name}: {status}");
}

fn login(address: &str, username: &str) -> Login {
    Login {
        site: Site::parse(address).unwrap(),
        username: username.into(),
    }
}

/// Save, list, read, change and delete against the real Keychain.
fn store_round_trip(store: &LoginStore, other: &LoginStore) {
    let first = login("https://shop.clast.test/login", "ada");
    let second = login("https://shop.clast.test/", "grace");
    let local = login("http://localhost:5173/", "dev");
    store.save(&first, "first-secret").unwrap();
    store.save(&second, "second-secret").unwrap();
    store.save(&local, "local-secret").unwrap();
    assert_eq!(
        store.list().unwrap(),
        vec![local.clone(), first.clone(), second.clone()],
        "list is sorted by site, then username"
    );
    assert_eq!(store.password(&first).unwrap(), "first-secret");
    assert_eq!(store.password(&local).unwrap(), "local-secret");

    // Saving again replaces the password, never adds a second item.
    store.save(&first, "newer-secret").unwrap();
    assert_eq!(store.list().unwrap().len(), 3);
    assert_eq!(store.password(&first).unwrap(), "newer-secret");

    // Renaming onto an existing username is refused and changes nothing.
    let refused = store.change(&first, "grace", None).unwrap_err();
    assert!(refused.contains("already exists"), "{refused}");
    assert_eq!(store.password(&second).unwrap(), "second-secret");

    store.delete(&local).unwrap();
    assert_eq!(store.list().unwrap(), vec![first.clone(), second.clone()]);
    assert!(store.password(&local).is_err());

    // Another store lists none of these items, and the same site and
    // username in it is a separate item.
    assert_eq!(other.list().unwrap(), Vec::new());
    other.save(&first, "other-secret").unwrap();
    store.change(&first, "ada", Some("newer-secret")).unwrap();
    assert_eq!(other.password(&first).unwrap(), "other-secret");
    other.delete(&first).unwrap();
    assert_eq!(store.password(&first).unwrap(), "newer-secret");
    assert_eq!(other.list().unwrap(), Vec::new());
}

/// #149: never-saved sites round-trip apart from the logins.
fn never_round_trip(store: &LoginStore, other: &LoginStore) {
    let shop = Site::parse("https://shop.clast.test/login").unwrap();
    let local = Site::parse("http://localhost:5173/").unwrap();
    assert_eq!(store.never_sites().unwrap(), Vec::new());
    assert!(!store.never_saves(&shop).unwrap());
    store.never_save(&shop).unwrap();
    store.never_save(&local).unwrap();
    // Choosing it twice keeps one item.
    store.never_save(&shop).unwrap();
    assert_eq!(
        store.never_sites().unwrap(),
        vec![local.clone(), shop.clone()]
    );
    assert!(store.never_saves(&shop).unwrap());
    assert!(!other.never_saves(&shop).unwrap(), "another store's list");
    assert_eq!(
        store.list().unwrap().len(),
        2,
        "never-saved sites are not logins"
    );
    store.allow_saving(&local).unwrap();
    assert_eq!(store.never_sites().unwrap(), vec![shop]);
    assert!(!store.never_saves(&local).unwrap());
}

fn unique() -> String {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    format!("clast-browser check {} {nanos}", std::process::id())
}

fn view(cx: &mut AsyncApp, shell: &Entity<Shell>) -> PasswordsView {
    cx.read_entity(shell, |shell, _| shell.passwords_view())
        .expect("the Passwords section is open")
}

fn open_passwords(
    cx: &mut AsyncApp,
    window: WindowHandle<Root>,
    shell: &Entity<Shell>,
    store: &LoginStore,
    authenticate: Authenticate,
) {
    let store = store.clone();
    window
        .update(cx, |_, window, cx| {
            shell.update(cx, |shell, cx| {
                shell.show_passwords_fixture(store, authenticate, window, cx)
            })
        })
        .unwrap();
}

async fn settings_flow(
    cx: &mut AsyncApp,
    window: WindowHandle<Root>,
    shell: &Entity<Shell>,
    store: &LoginStore,
) {
    let allow = Arc::new(AtomicBool::new(false));
    let asked = Arc::new(AtomicBool::new(false));
    let authenticate: Authenticate = {
        let (allow, asked) = (allow.clone(), asked.clone());
        Arc::new(move |_reason: &str| {
            asked.store(true, Ordering::SeqCst);
            let (tx, rx) = oneshot::channel();
            let _ = tx.send(allow.load(Ordering::SeqCst));
            rx
        })
    };
    open_passwords(cx, window, shell, store, authenticate);
    let first = login("https://shop.clast.test/", "ada");
    let second = login("https://shop.clast.test/", "grace");
    assert_eq!(view(cx, shell).logins, vec![first.clone(), second.clone()]);

    // Refused: nothing shows.
    shell.update(cx, |shell, cx| shell.show_password(&first, cx));
    let error = wait_for(cx, "the refusal", |cx| view(cx, shell).error).await;
    assert!(asked.load(Ordering::SeqCst), "Show asks macOS first");
    assert!(error.contains("did not confirm"), "{error}");
    assert!(view(cx, shell).shown.is_empty());

    // Confirmed: the password shows; a second click hides it.
    allow.store(true, Ordering::SeqCst);
    shell.update(cx, |shell, cx| shell.show_password(&first, cx));
    let shown = wait_for(cx, "the shown password", |cx| {
        view(cx, shell).shown.get(&first).cloned()
    })
    .await;
    assert_eq!(shown, "newer-secret");
    assert_eq!(view(cx, shell).error, None);
    capture(cx, window, "passwords-shown").await;
    shell.update(cx, |shell, cx| shell.show_password(&first, cx));
    assert!(view(cx, shell).shown.is_empty());

    // Leaving the section forgets a shown password.
    shell.update(cx, |shell, cx| shell.show_password(&first, cx));
    wait_for(cx, "the shown password", |cx| {
        view(cx, shell).shown.contains_key(&first).then_some(())
    })
    .await;
    shell.update(cx, |shell, cx| {
        shell.select_settings_section(Section::Search, cx)
    });
    assert!(
        cx.read_entity(shell, |shell, _| shell.passwords_view())
            .is_none()
    );

    // A reply to a request from before leaving shows nothing; only the
    // current request's reply does.
    let pending: Arc<Mutex<Vec<oneshot::Sender<bool>>>> = Arc::default();
    let held: Authenticate = {
        let pending = pending.clone();
        Arc::new(move |_reason: &str| {
            let (tx, rx) = oneshot::channel();
            pending.lock().unwrap().push(tx);
            rx
        })
    };
    open_passwords(cx, window, shell, store, held.clone());
    shell.update(cx, |shell, cx| shell.show_password(&first, cx));
    open_passwords(cx, window, shell, store, held);
    assert!(view(cx, shell).shown.is_empty(), "returning forgets it");
    shell.update(cx, |shell, cx| shell.show_password(&first, cx));
    let (stale, current) = {
        let mut pending = pending.lock().unwrap();
        assert_eq!(pending.len(), 2);
        let current = pending.pop().unwrap();
        (pending.pop().unwrap(), current)
    };
    stale.send(true).unwrap();
    cx.background_executor()
        .timer(Duration::from_millis(200))
        .await;
    assert!(
        view(cx, shell).shown.is_empty(),
        "a stale reply shows nothing"
    );
    current.send(true).unwrap();
    let shown = wait_for(cx, "the current reply", |cx| {
        view(cx, shell).shown.get(&first).cloned()
    })
    .await;
    assert_eq!(shown, "newer-secret");
    shell.update(cx, |shell, cx| shell.show_password(&first, cx));

    // Edit: a new username keeps the password when the field stays blank.
    let renamed = login("https://shop.clast.test/", "lovelace");
    window
        .update(cx, |_, window, cx| {
            shell.update(cx, |shell, cx| {
                shell.edit_login(&first, window, cx);
                shell.fill_login_edit("lovelace", "", window, cx);
                shell.save_login_edit(cx);
            })
        })
        .unwrap();
    assert_eq!(
        view(cx, shell).logins,
        vec![second.clone(), renamed.clone()]
    );
    assert_eq!(store.password(&renamed).unwrap(), "newer-secret");

    // Edit: a typed password replaces it.
    window
        .update(cx, |_, window, cx| {
            shell.update(cx, |shell, cx| {
                shell.edit_login(&renamed, window, cx);
                shell.fill_login_edit("lovelace", "edited-secret", window, cx);
            })
        })
        .unwrap();
    capture(cx, window, "passwords-edit").await;
    shell.update(cx, |shell, cx| shell.save_login_edit(cx));
    assert_eq!(store.password(&renamed).unwrap(), "edited-secret");

    // Delete takes a second click.
    shell.update(cx, |shell, cx| shell.delete_login(&second, cx));
    assert_eq!(view(cx, shell).logins.len(), 2, "the first click only asks");
    capture(cx, window, "passwords-delete").await;
    shell.update(cx, |shell, cx| shell.delete_login(&second, cx));
    assert_eq!(view(cx, shell).logins, vec![renamed.clone()]);
    assert!(store.password(&second).is_err());

    // A username with spaces around it stays exact when only the password
    // changes.
    let padded = login("https://shop.clast.test/", " pad ");
    store.save(&padded, "padded-secret").unwrap();
    open_passwords(
        cx,
        window,
        shell,
        store,
        Arc::new(|_: &str| oneshot::channel().1),
    );
    window
        .update(cx, |_, window, cx| {
            shell.update(cx, |shell, cx| {
                shell.edit_login(&padded, window, cx);
                shell.fill_login_edit(" pad ", "padded-edited", window, cx);
                shell.save_login_edit(cx);
            })
        })
        .unwrap();
    assert_eq!(view(cx, shell).error, None);
    assert_eq!(store.password(&padded).unwrap(), "padded-edited");

    // The never-saved site lists apart from the logins; Remove lets the
    // browser offer to save there again.
    let shop = Site::parse("https://shop.clast.test/").unwrap();
    // Opened as the section's button does, over the shell's own store.
    shell.update(cx, |shell, cx| {
        shell.use_login_store(store.clone());
        shell.select_settings_section(Section::Search, cx);
        shell.select_settings_section(Section::Passwords, cx);
    });
    assert_eq!(view(cx, shell).never, vec![shop.clone()]);
    capture(cx, window, "passwords-never-saved").await;
    shell.update(cx, |shell, cx| shell.allow_saving(&shop, cx));
    assert_eq!(view(cx, shell).never, Vec::new());
    assert_eq!(view(cx, shell).error, None);
    assert!(!store.never_saves(&shop).unwrap());
}

fn clear(store: &LoginStore) {
    for login in store.list().unwrap_or_default() {
        let _ = store.delete(&login);
    }
    for site in store.never_sites().unwrap_or_default() {
        let _ = store.allow_saving(&site);
    }
}

pub(crate) fn run() {
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let (daemon, endpoint) = runtime.block_on(crate::daemon::start());
    let name = unique();
    let store = LoginStore::marked(&name);
    let other = LoginStore::marked(&format!("{name} other"));
    gpui_platform::application()
        .with_assets(clast_browser_shell::ShellAssets)
        .run(move |cx| {
            let window = open_shell(cx, runtime.handle(), Ok(endpoint.clone()), false);
            let shell: Entity<Shell> = window
                .update(cx, |root, _, _| {
                    root.view().clone().downcast().ok().unwrap()
                })
                .unwrap();
            cx.spawn(async move |cx| {
                // The shell's tasks run on it for as long as the check does.
                let _runtime = runtime;
                let result = {
                    let mut test = std::pin::pin!(async {
                        // The Settings view needs the service's state directory.
                        // An occluded GPUI window does not draw.
                        window
                            .update(cx, |_, window, _| {
                                let RawWindowHandle::AppKit(handle) =
                                    window.window_handle().unwrap().as_raw()
                                else {
                                    panic!("the native harness needs an AppKit window");
                                };
                                // SAFETY: GPUI keeps its AppKit view alive while the window is open.
                                let view = unsafe { handle.ns_view.cast::<NSView>().as_ref() };
                                view.window().unwrap().orderFrontRegardless();
                            })
                            .unwrap();
                        wait_for(cx, "the launch tab", |cx| {
                            cx.read_entity(&shell, |shell, _| shell.frame().tabs().len() == 1)
                                .then_some(())
                        })
                        .await;
                        wait_for(cx, "Settings", |cx| {
                            window
                                .update(cx, |_, window, cx| {
                                    shell.update(cx, |shell, cx| shell.show_settings(window, cx))
                                })
                                .ok()
                                .filter(|&open| open)
                        })
                        .await;
                        store_round_trip(&store, &other);
                        never_round_trip(&store, &other);
                        settings_flow(cx, window, &shell, &store).await;
                    });
                    std::future::poll_fn(|cx| {
                        catch_unwind(AssertUnwindSafe(|| test.as_mut().poll(cx))).map_or_else(
                            |panic| std::task::Poll::Ready(Err(panic)),
                            |poll| poll.map(Ok),
                        )
                    })
                    .await
                };
                clear(&store);
                clear(&other);
                assert_eq!(
                    store.list().unwrap(),
                    Vec::new(),
                    "no item outlives the check"
                );
                assert_eq!(store.never_sites().unwrap(), Vec::new());
                drop(daemon);
                if result.is_err() {
                    std::process::exit(1);
                }
                eprintln!("passwords: ok");
                cx.update(|cx| cx.quit());
            })
            .detach();
        });
}
