use std::cell::Cell;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context as TaskContext, Waker};
use std::time::{Duration, Instant};

use block2::{DynBlock, RcBlock};
use clast_browser_engine::{
    AnchorMatch, Area, Context, Engine, MarkerPlacement, MarkerTarget, OverlayItem, PageSnapshot,
    TabEvent, TabEventKind, TabId, anchor_expression,
};
use clast_browser_engine_webkit::{Mouse, WebKitContext, WebKitEngine};
use dispatch2::DispatchQueue;
use objc2::rc::Retained;
use objc2::runtime::{AnyClass, NSObject, NSObjectProtocol, ProtocolObject};
use objc2::{DefinedClass, MainThreadMarker, MainThreadOnly, define_class, msg_send};
use objc2_app_kit::{
    NSEvent, NSEventModifierFlags, NSEventType, NSFloatingWindowLevel, NSView, NSWindow,
};
use objc2_foundation::{NSPoint, NSRect, NSRunLoop, NSSize, NSString};
use objc2_web_kit::{WKFrameInfo, WKUIDelegate, WKWebView};
use tokio::{
    runtime::Runtime,
    sync::{broadcast, oneshot},
};

use super::{
    eval, eval_in_world, fixture_url, run_on_worker, test_window, wait, wait_for_occlusion,
};

#[path = "../../../../fixtures/picker_cases.rs"]
mod picker_cases;

pub(super) fn exercise_picks(mtm: MainThreadMarker, runtime: &Runtime, run_loop: &NSRunLoop) {
    let engine = WebKitEngine::new(mtm);
    let (context, tab) = run_on_worker(runtime, run_loop, async move {
        let context = engine.create_context().await.unwrap();
        let tab = context
            .open_tab(Some(&fixture_url("counter.html")))
            .await
            .unwrap();
        (Arc::new(context), tab)
    });
    let view = context.view(mtm, &tab).unwrap();
    let frame = NSRect::new(NSPoint::ZERO, NSSize::new(480.0, 320.0));
    let window = test_window(mtm, frame);
    window.setContentView(Some(&view));
    window.center();
    // Marker updates use animation frames, which WebKit can suspend while occluded.
    window.setLevel(NSFloatingWindowLevel);
    window.orderFrontRegardless();
    view.setFrame(frame);
    wait_for_occlusion(run_loop, &window, false);

    let mut fixture = PickerFixture {
        runtime,
        run_loop,
        context: &context,
        tab: &tab,
        view: &view,
        window: &window,
        events: context.events().unwrap(),
    };
    watch_console(run_loop, &view);
    fixture.a_native_click_picks_and_leaves_the_page();
    fixture.escape_cancels_the_pick();
    assert_eq!(fixture.client_eval("JSON.stringify(pickerConsole)"), "[]");
    println!("empty picker console after click and Escape");
    for (page, name, result) in picker_cases::HIT_TARGETS {
        fixture.navigate(&format!("{page}.html"));
        let snapshot = fixture.snapshot();
        fixture.start();
        fixture.click(name);
        fixture.picked_button(&snapshot, name);
        fixture.assert_action(button_ref(&snapshot.text, name), result);
    }
    println!("picker hit targets passed (pointer-events decoration and modal)");
    fixture.navigate("counter.html");
    fixture.a_removed_host_cancels_the_pick();
    fixture.a_stale_cancel_does_not_end_a_newer_pick(mtm);
    fixture.enter_on_a_focused_button_picks_that_button();
    fixture.a_pick_reports_a_button_row_but_not_a_column_or_an_only_child();
    fixture.shift_picks_and_arrow_navigation_leave_the_page_untouched();
    fixture.pagehide_removes_the_overlay_and_ends_the_pick();
    fixture.no_page_sees_the_click_that_picks();
    fixture.the_highlight_reaches_a_disabled_button_and_a_frame();
    fixture.a_picked_div_resolves_after_reload();
    fixture.markers_follow_scroll_and_stay_outside_the_page();
    fixture.an_anchor_lookup_requires_a_unique_match_in_the_same_context();
    fixture.closes_tab();
    window.close();
    draw_and_clear_feature_overlay(mtm, runtime, run_loop);
}

