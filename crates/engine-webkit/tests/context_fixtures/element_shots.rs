//! An element's screenshot leaves the page where the person scrolled it
//! (#808), and still shows the whole element.

use std::sync::Arc;
use std::time::{Duration, Instant};

use clast_browser_engine::{Area, Context, Engine, EngineError, Result, TabId};
use clast_browser_engine_webkit::{CapturedShot, WebKitContext, WebKitEngine};
use objc2::MainThreadMarker;
use objc2::rc::Retained;
use objc2_foundation::{NSPoint, NSRect, NSRunLoop, NSSize};
use objc2_web_kit::WKWebView;
use tokio::runtime::Runtime;

use super::element_page::{PAGE, SCROLL, SCROLLED, assert_whole, decode};
use super::support::eval_in_world;
use super::{eval, fixture_url, ref_of, run_on_worker};

const AT: &str = "[100,4304,0,0,7,11,3,5]";

pub(super) fn exercise_element_shots(
    mtm: MainThreadMarker,
    runtime: &Runtime,
    run_loop: &NSRunLoop,
) {
    let engine = WebKitEngine::new(mtm);
    let (context, tab) = run_on_worker(runtime, run_loop, async move {
        let context = engine.create_context().await.unwrap();
        let tab = context.open_tab(None).await.unwrap();
        (Arc::new(context), tab)
    });
    let view = context.view(mtm, &tab).unwrap();
    view.setFrame(NSRect::new(NSPoint::ZERO, NSSize::new(1280.0, 720.0)));
    let (shared, id) = (context.clone(), tab.clone());
    let snapshot = run_on_worker(runtime, run_loop, async move {
        shared.navigate(&id, PAGE).await.unwrap();
        shared.snapshot(&id).await.unwrap().text
    });
    let mut page = Page {
        context,
        tab,
        view,
        snapshot,
        runtime,
        run_loop,
    };
    // `tight` has no room for a scrollbar.
    page.eval(&format!(
        "document.head.insertAdjacentHTML('beforeend', '<style>.part{{scrollbar-width:none}}</style>'); \
         {SCROLL} ''"
    ));
    assert_eq!(page.scrolled(), AT);

    page.shows_each_element_and_leaves_the_page();
    page.keeps_what_the_person_scrolls_meanwhile();
    page.puts_a_part_back_after_a_refused_capture();
    page.draws_a_canvas_in_its_own_colors();
    page.puts_back_only_its_own_changes();
    page.shows_no_fixed_bar_over_an_element_out_of_view();
}

struct Page<'a> {
    context: Arc<WebKitContext>,
    tab: TabId,
    view: Retained<WKWebView>,
    snapshot: String,
    runtime: &'a Runtime,
    run_loop: &'a NSRunLoop,
}

