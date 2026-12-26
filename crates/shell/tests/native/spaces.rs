//! A project's own space (#21) in the real app, against a real service that
//! kept it from an earlier run: the sessions section lists it, picking its
//! tab hands the space to this app and shows the tab live, an agent the
//! person lets back in finds the same page, and deleting it asks first. Set
//! `CLAST_SHELL_CAPTURE_DIR` to save `space-*.png`.

use std::cell::RefCell;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::time::Duration;

use clast_browser_sdk::{Client, Endpoint, Tab};
use clast_browser_shell::instance::{Claim, Request, claim};
use clast_browser_shell::{EndpointSource, Shell, ShellAssets, run_app};
use gpui::{AppContext as _, AsyncApp, Entity};
use gpui_component::Root;
use objc2::{ClassType as _, MainThreadMarker, rc::Retained, runtime::NSObjectProtocol as _};
use objc2_app_kit::{NSApplication, NSFloatingWindowLevel, NSView, NSWindow};
use objc2_foundation::NSString;
use objc2_web_kit::WKWebView;

#[path = "../support/first_tab.rs"]
mod first_tab;

const PROJECT: &str = "/work/shop";
const SPACE: &str = "w7";
/// Draws an id at load and counts on, so a reload shows.
const PAGE: &str = "data:text/html,<title>Shop admin</title><p id=p></p><script>\
                    const id=Math.random().toString(36).slice(2);let n=0;\
                    setInterval(()=>{p.textContent='load '+id+' tick '+(++n)},50)</script>";

/// The state file as an earlier service left it, with a store of its own.
fn keep_a_space(state_dir: &Path, store: &str) {
    let kept = serde_json::json!({
        "spaces": [{
            "id": 7, "project": PROJECT, "store": store, "created_ms": 1, "asks": true,
            "identity": {
                "color": 1, "glyph": "Sh", "silhouette": 2, "avatar_seed": "00", "recipe": 1,
            },
            "tabs": [[PAGE, "Shop admin"]],
        }],
        "deleted": [],
        "last_id": 7,
    });
    std::fs::write(state_dir.join("spaces.json"), kept.to_string()).unwrap();
}

async fn wait_for<T>(
    cx: &mut AsyncApp,
    label: &str,
    mut check: impl FnMut(&mut AsyncApp) -> Option<T>,
) -> T {
    for _ in 0..2400 {
        if let Some(value) = check(cx) {
            return value;
        }
        cx.background_executor()
            .timer(Duration::from_millis(25))
            .await;
    }
    panic!("timed out waiting for {label}");
}

/// The WebKit page views in `window`.
fn web_views(window: &NSWindow) -> usize {
    fn count(view: &NSView) -> usize {
        let own = usize::from(view.isKindOfClass(WKWebView::class()));
        own + view.subviews().iter().map(|v| count(&v)).sum::<usize>()
    }
    window.contentView().map_or(0, |view| count(&view))
}

async fn capture(cx: &mut AsyncApp, window: &NSWindow, name: &str) {
    let Some(dir) = std::env::var_os("CLAST_SHELL_CAPTURE_DIR") else {
        return;
    };
    cx.background_executor()
        .timer(Duration::from_millis(700))
        .await;
    let path = PathBuf::from(dir).join(format!("{name}.png"));
    let status = std::process::Command::new("screencapture")
        .args(["-x", "-o", "-l", &window.windowNumber().to_string()])
        .arg(&path)
        .status()
        .unwrap();
    assert!(status.success(), "screencapture {name}: {status}");
}

struct Env<'a> {
    shell: Entity<Shell>,
    native: Retained<NSWindow>,
    endpoint: Endpoint,
    runtime: &'a tokio::runtime::Runtime,
}

