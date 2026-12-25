//! An element's screenshot leaves the page where the person scrolled it
//! (#795), and still shows the whole element.

use std::time::{Duration, Instant};

use clast_browser_engine::{Area, Context, DriveInput, Engine, PageScriptValue, TabId};
use clast_browser_engine_chromium::{
    Chromium, ChromiumContext, LaunchOptions, default_cache_dir, ensure_chrome,
};
use serde_json::{Value, json};

/// Buttons of 80 by 60 with a blue border and a red fill. The person looks at
/// [100, 4304]: `edge` is cut by the top of the view, and `skipped`, `section`
/// and what `shadow` holds are not drawn out of view. `nested` is cut off by
/// two parts that scroll, `flipped` and `path` by one that shows upside down,
/// `tight` by one with a pixel to spare that starts on the right, and
/// `slotted` by one in a closed shadow root inside another. The page edits the
/// style of `unfiltered` as soon as someone else does.
const PAGE: &str = "data:text/html,<style>\
    *{margin:0} body{height:9000px;width:3000px}\
    button{all:unset;box-sizing:border-box;position:absolute;width:80px;height:60px;\
      background:rgb(255,0,0);border:5px solid rgb(0,0,255)}\
    .part{position:absolute;overflow:auto;width:200px;height:150px;scroll-behavior:smooth}\
    .part>div{position:relative;width:900px;height:2000px}\
    .insist{content-visibility:auto !important}\
    .bare{position:absolute;top:900px;width:80px;height:60px}\
    .unfiltered{content-visibility:auto;filter:none !important;width:80px;height:60px}\
    </style>\
    <button aria-label=top style='left:40px;top:30px'></button>\
    <div style='content-visibility:auto;position:absolute;top:200px;width:300px;height:200px'>\
      <button aria-label=skipped style='left:40px;top:30px'></button></div>\
    <div style='position:absolute;top:500px;width:300px;padding-top:100px'>\
      <div role=button aria-label=section tabindex=0 \
        style='content-visibility:auto;width:80px;height:60px'>\
        <button tabindex=-1 style='left:0;top:0'></button></div></div>\
    <div role=button aria-label=insisted tabindex=0 class=insist \
      style='position:absolute;top:800px;width:80px;height:60px;overflow-x:visible'>\
      <button tabindex=-1 style='left:0;top:0'></button></div>\
    <div role=button aria-label=bare tabindex=0 class='insist bare'>\
      <button tabindex=-1 style='left:0;top:0'></button></div>\
    <div role=button aria-label=mixed tabindex=0 class='insist mixed' \
      style='position:absolute;top:1000px;width:80px;height:60px;--y:visible;\
        overflow:var(--y) !important;overflow-x:visible !important'>\
      <button tabindex=-1 style='left:0;top:0'></button></div>\
    <div role=button aria-label=clipped tabindex=0 class='insist clipped' \
      style='position:absolute;top:1100px;width:80px;height:60px;--y:hidden;\
        overflow:var(--y) !important;overflow-x:clip !important'>\
      <button tabindex=-1 style='left:0;top:0'></button></div>\
    <div style='position:absolute;left:400px;top:500px;width:300px;padding-top:100px'>\
      <div role=button aria-label=unfiltered tabindex=0 class=unfiltered \
        style='--shown:visible;overflow:var(--shown) !important'>\
        <button tabindex=-1 style='left:0;top:0'></button></div></div>\
    <widget-card role=button aria-label=shadow tabindex=0 \
      style='position:absolute;left:400px;top:200px;width:80px;height:60px'></widget-card>\
    <button aria-label=edge style='left:140px;top:4270px'></button>\
    <button aria-label=aside style='left:2500px;top:8000px'></button>\
    <div class=part id=outer style='left:300px;top:4400px;width:300px;height:250px'><div>\
      <div class=part id=inner style='left:20px;top:900px'><div>\
        <button aria-label=nested style='left:500px;top:1200px'></button>\
        <button aria-label=fixed style='position:fixed;left:20px;top:300px'></button>\
      </div></div></div></div>\
    <div class=part id=list style='left:300px;top:4700px'><div>\
      <button aria-label=item style='left:500px;top:1200px'></button></div></div>\
    <form class=part style='left:600px;top:4400px;transform:scale(-1,-1)'><div>\
      <input name=scrollBy><input name=scrollTo><input name=animate>\
      <button aria-label=flipped style='left:500px;top:1200px'></button></div></form>\
    <div class=part style='left:1200px;top:4400px;offset-path:path(\"M0 0L-100 0\")'><div>\
      <button aria-label=path style='left:500px;top:1200px'></button></div></div>\
    <div class=part style='left:1500px;top:4400px;width:81px;height:61px;border:9px solid;\
      border-left-width:30px;direction:rtl'><div>\
      <button aria-label=tight style='left:500px;top:1200px'></button></div></div>\
    <div class=part style='left:900px;top:2350px;zoom:2'><div>\
      <button aria-label=zoomed style='left:1000px;top:2400px;zoom:.5'></button></div></div>\
    <slot-card style='position:absolute;left:900px;top:4400px'>\
      <button aria-label=slotted style='left:500px;top:1200px'></button></slot-card>\
    <form role=button aria-label=form tabindex=0 style='position:absolute;left:600px;top:200px;\
      width:80px;height:60px'><input type=hidden name=querySelectorAll>\
      <button tabindex=-1 style='left:0;top:0'></button></form>\
    <div class=part style='left:500px;top:4700px;width:200px;height:200px;transform:rotate(45deg)'>\
      <div><b role=button aria-label=turned tabindex=0 style='position:absolute;left:210px;top:90px;\
        width:20px;height:20px;background:rgb(0,200,0)'></b></div></div>\
    <script>\
      const root = document.querySelector('widget-card').attachShadow({mode: 'open'});\
      root.innerHTML = `<div style='content-visibility:auto;height:60px'><div style='box-sizing:\
        border-box;height:60px;background:rgb(255,0,0);border:5px solid rgb(0,0,255)'></div></div>`;\
      const card = document.querySelector('slot-card').attachShadow({mode: 'closed'});\
      card.innerHTML = `<slot-part><slot></slot></slot-part>`;\
      const part = card.firstChild.attachShadow({mode: 'closed'});\
      part.innerHTML = `<div style='position:relative;overflow:auto;width:200px;height:150px'>\
        <div style='width:900px;height:2000px'><slot></slot></div></div>`;\
      var panel = part.firstChild;\
      const own = document.querySelector('.unfiltered');\
      const watch = new MutationObserver(() => {\
        watch.disconnect(); own.style.setProperty('--seen', 1) });\
      watch.observe(own, {attributes: true})\
    </script>";

