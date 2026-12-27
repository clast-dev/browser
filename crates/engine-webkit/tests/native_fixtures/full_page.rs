//! Full-page screenshots of a document taller than its window: all of it
//! once, while the page the person looks at stays where it is.

use std::io::Cursor;
use std::sync::Arc;

use clast_browser_engine::{Area, Context, Engine, Result, Screenshot};
use clast_browser_engine_webkit::WebKitEngine;
use objc2::MainThreadMarker;
use objc2_foundation::{NSPoint, NSRect, NSRunLoop, NSSize};
use tokio::runtime::Runtime;

use super::eval;
use super::pointer::eval_until;
use super::{fixture_url, run_on_worker, test_window, wait_for_occlusion};

const STATE: &str = "JSON.stringify([scrollX, scrollY, innerWidth, innerHeight, moves])";

pub(super) fn exercise_full_page(mtm: MainThreadMarker, runtime: &Runtime, run_loop: &NSRunLoop) {
    let engine = WebKitEngine::new(mtm);
    let (context, tab) = run_on_worker(runtime, run_loop, async move {
        let context = engine.create_context().await.unwrap();
        let url = fixture_url("full-page.html");
        let tab = context.open_tab(Some(&url)).await.unwrap();
        (Arc::new(context), tab)
    });
    let view = context.view(mtm, &tab).unwrap();
    let window = test_window(mtm, NSRect::new(NSPoint::ZERO, NSSize::new(480.0, 320.0)));
    window.setContentView(Some(&view));
    window.center();
    window.orderFrontRegardless();
    wait_for_occlusion(run_loop, &window, false);
    let shoot = || -> Result<Screenshot> {
        let (context, tab) = (context.clone(), tab.clone());
        run_on_worker(runtime, run_loop, async move {
            context.screenshot(&tab, &Area::FullPage).await
        })
    };

    // SAFETY: the view belongs to this AppKit thread.
    for zoom in [1.0, 1.5] {
        unsafe { view.setPageZoom(zoom) };
        eval(run_loop, &view, "scrollTo(0, 500); ''");
        // The page reports a zoom or scroll some frames later.
        let settle = || {
            let wait = "window.settled = ''; setTimeout(() => settled = 'yes', 300); ''";
            eval(run_loop, &view, wait);
            assert_eq!(
                eval_until(run_loop, &view, "settled", |v| v == "yes"),
                "yes"
            );
        };
        settle();
        eval(run_loop, &view, "moves.length = 0; ''");
        let before = eval(run_loop, &view, STATE);
        assert!(
            before.starts_with("[0,500,") && before.ends_with(",[]]"),
            "{before}"
        );
        let shot = shoot().expect("capture a page taller than the window");
        settle();
        assert_eq!(eval(run_loop, &view, STATE), before, "the page moved");

        let band = (700.0 * zoom) as usize;
        let edge = (40.0 * zoom) as usize;
        let colors = [[255, 0, 0], [0, 255, 0], [0, 0, 255]];
        assert_runs(
            &column(&shot.png, (50.0 * zoom) as usize),
            &[(colors[0], band), (colors[1], band), (colors[2], band)],
        );
        assert_runs(
            &column(&shot.png, (125.0 * zoom) as usize),
            &[
                ([0, 0, 0], edge),
                (colors[0], band - edge),
                (colors[1], band),
                (colors[2], band),
            ],
        );
        // The last band is wider than the window; its last column is the
        // image's last.
        let right = (900.0 * zoom) as usize;
        let header = png::Decoder::new(Cursor::new(&shot.png)).read_info();
        assert_eq!(header.unwrap().info().width as usize, right);
        assert_runs(
            &column(&shot.png, right - 1),
            &[([255, 255, 255], 2 * band), (colors[2], band)],
        );
    }
    // SAFETY: as above.
    unsafe { view.setPageZoom(1.0) };

    // An element capture records its crop in document coordinates, as
    // Chromium does, so a scroll between two captures keeps them comparable.
    // Out of view it is drawn, and the page stays (#808).
    eval(
        run_loop,
        &view,
        "document.body.insertAdjacentHTML('beforeend', '<button style=\"position: absolute; \
         top: 900px; left: 20px; width: 120px; height: 30px\">Probe</button>'); ''",
    );
    let probe = {
        let (context, tab) = (context.clone(), tab.clone());
        let page = run_on_worker(runtime, run_loop, async move {
            context.snapshot(&tab).await.unwrap().text
        });
        let line = page.lines().find(|l| l.contains("\"Probe\"")).unwrap();
        super::ref_of(line).to_owned()
    };
    let mut crops = Vec::new();
    for scroll in [600, 700, 0, 910] {
        eval(run_loop, &view, &format!("scrollTo(0, {scroll}); ''"));
        let (context, tab, probe) = (context.clone(), tab.clone(), probe.clone());
        let shot = run_on_worker(runtime, run_loop, async move {
            context.screenshot(&tab, &Area::Element(probe)).await
        })
        .expect("capture the probe");
        crops.push(shot.geometry.expect("WebKit measures the crop").crop);
        let at = eval(run_loop, &view, "String(scrollY)");
        assert_eq!(at, scroll.to_string(), "the page moved");
    }
    assert_eq!(crops, [[20.0, 900.0, 120.0, 30.0]; 4]);
    window.close();
    println!("full-page screenshots passed");
}

/// The colors of the image's pixels at `x`, top to bottom.
fn column(png: &[u8], x: usize) -> Vec<[u8; 3]> {
    let mut reader = png::Decoder::new(Cursor::new(png)).read_info().unwrap();
    let mut pixels = vec![0; reader.output_buffer_size().unwrap()];
    let info = reader.next_frame(&mut pixels).unwrap();
    let samples = info.color_type.samples();
    pixels[..info.buffer_size()]
        .chunks_exact(info.line_size)
        .map(|row| row[x * samples..][..3].try_into().unwrap())
        .collect()
}

/// `column` is these colors, each for that many pixels, in this order. A
/// color profile may shift a channel a little.
#[track_caller]
fn assert_runs(column: &[[u8; 3]], want: &[([u8; 3], usize)]) {
    let mut runs: Vec<([u8; 3], usize)> = Vec::new();
    for pixel in column {
        let color = pixel.map(|channel| if channel > 127 { 255 } else { 0 });
        match runs.last_mut() {
            Some((last, count)) if *last == color => *count += 1,
            _ => runs.push((color, 1)),
        }
    }
    assert_eq!(runs, want);
}
