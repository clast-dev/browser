//! The shell app started with `--background`: it runs from the menu bar,
//! takes a later launch's request, and returns to the menu bar when its last
//! window closes.

use std::cell::{Cell, RefCell};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::time::Duration;

use clast_browser_sdk::{Client, Endpoint, ErrorCode, Tab};
use clast_browser_shell::instance::{Claim, Request, claim};
use clast_browser_shell::{EndpointSource, Shell, ShellAssets, open_settings, run_app};
use gpui::{AnyWindowHandle, AsyncApp};
use gpui_component::Root;
use objc2::MainThreadMarker;
use objc2_app_kit::{NSApplication, NSApplicationActivationPolicy, NSWorkspace};
use objc2_foundation::NSString;

fn policy() -> NSApplicationActivationPolicy {
    NSApplication::sharedApplication(MainThreadMarker::new().unwrap()).activationPolicy()
}

fn frontmost_pid() -> Option<i32> {
    NSWorkspace::sharedWorkspace()
        .frontmostApplication()
        .map(|app| app.processIdentifier())
}

async fn delay(cx: &mut AsyncApp, time: Duration) {
    cx.background_executor().timer(time).await;
}

async fn wait_for<T>(
    cx: &mut AsyncApp,
    label: &str,
    mut check: impl FnMut(&mut AsyncApp) -> Option<T>,
) -> T {
    let deadline = std::time::Instant::now() + Duration::from_secs(20);
    loop {
        if let Some(value) = check(cx) {
            return value;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "timed out waiting for {label}"
        );
        delay(cx, Duration::from_millis(20)).await;
    }
}

fn first_window(cx: &mut AsyncApp) -> Option<AnyWindowHandle> {
    cx.update(|cx| cx.windows().first().copied())
}

/// Launches the shell again, as a second `clast-browser-shell` would.
async fn launch_again(runtime: &tokio::runtime::Handle, dir: &Path, request: Request) {
    let dir = dir.to_path_buf();
    let claimed = runtime
        .spawn_blocking(move || claim(&dir, request))
        .await
        .unwrap()
        .unwrap();
    assert!(
        matches!(claimed, Claim::Handed),
        "a later launch hands its request over"
    );
}

/// #94: the app holds the service's profile host role, which a second
/// `attach_profile` finds taken. Waits for the app's own registration, which
/// follows its start.
async fn profile_host_is_registered(runtime: &tokio::runtime::Handle, endpoint: &Endpoint) {
    if !objc2::available!(macos = 14.0) {
        return;
    }
    let endpoint = endpoint.clone();
    runtime
        .spawn(async move {
            tokio::time::timeout(Duration::from_secs(20), async move {
                loop {
                    match endpoint.attach_profile().await {
                        // Nobody held it yet; give it back for the app to take.
                        Ok(host) => drop(host),
                        Err(error) if error.code() == Some(ErrorCode::HostTaken) => return,
                        Err(error) => panic!("attach_profile: {error}"),
                    }
                    tokio::time::sleep(Duration::from_millis(100)).await;
                }
            })
            .await
        })
        .await
        .unwrap()
        .expect("the app registers as the profile host with no window open");
}