pub(super) fn draw_and_clear_feature_overlay(
    mtm: MainThreadMarker,
    runtime: &Runtime,
    run_loop: &NSRunLoop,
) {
    fn orange_pixels(png: &[u8]) -> usize {
        let mut reader = png::Decoder::new(std::io::Cursor::new(png))
            .read_info()
            .unwrap();
        let mut pixels = vec![0; reader.output_buffer_size().unwrap()];
        let info = reader.next_frame(&mut pixels).unwrap();
        pixels[..info.buffer_size()]
            .chunks_exact(info.color_type.samples())
            .filter(|pixel| pixel.starts_with(&[255, 165, 0]))
            .count()
    }

    let engine = WebKitEngine::new(mtm);
    run_on_worker(runtime, run_loop, async move {
        let context = engine.create_context().await.unwrap();
        let tab = context
            .open_tab(Some(&fixture_url("counter.html")))
            .await
            .unwrap();
        let snapshot = context.snapshot(&tab).await.unwrap();
        let r#ref = button_ref(&snapshot.text, "Add one").to_owned();
        let screenshot = async || context.screenshot(&tab, &Area::Viewport).await.unwrap();
        let initial = orange_pixels(&screenshot().await.png);
        let layer = "1";
        let placement = context
            .set_overlay(
                &tab,
                layer,
                snapshot.revision,
                &[OverlayItem {
                    r#ref: r#ref.clone(),
                    badge: Some("Review".into()),
                    outline: true,
                }],
            )
            .await
            .unwrap();
        assert_eq!(placement.drawn, [r#ref]);
        let painted = |png: &[u8]| orange_pixels(png) > initial;
        tokio::time::timeout(Duration::from_secs(5), async {
            while !painted(&screenshot().await.png) {
                tokio::time::sleep(Duration::from_millis(16)).await;
            }
        })
        .await
        .expect("WebKit painted the overlay");
        context.clear_overlay(&tab, layer).await.unwrap();
        tokio::time::timeout(Duration::from_secs(5), async {
            while painted(&screenshot().await.png) {
                tokio::time::sleep(Duration::from_millis(16)).await;
            }
        })
        .await
        .expect("WebKit removed the cleared layer");
        assert_eq!(context.list_tabs().await.unwrap()[0].0, tab);
        context.close_tab(&tab).await.unwrap();
    });
    println!("WebKit painted and cleared the feature overlay");
}

struct PickerFixture<'a> {
    runtime: &'a Runtime,
    run_loop: &'a NSRunLoop,
    context: &'a Arc<WebKitContext>,
    tab: &'a TabId,
    view: &'a WKWebView,
    window: &'a NSWindow,
    events: broadcast::Receiver<TabEvent>,
}

impl PickerFixture<'_> {
    fn an_anchor_lookup_requires_a_unique_match_in_the_same_context(&self) {
        self.navigate("counter.html");
        self.eval(
            "document.body.innerHTML = \"<section aria-label='Choices'><button>Keep</button>\
             <button>Swap</button><button>Repeat</button><button>Repeat</button></section>\"; 'ok'",
        );
        let anchor_at = |index: usize| {
            self.client_eval(&format!(
                "({})('describe', document.querySelectorAll('button')[{index}])",
                anchor_expression()
            ))
        };
        let lookup = |anchor: &str| {
            let (context, tab, anchor) =
                (self.context.clone(), self.tab.clone(), anchor.to_owned());
            run_on_worker(self.runtime, self.run_loop, async move {
                context.lookup_anchor(&tab, &anchor).await.unwrap()
            })
        };
        let keep = anchor_at(0);
        let repeated = anchor_at(2);
        assert_eq!(lookup(&repeated), AnchorMatch::Ambiguous);

        self.eval("window.buttons = document.querySelectorAll('button'); buttons[0].before(buttons[1]); 'ok'");
        let AnchorMatch::Found { r#ref } = lookup(&keep) else {
            panic!("expected the moved button");
        };
        let (context, tab) = (self.context.clone(), self.tab.clone());
        let named = run_on_worker(self.runtime, self.run_loop, async move {
            context.describe(&tab, &r#ref).await.unwrap()
        });
        assert_eq!(named.text.as_deref(), Some("Keep"));

        self.eval("buttons[2].remove(); 'ok'");
        assert_eq!(lookup(&repeated), AnchorMatch::Ambiguous);
        self.eval("buttons[3].remove(); 'ok'");
        assert_eq!(lookup(&repeated), AnchorMatch::Missing);
        self.eval("buttons[0].after(buttons[0].cloneNode(true)); 'ok'");
        assert_eq!(lookup(&keep), AnchorMatch::Ambiguous);
        self.eval("buttons[0].nextElementSibling.remove(); buttons[0].parentElement.setAttribute('aria-label', 'Other choices'); 'ok'");
        assert_eq!(lookup(&keep), AnchorMatch::Missing);
    }

    fn a_picked_div_resolves_after_reload(&mut self) {
        self.navigate("picked-div.html");
        let snapshot = self.snapshot();
        self.start();
        let point = self.eval(
            "(() => { const r = document.querySelector('a div').getBoundingClientRect(); \
             return JSON.stringify([r.x + r.width / 2, r.y + r.height / 2]); })()",
        );
        click_at(self.view, self.window, &point);
        let (reference, revision, anchor) = picked(self.run_loop, self.tab, &mut self.events);
        assert!(!snapshot.text.contains(&format!("[ref={reference}]")));
        assert_eq!(revision, snapshot.revision);
        let anchor = anchor.expect("the picked div carries a DOM anchor");
        let scale = self.window.backingScaleFactor();
        let (context, tab, recorded) = (self.context.clone(), self.tab.clone(), anchor.clone());
        run_on_worker(self.runtime, self.run_loop, async move {
            assert_eq!(
                context
                    .picked_anchor(&tab, &reference, revision)
                    .await
                    .unwrap(),
                Some(recorded.clone())
            );
            context.reload(&tab).await.unwrap();
            let found = context.find_anchor(&tab, &recorded).await.unwrap().unwrap();
            assert_ne!(found, reference);
            let screenshot = context
                .screenshot(&tab, &Area::Element(found))
                .await
                .unwrap();
            assert!(screenshot.revision > revision);
            let decoder = png::Decoder::new(std::io::Cursor::new(screenshot.png));
            let reader = decoder.read_info().unwrap();
            let (width, height) = reader.info().size();
            assert_eq!(
                (f64::from(width), f64::from(height)),
                (200.0 * scale, 50.0 * scale)
            );
        });
        self.eval("document.querySelector('a div').remove(); 'ok'");
        let (context, tab) = (self.context.clone(), self.tab.clone());
        run_on_worker(self.runtime, self.run_loop, async move {
            assert_eq!(context.find_anchor(&tab, &anchor).await.unwrap(), None);
        });
        println!("picked plain div resolves after reload and is missing after removal");
    }

    fn set_markers(&self, revision: u64, targets: Vec<MarkerTarget>) -> MarkerPlacement {
        let (context, tab) = (self.context.clone(), self.tab.clone());
        run_on_worker(self.runtime, self.run_loop, async move {
            context
                .set_markers(&tab, Some(revision), &targets)
                .await
                .unwrap()
        })
    }

    fn marker_overlay(&self) -> Option<Retained<NSView>> {
        let class = AnyClass::get(c"ClastNoteMarkerOverlay").unwrap();
        self.view
            .subviews()
            .to_vec()
            .into_iter()
            .find(|view| view.isKindOfClass(class))
    }

    fn markers_follow_scroll_and_stay_outside_the_page(&mut self) {
        self.navigate("counter.html");
        self.eval("document.body.style.height = '1500px'; document.querySelector('button').style.marginTop = '130px'; 'ok'");
        self.eval("document.body.insertAdjacentHTML('beforeend', '<button id=\"marker-hidden\">Hide me</button>'); 'ok'");
        self.client_eval(
            r#"
            globalThis.markerReads = 0;
            globalThis.markerReports = 0;
            const rect = Element.prototype.getBoundingClientRect;
            Element.prototype.getBoundingClientRect = function () {
                markerReads++;
                return rect.call(this);
            };
            const handler = window.webkit.messageHandlers.clastMarkers;
            const post = handler.postMessage.bind(handler);
            handler.postMessage = (report) => {
                markerReports++;
                post(report);
            };
            'ok'
            "#,
        );
        let snapshot = self.snapshot();
        self.eval("document.querySelector('#marker-hidden').style.visibility = 'hidden'; 'ok'");
        let html = self.eval("document.documentElement.outerHTML");
        let placement = self.set_markers(
            snapshot.revision,
            vec![
                MarkerTarget {
                    note: "n1".into(),
                    r#ref: button_ref(&snapshot.text, "Add one").into(),
                    ..MarkerTarget::default()
                },
                MarkerTarget {
                    note: "n2".into(),
                    r#ref: "e999999".into(),
                    ..MarkerTarget::default()
                },
                MarkerTarget {
                    note: "n3".into(),
                    r#ref: button_ref(&snapshot.text, "Hide me").into(),
                    ..MarkerTarget::default()
                },
            ],
        );
        assert_eq!(
            placement.drawn,
            ["n1"],
            "only the visible anchor has a badge"
        );
        assert_eq!(placement.hidden, ["n3"], "a hidden anchor stays resolved");
        let badge_view = self.marker_overlay().unwrap();
        assert!(badge_view.hitTest(NSPoint::new(15.0, 15.0)).is_none());
        let image = || {
            let bounds = badge_view.bounds();
            let bitmap = badge_view
                .bitmapImageRepForCachingDisplayInRect(bounds)
                .unwrap();
            badge_view.cacheDisplayInRect_toBitmapImageRep(bounds, &bitmap);
            bitmap.TIFFRepresentation().unwrap().to_vec()
        };
        let before = image();

        assert_eq!(self.eval("document.documentElement.outerHTML"), html);
        assert_eq!(self.eval("JSON.stringify([typeof __clastPage, typeof window.webkit?.messageHandlers?.clastMarkers])"), r#"["undefined","undefined"]"#);
        self.eval("const spacer = document.createElement('div'); spacer.style.height = '52px'; document.body.prepend(spacer); 'ok'");
        wait(self.run_loop, || (image() != before).then_some(()));
        assert_eq!(self.eval("String(scrollY)"), "0");

        let shifted = image();
        self.eval("scrollTo(0, 90); 'ok'");
        wait(self.run_loop, || (image() != shifted).then_some(()));
        assert!(
            self.client_eval("String(markerReports)")
                .parse::<usize>()
                .unwrap()
                >= 2
        );

        let idle_counts = || self.client_eval("JSON.stringify([markerReads, markerReports])");
        let settle_until = Instant::now() + Duration::from_millis(250);
        wait(self.run_loop, || {
            (Instant::now() >= settle_until).then_some(())
        });
        let idle_before = idle_counts();
        let idle_until = Instant::now() + Duration::from_secs(1);
        wait(self.run_loop, || {
            (Instant::now() >= idle_until).then_some(())
        });
        assert_eq!(
            idle_counts(),
            idle_before,
            "idle marker geometry reads and posts"
        );

        self.eval("document.querySelectorAll('button').forEach(button => button.remove()); 'ok'");
        wait(self.run_loop, || {
            self.marker_overlay().is_none().then_some(())
        });
        assert_eq!(
            self.client_eval("typeof __clastPage.stopMarkers"),
            "undefined"
        );
        let lost = wait(self.run_loop, || self.events.try_recv().ok());
        assert_eq!(&lost.tab, self.tab);
        assert_eq!(lost.kind, TabEventKind::NoteAnchorLost);
        assert!(
            self.events.try_recv().is_err(),
            "one report loses both anchors, so one event"
        );

        self.eval("document.body.insertAdjacentHTML('afterbegin', '<button>Add one</button>'); scrollTo(0, 0); 'ok'");
        let snapshot = self.snapshot();
        assert_eq!(
            self.set_markers(
                snapshot.revision,
                vec![MarkerTarget {
                    note: "n1".into(),
                    r#ref: button_ref(&snapshot.text, "Add one").into(),
                    ..MarkerTarget::default()
                }]
            )
            .drawn,
            ["n1"],
        );

        self.eval("document.body.insertAdjacentHTML('beforeend', '<div id=\"marker-panel\" style=\"position: fixed; top: 0; left: 0; width: 200px; height: 60px; overflow: auto\"><div style=\"height: 200px\"></div><button>In panel</button></div>'); 'ok'");
        let snapshot = self.snapshot();
        let in_panel = || {
            vec![MarkerTarget {
                note: "n4".into(),
                r#ref: button_ref(&snapshot.text, "In panel").into(),
                ..MarkerTarget::default()
            }]
        };
        let placement = self.set_markers(snapshot.revision, in_panel());
        assert!(
            placement.drawn.is_empty(),
            "an anchor scrolled out of its overflow panel has no badge"
        );
        assert_eq!(placement.hidden, ["n4"]);
        self.eval("document.querySelector('#marker-panel').scrollTop = 200; 'ok'");
        assert_eq!(
            self.set_markers(snapshot.revision, in_panel()).drawn,
            ["n4"],
            "the anchor scrolled into its panel has a badge"
        );

        // Smooth scrolling must not delay the revealed element's outline.
        self.eval("document.querySelector('#marker-panel').remove(); document.body.insertAdjacentHTML('beforeend', '<div style=\"height: 3000px\"></div><button>Far away</button>'); scrollTo(0, 0); document.documentElement.style.scrollBehavior = 'smooth'; 'ok'");
        // Removing the panel drops n4's anchor. Wait for that report, or it
        // can arrive after the next set only when frames run late.
        let lost = wait(self.run_loop, || self.events.try_recv().ok());
        assert_eq!(lost.kind, TabEventKind::NoteAnchorLost);
        let snapshot = self.snapshot();
        let far = |reveal| {
            vec![MarkerTarget {
                r#ref: button_ref(&snapshot.text, "Far away").into(),
                outline: true,
                reveal,
                ..MarkerTarget::default()
            }]
        };
        let placement = self.set_markers(snapshot.revision, far(false));
        assert_eq!(
            (placement.drawn.len(), placement.hidden.len()),
            (0, 0),
            "an outline without a note has no badge"
        );
        assert_eq!(self.eval("String(scrollY)"), "0");
        assert!(
            self.marker_overlay().is_none(),
            "an offscreen outline draws nothing"
        );
        self.set_markers(snapshot.revision, far(true));
        // Checked before any later report could draw it.
        assert!(
            self.marker_overlay().is_some(),
            "the revealed element is outlined at once"
        );
        assert_ne!(self.eval("String(scrollY)"), "0", "reveal scrolls to it");
        self.navigate("other.html");
        assert!(
            self.marker_overlay().is_none(),
            "a new document clears the native badges"
        );
        println!(
            "WebKit markers follow scroll and layout, idle, distinguish hidden anchors and clear on navigation"
        );
    }

    fn start(&self) {
        run_on_worker(self.runtime, self.run_loop, self.start_operation());
    }

    fn start_operation(&self) -> impl Future<Output = ()> + Send + 'static {
        let (context, tab) = (self.context.clone(), self.tab.clone());
        async move { context.pick_start(&tab).await.unwrap() }
    }

    fn navigate(&self, fixture: &str) {
        let url = fixture_url(fixture);
        let (context, tab) = (self.context.clone(), self.tab.clone());
        run_on_worker(self.runtime, self.run_loop, async move {
            context.navigate(&tab, &url).await.unwrap()
        });
    }

    fn snapshot(&self) -> PageSnapshot {
        let (context, tab) = (self.context.clone(), self.tab.clone());
        run_on_worker(self.runtime, self.run_loop, async move {
            context.snapshot(&tab).await.unwrap()
        })
    }

    fn eval(&self, script: &str) -> String {
        eval(self.run_loop, self.view, script)
    }

    fn client_eval(&self, script: &str) -> String {
        eval_in_world(self.run_loop, self.view, script, true)
    }

    fn cancelled(&mut self) {
        let event = wait(self.run_loop, || self.events.try_recv().ok());
        assert_eq!(&event.tab, self.tab);
        assert_eq!(event.kind, TabEventKind::PickCancelled);
    }

    fn picked_button(&mut self, snapshot: &PageSnapshot, name: &str) {
        let (reference, revision, _) = picked(self.run_loop, self.tab, &mut self.events);
        assert_eq!(reference, button_ref(&snapshot.text, name));
        assert_eq!(revision, snapshot.revision);
    }

    fn click(&self, name: &str) {
        click_button(self.run_loop, self.view, self.window, name);
    }

    fn assert_action(&self, reference: &str, expected: &str) {
        assert!(!self.snapshot().text.contains(expected));
        let (context, tab, reference) =
            (self.context.clone(), self.tab.clone(), reference.to_owned());
        run_on_worker(self.runtime, self.run_loop, async move {
            context.click(&tab, &reference).await.unwrap()
        });
        assert!(self.snapshot().text.contains(expected));
    }

    fn key(&self, kind: NSEventType, characters: &NSString, key_code: u16) {
        self.key_with_flags(kind, characters, key_code, NSEventModifierFlags::empty());
    }

    fn key_with_flags(
        &self,
        kind: NSEventType,
        characters: &NSString,
        key_code: u16,
        flags: NSEventModifierFlags,
    ) {
        let event = NSEvent::keyEventWithType_location_modifierFlags_timestamp_windowNumber_context_characters_charactersIgnoringModifiers_isARepeat_keyCode(
            kind, NSPoint::ZERO, flags, 0.0,
            self.window.windowNumber(), None, characters, characters, false, key_code,
        ).unwrap();
        if kind == NSEventType::KeyDown {
            self.view.keyDown(&event);
        } else {
            self.view.keyUp(&event);
        }
    }

    fn escape_cancels_the_pick(&mut self) {
        let html = "document.documentElement.outerHTML";
        let before = self.eval(html);
        self.start();
        self.key(NSEventType::KeyDown, &NSString::from_str("\u{1b}"), 53);
        self.cancelled();
        assert_eq!(self.eval(html), before);
        println!("native Escape cancelled and removed the picker");
    }

    fn a_native_click_picks_and_leaves_the_page(&mut self) {
        let html = "document.documentElement.outerHTML";
        let before = self.eval(html);
        let snapshot = self.snapshot();
        self.start();
        self.click("Add one");
        self.picked_button(&snapshot, "Add one");
        assert_eq!(self.eval(html), before);
        self.assert_action(button_ref(&snapshot.text, "Add one"), "Count: 1");
        println!("a_native_click_picks_and_leaves_the_page passed");
    }

    fn a_removed_host_cancels_the_pick(&mut self) {
        let before = self.eval("document.documentElement.outerHTML");
        self.start();
        assert_ne!(self.eval("document.documentElement.outerHTML"), before);
        self.eval("document.documentElement.lastElementChild.remove(); 'ok'");
        self.click("Add one");
        self.cancelled();
        let snapshot = self.snapshot();
        self.start();
        self.click("Add one");
        self.picked_button(&snapshot, "Add one");
        println!("a_removed_host_cancels_the_pick passed");
    }

    fn a_stale_cancel_does_not_end_a_newer_pick(&mut self, mtm: MainThreadMarker) {
        let dialog = CancelDialog::new(mtm);
        // SAFETY: the delegate is retained locally on the view's AppKit thread.
        unsafe {
            self.view
                .setUIDelegate(Some(ProtocolObject::from_ref(&*dialog)))
        };
        self.start();
        // The controller posts the old cancellation before the alert. WebKit
        // withholds the Rust evaluation callback until the alert is completed.
        self.client_eval(
            r#"
            (() => {
                const picker = __clastPicker;
                const cancel = picker.cancel;
                picker.cancel = (id) => {
                    picker.cancel = cancel;
                    const result = cancel(id);
                    alert('hold picker cancel');
                    return result;
                };
                return 'ok';
            })()
        "#,
        );
        let (context, tab) = (self.context.clone(), self.tab.clone());
        let mut cancel = queue_operation(self.runtime, async move {
            context.pick_cancel(&tab).await.unwrap()
        });
        let complete = wait(self.run_loop, || dialog.ivars().take());
        self.cancelled();
        {
            let _tokio = self.runtime.enter();
            assert!(
                cancel
                    .as_mut()
                    .poll(&mut TaskContext::from_waker(Waker::noop()))
                    .is_pending()
            );
        }

        let start = queue_operation(self.runtime, self.start_operation());
        let (dispatched, ready) = oneshot::channel();
        DispatchQueue::main().exec_async(move || dispatched.send(()).unwrap());
        run_on_worker(
            self.runtime,
            self.run_loop,
            async move { ready.await.unwrap() },
        );
        complete.call(());
        run_on_worker(self.runtime, self.run_loop, async move {
            cancel.await;
            start.await;
        });
        // SAFETY: this fixture owns the delegate assignment on the AppKit thread.
        unsafe { self.view.setUIDelegate(None) };
        let snapshot = self.snapshot();
        self.click("Add one");
        self.picked_button(&snapshot, "Add one");
        println!("a_stale_cancel_does_not_end_a_newer_pick passed");
    }

    fn enter_on_a_focused_button_picks_that_button(&mut self) {
        let count = "document.querySelector('h1').textContent";
        let before = self.eval(count);
        assert!(self.window.makeFirstResponder(Some(self.view)));
        self.eval(
            r#"
            document.body.prepend(document.createElement('input'));
            document.querySelector('button').focus();
            addEventListener('click', e => { window.pickerClickDetail = e.detail; }, true);
            'ok'
        "#,
        );
        assert_eq!(self.eval("document.activeElement.tagName"), "BUTTON");
        let snapshot = self.snapshot();
        self.start();
        let enter = NSString::from_str("\r");
        for kind in [NSEventType::KeyDown, NSEventType::KeyUp] {
            self.key(kind, &enter, 36);
        }
        self.picked_button(&snapshot, "Add one");
        assert_eq!(self.eval("String(window.pickerClickDetail)"), "undefined");
        assert_eq!(self.eval(count), before);
        println!("enter_on_a_focused_button_picks_that_button passed");
    }

    fn a_pick_reports_a_button_row_but_not_a_column_or_an_only_child(&mut self) {
        self.navigate("note-group.html");
        for (setup, expected) in [
            ("", true),
            (
                "Object.assign(document.querySelector('main').style, \
              { flexDirection: 'column', alignItems: 'start' });",
                false,
            ),
            (
                "document.querySelectorAll('main button:not(:first-child), body > p')\
              .forEach(el => el.remove());",
                false,
            ),
        ] {
            self.eval(&format!("{setup} 'ok'"));
            let snapshot = self.snapshot();
            self.start();
            self.click("Save");
            let event = wait(self.run_loop, || self.events.try_recv().ok());
            assert!(
                matches!(&event.kind, TabEventKind::Picked { r#ref, in_row, .. }
                    if *r#ref == button_ref(&snapshot.text, "Save") && *in_row == expected),
                "{setup:?}: {event:?}"
            );
        }
        println!("a_pick_reports_a_button_row_but_not_a_column_or_an_only_child passed");
    }

    fn shift_picks_and_arrow_navigation_leave_the_page_untouched(&mut self) {
        self.navigate("note-group.html");
        assert!(self.window.makeFirstResponder(Some(self.view)));
        self.eval(r#"
            document.body.innerHTML = '<main><section><button>One</button><button>Two</button></section><section><button>Three</button></section></main>';
            window.heard = [];
            for (const type of ['click', 'keydown', 'keypress', 'keyup']) {
                addEventListener(type, e => heard.push(e.type), true);
            }
            document.querySelector('section + section button').focus();
            'ok'
        "#);
        let snapshot = self.snapshot();
        let at = self.eval(
            r#"
            (() => {
                const r = document.querySelector('button').getBoundingClientRect();
                return JSON.stringify([r.x + r.width / 2, r.y + r.height / 2]);
            })()
        "#,
        );
        self.start();
        press_times(
            self.view,
            self.window,
            serde_json::from_str(&at).unwrap(),
            LEFT,
            1,
            NSEventModifierFlags::Shift,
        );
        let event = wait(self.run_loop, || self.events.try_recv().ok());
        assert!(
            matches!(&event.kind, TabEventKind::Picked { r#ref, extend: true, .. }
            if *r#ref == button_ref(&snapshot.text, "One")),
            "{event:?}"
        );

        self.start();
        // The new pick starts at One even though the page still focuses Three.
        for (code, characters, flags) in [
            (126, "\u{f700}", NSEventModifierFlags::empty()),
            (125, "\u{f701}", NSEventModifierFlags::empty()),
            (124, "\u{f703}", NSEventModifierFlags::empty()),
            (36, "\r", NSEventModifierFlags::Shift),
        ] {
            for kind in [NSEventType::KeyDown, NSEventType::KeyUp] {
                self.key_with_flags(kind, &NSString::from_str(characters), code, flags);
            }
        }
        let event = wait(self.run_loop, || self.events.try_recv().ok());
        assert!(
            matches!(&event.kind, TabEventKind::Picked { r#ref, extend: true, .. }
            if *r#ref == button_ref(&snapshot.text, "Two")),
            "{event:?}"
        );
        assert_eq!(self.eval("JSON.stringify(heard)"), "[]");
        println!("shift_picks_and_arrow_navigation_leave_the_page_untouched passed");
    }

    fn pagehide_removes_the_overlay_and_ends_the_pick(&mut self) {
        self.navigate("counter.html");
        self.eval(
            r#"
            addEventListener('pagehide', e => {
                window.cachedPickerPage = [e.isTrusted, e.persisted];
            }, { once: true });
            'ok'
        "#,
        );
        let before = self.eval("document.documentElement.outerHTML");
        let snapshot = self.snapshot();
        let revision = snapshot.revision;
        let marker = MarkerTarget {
            note: "n1".into(),
            r#ref: button_ref(&snapshot.text, "Add one").into(),
            ..MarkerTarget::default()
        };
        assert_eq!(
            self.set_markers(revision, vec![marker.clone()]).drawn,
            ["n1"]
        );
        assert!(self.marker_overlay().is_some());
        self.start();
        self.navigate("other.html");
        self.cancelled();
        assert!(self.marker_overlay().is_none());
        // Block this document's picker listener so only the native commit
        // invalidation can end the pick when going back.
        self.client_eval(
            "addEventListener('pagehide', e => e.stopImmediatePropagation(), true); 'ok'",
        );
        self.start();
        // SAFETY: the view and the native history API are used on the AppKit thread.
        assert!(unsafe { self.view.goBack() }.is_some());
        self.cancelled();
        wait(self.run_loop, || {
            // SAFETY: the fixture is on the AppKit thread.
            (!unsafe { self.view.isLoading() }).then_some(())
        });
        assert_eq!(
            self.eval("JSON.stringify(window.cachedPickerPage ?? null)"),
            "[true,true]"
        );
        let restored = self.snapshot();
        assert!(restored.revision > revision + 1);
        assert!(
            self.marker_overlay().is_none(),
            "cached page resurrected a badge"
        );
        assert_eq!(
            self.client_eval("typeof __clastPage.stopMarkers"),
            "undefined"
        );
        assert_eq!(
            self.set_markers(restored.revision, vec![marker]),
            MarkerPlacement::default(),
            "the cached document must not resurrect the old ref",
        );
        assert_eq!(self.eval("document.documentElement.outerHTML"), before);
        self.click("Add one");
        wait(self.run_loop, || {
            (self.eval("document.querySelector('h1').textContent") == "Count: 1").then_some(())
        });
        assert!(
            self.events.try_recv().is_err(),
            "navigation cancelled twice"
        );
        println!("pagehide_removes_the_overlay_and_ends_the_pick passed");
    }

    /// Neither the page, whose own `window` listener is older than the pick,
    /// nor a page in one of its frames hears of the press (#981, #751).
    fn no_page_sees_the_click_that_picks(&mut self) {
        self.navigate("counter.html");
        self.eval(
            r#"
            document.head.insertAdjacentHTML('beforeend', `<style>* { margin: 0 }
                body > * { position: absolute; left: 0; width: 200px; height: 40px; border: 0 }
                </style>`);
            window.heard = [];
            for (const type of ['pointerdown', 'mousedown', 'pointerup', 'mouseup', 'click',
                'auxclick', 'contextmenu'])
                addEventListener(type, (e) => heard.push(type), true);
            addEventListener('message', (e) => heard.push(e.data));
            const button = `<style>* { margin: 0 }</style>
                <button style='width: 200px; height: 40px'`;
            document.body.innerHTML = `
                <button id=off disabled style='top: 0'>off</button>
                <iframe id=same style='top: 50px'
                    srcdoc="${button} onmousedown='parent.heard.push(1)'>in</button>"></iframe>
                <iframe id=other style='top: 100px' src="data:text/html,${encodeURIComponent(
                    button + ` onmousedown='parent.postMessage(2, "*")'>in</button>`)}"></iframe>
                <video id=film controls style='top: 150px'></video>
                <button id=on style='top: 200px'>on</button>`;
            document.body.insertAdjacentHTML('beforeend', '<i id=loaded hidden></i>');
            Promise.all([...document.querySelectorAll('iframe')].map(
                (frame) => new Promise((done) => frame.onload = done)
            )).then(() => { loaded.title = 'yes'; });
            'ok'
        "#,
        );
        wait(self.run_loop, || {
            (self.eval("loaded.title") == "yes").then_some(())
        });
        for (id, y) in [
            ("off", 20.0),
            ("same", 70.0),
            ("other", 120.0),
            ("film", 170.0),
            ("on", 220.0),
        ] {
            self.start();
            let at = [20.0, y];
            press_at(self.view, self.window, at, RIGHT);
            press_at(self.view, self.window, at, LEFT);
            let (.., anchor) = picked(self.run_loop, self.tab, &mut self.events);
            let anchor = anchor.expect("an anchor");
            assert!(anchor.contains(&format!("\"{id}\"")), "{id}: {anchor}");
            // The second press of a double-click, with the pick over.
            press_times(
                self.view,
                self.window,
                at,
                LEFT,
                2,
                NSEventModifierFlags::empty(),
            );
        }
        assert_eq!(self.eval("JSON.stringify(heard)"), "[]");
        // A press belongs to the pick it was made for, not to the next.
        let [down, up] = LEFT;
        self.start();
        press_at(self.view, self.window, [20.0, 220.0], [down]);
        let (context, tab) = (self.context.clone(), self.tab.clone());
        run_on_worker(self.runtime, self.run_loop, async move {
            context.pick_cancel(&tab).await.unwrap();
        });
        self.cancelled();
        self.start();
        press_at(self.view, self.window, [20.0, 220.0], [up]);
        assert_eq!(self.eval("JSON.stringify(heard)"), "[]");
        press_at(self.view, self.window, [20.0, 20.0], LEFT);
        let (.., anchor) = picked(self.run_loop, self.tab, &mut self.events);
        let anchor = anchor.expect("an anchor");
        assert!(anchor.contains("\"off\""), "{anchor}");
        // The page has its clicks again, also in a frame.
        press_at(self.view, self.window, [20.0, 70.0], LEFT);
        wait(self.run_loop, || {
            (self.eval("JSON.stringify(heard)") == "[1]").then_some(())
        });
        press_at(self.view, self.window, [20.0, 220.0], LEFT);
        wait(self.run_loop, || {
            self.eval("JSON.stringify(heard)")
                .ends_with("\"click\"]")
                .then_some(())
        });
        println!("no_page_sees_the_click_that_picks passed");
    }

    /// The page hears of no move over a disabled button or a frame.
    fn the_highlight_reaches_a_disabled_button_and_a_frame(&mut self) {
        self.client_eval(
            "(() => { const attach = Element.prototype.attachShadow;
            Element.prototype.attachShadow = function (init) {
                return (globalThis.overlay = attach.call(this, init));
            }; return 'ok'; })()",
        );
        self.start();
        for (y, top) in [
            (220.0, "200px"),
            (20.0, "0px"),
            (220.0, "200px"),
            (70.0, "50px"),
        ] {
            let (context, tab) = (self.context.clone(), self.tab.clone());
            run_on_worker(self.runtime, self.run_loop, async move {
                let moved = Mouse::Move {
                    at: [20.0, y],
                    held: false,
                };
                context.mouse(&tab, moved).await.unwrap();
            });
            assert_eq!(self.client_eval("overlay.firstChild.style.top"), top, "{y}");
        }
        let (context, tab) = (self.context.clone(), self.tab.clone());
        run_on_worker(self.runtime, self.run_loop, async move {
            context.pick_cancel(&tab).await.unwrap();
        });
        self.cancelled();
        println!("the_highlight_reaches_a_disabled_button_and_a_frame passed");
    }

    fn closes_tab(&mut self) {
        let html = "document.documentElement.outerHTML";
        let before = self.eval(html);
        self.start();
        assert_ne!(self.eval(html), before);
        let (context, tab) = (self.context.clone(), self.tab.clone());
        run_on_worker(self.runtime, self.run_loop, async move {
            context.close_tab(&tab).await.unwrap()
        });
        // A host can still retain the detached view. The script round trip
        // checks teardown and gives any late script report time to arrive.
        assert_eq!(self.eval(html), before);
        let stray = self.events.try_recv();
        assert!(
            matches!(stray, Err(broadcast::error::TryRecvError::Empty)),
            "event after close: {stray:?}"
        );
        println!("closes_tab passed (overlay removed and no picker event)");
    }
}

fn queue_operation<F: Future>(runtime: &Runtime, operation: F) -> Pin<Box<F>> {
    let _tokio = runtime.enter();
    let mut operation = Box::pin(operation);
    let mut cx = TaskContext::from_waker(Waker::noop());
    assert!(operation.as_mut().poll(&mut cx).is_pending());
    operation
}

define_class!(
    // SAFETY: NSObject supports subclassing and WebKit invokes its UI delegate on AppKit.
    #[unsafe(super(NSObject))]
    #[thread_kind = MainThreadOnly]
    #[ivars = Cell<Option<RcBlock<dyn Fn()>>>]
    struct CancelDialog;

    unsafe impl NSObjectProtocol for CancelDialog {}

    unsafe impl WKUIDelegate for CancelDialog {
        #[unsafe(method(webView:runJavaScriptAlertPanelWithMessage:initiatedByFrame:completionHandler:))]
        fn alert(&self, _: &WKWebView, message: &NSString, _: &WKFrameInfo, complete: &DynBlock<dyn Fn()>) {
            assert_eq!(message.to_string(), "hold picker cancel");
            self.ivars().set(Some(complete.copy()));
        }
    }
);

impl CancelDialog {
    fn new(mtm: MainThreadMarker) -> Retained<Self> {
        let this = Self::alloc(mtm).set_ivars(Cell::default());
        // SAFETY: the allocated NSObject is initialized exactly once.
        unsafe { msg_send![super(this), init] }
    }
}

fn watch_console(run_loop: &NSRunLoop, view: &WKWebView) {
    // The engine records the page's console, not that of the picker's world.
    eval_in_world(
        run_loop,
        view,
        r#"
        (() => {
            const messages = globalThis.pickerConsole = [];
            for (const method of ['log', 'debug', 'info', 'warn', 'error', 'assert', 'trace']) {
                const original = console[method];
                console[method] = (...args) => {
                    messages.push(method);
                    original.apply(console, args);
                };
            }
            addEventListener('error', e => messages.push(e.message));
            addEventListener('unhandledrejection', e => messages.push(String(e.reason)));
            return 'ok';
        })()
    "#,
        true,
    );
}

fn button_ref<'a>(text: &'a str, name: &str) -> &'a str {
    let role = format!(" - button \"{name}\" [ref=");
    let line = text
        .lines()
        .find(|line| line.contains(&role))
        .unwrap_or_else(|| panic!("missing {name} in {text}"));
    super::ref_of(line)
}

fn click_button(run_loop: &NSRunLoop, view: &WKWebView, window: &NSWindow, name: &str) {
    let name = serde_json::to_string(name).unwrap();
    let point = eval(
        run_loop,
        view,
        &format!(
            r#"
        (() => {{
            const button = [...document.querySelectorAll('button')]
                .find(node => node.textContent.trim() === {name});
            const r = button.getBoundingClientRect();
            return JSON.stringify([r.x + r.width / 2, r.y + r.height / 2]);
        }})()
    "#
        ),
    );
    click_at(view, window, &point);
}

fn click_at(view: &WKWebView, window: &NSWindow, point: &str) {
    press_at(view, window, serde_json::from_str(point).unwrap(), LEFT);
}

const LEFT: [NSEventType; 2] = [NSEventType::LeftMouseDown, NSEventType::LeftMouseUp];
const RIGHT: [NSEventType; 2] = [NSEventType::RightMouseDown, NSEventType::RightMouseUp];

fn press_at<const N: usize>(
    view: &WKWebView,
    window: &NSWindow,
    at: [f64; 2],
    button: [NSEventType; N],
) {
    press_times(view, window, at, button, 1, NSEventModifierFlags::empty());
}

fn press_times<const N: usize>(
    view: &WKWebView,
    window: &NSWindow,
    [x, y]: [f64; 2],
    button: [NSEventType; N],
    clicks: isize,
    flags: NSEventModifierFlags,
) {
    let local_y = if view.isFlipped() {
        y
    } else {
        view.bounds().size.height - y
    };
    let point = view.convertPoint_toView(NSPoint::new(x, local_y), None);
    for kind in button {
        let event = NSEvent::mouseEventWithType_location_modifierFlags_timestamp_windowNumber_context_eventNumber_clickCount_pressure(
            kind, point, flags, 0.0, window.windowNumber(), None, 0, clicks, 1.0,
        ).unwrap();
        window.sendEvent(&event);
    }
}

fn picked(
    run_loop: &NSRunLoop,
    tab: &TabId,
    events: &mut broadcast::Receiver<TabEvent>,
) -> (String, u64, Option<String>) {
    let event = wait(run_loop, || events.try_recv().ok());
    assert_eq!(&event.tab, tab);
    let TabEventKind::Picked {
        r#ref,
        bounds,
        revision,
        anchor,
        ..
    } = event.kind
    else {
        panic!("native input did not pick: {event:?}");
    };
    assert!(bounds.width > 0.0 && bounds.height > 0.0);
    (r#ref, revision, anchor)
}
