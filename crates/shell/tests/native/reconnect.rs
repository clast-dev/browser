//! A window outlives its browser service (#1062). Set
//! `CLAST_SHELL_CAPTURE_DIR` for captures of it without one and with the next.

use std::panic::{AssertUnwindSafe, catch_unwind};
use std::time::Duration;

use clast_browser_sdk::{Client, Endpoint, WorkspaceEngine};
use clast_browser_shell::{Shell, open_shell};
use gpui::{AppContext as _, AsyncApp, Entity, WindowHandle};
use gpui_component::Root;
use objc2::rc::Retained;
use objc2_app_kit::{NSFloatingWindowLevel, NSView, NSWindow};
use raw_window_handle::{HasWindowHandle, RawWindowHandle};

use crate::daemon::{Daemon, build_daemon, start_in};

#[path = "../support/first_tab.rs"]
mod first_tab;

async fn wait_for<T>(
    cx: &mut AsyncApp,
    shell: &Entity<Shell>,
    label: &str,
    mut check: impl FnMut(&Shell, &gpui::App) -> Option<T>,
) -> T {
    // The window waits longer after each try.
    for _ in 0..1200 {
        if let Some(result) = cx.read_entity(shell, &mut check) {
            return result;
        }
        cx.background_executor()
            .timer(Duration::from_millis(25))
            .await;
    }
    panic!("timed out waiting for {label}");
}

fn native_window(cx: &mut AsyncApp, window: WindowHandle<Root>) -> Retained<NSWindow> {
    window
        .update(cx, |_, window, _| {
            let RawWindowHandle::AppKit(handle) = window.window_handle().unwrap().as_raw() else {
                panic!("the native test needs an AppKit window");
            };
            // SAFETY: GPUI owns this main-thread AppKit view.
            let view = unsafe { handle.ns_view.cast::<NSView>().as_ref() };
            view.window().unwrap()
        })
        .unwrap()
}

async fn capture(cx: &mut AsyncApp, window: WindowHandle<Root>, name: &str) {
    let Some(dir) = std::env::var_os("CLAST_SHELL_CAPTURE_DIR") else {
        return;
    };
    cx.background_executor()
        .timer(Duration::from_millis(500))
        .await;
    let number = native_window(cx, window).windowNumber();
    let status = std::process::Command::new("/usr/sbin/screencapture")
        .args(["-x", "-o", "-l", &number.to_string()])
        .arg(std::path::Path::new(&dir).join(format!("{name}.png")))
        .status()
        .unwrap();
    assert!(status.success(), "screencapture: {status}");
}

async fn check(
    cx: &mut AsyncApp,
    window: WindowHandle<Root>,
    shell: Entity<Shell>,
    runtime: &tokio::runtime::Runtime,
    mut daemon: Daemon,
    endpoint: Endpoint,
) {
    // The inactive test window keeps drawing.
    let native = native_window(cx, window);
    native.setLevel(NSFloatingWindowLevel);
    native.orderFrontRegardless();
    let tabs = |shell: &Shell, _: &gpui::App| {
        let tabs = shell.frame().tabs().len();
        shell
            .workspace_token()
            .map(|token| (token.to_owned(), tabs))
    };
    let with_a_tab = |shell: &Shell, cx: &gpui::App| tabs(shell, cx).filter(|(_, tabs)| *tabs == 1);
    first_tab::open_first_tab(cx, &shell, window).await;
    let (first, _) = wait_for(cx, &shell, "the first tab", with_a_tab).await;

    daemon.0.kill().unwrap();
    daemon.0.wait().unwrap();
    wait_for(cx, &shell, "the end of the connection", |shell, _| {
        shell.workspace_token().is_none().then_some(())
    })
    .await;
    capture(cx, window, "service-away").await;
    // The window's own tries fail meanwhile: it finds no service to start.
    cx.background_executor().timer(Duration::from_secs(2)).await;
    assert_eq!(cx.read_entity(&shell, tabs), None);
    capture(cx, window, "service-not-found").await;

    // The next service has the same state directory, as an agent's command
    // starts it, and a session of an agent.
    let state = std::mem::replace(&mut daemon.1, tempfile::tempdir().unwrap());
    let (_daemon, _) = runtime
        .spawn(start_in(build_daemon(), state))
        .await
        .unwrap();
    let agent = endpoint.clone();
    let _agent = runtime
        .spawn(async move {
            let engine = Some(WorkspaceEngine::Hosted);
            let token = agent.workspace_token_on(engine).await.unwrap();
            Client::connect(&agent.socket, &token).await.unwrap()
        })
        .await
        .unwrap();
    let (second, _) = wait_for(cx, &shell, "the tab in a new workspace", with_a_tab).await;
    assert_ne!(first, second);
    wait_for(cx, &shell, "the new service's sessions", |shell, cx| {
        (shell.session_counts(cx).0 >= 1).then_some(())
    })
    .await;
    first_tab::open_first_tab(cx, &shell, window).await;
    wait_for(cx, &shell, "another tab", |shell, cx| {
        tabs(shell, cx).filter(|(_, tabs)| *tabs == 2)
    })
    .await;
    capture(cx, window, "service-back").await;
    println!("ok a_window_connects_to_the_next_service");
}

pub(crate) fn run() {
    // Built now: Cargo is on the `PATH` that goes.
    build_daemon();
    // A window without a service starts the first `clast-browser` there, which
    // is not this build's.
    // SAFETY: no other thread runs yet.
    unsafe { std::env::set_var("PATH", "/usr/bin:/bin") };
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let (daemon, endpoint) = runtime.block_on(crate::daemon::start());
    gpui_platform::application()
        .with_assets(clast_browser_shell::ShellAssets)
        .run(move |cx| {
            let window = open_shell(cx, runtime.handle(), Ok(endpoint.clone()), false);
            let shell = window
                .update(cx, |root, _, _| {
                    root.view().clone().downcast().ok().unwrap()
                })
                .unwrap();
            cx.spawn(async move |cx| {
                let result = {
                    let test = check(cx, window, shell, &runtime, daemon, endpoint);
                    let mut test = std::pin::pin!(test);
                    std::future::poll_fn(|cx| {
                        catch_unwind(AssertUnwindSafe(|| test.as_mut().poll(cx))).map_or_else(
                            |panic| std::task::Poll::Ready(Err(panic)),
                            |poll| poll.map(Ok),
                        )
                    })
                    .await
                };
                if result.is_err() {
                    std::process::exit(1);
                }
                cx.update(|cx| cx.quit());
            })
            .detach();
        });
}
