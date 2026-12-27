//! An element's screenshot leaves the page where the person scrolled it
//! (#795), and still shows the whole element.

use std::time::{Duration, Instant};

use clast_browser_engine::{Area, Context, DriveInput, Engine, PageScriptValue, TabId};
use clast_browser_engine_chromium::{
    Chromium, ChromiumContext, LaunchOptions, default_cache_dir, ensure_chrome,
};
use serde_json::{Value, json};

use super::element_page::{PAGE, SCROLL, SCROLLED, assert_whole, decode};

async fn launch() -> Chromium {
    launch_at(None).await
}

/// At `scale` pixels per CSS pixel, as on a dense display.
async fn launch_at(scale: Option<f64>) -> Chromium {
    let exe = tokio::task::spawn_blocking(|| ensure_chrome(&default_cache_dir()))
        .await
        .unwrap()
        .unwrap();
    let opts = LaunchOptions {
        no_sandbox: std::env::var_os("CLAST_BROWSER_NO_SANDBOX").is_some_and(|v| v == "1"),
        scale,
        ..LaunchOptions::default()
    };
    Chromium::launch(&exe, &opts).await.unwrap()
}

async fn eval(context: &ChromiumContext, tab: &TabId, script: &str) -> Value {
    let answer = context.run_page_script(tab, script, Duration::from_secs(5));
    match answer.await.unwrap().1 {
        PageScriptValue::Returned(value) => value,
        other => panic!("{script}: {other:?}"),
    }
}

/// [`PAGE`] where the person scrolled it, and the ref of each of `names`.
async fn scrolled<const N: usize>(
    context: &ChromiumContext,
    names: [&str; N],
) -> (TabId, [Area; N]) {
    let tab = context.open_tab(Some(PAGE)).await.unwrap();
    // What `content-visibility: auto` skips is listed once it was drawn.
    let deadline = Instant::now() + Duration::from_secs(5);
    let areas = loop {
        let text = context.snapshot(&tab).await.unwrap().text;
        let found = names.map(|name| {
            let line = text
                .lines()
                .find(|line| line.contains(&format!("{name:?} [ref=")))?;
            let r = line.split("[ref=").nth(1)?.split(']').next()?;
            Some(Area::Element(r.to_owned()))
        });
        if found.iter().all(Option::is_some) {
            break found.map(Option::unwrap);
        }
        assert!(Instant::now() < deadline, "{names:?} are not all in {text}");
        tokio::time::sleep(Duration::from_millis(20)).await;
    };
    let at = eval(context, &tab, &format!("{SCROLL} {SCROLLED}")).await;
    assert_eq!(at, json!([100, 4304, 0, 0, 7, 11, 3, 5]));
    // `skipped` is dropped from the picture a frame later.
    eval(
        context,
        &tab,
        "new Promise(done => requestAnimationFrame(() => setTimeout(() => done(1), 50)))",
    )
    .await;
    (tab, areas)
}

#[tokio::test]
async fn an_elements_screenshot_leaves_the_page_where_it_was_scrolled() {
    shows_each_element_and_leaves_the_page(launch().await).await;
}

#[tokio::test]
async fn an_elements_screenshot_leaves_the_page_of_a_dense_display() {
    shows_each_element_and_leaves_the_page(launch_at(Some(2.0)).await).await;
}

async fn shows_each_element_and_leaves_the_page(chromium: Chromium) {
    let context = chromium.create_context().await.unwrap();
    let names = [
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
        "flipped",
        "path",
        "tight",
        "zoomed",
        "slotted",
    ];
    let (tab, areas) = scrolled(&context, names).await;
    for (name, area) in names.iter().zip(&areas) {
        let shot = context.screenshot(&tab, area).await.unwrap();
        assert_whole(&shot.png, name);
        let at = eval(&context, &tab, SCROLLED).await;
        assert_eq!(at, json!([100, 4304, 0, 0, 7, 11, 3, 5]), "{name}");
    }
    let bare = "document.querySelector('.bare').hasAttribute('style')";
    assert_eq!(eval(&context, &tab, bare).await, json!(false));
    for (name, was) in [
        (
            "insist",
            "position:absolute;top:800px;width:80px;height:60px;overflow-x:visible",
        ),
        (
            "mixed",
            "position:absolute;top:1000px;width:80px;height:60px;--y:visible;\
             overflow:var(--y)!important;overflow-x:visible!important",
        ),
        (
            "clipped",
            "position:absolute;top:1100px;width:80px;height:60px;--y:hidden;\
             overflow:var(--y)!important;overflow-x:clip!important",
        ),
        (
            "unfiltered",
            "--shown:visible;--seen:1;overflow:var(--shown)!important",
        ),
    ] {
        let style = format!("document.querySelector('.{name}').getAttribute('style')");
        let style = eval(&context, &tab, &style).await;
        let style = style.as_str().unwrap().replace(' ', "");
        assert_eq!(style.trim_end_matches(';'), was);
    }
}