async fn first_agent_tab_keeps_keyboard_focus(
    cx: &mut AsyncApp,
    runtime: &tokio::runtime::Handle,
    endpoint: &Endpoint,
    window: AnyWindowHandle,
) {
    let window = window.downcast::<Root>().unwrap();
    let app = NSApplication::sharedApplication(MainThreadMarker::new().unwrap());
    let title = NSString::from_str("Clast Browser");
    let native = app
        .windows()
        .to_vec()
        .into_iter()
        .find(|window| window.title() == title)
        .expect("the browser NSWindow");
    let join = || {
        let socket = endpoint.socket.clone();
        runtime.spawn(async move {
            let mut pairing = Client::pair(&socket).await.unwrap();
            let workspace = tokio::time::timeout(Duration::from_secs(10), async {
                loop {
                    if let Some(workspace) = pairing
                        .list_joinable()
                        .await
                        .unwrap()
                        .workspaces
                        .into_iter()
                        .next()
                    {
                        break workspace;
                    }
                    tokio::time::sleep(Duration::from_millis(25)).await;
                }
            })
            .await
            .expect("the new shell window is joinable");
            pairing
                .request_join(&workspace.workspace, "Example MCP agent")
                .await
                .unwrap()
        })
    };
    // A profile window always asks (#105); the person allows each join.
    let allow = async |cx: &mut AsyncApp| {
        wait_for(cx, "the join prompt", |cx| {
            window
                .update(cx, |root, _, cx| {
                    let shell = root.view().clone().downcast::<Shell>().unwrap();
                    shell.update(cx, |shell, cx| {
                        shell.join_request().map(|_| shell.answer_join(true, cx))
                    })
                })
                .unwrap()
        })
        .await;
    };
    let joining = join();
    allow(cx).await;
    let grant = joining.await.unwrap();
    let frontmost = frontmost_pid();
    assert!(frontmost.is_some_and(|pid| pid != std::process::id() as i32));
    let key = app.keyWindow();
    native.orderOut(None);
    assert!(!native.isVisible());
    assert!(
        native.isOnActiveSpace(),
        "the test window must be on the active Space"
    );

    let open = |token: &str| {
        let socket = endpoint.socket.clone();
        let token = token.to_owned();
        runtime.spawn(async move {
            Client::connect(&socket, &token)
                .await
                .unwrap()
                .open_tab(None)
                .await
                .unwrap()
        })
    };
    let active_and_listed = |cx: &mut AsyncApp, tab: &Tab| {
        window
            .update(cx, |root, _, cx| {
                let shell = root.view().clone().downcast::<Shell>().unwrap();
                let frame = shell.read(cx).frame();
                let listed = frame.tabs().iter().any(|item| &item.tab == tab);
                (listed, frame.active().is_some_and(|item| &item.tab == tab))
            })
            .unwrap()
    };

    let first = open(&grant.token).await.unwrap();
    wait_for(cx, "the first agent tab to be visible and selected", |cx| {
        (native.isVisible() && active_and_listed(cx, &first) == (true, true)).then_some(())
    })
    .await;
    assert_eq!(frontmost_pid(), frontmost, "the frontmost app is unchanged");
    assert_eq!(app.keyWindow(), key, "the shell's key window is unchanged");
    assert!(
        !native.isKeyWindow(),
        "the reordered browser window is non-key"
    );

    native.orderOut(None);
    let second = open(&grant.token).await.unwrap();
    wait_for(cx, "the later tab to be listed", |cx| {
        active_and_listed(cx, &second).0.then_some(())
    })
    .await;
    // Let the shell consume the paired event too, which may follow TabOpened.
    delay(cx, Duration::from_millis(300)).await;
    assert!(
        !native.isVisible(),
        "a reconnect under the grant does not re-show the window"
    );
    assert_eq!(active_and_listed(cx, &first), (true, true));
    assert_eq!(frontmost_pid(), frontmost);
    assert_eq!(app.keyWindow(), key);
    println!("ok first approved agent tab is selected and shown non-key; later tab stays hidden");

    let joining = join();
    allow(cx).await;
    let other_grant = joining.await.unwrap();
    native.orderFrontRegardless();
    native.miniaturize(None);
    wait_for(cx, "the browser window to minimize", |_| {
        native.isMiniaturized().then_some(())
    })
    .await;
    let other_tab = open(&other_grant.token).await.unwrap();
    wait_for(
        cx,
        "a different grant to restore and select its first tab",
        |cx| {
            (native.isVisible()
                && !native.isMiniaturized()
                && active_and_listed(cx, &other_tab) == (true, true))
                .then_some(())
        },
    )
    .await;
    assert_eq!(frontmost_pid(), frontmost);
    assert_eq!(app.keyWindow(), key);
    assert!(!native.isKeyWindow());
    println!("ok a different grant restores the minimized window without taking focus");
}

async fn background_app_lives_in_the_menu_bar(
    cx: &mut AsyncApp,
    runtime: &tokio::runtime::Handle,
    dir: &Path,
    frontmost: Option<i32>,
    endpoint: &Endpoint,
) {
    delay(cx, Duration::from_millis(500)).await;
    assert!(first_window(cx).is_none(), "--background opens no window");
    assert_eq!(
        policy(),
        NSApplicationActivationPolicy::Accessory,
        "--background shows no Dock icon"
    );
    assert_eq!(frontmost_pid(), frontmost, "the frontmost app is unchanged");
    profile_host_is_registered(runtime, endpoint).await;

    launch_again(runtime, dir, Request::Background).await;
    delay(cx, Duration::from_millis(300)).await;
    assert!(
        first_window(cx).is_none(),
        "a second background launch adds no window"
    );

    launch_again(runtime, dir, Request::Open { activate: false }).await;
    let window = wait_for(cx, "the handed-over window", first_window).await;
    assert_eq!(policy(), NSApplicationActivationPolicy::Regular);
    // Let the window connect before it closes.
    delay(cx, Duration::from_secs(2)).await;

    window
        .update(cx, |_, window, _| window.remove_window())
        .unwrap();
    wait_for(cx, "the last window to close", |cx| {
        first_window(cx).is_none().then_some(())
    })
    .await;
    delay(cx, Duration::from_millis(500)).await;
    assert_eq!(
        policy(),
        NSApplicationActivationPolicy::Accessory,
        "closing the last window returns the app to the menu bar"
    );

    launch_again(runtime, dir, Request::Open { activate: false }).await;
    let window = wait_for(cx, "a window opened from the menu bar", first_window).await;
    assert_eq!(frontmost_pid(), frontmost, "the frontmost app is unchanged");

    first_agent_tab_keeps_keyboard_focus(cx, runtime, endpoint, window).await;

    // Settings… shows the settings view in the open window, and choosing
    // it again keeps the view open rather than closing it.
    delay(cx, Duration::from_secs(1)).await;
    for _ in 0..2 {
        assert!(
            cx.update(|cx| open_settings(cx, false)),
            "Settings… shows the settings view"
        );
        assert_eq!(first_window(cx), Some(window), "and opens no other window");
    }
    window
        .update(cx, |_, window, _| window.remove_window())
        .unwrap();
    wait_for(cx, "the last window to close", |cx| {
        first_window(cx).is_none().then_some(())
    })
    .await;

    // From the menu bar alone, Settings… opens a window on the view.
    assert!(
        cx.update(|cx| open_settings(cx, false)),
        "Settings… with no window opens one on the settings view"
    );
    assert!(first_window(cx).is_some());
    assert_eq!(policy(), NSApplicationActivationPolicy::Regular);
    assert_eq!(frontmost_pid(), frontmost, "the frontmost app is unchanged");
    profile_host_is_registered(runtime, endpoint).await;
}

