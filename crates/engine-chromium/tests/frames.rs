//! A tab's frame stream (#10), which the service starts while a person
//! drives the tab: a start dropped midway, as a cancelled watch drops it,
//! leaves the tab free for the next stream.

use std::time::{Duration, Instant};

use clast_browser_engine::{Context, DriveInput, Engine, EngineError};
use clast_browser_engine_chromium::{Chromium, LaunchOptions, default_cache_dir, ensure_chrome};

async fn launch() -> Chromium {
    let exe = tokio::task::spawn_blocking(|| ensure_chrome(&default_cache_dir()))
        .await
        .unwrap()
        .unwrap();
    let opts = LaunchOptions {
        no_sandbox: std::env::var_os("CLAST_BROWSER_NO_SANDBOX").is_some_and(|v| v == "1"),
        ..LaunchOptions::default()
    };
    Chromium::launch(&exe, &opts).await.unwrap()
}

/// The watch maps a click by the stream's size while driven and by
/// `viewport` at watch rate: on a page that scrolls, both must name the
/// same viewport, or a click lands elsewhere after the takeover. The page
/// asks for classic scrollbars, which the headless shell still hides.
#[tokio::test]
async fn a_streamed_frame_and_the_viewport_agree_on_a_scrolling_page() {
    let chromium = launch().await;
    let context = chromium.create_context().await.unwrap();
    let tall = "data:text/html,<style>::-webkit-scrollbar{width:15px;height:15px}</style>\
                <body style='height:5000px;width:5000px'>tall</body>";
    let tab = context.open_tab(Some(tall)).await.unwrap();
    let viewport = context.viewport(&tab).await.unwrap();
    let mut stream = context.frames(&tab).await.unwrap();
    let frame = tokio::time::timeout(Duration::from_secs(5), stream.wait_for(Option::is_some))
        .await
        .expect("a frame in time")
        .unwrap()
        .clone()
        .unwrap();
    assert_eq!(frame.css_size, viewport);
}

#[tokio::test]
async fn a_frame_stream_start_dropped_midway_leaves_the_tab_free() {
    let chromium = launch().await;
    let context = chromium.create_context().await.unwrap();
    let tab = context.open_tab(None).await.unwrap();
    // Dropped after each wait in turn, up to one that finishes.
    for micros in (0..3000).step_by(100) {
        let _ = tokio::time::timeout(Duration::from_micros(micros), context.frames(&tab)).await;
        // A stream that did start frees the tab once its task stops it.
        let deadline = Instant::now() + Duration::from_secs(3);
        loop {
            match context.frames(&tab).await {
                Ok(stream) => break drop(stream),
                Err(EngineError::Busy(_)) if Instant::now() < deadline => {
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
                Err(e) => panic!("a start dropped after {micros} µs kept the tab: {e}"),
            }
        }
    }
}

/// The pixel size of a JPEG, read from its start-of-frame marker.
fn jpeg_size(jpeg: &[u8]) -> [f64; 2] {
    let mut at = 2;
    while at + 9 < jpeg.len() {
        assert_eq!(jpeg[at], 0xff, "a marker at {at}");
        let marker = jpeg[at + 1];
        if (0xc0..=0xcf).contains(&marker) && ![0xc4, 0xc8, 0xcc].contains(&marker) {
            let word = |i: usize| f64::from(u16::from_be_bytes([jpeg[at + i], jpeg[at + i + 1]]));
            return [word(7), word(5)];
        }
        at += 2 + usize::from(u16::from_be_bytes([jpeg[at + 2], jpeg[at + 3]]));
    }
    panic!("no frame header in the JPEG");
}

/// The page's `devicePixelRatio`, as its own script last wrote it.
async fn density(context: &impl Context, tab: &clast_browser_engine::TabId) -> String {
    let text = context.snapshot(tab).await.unwrap().text;
    let at = text.find("dpr ").expect("the page writes its density");
    text[at + 4..]
        .chars()
        .take_while(|c| c.is_ascii_digit() || *c == '.')
        .collect()
}

async fn until_density(context: &impl Context, tab: &clast_browser_engine::TabId, want: &str) {
    let deadline = Instant::now() + Duration::from_secs(3);
    while density(context, tab).await != want {
        assert!(Instant::now() < deadline, "the page never saw {want}x");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

/// #15: after a display scale of 2, frames are twice the viewport's CSS
/// size in pixels, the viewport and the frame's CSS size do not change, the
/// page sees the density, and the tab's own density returns on a scale of 1.
#[tokio::test]
async fn a_scaled_frame_stream_is_2x_in_pixels_and_restores_the_density_after() {
    let chromium = launch().await;
    let context = chromium.create_context().await.unwrap();
    let page = "data:text/html,<p id=d></p><script>setInterval(() => \
                d.textContent = 'dpr ' + devicePixelRatio, 20)</script>";
    let tab = context.open_tab(Some(page)).await.unwrap();
    let viewport = context.viewport(&tab).await.unwrap();
    assert!(viewport[0] < 960.0, "{viewport:?} fits the frame cap at 2x");

    let mut stream = context.frames(&tab).await.unwrap();
    let newest = |stream: &mut clast_browser_engine::FrameStream| {
        let frame = stream.borrow_and_update().clone();
        frame.expect("a frame")
    };
    let shown = tokio::time::timeout(Duration::from_secs(5), stream.wait_for(Option::is_some))
        .await
        .expect("a frame in time")
        .unwrap()
        .clone()
        .unwrap();
    assert_eq!(
        jpeg_size(&shown.jpeg),
        viewport,
        "1x: a pixel per CSS pixel"
    );

    context.drive(&tab, &DriveInput::Scale(2.0)).await.unwrap();
    assert_eq!(context.viewport(&tab).await.unwrap(), viewport);
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        // The stream is the same one, now at the new density.
        stream.changed().await.unwrap();
        let frame = newest(&mut stream);
        assert_eq!(frame.css_size, viewport, "the CSS size does not change");
        if jpeg_size(&frame.jpeg) == [viewport[0] * 2.0, viewport[1] * 2.0] {
            break;
        }
        assert!(Instant::now() < deadline, "no 2x frame");
    }
    until_density(&context, &tab, "2").await;

    context.drive(&tab, &DriveInput::Scale(1.0)).await.unwrap();
    until_density(&context, &tab, "1").await;
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        stream.changed().await.unwrap();
        if jpeg_size(&newest(&mut stream).jpeg) == viewport {
            break;
        }
        assert!(Instant::now() < deadline, "the frames stayed at 2x");
    }
    assert_eq!(context.viewport(&tab).await.unwrap(), viewport);
}