impl Env<'_> {
    fn act(&self, cx: &mut AsyncApp, act: impl FnOnce(&mut Shell, &mut gpui::Context<Shell>)) {
        cx.update_entity(&self.shell, act);
    }

    /// Picks the space's tab in the section, and waits for its view.
    async fn show(&self, cx: &mut AsyncApp, tab: &Tab, own_views: usize) {
        let banner = wait_for(cx, "the space's tab in the section", |cx| {
            cx.read_entity(&self.shell, |shell, cx| shell.watch_offer(SPACE, tab, cx))
        })
        .await;
        assert!(banner.ends_with("shop · WebKit"), "banner: {banner}");
        self.act(cx, |shell, cx| {
            shell.watch_tab(SPACE.into(), tab.clone(), banner, cx)
        });
        wait_for(cx, "the space's view in the window", |_| {
            // An occluded window does not lay out the page area.
            self.native.orderFrontRegardless();
            (web_views(&self.native) == own_views + 1).then_some(())
        })
        .await;
    }

    /// The toolbar's address, once it contains `part` and its page loaded.
    async fn toolbar(&self, cx: &mut AsyncApp, part: &str) -> String {
        wait_for(cx, &format!("{part} in the toolbar's address"), |cx| {
            cx.read_entity(&self.shell, |shell, cx| {
                let address = shell.address_text(cx).to_string();
                (address.contains(part) && shell.load_state() == Some("Loaded")).then_some(address)
            })
        })
        .await
    }

    /// An agent of the project that asks for its own space.
    fn ask(&self) -> tokio::task::JoinHandle<Client> {
        let socket = self.endpoint.socket.clone();
        self.runtime.spawn(async move {
            let mut pairing = Client::pair(&socket).await.unwrap();
            let window = pairing.list_joinable().await.unwrap().workspaces.remove(0);
            let joined = pairing
                .request_own_space(&window.workspace, "Claude Code", PROJECT)
                .await
                .unwrap();
            assert_eq!(joined.workspace, SPACE, "the space it had");
            Client::connect(&socket, &joined.token).await.unwrap()
        })
    }
}