pub(crate) fn run() {
    let activation_watch = (!crate::native_focus::focus_tests_enabled())
        .then(crate::native_focus::ActivationWatch::start);
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let (daemon, endpoint) = runtime.block_on(crate::daemon::start());
    let launches_dir = tempfile::tempdir().unwrap();
    // Stands for the service socket the shell's launches are keyed on.
    let dir: PathBuf = launches_dir.path().join("browser.sock");
    let Claim::First(instance) = claim(&dir, Request::Background).unwrap() else {
        panic!("the first launch runs the shell");
    };
    let launches = {
        let _entered = runtime.enter();
        instance.serve().unwrap()
    };
    let frontmost = frontmost_pid();
    let daemon = Rc::new(RefCell::new(Some(daemon)));
    let finished = Rc::new(Cell::new(false));
    gpui_platform::application()
        .with_assets(ShellAssets)
        .with_windowing(gpui::WindowingRequest::Headless)
        .run(move |cx| {
            // AppKit ends the process when the app quits, so an app that
            // quits early would otherwise pass.
            let (quit_daemon, quit_finished) = (daemon.clone(), finished.clone());
            cx.on_app_quit(move |_| {
                if !quit_finished.get() {
                    drop(quit_daemon.take());
                    eprintln!("the app quit before the test finished");
                    std::process::exit(1);
                }
                async {}
            })
            .detach();
            let probe = endpoint.clone();
            let source: EndpointSource = Rc::new(move || Ok(endpoint.clone()));
            run_app(
                cx,
                runtime.handle(),
                source,
                Request::Background,
                Some(launches),
            );
            // Registered after the app's own, so it runs after it.
            cx.on_app_quit(|_| {
                if policy() != NSApplicationActivationPolicy::Accessory {
                    eprintln!("the app quit with a Dock icon, which macOS may keep");
                    std::process::exit(1);
                }
                println!("ok SIGTERM quits the app without a Dock icon");
                async {}
            })
            .detach();
            cx.spawn(async move |cx| {
                let result = {
                    let mut test = std::pin::pin!(async {
                        background_app_lives_in_the_menu_bar(
                            cx,
                            runtime.handle(),
                            &dir,
                            frontmost,
                            &probe,
                        )
                        .await;
                        if let Some(watch) = &activation_watch {
                            watch.assert_inactive();
                        }
                    });
                    std::future::poll_fn(|cx| {
                        catch_unwind(AssertUnwindSafe(|| test.as_mut().poll(cx))).map_or_else(
                            |panic| std::task::Poll::Ready(Err(panic)),
                            |poll| poll.map(Ok),
                        )
                    })
                    .await
                };
                drop(daemon.take());
                drop(launches_dir);
                if result.is_err() {
                    std::process::exit(1);
                }
                finished.set(true);
                // The last window is still open, so the app is regular here.
                assert_eq!(policy(), NSApplicationActivationPolicy::Regular);
                // The app's SIGTERM listener runs on this runtime, so it has
                // to outlive this task. A thread also ends a test whose main
                // thread is stuck, which would keep the window lock.
                std::thread::spawn(move || {
                    let _runtime = runtime;
                    std::thread::sleep(Duration::from_secs(30));
                    eprintln!("the app did not quit within 30 s of SIGTERM");
                    std::process::exit(1);
                });
                std::process::Command::new("kill")
                    .arg(std::process::id().to_string())
                    .status()
                    .unwrap();
            })
            .detach();
        });
}