/// The box around the turned part holds the box around the element, and yet
/// the part cuts it off.
#[tokio::test]
async fn an_element_in_a_turned_part_shows() {
    let chromium = launch().await;
    let context = chromium.create_context().await.unwrap();
    let (tab, [turned]) = scrolled(&context, ["turned"]).await;
    let png = context.screenshot(&tab, &turned).await.unwrap().png;
    let (.., pixels) = decode(&png);
    let green = pixels.iter().filter(|p| **p == [0, 200, 0]).count();
    assert!((330..=420).contains(&green), "{green} of 400 pixels");
}

/// The page, and a part whose own element is captured, which moves for it.
#[tokio::test]
async fn a_person_scrolls_on_while_an_element_is_captured_over_and_over() {
    let chromium = launch().await;
    let context = chromium.create_context().await.unwrap();
    for (name, at, scroll, end) in [
        ("item", [210.0, 400.0], "list.scrollTop", 1000),
        ("top", [20.0, 20.0], "scrollY", 5304),
    ] {
        // A tab each: Chromium sends the next wheel to the part it last scrolled.
        let (tab, [area]) = scrolled(&context, [name]).await;
        let wheel = async {
            for _ in 0..10 {
                let down = DriveInput::Wheel(at, [0.0, 100.0]);
                context.drive(&tab, &down).await.unwrap();
                tokio::time::sleep(Duration::from_millis(37)).await;
            }
        };
        let mut wheel = std::pin::pin!(wheel);
        loop {
            tokio::select! {
                () = &mut wheel => break,
                shot = context.screenshot(&tab, &area) => match shot {
                    Ok(shot) => assert_whole(&shot.png, name),
                    // Scrolling the part moves the element off its picture.
                    Err(error) if name == "item" && error.to_string().contains("retry") => {}
                    Err(error) => panic!("{name}: {error}"),
                }
            }
        }
        let deadline = Instant::now() + Duration::from_secs(5);
        while eval(&context, &tab, scroll).await != json!(end) {
            let at = eval(&context, &tab, scroll).await;
            assert!(Instant::now() < deadline, "{name}: stopped at {at}");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }
}

#[tokio::test]
async fn a_part_scrolled_while_it_shows_an_element_keeps_that_distance() {
    let chromium = launch().await;
    let context = chromium.create_context().await.unwrap();
    let (tab, [item]) = scrolled(&context, ["item"]).await;
    // As the person's own scroll would, when the part has moved for the capture.
    let scroll = "list.onscroll = () => { \
                    window.moved = list.scrollTop; list.onscroll = null; list.scrollBy({top: 50, behavior: 'instant'}) }; 1";
    eval(&context, &tab, scroll).await;
    let error = context.screenshot(&tab, &item).await.unwrap_err();
    assert!(error.to_string().contains("retry"), "{error}");
    let at = eval(&context, &tab, "[moved, list.scrollLeft, list.scrollTop]").await;
    assert_eq!(at, json!([1155, 0, 50]));
    assert_whole(&context.screenshot(&tab, &item).await.unwrap().png, "item");
}

/// A watch takes pictures of the view in between.
#[tokio::test]
async fn a_picture_of_the_view_never_shows_a_part_moved_for_an_element() {
    let chromium = launch().await;
    let context = chromium.create_context().await.unwrap();
    let (tab, [item]) = scrolled(&context, ["item"]).await;
    let still = context.screenshot(&tab, &Area::Viewport).await.unwrap().png;
    for _ in 0..15 {
        let (shot, view) = tokio::join!(
            context.screenshot(&tab, &item),
            context.screenshot(&tab, &Area::Viewport)
        );
        assert_whole(&shot.unwrap().png, "item");
        assert!(view.unwrap().png == still, "the part was moved");
    }
}
