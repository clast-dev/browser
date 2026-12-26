//! Opens the same local fixture in the shell's mounted WebKit view and in
//! its watched Chromium view. Input goes through the fixture window only.

use std::path::Path;
use std::time::Duration;

use clast_browser_sdk::{Client, Endpoint, WorkspaceEngine, WorkspaceOptions};
use clast_browser_shell::{PickerState, Shell};
use gpui::{AppContext as _, AsyncApp, Entity};
use objc2::runtime::{NSObject, NSObjectProtocol as _};
use objc2::{msg_send, rc::Retained, sel};
use objc2_app_kit::{NSImageView, NSView};
use objc2_foundation::{NSArray, NSPoint, NSRect, NSString};

use super::{
    Fixtures, ShellWindow, capture, chrome, click, enter_address, javascript, mounted, wait_for,
    wait_for_next_frame,
};

pub(super) const PAGE: &str = r#"<!doctype html>
<title>Clip fixture</title>
<style>
  body { margin: 0; background: #d72b60; }
  #target { position: fixed; left: calc(50% - 48px); top: calc(50% - 24px);
            width: 96px; height: 48px; border: 0; background: #376654; color: white; }
  #target.clicked { background: #2549a4; }
  #second { position: fixed; left: 10%; top: 10%; width: 20%; height: 10%; }
</style>
<button id="target">Clip target</button>
<button id="second">Second target</button>
<output id="clicks">Clicks: 0</output>
<script>
  let clicks = 0;
  for (const button of document.querySelectorAll('button')) {
    button.addEventListener('click', () => {
      document.querySelector('#clicks').textContent = `Clicks: ${++clicks}`;
    });
  }
  document.querySelector('#target').addEventListener('click', event => {
    if (!event.isTrusted) return;
    event.target.classList.add('clicked');
    document.title = 'Clip clicked';
  });
  // The target stays stationary. Wait for the picker's visible DOM host
  // before clicking the Chromium watch view from its separate connection.
  const ready = new MutationObserver(records => {
    if (records.some(record => Array.from(record.addedNodes).some(
        node => node instanceof HTMLElement && node.style.zIndex === '2147483647'))) {
      document.title = 'Clip picker ready';
      ready.disconnect();
    }
  });
  ready.observe(document, { childList: true, subtree: true });
</script>"#;

pub(super) fn button_frame(node: &NSObject, name: &NSString) -> Option<NSRect> {
    find_button(node, name, false)
}

/// The first button called `name`, or the first one that takes a click.
fn find_button(node: &NSObject, name: &NSString, enabled: bool) -> Option<NSRect> {
    // SAFETY: AccessKit nodes and AppKit views are read on the main thread.
    // The node class decides which NSAccessibility selectors it implements.
    unsafe {
        if node.respondsToSelector(sel!(accessibilityTitle))
            && node.respondsToSelector(sel!(accessibilityRole))
            && node.respondsToSelector(sel!(accessibilityFrame))
        {
            let title: Option<Retained<NSString>> = msg_send![node, accessibilityTitle];
            let role: Option<Retained<NSString>> = msg_send![node, accessibilityRole];
            let takes_clicks = || -> bool {
                node.respondsToSelector(sel!(isAccessibilityEnabled))
                    && msg_send![node, isAccessibilityEnabled]
            };
            if title.as_deref() == Some(name)
                && role.as_deref() == Some(&NSString::from_str("AXButton"))
                && (!enabled || takes_clicks())
            {
                let frame: NSRect = msg_send![node, accessibilityFrame];
                return (frame.size.width > 0. && frame.size.height > 0.).then_some(frame);
            }
        }
        if !node.respondsToSelector(sel!(accessibilityChildren)) {
            return None;
        }
        let children: Option<Retained<NSArray<NSObject>>> = msg_send![node, accessibilityChildren];
        children?
            .iter()
            .find_map(|child| find_button(&child, name, enabled))
    }
}

pub(super) async fn click_button(
    cx: &mut AsyncApp,
    window: ShellWindow,
    view: &NSView,
    title: &str,
) {
    let name = NSString::from_str(title);
    let native = view.window().unwrap();
    let content = native.contentView().unwrap();
    // Discard and playback resize the toolbar. Read the button's new
    // coordinates only once the preceding layout has reached AccessKit.
    wait_for_next_frame(cx, window).await;
    let frame = wait_for(cx, title, |_| find_button(&content, &name, true)).await;
    let screen = NSPoint::new(
        frame.origin.x + frame.size.width / 2.,
        frame.origin.y + frame.size.height / 2.,
    );
    let point = view.convertPoint_fromView(native.convertPointFromScreen(screen), None);
    let top = if view.isFlipped() {
        point.y
    } else {
        view.bounds().size.height - point.y
    };
    click(view, point.x, top);
}

fn click_center(view: &NSView) {
    let size = view.bounds().size;
    click(view, size.width / 2., size.height / 2.);
}

pub(super) fn watched_view(view: &NSView) -> Option<Retained<NSImageView>> {
    for child in view.subviews().to_vec() {
        if child.isHiddenOrHasHiddenAncestor() {
            continue;
        }
        match child.downcast::<NSImageView>() {
            Ok(image) => return Some(image),
            Err(child) => {
                if let Some(view) = watched_view(&child) {
                    return Some(view);
                }
            }
        }
    }
    None
}

async fn finish_review(
    cx: &mut AsyncApp,
    window: ShellWindow,
    shell: &Entity<Shell>,
    view: &NSView,
    state: &Path,
    engine: &str,
) {
    wait_for(cx, "one second of sampled frames", |cx| {
        cx.read_entity(shell, |shell, _| {
            shell
                .clip_test_state()
                .0
                .starts_with("Recording · 1 s")
                .then_some(())
        })
    })
    .await;
    wait_for_next_frame(cx, window).await;
    if engine == "chromium" {
        // A cropped screenshot can temporarily shift the viewport origin
        // without changing its dimensions. Check the actual clicked button.
        let bytes = cx.read_entity(shell, |shell, _| shell.watched_frame().unwrap().clone());
        let mut reader = png::Decoder::new(std::io::Cursor::new(bytes))
            .read_info()
            .unwrap();
        let mut pixels = vec![0; reader.output_buffer_size().unwrap()];
        let info = reader.next_frame(&mut pixels).unwrap();
        let offset = (info.height as usize / 2 - 16) * info.line_size
            + info.width as usize / 2 * info.color_type.samples();
        assert_eq!(
            &pixels[offset..offset + 3],
            &[37, 73, 164],
            "button moved out of the viewport center"
        );
    }
    capture(
        &view.window().unwrap(),
        &format!("recording-{engine}-active"),
    );
    click_button(cx, window, view, "Stop").await;
    wait_for(cx, "a stopped clip ready to review", |cx| {
        cx.read_entity(shell, |shell, _| {
            let (status, frames, playing) = shell.clip_test_state();
            (status.starts_with("Stopped ·") && frames > 1 && !playing).then_some(())
        })
    })
    .await;
    assert!(
        !state.join("recordings").exists(),
        "an unsaved clip stays private in memory"
    );
    click_button(cx, window, view, "Play").await;
    wait_for(cx, "the first decoded playback frame", |cx| {
        cx.read_entity(shell, |shell, _| shell.clip_test_state().2.then_some(()))
    })
    .await;
    wait_for_next_frame(cx, window).await;
    capture(
        &view.window().unwrap(),
        &format!("recording-{engine}-playback"),
    );
    click_button(cx, window, view, "Discard").await;
    wait_for(cx, "discard to release the clip and playback", |cx| {
        cx.read_entity(shell, |shell, _| {
            (shell.clip_test_state() == ("", 0, false)).then_some(())
        })
    })
    .await;
    assert!(!state.join("recordings").exists());
    println!("ok native_recording_{engine}_picker_capture_stop_play_discard");
}

pub(super) async fn check(
    cx: &mut AsyncApp,
    window: ShellWindow,
    shell: &Entity<Shell>,
    fixtures: &Fixtures,
    socket: &Path,
    runtime: &tokio::runtime::Runtime,
) {
    let view = window
        .update(cx, |_, window, _| Retained::<NSView>::from(chrome(window)))
        .unwrap();
    let native = view.window().unwrap();
    let url = fixtures.url("recording");
    let state = socket.parent().unwrap();
    enter_address(&native, &url);
    wait_for(cx, "the mounted fixture to load", |cx| {
        cx.read_entity(shell, |shell, _| {
            let tab = shell.frame().active()?;
            (tab.url == url && tab.title == "Clip fixture" && !tab.loading).then_some(())
        })
    })
    .await;
    let page = mounted(cx, window).expect("the local WebKit view");
    click_button(cx, window, &view, "Annotate").await;
    let picker = |cx: &mut AsyncApp| {
        cx.read_entity(shell, |shell, _| {
            let frame = shell.frame();
            frame.notes().picker(&frame.active()?.tab).cloned()
        })
    };
    wait_for(cx, "the WebKit picker", |cx| {
        (picker(cx) == Some(PickerState::Picking)).then_some(())
    })
    .await;
    click_center(&page);
    wait_for(cx, "the local element selection", |cx| {
        matches!(picker(cx), Some(PickerState::Picked { .. })).then_some(())
    })
    .await;
    click_button(cx, window, &view, "Record element").await;
    wait_for(cx, "the first WebKit sample", |cx| {
        cx.read_entity(shell, |shell, _| {
            shell
                .clip_test_state()
                .0
                .starts_with("Recording ·")
                .then_some(())
        })
    })
    .await;
    let active = cx.read_entity(shell, |shell, _| {
        shell.frame().active().unwrap().tab.clone()
    });
    click_button(cx, window, &view, "Take control").await;
    super::wait_for_lease(cx, shell, &active, true).await;
    click_button(cx, window, &view, "Hand back").await;
    super::wait_for_lease(cx, shell, &active, false).await;
    click_center(&page);
    let mut title = String::new();
    for _ in 0..120 {
        title = javascript(&page, "document.title").await;
        if title == "Clip clicked" {
            break;
        }
        cx.background_executor()
            .timer(Duration::from_millis(25))
            .await;
    }
    assert_eq!(title, "Clip clicked", "click in the mounted WebKit page");
    finish_review(cx, window, shell, &view, state, "webkit").await;
    // The composer is an AppKit subview outside the GPUI accessibility tree.
    fn cancel_button(view: &NSView) -> Option<Retained<objc2_app_kit::NSButton>> {
        for child in view.subviews().to_vec() {
            if child.isHiddenOrHasHiddenAncestor() {
                continue;
            }
            if let Some(button) = child.downcast_ref::<objc2_app_kit::NSButton>()
                && button.title().to_string() == "Cancel"
            {
                return Some(Retained::from(button));
            }
            if let Some(button) = cancel_button(&child) {
                return Some(button);
            }
        }
        None
    }
    let cancel = wait_for(cx, "the native composer Cancel button", |_| {
        cancel_button(&view)
    })
    .await;
    click_center(&cancel);
    wait_for(cx, "the note composer to close", |cx| {
        picker(cx).is_none().then_some(())
    })
    .await;

    let endpoint = Endpoint {
        socket: socket.into(),
        state_dir: Some(state.into()),
        token: None,
        host_token: None,
    };
    let owner = endpoint.clone();
    let (session, tab, mut agent) = runtime
        .spawn(async move {
            let mut owner = endpoint.driver().await.unwrap();
            let grant = owner
                .create_workspace_on(WorkspaceOptions::new(WorkspaceEngine::Chromium))
                .await
                .unwrap();
            let mut agent = Client::connect(&endpoint.socket, &grant.token)
                .await
                .unwrap();
            let tab = agent.open_tab(Some(&url)).await.unwrap();
            (grant.workspace, tab, agent)
        })
        .await
        .unwrap();
    let (watched_session, target) = (session.clone(), tab.clone());
    cx.update_entity(shell, |shell, cx| {
        shell.watch_tab(
            watched_session,
            target,
            "Watching clip fixture · Chromium".into(),
            cx,
        );
    });
    let watched = wait_for(cx, "the real Chromium watch view", |_| watched_view(&view)).await;
    click_button(cx, window, &view, "Pick element to record").await;
    let target = tab.clone();
    agent = runtime
        .spawn(async move {
            tokio::time::timeout(Duration::from_secs(8), async {
                while agent.tab_info(&target).await.unwrap().title.text != "Clip picker ready" {
                    tokio::time::sleep(Duration::from_millis(25)).await;
                }
            })
            .await
            .expect("the watched picker mounted before input");
            agent
        })
        .await
        .unwrap();
    click_center(&watched);
    // The picker and the drive stream have separate connections. The first
    // frame can arrive before AppKit has switched to the driven view.
    wait_for(cx, "the first sample and the Chromium drive lease", |cx| {
        cx.read_entity(shell, |shell, _| {
            (shell.driving() && shell.clip_test_state().0.starts_with("Recording ·")).then_some(())
        })
    })
    .await;
    wait_for_next_frame(cx, window).await;
    let watched = watched_view(&view).expect("the mounted driven view");
    capture(&native, "recording-chromium-driving");
    let size = watched.image().unwrap().size();
    assert!(
        size.width > 96. && size.height > 48.,
        "a crop replaced the watched viewport: {size:?}"
    );
    click_center(&watched);
    let target = tab.clone();
    let agent = runtime
        .spawn(async move {
            tokio::time::timeout(Duration::from_secs(8), async {
                while agent.tab_info(&target).await.unwrap().title.text != "Clip clicked" {
                    tokio::time::sleep(Duration::from_millis(25)).await;
                }
            })
            .await
            .expect("the recording accepts native input into the watched page");
            agent
        })
        .await
        .unwrap();
    finish_review(cx, window, shell, &view, state, "chromium").await;
    let watched = super::watched_notes::Watched {
        session: &session,
        tab: &tab,
        agent,
        endpoint: owner,
    };
    super::watched_notes::check(cx, window, shell, &view, watched, runtime).await;
    cx.update_entity(shell, |shell, cx| shell.stop_watching(cx));
    wait_for(cx, "the local page to remount", |cx| mounted(cx, window)).await;
    wait_for_next_frame(cx, window).await;
}
