use std::cell::Cell;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use block2::RcBlock;
use clast_browser_sdk::{Client, Event, Notice, Tab};
use clast_browser_shell::{Shell, open_shell_with_idle_timeout};
use gpui::{AppContext as _, AsyncApp, Entity, WindowHandle};
use gpui_component::Root;
use objc2::MainThreadMarker;
use objc2::rc::Retained;
use objc2_app_kit::{
    NSApplication, NSEvent, NSEventModifierFlags, NSEventType, NSFloatingWindowLevel, NSImageView,
    NSView,
};
use objc2_foundation::NSPoint;
use objc2_web_kit::{WKMediaPlaybackState, WKWebView};
use raw_window_handle::{HasWindowHandle, RawWindowHandle};
use tokio::io::{AsyncBufReadExt as _, AsyncWriteExt as _, BufReader};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{Notify, oneshot};

struct App<'a> {
    window: WindowHandle<Root>,
    shell: Entity<Shell>,
    runtime: &'a tokio::runtime::Runtime,
}

impl App<'_> {
    fn chrome(&self, cx: &mut AsyncApp) -> Retained<NSView> {
        self.window
            .update(cx, |_, window, _| {
                let RawWindowHandle::AppKit(handle) = window.window_handle().unwrap().as_raw()
                else {
                    panic!("the native test needs an AppKit window");
                };
                // SAFETY: GPUI owns this main-thread AppKit view.
                Retained::from(unsafe { handle.ns_view.cast::<NSView>().as_ref() })
            })
            .unwrap()
    }

    fn asleep(&self, cx: &mut AsyncApp, tab: &Tab) -> bool {
        cx.read_entity(&self.shell, |shell, _| shell.tab_is_asleep(tab))
    }
}

fn descendant<T: objc2::Message + objc2::DowncastTarget>(view: &NSView) -> Option<Retained<T>> {
    view.subviews().to_vec().into_iter().find_map(|view| {
        if view.isHidden() {
            return None;
        }
        match view.downcast::<T>() {
            Ok(found) => Some(found),
            Err(view) => descendant(&view),
        }
    })
}

/// The vertical center of the sidebar's tab row at `index`.
fn tab_row(index: u32) -> f64 {
    87. + 32. * f64::from(index)
}

fn click(view: &NSView, x: f64, y: f64) {
    let app = NSApplication::sharedApplication(MainThreadMarker::new().unwrap());
    let window = view.window().unwrap();
    let y = if view.isFlipped() {
        y
    } else {
        view.bounds().size.height - y
    };
    let point = view.convertPoint_toView(NSPoint::new(x, y), None);
    for kind in [NSEventType::LeftMouseDown, NSEventType::LeftMouseUp] {
        let event = NSEvent::mouseEventWithType_location_modifierFlags_timestamp_windowNumber_context_eventNumber_clickCount_pressure(
            kind, point, NSEventModifierFlags::empty(), 0., window.windowNumber(), None, 1, 1, 1.,
        )
        .unwrap();
        match (view.downcast_ref::<WKWebView>().is_some(), kind) {
            (true, NSEventType::LeftMouseDown) => view.mouseDown(&event),
            (true, _) => view.mouseUp(&event),
            (false, _) => app.sendEvent(&event),
        }
    }
}