/// The page's text as the agent reads it: the load id and the tick count.
async fn page(env: &Env<'_>, mut agent: Client, tab: &Tab) -> (Client, String, u64) {
    let tab = tab.clone();
    let read = env.runtime.spawn(async move {
        // A page that just woke has no text until its script ran.
        for _ in 0..400 {
            let text = agent.snapshot(&tab).await.unwrap().content.text;
            if text.contains(" tick ") {
                return (agent, text);
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        let text = agent.snapshot(&tab).await.unwrap().content.text;
        (agent, text)
    });
    let (agent, text) = read.await.unwrap();
    let line = text.lines().find_map(|l| l.split_once("load "));
    let line = line.unwrap_or_else(|| panic!("no load id:\n{text}")).1;
    let (id, ticks) = line.split_once(" tick ").unwrap();
    let ticks = ticks.trim_matches(|c: char| !c.is_ascii_digit());
    (agent, id.to_owned(), ticks.parse().unwrap())
}

/// Where WebKit keeps this test app's store `hex`.
fn store_dir(hex: &str) -> PathBuf {
    let app = std::env::current_exe().unwrap();
    let part = |range: std::ops::Range<usize>| hex[range].to_uppercase();
    let name = [0..8, 8..12, 12..16, 16..20, 20..32].map(part).join("-");
    std::env::home_dir()
        .unwrap()
        .join("Library/WebKit")
        .join(app.file_name().unwrap())
        .join("WebsiteDataStore")
        .join(name)
}

async fn check(
    cx: &mut AsyncApp,
    runtime: &tokio::runtime::Runtime,
    endpoint: Endpoint,
    store: &Path,
) {
    let window = wait_for(cx, "the app's window", |cx| {
        cx.update(|cx| cx.windows().first().copied())
    })
    .await;
    let shell = window
        .downcast::<Root>()
        .unwrap()
        .update(cx, |root, _, _| {
            root.view().clone().downcast::<Shell>().unwrap()
        })
        .unwrap();
    let title = NSString::from_str("Clast Browser");
    let app = NSApplication::sharedApplication(MainThreadMarker::new().unwrap());
    let native = wait_for(cx, "the browser NSWindow", |_| {
        app.windows().iter().find(|w| w.title() == title)
    })
    .await;
    // An occluded GPUI window does not draw. The active app can raise its
    // windows at any time, so stay above normal ones.
    native.setLevel(NSFloatingWindowLevel);
    native.orderFrontRegardless();
    let env = Env {
        shell,
        native,
        endpoint,
        runtime,
    };
    wait_for(cx, "the kept space, settled", |cx| {
        cx.read_entity(&env.shell, |shell, cx| {
            (shell.session_counts(cx).1 == 1).then_some(())
        })
    })
    .await;
    if !cx.read_entity(&env.shell, |shell, _| shell.sessions_open()) {
        env.act(cx, |shell, cx| shell.toggle_sessions(cx));
    }
    // Home has no page; the person's own tab is opened explicitly.
    first_tab::open_first_tab(cx, &env.shell, window.downcast::<Root>().unwrap()).await;
    wait_for(cx, "the person's own tab", |cx| {
        cx.read_entity(&env.shell, |shell, _| shell.frame().active().map(|_| ()))
    })
    .await;
    // The start page lists this Mac's dev servers, which no capture should
    // show.
    let token = cx.read_entity(&env.shell, |shell, _| {
        shell.workspace_token().map(str::to_owned)
    });
    let (socket, token) = (env.endpoint.socket.clone(), token.unwrap());
    let own = env.runtime.spawn(async move {
        let mut own = Client::connect(&socket, &token).await.unwrap();
        let tab = own.list_tabs().await.unwrap().remove(0).tab;
        let page = "data:text/html,<title>My tab</title><h1>The person's own tab</h1>";
        own.navigate(&tab, page).await.unwrap();
    });
    own.await.unwrap();
    wait_for(cx, "the window's own page view", |_| {
        (web_views(&env.native) > 0).then_some(())
    })
    .await;
    let own_views = web_views(&env.native);
    let own_toolbar = env.toolbar(cx, "My").await;
    capture(cx, &env.native, "space-kept").await;

    // No app hosts it yet: picking its tab wakes it here.
    let tab = Tab("t1".into());
    env.show(cx, &tab, own_views).await;
    env.toolbar(cx, "tick").await;
    wait_for(cx, "the space's own store", |_| {
        store.exists().then_some(())
    })
    .await;
    capture(cx, &env.native, "space-shown").await;
    println!("ok a_kept_space_wakes_in_this_app_to_show_its_tab");

    let joining = env.ask();
    wait_for(cx, "the join prompt", |cx| {
        cx.read_entity(&env.shell, |shell, cx| shell.join_request(cx).map(drop))
    })
    .await;
    capture(cx, &env.native, "space-prompt").await;
    env.act(cx, |shell, cx| shell.choose_join_space(false, cx));
    capture(cx, &env.native, "space-prompt-window").await;
    env.act(cx, |shell, cx| shell.choose_join_space(true, cx));
    env.act(cx, |shell, cx| shell.answer_join(true, cx));
    let agent = joining.await.unwrap();
    let (agent, loaded, shown) = page(&env, agent, &tab).await;
    env.act(cx, |shell, cx| shell.stop_watching(cx));
    wait_for(cx, "the view out of the window", |_| {
        (web_views(&env.native) == own_views).then_some(())
    })
    .await;
    env.show(cx, &tab, own_views).await;
    // Hiding and showing can take less than one 50 ms tick: the page gets
    // 1 s to draw the next one.
    let (mut agent, mut again) = (agent, shown);
    for _ in 0..10 {
        let id;
        (agent, id, again) = page(&env, agent, &tab).await;
        assert_eq!(id, loaded, "showing the tab reloaded it");
        if again > shown {
            break;
        }
        cx.background_executor()
            .timer(Duration::from_millis(100))
            .await;
    }
    assert!(again > shown, "the page stopped at tick {shown}");
    println!("ok a_spaces_tab_is_shown_live_with_its_page_state");

    // #234: the toolbar follows the shown page, not the window's own tab.
    let own_on_screen =
        |cx: &mut AsyncApp| cx.read_entity(&env.shell, |shell, _| shell.own_page().is_some());
    let moved = tab.clone();
    let navigated = env.runtime.spawn(async move {
        let page = "data:text/html,<title>Orders</title><h1>Orders</h1>";
        agent.navigate(&moved, page).await.unwrap();
        agent
    });
    let agent = navigated.await.unwrap();
    env.toolbar(cx, "Orders").await;
    assert!(!own_on_screen(cx), "the own tab looks shown");
    capture(cx, &env.native, "space-navigated").await;
    env.act(cx, |shell, cx| shell.stop_watching(cx));
    assert_eq!(env.toolbar(cx, "My").await, own_toolbar);
    assert!(own_on_screen(cx));
    capture(cx, &env.native, "space-stopped").await;
    println!("ok the_toolbar_follows_the_shown_tab_and_gives_the_own_one_back");

    env.act(cx, |shell, cx| shell.end_session(SPACE.into(), cx));
    let asked = cx.read_entity(&env.shell, |shell, cx| {
        shell.deleting_space(cx).map(str::to_owned)
    });
    assert_eq!(asked.as_deref(), Some(SPACE));
    capture(cx, &env.native, "space-delete").await;
    env.act(cx, |shell, cx| shell.delete_space(true, cx));
    capture(cx, &env.native, "space-deleted").await;
    let file = env.endpoint.state_dir.as_ref().unwrap().join("spaces.json");
    wait_for(cx, "the deleted space out of the state file", |_| {
        let kept = std::fs::read_to_string(&file).unwrap();
        (!kept.contains(PROJECT)).then_some(())
    })
    .await;
    drop(agent);
    wait_for(cx, "the app to remove the store", |_| {
        (!store.exists()).then_some(())
    })
    .await;
    println!("ok a_space_is_deleted_after_the_person_confirms");
}

pub(crate) fn run() {
    if !objc2::available!(macos = 14.0) {
        println!("skipped spaces (macOS 14 or later)");
        return;
    }
    let activation_watch = (!crate::native_focus::focus_tests_enabled())
        .then(crate::native_focus::ActivationWatch::start);
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let state = tempfile::tempdir().unwrap();
    // A store of this run only, as the service names them.
    let nanos = std::time::UNIX_EPOCH.elapsed().unwrap().as_nanos();
    let store = format!("{nanos:032x}");
    keep_a_space(state.path(), &store);
    let asks = "[sessions]\nauto_allow_join = \"off\"\n";
    std::fs::write(state.path().join("settings.toml"), asks).unwrap();
    let store = store_dir(&store);
    let (daemon, endpoint) = runtime.block_on(crate::daemon::start_in(
        crate::daemon::build_daemon(),
        state,
    ));
    let Claim::First(instance) =
        claim(&endpoint.socket, Request::Open { activate: false }).unwrap()
    else {
        panic!("another app serves this test's service");
    };
    let launches = {
        let _entered = runtime.enter();
        instance.serve().unwrap()
    };
    let daemon = Rc::new(RefCell::new(Some(daemon)));
    gpui_platform::application()
        .with_assets(ShellAssets)
        .run(move |cx| {
            let service = endpoint.clone();
            let source: EndpointSource = Rc::new(move || Ok(service.clone()));
            let open = Request::Open { activate: false };
            run_app(cx, runtime.handle(), source, open, Some(launches));
            cx.spawn(async move |cx| {
                let result = {
                    let mut test = std::pin::pin!(async {
                        check(cx, &runtime, endpoint, &store).await;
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
                if result.is_err() {
                    std::process::exit(1);
                }
                cx.update(|cx| cx.quit());
            })
            .detach();
        });
}