impl Page<'_> {
    fn eval(&self, script: &str) -> String {
        eval(self.run_loop, &self.view, script)
    }

    fn scrolled(&self) -> String {
        self.eval(&format!("JSON.stringify({SCROLLED})"))
    }

    fn read_again(&mut self) {
        let (context, tab) = (self.context.clone(), self.tab.clone());
        self.snapshot = run_on_worker(self.runtime, self.run_loop, async move {
            context.snapshot(&tab).await.unwrap().text
        });
    }

    fn shoot(&self, name: &str, css: bool) -> Result<CapturedShot> {
        let line = format!("{name:?} [ref=");
        let line = self.snapshot.lines().find(|l| l.contains(&line)).unwrap();
        let area = Area::Element(ref_of(line).to_owned());
        let (context, tab) = (self.context.clone(), self.tab.clone());
        run_on_worker(self.runtime, self.run_loop, async move {
            context.capture(&tab, area, css).await
        })
    }

    fn shows_each_element_and_leaves_the_page(&self) {
        // A declaration set and put back can change its place in the text.
        let styles = "JSON.stringify(Array.from(document.querySelectorAll('[style], .bare'), \
                      (n) => n.getAttribute('style')?.replace(/ /g, '').split(';').filter(Boolean).sort()))";
        // The page edits `unfiltered` the first time.
        self.shoot("unfiltered", true).unwrap();
        let before = self.eval(styles);
        for name in [
            "top",
            "skipped",
            "section",
            "insisted",
            "bare",
            "mixed",
            "clipped",
            "unfiltered",
            "shadow",
            "form",
            "edge",
            "aside",
            "nested",
            "fixed",
            "item",
            "flipped",
            "path",
            "tight",
            "zoomed",
        ] {
            // Twice: a section is skipped only once WebKit has drawn the page.
            for css in [true, false] {
                let shot = self.shoot(name, css).unwrap();
                assert_whole(&shot.png, name);
                assert_eq!(self.scrolled(), AT, "{name}");
            }
        }
        assert_eq!(self.eval(styles), before);

        // The box around the turned part holds the box around the element,
        // and yet the part cuts it off.
        let (.., pixels) = decode(&self.shoot("turned", true).unwrap().png);
        let green = pixels.iter().filter(|p| p[1] > 150 && p[0] < 100).count();
        assert!((330..=420).contains(&green), "{green} of 400 pixels");
        assert_eq!(self.scrolled(), AT);

        // Only the part in the closed shadow root stays moved (#1002).
        assert_whole(&self.shoot("slotted", true).unwrap().png, "slotted");
        let at = self.scrolled();
        assert!(at.starts_with("[100,4304,0,0,7,11,") && at != AT, "{at}");
        self.eval("panel.scrollTo(3, 5); ''");
        assert_eq!(self.scrolled(), AT);
        println!("an_elements_screenshot_leaves_the_page_where_it_was_scrolled passed");
    }

    /// The page scrolls as the person would, a little at a time, while one
    /// capture follows the other.
    fn keeps_what_the_person_scrolls_meanwhile(&self) {
        for (name, scrolls, at) in [
            ("item", "list", "list.scrollTop"),
            ("top", "window", "scrollY - 4304"),
        ] {
            self.eval(&format!(
                "window.steps = 0; window.by = setInterval(() => {{ steps++; \
                 {scrolls}.scrollBy({{top: 1, behavior: 'instant'}}) }}, 1); ''"
            ));
            // A view in no window runs its timers slowly.
            let deadline = Instant::now() + Duration::from_secs(10);
            let mut shots = 0;
            while self.eval("String(steps > 20)") == "false" || shots < 20 {
                assert!(Instant::now() < deadline, "{name}: {shots} shots");
                shots += 1;
                match self.shoot(name, true) {
                    Ok(shot) => assert_whole(&shot.png, name),
                    // Scrolling the part moves the element off its picture.
                    Err(error) if name == "item" && error.to_string().contains("retry") => {}
                    Err(error) => panic!("{name}: {error}"),
                }
            }
            let end = format!("clearInterval(by); String({at} - steps)");
            assert_eq!(self.eval(&end), "0", "{name}");
        }
        self.eval(&format!(
            "list.scrollTo({{top: 0, behavior: 'instant'}}); {SCROLL} ''"
        ));
        assert_eq!(self.scrolled(), AT);
        println!("a_person_scrolls_on_while_an_element_is_captured_over_and_over passed");
    }

    fn puts_a_part_back_after_a_refused_capture(&self) {
        self.eval(
            "const item = document.querySelector('[aria-label=item]'); \
             item.style.width = '5000px'; ''",
        );
        let shot = self.shoot("item", true).map(|shot| shot.png.len());
        assert!(
            matches!(&shot, Err(EngineError::CannotCapture(why)) if why.contains("too large")),
            "{shot:?}"
        );
        assert_eq!(self.scrolled(), AT);
        assert_eq!(
            self.eval("JSON.stringify([list.scrollLeft, list.scrollTop])"),
            "[0,0]"
        );
        println!("a_refused_element_screenshot_puts_the_page_back passed");
    }

    /// A drawing holds a canvas as an image, unlike a plain background.
    fn draws_a_canvas_in_its_own_colors(&mut self) {
        self.eval(
            "document.body.insertAdjacentHTML('beforeend', '<canvas role=button \
             aria-label=canvas width=80 height=60 style=\"position:absolute;top:2000px\">'); \
             const drawing = document.querySelector('canvas').getContext('2d'); \
             drawing.fillStyle = 'rgb(255,0,0)'; drawing.fillRect(0, 0, 80, 60); ''",
        );
        self.read_again();
        let (.., pixels) = decode(&self.shoot("canvas", true).unwrap().png);
        assert!(
            pixels.iter().all(|pixel| *pixel == [255, 0, 0]),
            "{:?}",
            pixels[0]
        );
        println!("a_drawn_canvas_keeps_its_colors passed");
    }

    fn puts_back_only_its_own_changes(&self) {
        // The page hides the section as soon as it is shown for the capture.
        self.eval(
            "const hidden = document.querySelector('[aria-label=section]'); \
             const hide = new MutationObserver(() => { hide.disconnect(); \
               hidden.style.contentVisibility = 'hidden' }); \
             hide.observe(hidden, {attributes: true}); ''",
        );
        let _ = self.shoot("section", true);
        assert_eq!(self.eval("hidden.style.contentVisibility"), "hidden");
        // The same value without `!important`, and one axis of `overflow`.
        self.eval(
            "const mixed = document.querySelector('.mixed'); \
             const edit = new MutationObserver(() => { edit.disconnect(); \
               mixed.style.setProperty('content-visibility', 'visible'); \
               mixed.style.setProperty('overflow-x', 'hidden') }); \
             edit.observe(mixed, {attributes: true}); ''",
        );
        let _ = self.shoot("mixed", true);
        assert_eq!(
            self.eval(
                "String(['content-visibility', 'overflow-x'].map((name) => \
                 mixed.style.getPropertyValue(name) + mixed.style.getPropertyPriority(name)))"
            ),
            "visible,hidden"
        );

        // An earlier capture's changes go first, and when the page is left.
        let left_behind = || {
            let script = "list.scrollTo({top: 50, behavior: 'instant'}); \
                          globalThis.__clastRevealed = { capture: 0, shown: [], styled: [], \
                            moved: [{ part: list, left: 0, top: -50 }] }; ''";
            let script = script.replace("list", "document.getElementById('list')");
            eval_in_world(self.run_loop, &self.view, &script, true);
            assert_eq!(self.eval("String(list.scrollTop)"), "50");
        };
        left_behind();
        assert_whole(&self.shoot("top", true).unwrap().png, "top");
        assert_eq!(self.eval("String(list.scrollTop)"), "0");
        left_behind();
        self.eval("dispatchEvent(new PageTransitionEvent('pagehide')); ''");
        assert_eq!(
            self.eval("String(list.scrollTop)"),
            "50",
            "a page's own event"
        );
        self.eval("window.kept = true; ''");
        let (context, tab) = (self.context.clone(), self.tab.clone());
        run_on_worker(self.runtime, self.run_loop, async move {
            let other = fixture_url("counter.html");
            context.navigate(&tab, &other).await.unwrap();
            context.back(&tab).await.unwrap();
        });
        assert_eq!(self.eval("String([window.kept, list.scrollTop])"), "true,0");
        println!("an_element_screenshot_puts_back_only_its_own_changes passed");
    }

    /// Bars at the top and the bottom of the view, and an element fixed in it
    /// that its edge cuts.
    fn shows_no_fixed_bar_over_an_element_out_of_view(&mut self) {
        let bar = "position:fixed;left:0;right:0;height:64px;background:rgb(0,200,0);z-index:9";
        self.eval(&format!(
            "document.body.innerHTML = `<div style='top:0;{bar}'></div>\
             <div style='bottom:0;{bar}'></div>\
             <button aria-label=above style='top:1000px;left:300px'></button>\
             <button aria-label=below style='top:6000px;left:300px'></button>\
             <button aria-label=cut style='position:fixed;top:690px;z-index:10'></button>`; ''"
        ));
        self.read_again();
        for name in ["above", "below", "cut"] {
            assert_whole(&self.shoot(name, true).unwrap().png, name);
            assert_eq!(self.eval("String([scrollX, scrollY])"), "100,4304");
        }
        println!("a_fixed_bar_stays_off_an_element_out_of_view passed");
    }
}