async fn wait_for<T>(
    cx: &mut AsyncApp,
    label: &str,
    timeout: Duration,
    mut check: impl FnMut(&mut AsyncApp) -> Option<T>,
) -> T {
    let deadline = std::time::Instant::now() + timeout;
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

async fn delay(cx: &mut AsyncApp, time: Duration) {
    cx.background_executor().timer(time).await;
}

async fn media_state(page: &WKWebView) -> WKMediaPlaybackState {
    let (send, receive) = oneshot::channel();
    let send = Cell::new(Some(send));
    let callback = RcBlock::new(move |state| {
        if let Some(send) = send.take() {
            let _ = send.send(state);
        }
    });
    // SAFETY: This test uses the main AppKit thread and the callback owns its reply.
    unsafe { page.requestMediaPlaybackStateWithCompletionHandler(&callback) };
    receive.await.unwrap()
}

#[derive(Default)]
struct HoldReload {
    hold: AtomicBool,
    requested: Notify,
    release: Notify,
}

async fn fixtures() -> (u16, Arc<HoldReload>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let hold = Arc::new(HoldReload::default());
    let state = hold.clone();
    tokio::spawn(async move {
        while let Ok((socket, _)) = listener.accept().await {
            tokio::spawn(serve(socket, state.clone()));
        }
    });
    (port, hold)
}

fn fixture_host(port: u16) -> String {
    // This IPv4-mapped address reaches the loopback-only fixture without DNS
    // or LAN access and is distinct from the literal localhost exemptions.
    format!("[::ffff:7f00:1]:{port}")
}

async fn serve(mut socket: TcpStream, state: Arc<HoldReload>) {
    let mut reader = BufReader::new(&mut socket);
    let mut request = String::new();
    if reader.read_line(&mut request).await.unwrap_or(0) == 0 {
        return;
    }
    let mut header = String::new();
    let mut range = None;
    while reader
        .read_line(&mut header)
        .await
        .is_ok_and(|size| size > 2)
    {
        if let Some((name, value)) = header.trim().split_once(':')
            && name.eq_ignore_ascii_case("range")
        {
            range = value.trim().strip_prefix("bytes=").map(str::to_owned);
        }
        header.clear();
    }
    let path = request.split_whitespace().nth(1).unwrap_or_default();
    let waking = path == "/still" && state.hold.load(Ordering::Relaxed);
    if waking {
        state.requested.notify_one();
        state.release.notified().await;
    }
    if path == "/quiet.wav" {
        // Two seconds of 8 kHz mono PCM silence, looped by the media fixture.
        let bytes = 32_000u32;
        let mut wav = Vec::new();
        wav.extend(b"RIFF");
        wav.extend((bytes + 36).to_le_bytes());
        wav.extend(b"WAVEfmt ");
        wav.extend(16u32.to_le_bytes());
        wav.extend([1, 0, 1, 0]);
        wav.extend(8_000u32.to_le_bytes());
        wav.extend(16_000u32.to_le_bytes());
        wav.extend([2, 0, 16, 0]);
        wav.extend(b"data");
        wav.extend(bytes.to_le_bytes());
        wav.resize(wav.len() + bytes as usize, 0);
        respond_audio(&mut socket, &wav, range.as_deref()).await;
        return;
    }
    let body = match path {
        "/still" => {
            let page = "<title>Morning Journal</title><style>body{background:#dce8fc;color:#152e49;font:30px system-ui;margin:60px}</style><h1>Morning Journal</h1><button>Keep this note</button>";
            let marker = if waking {
                "Live page after reload"
            } else {
                "First visit"
            };
            let page = format!("{page}<p>{marker}</p>");
            respond(&mut socket, "text/html", page.as_bytes()).await;
            return;
        }
        "/notes" => "<title>Open Notes</title><h1>Open Notes</h1><button>Keep this note</button>",
        "/media" => {
            r#"<title>Playing Audio</title><style>body{margin:0}button{width:280px;height:100px}</style><button onclick='document.querySelector("audio").play()'>Play audio</button><audio loop preload='auto' src='/quiet.wav'></audio>"#
        }
        path if path.starts_with("/bench/") => {
            let index = path.rsplit('/').next().unwrap().parse::<usize>().unwrap();
            let page = benchmark_page(index);
            respond(&mut socket, "text/html", page.as_bytes()).await;
            return;
        }
        _ => "<title>Local Development</title><h1>Local Development</h1>",
    };
    respond(&mut socket, "text/html", body.as_bytes()).await;
}

fn benchmark_page(index: usize) -> String {
    use std::fmt::Write as _;

    let subject = [
        "News",
        "Documentation",
        "Catalog",
        "Dashboard",
        "Photo Archive",
    ][index % 5];
    let accent = 30 + index * 17;
    let mut page = format!(
        "<!doctype html><meta charset='utf-8'><title>{subject} {index}</title>
        <style>body{{font:16px system-ui;margin:32px;background:#f1f4f9}}
        header{{background:hsl({accent} 40% 35%);color:white;padding:18px}}
        main{{display:grid;grid-template-columns:repeat(auto-fit,minmax(220px,1fr));gap:18px;margin-top:20px}}
        article{{background:white;padding:16px}} svg{{width:100%;height:110px}}</style>
        <header><h1>{subject} {index}</h1><nav>Overview · Topics · Latest updates</nav></header><main>"
    );
    for card in 0..(45 + index * 3) {
        write!(page, "<article><svg viewBox='0 0 220 110'><rect width='220' height='110' fill='hsl({} 48% 70%)'/><path d='M0 95 L60 37 L110 89 L160 23 L220 95 Z' fill='white' opacity='.8'/></svg><h2>{subject} entry {card}</h2><p>Updated forecasts, related links and notes for the current edition. Review the original details before sharing.</p><a href='#entry-{card}'>Read more</a></article>", accent + card).unwrap();
    }
    page.push_str("</main>");
    page
}

async fn respond(socket: &mut TcpStream, content_type: &str, body: &[u8]) {
    let headers = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: {content_type}\r\nCache-Control: no-store\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    );
    if socket.write_all(headers.as_bytes()).await.is_ok() {
        let _ = socket.write_all(body).await;
    }
}

async fn respond_audio(socket: &mut TcpStream, wav: &[u8], range: Option<&str>) {
    if let Some((from, to)) = range.and_then(|range| range.split_once('-'))
        && let Ok(from) = from.parse::<usize>()
    {
        let to = to
            .parse::<usize>()
            .unwrap_or(wav.len() - 1)
            .min(wav.len() - 1);
        if let Some(body) = wav.get(from..=to) {
            let headers = format!(
                "HTTP/1.1 206 Partial Content\r\nContent-Type: audio/wav\r\nAccept-Ranges: bytes\r\nContent-Range: bytes {from}-{to}/{}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                wav.len(),
                body.len()
            );
            if socket.write_all(headers.as_bytes()).await.is_ok() {
                let _ = socket.write_all(body).await;
            }
            return;
        }
    }
    respond(socket, "audio/wav", wav).await;
}

async fn pin(client: &mut Client, tab: &Tab) -> clast_browser_sdk::Note {
    let snapshot = client.snapshot(tab).await.unwrap();
    let (_, reference) = snapshot
        .content
        .text
        .lines()
        .find(|line| line.contains("button \"Keep this note\""))
        .unwrap()
        .split_once("[ref=")
        .unwrap();
    client
        .create_note(
            tab,
            reference.trim_end_matches(']'),
            snapshot.revision,
            "Keep the title",
            false,
        )
        .await
        .unwrap()
}

async fn idle_tab_keeps_still_and_metadata_and_wakes_on_click(
    cx: &mut AsyncApp,
    app: &App<'_>,
    mut client: Client,
    mut events: clast_browser_sdk::Subscription,
    first: Tab,
    fixture: (u16, Arc<HoldReload>),
) {
    let (port, hold) = fixture;
    let address = fixture_host(port);
    let url = format!("http://{address}/still");
    let opens = app.runtime.spawn(async move {
        client.navigate(&first, &url).await.unwrap();
        let before = client.tab_info(&first).await.unwrap();
        let note = pin(&mut client, &first).await;
        client.send_notes().await.unwrap();
        let resolved = client.resolve_note(&note.note).await.unwrap();
        let local = client
            .open_tab(Some(&format!("http://127.0.0.1:{port}/dev")))
            .await
            .unwrap();
        let notes = client
            .open_tab(Some(&format!("http://{address}/notes")))
            .await
            .unwrap();
        pin(&mut client, &notes).await;
        let open_note = client.send_notes().await.unwrap().pop().unwrap();
        let media = client
            .open_tab(Some(&format!("http://{address}/media")))
            .await
            .unwrap();
        (
            client, first, before, resolved, local, notes, open_note, media,
        )
    });
    let (mut client, first, before, resolved, local, notes, open_note, media) =
        opens.await.unwrap();
    assert_eq!(before.title.text, "Morning Journal");
    wait_for(cx, "four tabs in chrome", Duration::from_secs(10), |cx| {
        cx.read_entity(&app.shell, |shell, _| {
            (shell.frame().tabs().len() == 4).then_some(())
        })
    })
    .await;
    let chrome = app.chrome(cx);
    assert!(!chrome.window().unwrap().isKeyWindow());
    let (drawn, mut frame) = oneshot::channel();
    app.window
        .update(cx, |_, window, _| {
            // GPUI runs these callbacks before painting. Waiting for the
            // second one gives the tab strip one full draw before the click.
            window.on_next_frame(move |window, _| {
                window.on_next_frame(move |_, _| {
                    let _ = drawn.send(());
                });
            });
        })
        .unwrap();
    wait_for(cx, "tab strip draw", Duration::from_secs(10), |_| {
        frame.try_recv().ok()
    })
    .await;
    let capture = std::env::var_os("CLAST_BROWSER_CAPTURE_SLEEP").is_some();
    if capture {
        println!("CAPTURE window={}", chrome.window().unwrap().windowNumber());
        delay(cx, Duration::from_secs(3)).await;
    }
    click(&chrome, 70., tab_row(3));
    wait_for(cx, "media tab selected", Duration::from_secs(10), |cx| {
        cx.read_entity(&app.shell, |shell, _| {
            (shell.frame().active()?.tab == media).then_some(())
        })
    })
    .await;
    let page = wait_for(cx, "media tab mounted", Duration::from_secs(10), |cx| {
        let page = descendant::<WKWebView>(&app.chrome(cx))?;
        // SAFETY: This is the live main-thread WKWebView.
        (unsafe { page.title() }?.to_string() == "Playing Audio").then_some(page)
    })
    .await;
    click(&page, 70., 40.);
    for _ in 0..40 {
        if media_state(&page).await == WKMediaPlaybackState::Playing {
            break;
        }
        delay(cx, Duration::from_millis(50)).await;
    }
    assert_eq!(media_state(&page).await, WKMediaPlaybackState::Playing);
    drop(page);
    // An agent's input parks the background tab (#189); it still sleeps.
    let target = first.clone();
    let mut client = app
        .runtime
        .spawn(async move {
            client.press(&target, None, "Escape").await.unwrap();
            client
        })
        .await
        .unwrap();
    assert!(!app.asleep(cx, &first));
    click(&chrome, 70., tab_row(1));
    wait_for(cx, "idle tab to sleep", Duration::from_secs(10), |cx| {
        app.asleep(cx, &first).then_some(())
    })
    .await;
    delay(cx, Duration::from_millis(2500)).await;
    for exempt in [&local, &notes, &media] {
        assert!(!app.asleep(cx, exempt), "exempt tab {} slept", exempt.0);
    }
    println!("ok active_and_exempt_tabs_survive_the_idle_timeout");

    hold.hold.store(true, Ordering::Relaxed);
    click(&chrome, 70., tab_row(0));
    let still = wait_for(
        cx,
        "last-look image in the slot",
        Duration::from_secs(2),
        |cx| descendant::<NSImageView>(&app.chrome(cx)).filter(|still| still.image().is_some()),
    )
    .await;
    assert!(still.frame().size.width > 400.);
    assert!(descendant::<WKWebView>(&app.chrome(cx)).is_none());
    cx.read_entity(&app.shell, |shell, _| {
        let active = shell.frame().active().unwrap();
        assert_eq!(active.tab, first);
        assert_eq!(active.title, before.title.text);
        assert_eq!(active.url, before.url);
    });
    app.runtime
        .spawn({
            let hold = hold.clone();
            async move {
                tokio::time::timeout(Duration::from_secs(5), hold.requested.notified())
                    .await
                    .unwrap()
            }
        })
        .await
        .unwrap();
    if capture {
        delay(cx, Duration::from_secs(5)).await;
    }
    hold.hold.store(false, Ordering::Relaxed);
    hold.release.notify_one();
    wait_for(
        cx,
        "live view to replace the still",
        Duration::from_secs(10),
        |cx| {
            let chrome = app.chrome(cx);
            (descendant::<WKWebView>(&chrome).is_some()
                && descendant::<NSImageView>(&chrome).is_none())
            .then_some(())
        },
    )
    .await;
    app.runtime
        .spawn(async move {
            let after = client.tab_info(&first).await.unwrap();
            assert!(after.revision > before.revision);
            assert_eq!(after.title, before.title);
            assert_eq!(after.url, before.url);
            assert!(
                client
                    .snapshot(&first)
                    .await
                    .unwrap()
                    .content
                    .text
                    .contains("Live page after reload")
            );
            assert_eq!(
                client.list_notes(true).await.unwrap(),
                [resolved, open_note]
            );
            tokio::time::timeout(Duration::from_secs(5), async {
                while let Some(event) = events.next().await.unwrap() {
                    if let Event::Notice {
                        notice: Notice::Reloaded { tab, url },
                    } = event
                    {
                        assert_eq!(tab, first.0);
                        assert_eq!(url, before.url);
                        return;
                    }
                }
                panic!("the service did not report the wake");
            })
            .await
            .unwrap();
        })
        .await
        .unwrap();
    println!("ok idle_tab_keeps_still_and_metadata_and_wakes_on_click");
    if capture {
        delay(cx, Duration::from_secs(5)).await;
    }
}

async fn measure_memory(
    cx: &mut AsyncApp,
    app: &App<'_>,
    mut client: Client,
    first: Tab,
    port: u16,
) {
    let tabs = app
        .runtime
        .spawn(async move {
            let address = fixture_host(port);
            let url = |index| format!("http://{address}/bench/{index}");
            client.navigate(&first, &url(0)).await.unwrap();
            let mut tabs = vec![first];
            for index in 1..20 {
                tabs.push(client.open_tab(Some(&url(index))).await.unwrap());
            }
            tabs
        })
        .await
        .unwrap();
    let asleep = |cx: &mut AsyncApp| tabs.iter().filter(|tab| app.asleep(cx, tab)).count();
    delay(cx, Duration::from_secs(10)).await;
    assert_eq!(
        asleep(cx),
        0,
        "all 20 views must be live for the first sample"
    );
    sample("all-awake");
    wait_for(
        cx,
        "19 inactive tabs to sleep",
        Duration::from_secs(90),
        |cx| (asleep(cx) == 19).then_some(()),
    )
    .await;
    delay(cx, Duration::from_secs(10)).await;
    assert!(!app.asleep(cx, &tabs[0]));
    assert_eq!(asleep(cx), 19);
    sample("19-asleep");
}

fn sample(label: &str) {
    let script =
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../scripts/measure-tab-sleep.py");
    let output = std::process::Command::new("python3")
        .arg("-B")
        .arg(script)
        .arg("--sample")
        .arg(std::process::id().to_string())
        .arg(label)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    print!("SAMPLE {}", String::from_utf8_lossy(&output.stdout));
}

pub(crate) fn run() {
    let activation_watch = (!crate::native_focus::focus_tests_enabled())
        .then(crate::native_focus::ActivationWatch::start);
    let benchmark = std::env::args().any(|arg| arg == "--memory");
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let (daemon, endpoint) = runtime.block_on(crate::daemon::start());
    let (port, hold) = runtime.block_on(fixtures());
    let socket = endpoint.socket.clone();
    gpui_platform::application()
        .with_assets(clast_browser_shell::ShellAssets)
        .run(move |cx| {
            let timeout = if benchmark {
                Duration::from_secs(30)
            } else {
                Duration::from_secs(2)
            };
            let window =
                open_shell_with_idle_timeout(cx, runtime.handle(), Ok(endpoint), timeout, false);
            let shell = window
                .update(cx, |root, _, _| {
                    root.view().clone().downcast().ok().unwrap()
                })
                .unwrap();
            cx.spawn(async move |cx| {
                let result = {
                    let app = App {
                        window,
                        shell,
                        runtime: &runtime,
                    };
                    let mut test = std::pin::pin!(async {
                        // An occluded GPUI window does not draw. The active app can raise its
                        // windows at any time, so stay above normal ones.
                        let native = app.chrome(cx).window().unwrap();
                        native.setLevel(NSFloatingWindowLevel);
                        native.orderFrontRegardless();
                        let (token, first) =
                            wait_for(cx, "shell connected", Duration::from_secs(10), |cx| {
                                cx.read_entity(&app.shell, |shell, _| {
                                    Some((
                                        shell.workspace_token()?.to_owned(),
                                        shell.frame().active()?.tab.clone(),
                                    ))
                                })
                            })
                            .await;
                        let (client, events) = runtime
                            .spawn(async move {
                                let client = Client::connect(&socket, &token).await.unwrap();
                                let events = Client::connect(&socket, &token)
                                    .await
                                    .unwrap()
                                    .subscribe()
                                    .await
                                    .unwrap();
                                (client, events)
                            })
                            .await
                            .unwrap();
                        if benchmark {
                            measure_memory(cx, &app, client, first, port).await;
                        } else {
                            idle_tab_keeps_still_and_metadata_and_wakes_on_click(
                                cx,
                                &app,
                                client,
                                events,
                                first,
                                (port, hold),
                            )
                            .await;
                        }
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
                drop(daemon);
                if result.is_err() {
                    std::process::exit(1);
                }
                cx.update(|cx| cx.quit());
            })
            .detach();
        });
}
