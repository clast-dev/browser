use std::io::Cursor;
use std::sync::Arc;
use std::time::Duration;

use clast_browser_engine::{Area, Context, Engine, EngineError};
use clast_browser_engine_webkit::{Mouse, WebKitEngine};
use objc2::MainThreadMarker;
use objc2_foundation::{NSPoint, NSRect, NSRunLoop, NSSize};
use tokio::runtime::Runtime;

use super::pointer::eval_until;
use super::{eval, fixture_url, run_on_worker, test_window, wait_for_occlusion};

pub(super) fn exercise_recording(mtm: MainThreadMarker, runtime: &Runtime, run_loop: &NSRunLoop) {
    let engine = WebKitEngine::new(mtm);
    let (context, tab) = run_on_worker(runtime, run_loop, async move {
        let context = engine.create_context().await.unwrap();
        let tab = context
            .open_tab(Some(&fixture_url("pointer.html")))
            .await
            .unwrap();
        (Arc::new(context), tab)
    });
    let view = context.view(mtm, &tab).unwrap();
    let window = test_window(mtm, NSRect::new(NSPoint::ZERO, NSSize::new(480.0, 320.0)));
    window.setContentView(Some(&view));
    window.center();
    window.orderFrontRegardless();
    wait_for_occlusion(run_loop, &window, false);

    eval(
        run_loop,
        &view,
        "document.body.style.cssText = 'background: blue; height: 1000px';
         document.body.innerHTML = '<div id=\"rec\" role=\"img\" aria-label=\"Recording\"></div>';
         rec.style.cssText = 'position: absolute; left: 40.25px; top: 50.25px; \
             width: 80.5px; height: 40.5px; background: red';
         rec.addEventListener('click', (e) => rec.dataset.click = String(e.isTrusted)); ''",
    );
    let reference = {
        let (context, tab) = (context.clone(), tab.clone());
        run_on_worker(runtime, run_loop, async move {
            context.locate(&tab, "#rec").await.unwrap().unwrap().r#ref
        })
    };
    let sample = |area| {
        let (context, tab) = (context.clone(), tab.clone());
        run_on_worker(runtime, run_loop, async move {
            context.capture(&tab, area, true).await
        })
    };
    let recording = || sample(Area::Recording(reference.clone()));
    let send_mouse = |events: Vec<Mouse>| {
        let (context, tab) = (context.clone(), tab.clone());
        run_on_worker(runtime, run_loop, async move {
            for event in events {
                context.mouse(&tab, event).await.unwrap();
            }
        });
    };
    let first = recording().unwrap();
    assert_eq!(first.element.unwrap().pointer, None);
    assert_red_crop(&first.png, (79, 39));

    eval(
        run_loop,
        &view,
        "rec.dispatchEvent(new PointerEvent('pointermove', { bubbles: true, clientX: 70, clientY: 70 })); ''",
    );
    assert_eq!(recording().unwrap().element.unwrap().pointer, None);

    {
        let (context, tab, reference) = (context.clone(), tab.clone(), reference.clone());
        run_on_worker(runtime, run_loop, async move {
            context.click(&tab, &reference).await.unwrap();
        });
    }
    assert_eq!(eval(run_loop, &view, "rec.dataset.click"), "false");
    assert_eq!(
        recording().unwrap().element.unwrap().pointer,
        Some([39.5, 19.5, 1.0])
    );

    send_mouse(vec![Mouse::Move {
        at: [65.0, 70.0],
        held: false,
    }]);
    let [x, y, _] = recording().unwrap().element.unwrap().pointer.unwrap();
    assert_eq!([x, y], [24.0, 19.0]);

    send_mouse(vec![Mouse::Down([70.0, 70.0]), Mouse::Up([70.0, 70.0])]);
    assert_eq!(
        eval_until(run_loop, &view, "rec.dataset.click || ''", |v| v == "true"),
        "true"
    );
    let clicked = recording().unwrap();
    assert_eq!(clicked.element.unwrap().pointer, Some([29.0, 19.0, 1.0]));

    eval(run_loop, &view, "rec.style.left = '47.25px'; ''");
    let moved = recording().unwrap();
    assert_red_crop(&moved.png, (79, 39));
    let [x, y, _] = moved.element.unwrap().pointer.unwrap();
    assert_eq!([x, y], [22.0, 19.0]);
    assert_eq!(
        sample(Area::Element(reference.clone()))
            .unwrap()
            .element
            .unwrap()
            .pointer,
        None
    );

    eval(
        run_loop,
        &view,
        "rec.style.transformOrigin = 'top left'; rec.style.transform = 'scale(1.25)'; scrollTo(0, 10); ''",
    );
    assert_eq!(
        eval_until(run_loop, &view, "String(scrollY)", |v| v == "10"),
        "10"
    );
    assert_red_crop(&recording().unwrap().png, (99, 49));
    eval(run_loop, &view, "rec.style.transform = 'rotate(15deg)'; ''");
    assert!(matches!(
        recording(),
        Err(EngineError::CannotCapture(reason)) if reason.contains("rectangular")
    ));
    eval(run_loop, &view, "rec.style.transform = 'scale(1.25)'; ''");
    eval(run_loop, &view, "scrollTo(0, 0); ''");
    assert_eq!(
        eval_until(run_loop, &view, "String(scrollY)", |v| v == "0"),
        "0"
    );

    send_mouse(vec![Mouse::Move {
        at: [75.0, 70.0],
        held: false,
    }]);
    assert!(recording().unwrap().element.unwrap().pointer.is_some());
    run_on_worker(runtime, run_loop, async {
        tokio::time::sleep(Duration::from_millis(2100)).await;
    });
    assert_eq!(recording().unwrap().element.unwrap().pointer, None);

    send_mouse(vec![Mouse::Move {
        at: [200.0, 70.0],
        held: false,
    }]);
    assert_eq!(recording().unwrap().element.unwrap().pointer, None);
    eval(run_loop, &view, "rec.style.opacity = '0'; ''");
    assert!(matches!(
        recording(),
        Err(EngineError::NotInteractable(r, reason)) if r == reference && reason == "offscreen"
    ));
    eval(run_loop, &view, "rec.style.opacity = '1'; ''");
    for top in ["300.25px", "700.25px"] {
        eval(run_loop, &view, &format!("rec.style.top = '{top}'; ''"));
        assert!(matches!(
            recording(),
            Err(EngineError::NotInteractable(r, reason)) if r == reference && reason == "offscreen"
        ));
        assert_eq!(eval(run_loop, &view, "String(scrollY)"), "0");
    }

    eval(run_loop, &view, "rec.replaceWith(rec.cloneNode(true)); ''");
    assert!(matches!(recording(), Err(EngineError::StaleRef(r)) if r == reference));
    window.close();
    println!("WebKit recording crop and pointer passed");
}

fn assert_red_crop(bytes: &[u8], dimensions: (u32, u32)) {
    let mut reader = png::Decoder::new(Cursor::new(bytes)).read_info().unwrap();
    let mut data = vec![0; reader.output_buffer_size().unwrap()];
    let info = reader.next_frame(&mut data).unwrap();
    assert_eq!((info.width, info.height), dimensions);
    let channels = match info.color_type {
        png::ColorType::Rgb => 3,
        png::ColorType::Rgba => 4,
        other => panic!("expected a color PNG, got {other:?}"),
    };
    assert!(
        data[..info.buffer_size()]
            .chunks_exact(channels)
            .all(|p| p[0] > 240 && p[1] < 15 && p[2] < 15 && p.get(3).is_none_or(|a| *a == 255))
    );
}