/// Where the page and three of its parts are scrolled to.
const SCROLLED: &str = "[scrollX, scrollY, outer.scrollLeft, outer.scrollTop, \
    inner.scrollLeft, inner.scrollTop, panel.scrollLeft, panel.scrollTop]";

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
    let scroll = "scrollTo(100, 4304); panel.scrollTo(3, 5); \
                  inner.scrollTo({left: 7, top: 11, behavior: 'instant'});";
    let at = eval(context, &tab, &format!("{scroll} {SCROLLED}")).await;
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

/// Width, height and pixels, row by row.
fn decode(png: &[u8]) -> (u32, u32, Vec<[u8; 3]>) {
    let mut reader = png::Decoder::new(std::io::Cursor::new(png))
        .read_info()
        .unwrap();
    let mut pixels = vec![0; reader.output_buffer_size().unwrap()];
    let info = reader.next_frame(&mut pixels).unwrap();
    let pixels = pixels[..info.buffer_size()].chunks(info.color_type.samples());
    let pixels = pixels.map(|p| [p[0], p[1], p[2]]).collect();
    (info.width, info.height, pixels)
}

/// Panics unless `png` is a whole button. On macOS Chromium blends a little
/// across the edges of a part that a motion path turns; a picture off by a pixel
/// has the other colour.
fn assert_whole(png: &[u8], name: &str) {
    let (width, height, pixels) = decode(png);
    assert_eq!((width, height), (80, 60), "{name}");
    for (i, pixel) in pixels.into_iter().enumerate() {
        let (x, y) = (i % 80, i / 80);
        let border = !(5..75).contains(&x) || !(5..55).contains(&y);
        let want = if border { [0, 0, 255] } else { [255, 0, 0] };
        let near = pixel.iter().zip(want).all(|(p, w)| p.abs_diff(w) <= 32);
        assert!(near, "{name}: pixel {x},{y} is {pixel:?}, not {want:?}");
    }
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
