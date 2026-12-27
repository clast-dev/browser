//! A tab's frame stream (#10), which the service starts while a person
//! drives the tab: a start dropped midway, as a cancelled watch drops it,
//! leaves the tab free for the next stream.

use std::time::{Duration, Instant};

use clast_browser_engine::{Context, DriveInput, Engine, EngineError, PageScriptValue, Viewport};
use clast_browser_engine_chromium::{
    Chromium, ChromiumContext, LaunchOptions, default_cache_dir, ensure_chrome,
};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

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

/// #435: a page that moves to another site gets a new renderer, and Chromium
/// refuses some calls while it swaps them. A stream that starts then must
/// wait for the new page instead of failing.
#[tokio::test]
async fn a_frame_stream_starts_while_the_page_leaves_for_another_site() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            tokio::spawn(async move {
                let _ = stream.read(&mut [0; 4096]).await;
                let reply = "HTTP/1.1 200 OK\r\ncontent-type: text/html\r\n\
                             content-length: 4\r\nconnection: close\r\n\r\npage";
                let _ = stream.write_all(reply.as_bytes()).await;
            });
        }
    });
    let chromium = launch().await;
    let context = chromium.create_context().await.unwrap();
    let tab = context.open_tab(None).await.unwrap();
    let mut failed = Vec::new();
    for i in 0..100 {
        let site = ["127.0.0.1", "localhost"][i % 2];
        let url = format!("http://{site}:{port}/");
        let mut load = std::pin::pin!(context.navigate(&tab, &url));
        let mut loaded = false;
        while !loaded {
            let start = async {
                match context.frames(&tab).await {
                    Ok(_) | Err(EngineError::Busy(_)) => {}
                    Err(e) => failed.push((i, e.to_string())),
                }
            };
            let mut start = std::pin::pin!(start);
            tokio::select! {
                done = &mut load => {
                    done.unwrap();
                    loaded = true;
                    start.await;
                }
                () = &mut start => {}
            }
        }
    }
    assert!(failed.is_empty(), "{} failed: {failed:?}", failed.len());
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

/// The page's `devicePixelRatio`, as its own script last wrote it, or `None`
/// before the script's first tick.
async fn density(context: &impl Context, tab: &clast_browser_engine::TabId) -> Option<String> {
    let text = context.snapshot(tab).await.unwrap().text;
    let (_, written) = text.split_once("dpr ")?;
    let digits = written
        .chars()
        .take_while(|c| c.is_ascii_digit() || *c == '.');
    Some(digits.collect())
}

/// The stream's next change, or a failure at `deadline`.
async fn changed(stream: &mut clast_browser_engine::FrameStream, deadline: Instant) {
    let left = deadline.saturating_duration_since(Instant::now());
    tokio::time::timeout(left, stream.changed())
        .await
        .expect("a frame in time")
        .expect("the stream is open");
}

async fn until_density(context: &impl Context, tab: &clast_browser_engine::TabId, want: &str) {
    let deadline = Instant::now() + Duration::from_secs(3);
    while density(context, tab).await.as_deref() != Some(want) {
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
        changed(&mut stream, deadline).await;
        let frame = newest(&mut stream);
        assert_eq!(frame.css_size, viewport, "the CSS size does not change");
        if jpeg_size(&frame.jpeg) == [viewport[0] * 2.0, viewport[1] * 2.0] {
            break;
        }
    }
    until_density(&context, &tab, "2").await;

    context.drive(&tab, &DriveInput::Scale(1.0)).await.unwrap();
    until_density(&context, &tab, "1").await;
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        changed(&mut stream, deadline).await;
        if jpeg_size(&newest(&mut stream).jpeg) == viewport {
            break;
        }
    }
    assert_eq!(context.viewport(&tab).await.unwrap(), viewport);
}

/// #91, #92: density round trips with the stream running. Every frame names
/// the viewport's CSS size (the screencast's own size is in device pixels
/// under the override, and a stale 2x size sent the next press elsewhere),
/// and each scale of 1 brings the page back to 1x (a change sent while a
/// screenshot was being taken was undone once it finished).
#[tokio::test]
async fn density_round_trips_keep_the_css_size_and_end_at_1x() {
    let chromium = launch().await;
    let context = chromium.create_context().await.unwrap();
    let page = "data:text/html,<p id=d></p><script>setInterval(() => \
                d.textContent = 'dpr ' + devicePixelRatio, 20)</script>";
    let tab = context.open_tab(Some(page)).await.unwrap();
    let viewport = context.viewport(&tab).await.unwrap();
    let mut stream = context.frames(&tab).await.unwrap();
    // Every frame until `until` names the viewport; the pixel size of the last.
    let watch = async |stream: &mut clast_browser_engine::FrameStream, until: Instant| {
        let mut pixels = None;
        while let Ok(Ok(())) = tokio::time::timeout_at(until.into(), stream.changed()).await {
            let frame = stream.borrow_and_update().clone().expect("a frame");
            assert_eq!(frame.css_size, viewport, "the CSS size does not change");
            pixels = Some(jpeg_size(&frame.jpeg));
        }
        pixels
    };
    for round in 0..10u64 {
        context.drive(&tab, &DriveInput::Scale(2.0)).await.unwrap();
        let at_2x = Instant::now() + Duration::from_millis(200 + round * 7 % 60);
        watch(&mut stream, at_2x).await;
        context.drive(&tab, &DriveInput::Scale(1.0)).await.unwrap();
        // A 2x frame sent before the scale of 1 returned may still be
        // unread; none may be sent after it (#314).
        stream.borrow_and_update();
        until_density(&context, &tab, "1").await;
        let pixels = watch(&mut stream, Instant::now() + Duration::from_millis(300)).await;
        assert!(
            pixels.is_none_or(|p| p == viewport),
            "round {round}: {pixels:?} at 1x"
        );
    }
}

/// The size in bytes of the stream's next frame that is scaled down to the
/// 3840 cap and has a `wanted` size.
async fn capped_frame(
    stream: &mut clast_browser_engine::FrameStream,
    viewport: [f64; 2],
    wanted: impl Fn(usize) -> bool,
    deadline: Instant,
) -> usize {
    loop {
        changed(stream, deadline).await;
        let frame = stream.borrow_and_update().clone().expect("a frame");
        let [width, height] = jpeg_size(&frame.jpeg);
        // Scaled down to fit 3840, not cropped.
        let capped = width.max(height) == 3840.0 && width > viewport[0] * 1.2;
        if capped && wanted(frame.jpeg.len()) {
            return frame.jpeg.len();
        }
    }
}

/// #15: a frame over the 3840 cap is still the viewport the person sees: the
/// clip follows a scrolled page. The page is flat for 2000 px and then
/// striped, so a frame of the striped part is far larger than one of the
/// flat top.
#[tokio::test]
async fn a_capped_frame_of_a_scrolled_page_shows_the_viewport_not_the_top() {
    let exe = tokio::task::spawn_blocking(|| ensure_chrome(&default_cache_dir()))
        .await
        .unwrap()
        .unwrap();
    let opts = LaunchOptions {
        no_sandbox: std::env::var_os("CLAST_BROWSER_NO_SANDBOX").is_some_and(|v| v == "1"),
        window_size: Some((2600, 1600)),
        ..LaunchOptions::default()
    };
    let chromium = Chromium::launch(&exe, &opts).await.unwrap();
    let context = chromium.create_context().await.unwrap();
    let page = "data:text/html,<body style='margin:0;height:6000px;background:\
                linear-gradient(white 2000px,transparent 2000px),\
                repeating-linear-gradient(90deg,red 0 3px,blue 3px 6px)'>";
    let tab = context.open_tab(Some(page)).await.unwrap();
    let viewport = context.viewport(&tab).await.unwrap();
    assert!(viewport[0] > 1920.0, "{viewport:?} is over the cap at 2x");
    let mut stream = context.frames(&tab).await.unwrap();
    context.drive(&tab, &DriveInput::Scale(2.0)).await.unwrap();

    // A hosted Mac takes 2 to 5 s for these frames, and longer when busy.
    let deadline = Instant::now() + Duration::from_secs(30);
    let flat = capped_frame(&mut stream, viewport, |size| size < 60_000, deadline).await;
    // Scrolled 3000 px: the viewport shows stripes only. A frame from the
    // middle of the scroll shows fewer and is passed over.
    let wheel = DriveInput::Wheel([100.0, 100.0], [0.0, 3000.0]);
    context.drive(&tab, &wheel).await.unwrap();
    capped_frame(&mut stream, viewport, |size| size > flat * 5, deadline).await;
}

/// #397: the view that shows a tab sets its viewport and density, for that
/// tab only, and its frames have every pixel of a Retina view.
#[tokio::test]
async fn a_view_sets_the_viewport_and_the_density() {
    let chromium = launch().await;
    let context = chromium.create_context().await.unwrap();
    let page = "data:text/html,<p id=d></p><script>setInterval(() => \
                d.textContent = 'dpr ' + devicePixelRatio, 20)</script>";
    let tab = context.open_tab(Some(page)).await.unwrap();
    let other = context.open_tab(None).await.unwrap();
    let before = context.viewport(&other).await.unwrap();
    for (size, scale, ratio) in [
        ([1312.0, 734.0], 1.0, "1"),
        ([1400.0, 900.0], 2.0, "2"),
        // Resized at 2x, then moved to a display of 1.
        ([900.0, 700.0], 2.0, "2"),
        ([640.0, 480.0], 1.0, "1"),
    ] {
        context.set_view(&tab, size, scale).await.unwrap();
        assert_eq!(context.viewport(&tab).await.unwrap(), size);
        until_density(&context, &tab, ratio).await;
    }
    assert_eq!(context.viewport(&other).await.unwrap(), before);

    context.set_view(&tab, [1400.0, 900.0], 2.0).await.unwrap();
    let mut stream = context.frames(&tab).await.unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        changed(&mut stream, deadline).await;
        let frame = stream.borrow_and_update().clone().unwrap();
        assert_eq!(frame.css_size, [1400.0, 900.0]);
        if jpeg_size(&frame.jpeg) == [2800.0, 1800.0] {
            break;
        }
    }

    // The size outlasts the density.
    context.drive(&tab, &DriveInput::Scale(1.0)).await.unwrap();
    until_density(&context, &tab, "1").await;
    assert_eq!(context.viewport(&tab).await.unwrap(), [1400.0, 900.0]);
}

#[tokio::test]
async fn resetting_a_headless_viewport_updates_its_stream_on_a_blank_page() {
    let chromium = launch().await;
    let context = chromium.create_context().await.unwrap();
    let tab = context.open_tab(None).await.unwrap();
    let automatic = context.viewport(&tab).await.unwrap();
    context
        .set_viewport(&tab, Some(Viewport::new(393, 852, 3.0)))
        .await
        .unwrap();
    let mut stream = context.frames(&tab).await.unwrap();
    let phone = stream.wait_for(|frame| {
        frame.as_ref().is_some_and(|frame| {
            frame.css_size == [393.0, 852.0] && jpeg_size(&frame.jpeg) == [1179.0, 2556.0]
        })
    });
    tokio::time::timeout(Duration::from_secs(10), phone)
        .await
        .unwrap()
        .unwrap();

    context.set_viewport(&tab, None).await.unwrap();
    let reset = stream.wait_for(|frame| {
        frame
            .as_ref()
            .is_some_and(|frame| frame.css_size == automatic && jpeg_size(&frame.jpeg) == automatic)
    });
    if !matches!(
        tokio::time::timeout(Duration::from_secs(10), reset).await,
        Ok(Ok(_))
    ) {
        let last = stream
            .borrow()
            .as_ref()
            .map(|frame| (frame.css_size, jpeg_size(&frame.jpeg)));
        panic!("no frame at automatic size {automatic:?}; last CSS and JPEG sizes: {last:?}");
    }
}

#[tokio::test]
async fn a_resize_keeps_streaming_screencast_frames_during_a_drag() {
    let chromium = launch().await;
    let context = chromium.create_context().await.unwrap();
    let page = "data:text/html,<body style='background:blue'><script>\
                onpointermove = event => {\
                  if (event.buttons && event.clientX > 100) document.body.style.background = 'red'\
                }\
                </script>";
    let tab = context.open_tab(Some(page)).await.unwrap();
    let at = [50.0, 50.0];
    context
        .drive(&tab, &DriveInput::Down { at, count: 1 })
        .await
        .unwrap();
    let size = [700.0, 500.0];
    context.set_view(&tab, size, 1.0).await.unwrap();

    let mut stream = context.frames(&tab).await.unwrap();
    let resized = stream.wait_for(|frame| {
        frame
            .as_ref()
            .is_some_and(|frame| frame.css_size == size && jpeg_size(&frame.jpeg) == size)
    });
    let before = tokio::time::timeout(Duration::from_secs(10), resized)
        .await
        .expect("a resized frame with the button still held")
        .unwrap()
        .as_ref()
        .unwrap()
        .jpeg
        .clone();

    let at = [150.0, 100.0];
    context
        .drive(&tab, &DriveInput::Move { at, pressed: true })
        .await
        .unwrap();
    let moved = stream.wait_for(|frame| {
        frame.as_ref().is_some_and(|frame| {
            frame.css_size == size && jpeg_size(&frame.jpeg) == size && frame.jpeg != before
        })
    });
    tokio::time::timeout(Duration::from_secs(10), moved)
        .await
        .expect("a new frame as the drag moves")
        .unwrap();
    context
        .drive(&tab, &DriveInput::Up { at, count: 1 })
        .await
        .unwrap();
}

/// #423: a blank page paints once, so a view size that discards that
/// picture must bring its own: when it comes while the stream starts, and
/// when it changes later.
#[tokio::test]
async fn a_blank_page_is_shown_at_its_view_size() {
    let chromium = launch().await;
    let context = chromium.create_context().await.unwrap();
    let mut missed = Vec::new();
    for round in 0..20 {
        let tab = context.open_tab(None).await.unwrap();
        let mut stream = context.frames(&tab).await.unwrap();
        for size in [[744.0, 556.0], [700.0, 500.0]] {
            tokio::time::sleep(Duration::from_millis(round % 6)).await;
            context.set_view(&tab, size, 1.0).await.unwrap();
            let shown = stream.wait_for(|frame| {
                let frame = frame.as_ref();
                frame.is_some_and(|f| f.css_size == size && jpeg_size(&f.jpeg) == size)
            });
            if tokio::time::timeout(Duration::from_secs(2), shown)
                .await
                .is_err()
            {
                let last = stream.borrow().clone();
                let last = last.map(|f| (f.css_size, jpeg_size(&f.jpeg)));
                missed.push(format!("{round}: {size:?}, last (css, jpeg) {last:?}"));
            }
        }
        drop(stream);
        context.close_tab(&tab).await.unwrap();
    }
    assert!(
        missed.is_empty(),
        "{} of 40 missed: {missed:?}",
        missed.len()
    );
}

/// A striped element that a scrolling part cuts off, and a sign that turns
/// striped when the page calls `signal`. Stripes make a frame far larger.
const PART: &str = "data:text/html,<style>*{margin:0}::-webkit-scrollbar{display:none}\
    .striped{background:repeating-linear-gradient(90deg,red 0 3px,blue 3px 6px)}</style>\
    <div id=part style='overflow:auto;width:600px;height:400px'>\
      <div style='box-sizing:border-box;height:3000px;padding-top:1500px'>\
        <div role=button tabindex=0 class=striped style='width:600px;height:400px'></div>\
      </div></div>\
    <div id=sign style='width:150px;height:100px'></div>\
    <script>const signal = () => { sign.className = 'striped' }</script>";

/// [`PART`] in a stream, and what its frames may show.
struct Watched {
    tab: clast_browser_engine::TabId,
    element: clast_browser_engine::Area,
    stream: clast_browser_engine::FrameStream,
    viewport: [f64; 2],
    scale: f64,
    /// Size in bytes of a frame of the page as it opened.
    still: usize,
}

impl Watched {
    async fn open(context: &ChromiumContext, scale: f64) -> Self {
        let tab = context.open_tab(Some(PART)).await.unwrap();
        let viewport = [700.0, 550.0];
        context.set_view(&tab, viewport, scale).await.unwrap();
        let text = context.snapshot(&tab).await.unwrap().text;
        let r = text.split("[ref=").nth(1).unwrap().split(']').next();
        let element = clast_browser_engine::Area::Element(r.unwrap().to_owned());
        let stream = context.frames(&tab).await.unwrap();
        let mut watched = Self {
            tab,
            element,
            stream,
            viewport,
            scale,
            still: 0,
        };
        watched.measure().await;
        watched
    }

    /// Takes the page as the next frames show it for `still`.
    async fn measure(&mut self) {
        self.still = usize::MAX / 8;
        let first = tokio::time::timeout(Duration::from_secs(10), self.next()).await;
        let first = first.expect("a frame in time");
        self.still = self.last().await.unwrap_or(first);
    }

    /// Checks the next frame and returns its size.
    async fn next(&mut self) -> usize {
        self.stream.changed().await.expect("the stream is open");
        let frame = self.stream.borrow_and_update().clone().expect("a frame");
        assert_eq!(frame.css_size, self.viewport);
        // Chromium's own frames have a pixel per CSS pixel at any density.
        let pixels = jpeg_size(&frame.jpeg);
        let whole = [1.0, self.scale].map(|scale| self.viewport.map(|side| side * scale));
        assert!(whole.contains(&pixels), "{pixels:?}");
        let size = frame.jpeg.len();
        assert!(size < self.still * 5, "{size} bytes show the element");
        size
    }

    /// The size of the last frame before none came for half a second.
    async fn last(&mut self) -> Option<usize> {
        let mut last = None;
        while let Ok(size) = tokio::time::timeout(Duration::from_millis(500), self.next()).await {
            last = Some(size);
        }
        last
    }

    /// Waits for a frame with the sign.
    async fn signalled(&mut self) {
        let sign = async { while self.next().await < self.still * 3 / 2 {} };
        let sign = tokio::time::timeout(Duration::from_secs(10), sign).await;
        sign.expect("a frame shows the sign");
    }

    /// Waits for a frame with the sign that `signals` brings up, while one
    /// screenshot of the element follows the other without a pause.
    async fn signalled_during_shots(
        &mut self,
        context: &ChromiumContext,
        signals: impl Future<Output = ()>,
    ) {
        let (tab, element) = (self.tab.clone(), self.element.clone());
        let mut signals = Some(signals);
        let shots = async {
            for round in 0..200 {
                let shot = context.screenshot(&tab, &element).await;
                shot.unwrap_or_else(|error| panic!("{round}: {error}"));
                if round == 3 {
                    signals.take().expect("one round").await;
                }
            }
        };
        tokio::select! {
            () = self.signalled() => {}
            () = shots => panic!("the screenshots leave the stream no frame"),
        }
        self.last().await;
    }
}

async fn run(context: &impl Context, tab: &clast_browser_engine::TabId, script: &str) {
    let ran = context.run_page_script(tab, script, Duration::from_secs(5));
    ran.await.unwrap();
}

/// #813: an element's screenshot moves the part of the page that cuts the
/// element off, and Chromium sends frames of that. A person who watches never
/// sees it, and still what the page changes meanwhile.
#[tokio::test]
async fn a_watch_shows_no_part_that_moves_for_an_elements_screenshot() {
    let chromium = launch().await;
    let context = chromium.create_context().await.unwrap();
    let mut watched = Watched::open(&context, 1.0).await;
    let (tab, element) = (watched.tab.clone(), watched.element.clone());
    for round in 0..15 {
        let (shot, _) = tokio::join!(context.screenshot(&tab, &element), watched.last());
        shot.unwrap_or_else(|error| panic!("{round}: {error}"));
    }
    let signals = async {
        run(&context, &tab, "signal(); 1").await;
    };
    watched.signalled_during_shots(&context, signals).await;
}

#[tokio::test]
async fn a_drag_goes_on_in_the_stream_during_an_elements_screenshot() {
    let chromium = launch().await;
    let context = chromium.create_context().await.unwrap();
    for scale in [1.0, 2.0] {
        let mut watched = Watched::open(&context, scale).await;
        let (tab, element) = (watched.tab.clone(), watched.element.clone());
        run(
            &context,
            &tab,
            "onpointermove = (event) => { if (event.clientX > 350) signal() }; 1",
        )
        .await;
        let at = [300.0, 450.0];
        let down = DriveInput::Down { at, count: 1 };
        context.drive(&tab, &down).await.unwrap();
        // The stream takes no picture of its own while the button is down:
        // Chromium's frames stand in, which have their own size.
        run(&context, &tab, "document.body.style.background = 'snow'; 1").await;
        watched.measure().await;
        let (shot, _) = tokio::join!(context.screenshot(&tab, &element), watched.last());
        shot.unwrap();
        let at = [400.0, 450.0];
        let signals = async {
            let moved = DriveInput::Move { at, pressed: true };
            context.drive(&tab, &moved).await.unwrap();
        };
        watched.signalled_during_shots(&context, signals).await;
        let up = DriveInput::Up { at, count: 1 };
        context.drive(&tab, &up).await.unwrap();
    }
}

/// The page is back only once the dialog is gone. Until then the stream has
/// nothing to show, and can still end.
#[tokio::test]
async fn a_dialog_during_an_elements_screenshot_holds_up_no_stream() {
    let chromium = launch().await;
    let context = chromium.create_context().await.unwrap();
    let mut watched = Watched::open(&context, 1.0).await;
    let (tab, element) = (watched.tab.clone(), watched.element.clone());
    let asks = "part.onscroll = () => { part.onscroll = null; signal(); alert('Sure?') }; 1";
    run(&context, &tab, asks).await;
    let (shot, _) = tokio::join!(context.screenshot(&tab, &element), watched.last());
    assert!(
        matches!(
            shot,
            Err(EngineError::DialogOpened(_) | EngineError::DialogOpen(_))
        ),
        "{shot:?}"
    );
    let view = context.screenshot(&tab, &clast_browser_engine::Area::Viewport);
    let view = tokio::time::timeout(Duration::from_secs(2), view).await;
    assert!(
        matches!(view, Ok(Err(EngineError::DialogOpen(_)))),
        "{view:?}"
    );

    // The stream ends at once: only the dialog keeps another from starting.
    let (_, unused) = tokio::sync::watch::channel(None);
    drop(std::mem::replace(&mut watched.stream, unused));
    let deadline = Instant::now() + Duration::from_secs(3);
    while let Err(EngineError::Busy(_)) = context.frames(&tab).await {
        assert!(Instant::now() < deadline, "the old stream keeps the tab");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    context.answer_dialog(&tab, true, None).await.unwrap();
    watched.stream = context.frames(&tab).await.unwrap();
    watched.signalled().await;
}

/// The count once it stayed the same for half a second.
async fn settled(changes: &mut clast_browser_engine::Changes) -> u64 {
    let quiet = Duration::from_millis(500);
    while tokio::time::timeout(quiet, changes.changed()).await.is_ok() {}
    *changes.borrow_and_update()
}

/// What a watch relies on to leave a still page alone: its own screenshots
/// and anyone else's are no change, and the tab's one screencast stays free.
#[tokio::test]
async fn changes_rise_with_the_page_and_not_with_a_screenshot_or_a_recording() {
    let chromium = launch().await;
    let context = chromium.create_context().await.unwrap();
    let page = |text: &str| {
        let style = "<style>::-webkit-scrollbar{display:none}</style>";
        format!(
            "data:text/html,{style}<body style='height:5000px'>{text}<p style='margin-top:900px'>below"
        )
    };
    let tab = context.open_tab(Some(&page("one"))).await.unwrap();
    let mut changes = context.changes(&tab).await.unwrap();
    let rises = async |changes: &mut clast_browser_engine::Changes, what: &str| {
        tokio::time::timeout(Duration::from_secs(2), changes.changed())
            .await
            .unwrap_or_else(|_| panic!("{what} is a change"))
            .unwrap();
    };
    rises(&mut changes, "the first picture").await;
    let still = settled(&mut changes).await;
    for _ in 0..5 {
        let area = clast_browser_engine::Area::Viewport;
        context.screenshot(&tab, &area).await.unwrap();
    }
    assert_eq!(settled(&mut changes).await, still, "only screenshots");

    let wheel = DriveInput::Wheel([100.0, 100.0], [0.0, 900.0]);
    context.drive(&tab, &wheel).await.unwrap();
    rises(&mut changes, "a scroll").await;
    settled(&mut changes).await;

    let dir = tempfile::tempdir().unwrap();
    let movie = dir.path().join("tab.mp4");
    context.record_start(&tab, &movie).await.unwrap();
    context.navigate(&tab, &page("two")).await.unwrap();
    rises(&mut changes, "a new page during a recording").await;
    settled(&mut changes).await;
    context.record_stop(&tab).await.unwrap();
    context.navigate(&tab, &page("three")).await.unwrap();
    rises(&mut changes, "a new page after the recording").await;
    drop(context.frames(&tab).await.unwrap());

    context.close_tab(&tab).await.unwrap();
    let ended = async { while changes.changed().await.is_ok() {} };
    tokio::time::timeout(Duration::from_secs(5), ended)
        .await
        .expect("the count ends with the tab");
}

/// A capture with a clip has Chromium change the page's size and put it back.
#[tokio::test]
async fn a_view_size_set_during_an_elements_screenshot_stays() {
    let chromium = launch().await;
    let context = chromium.create_context().await.unwrap();
    let page = "data:text/html,<button onclick='document.title = innerWidth + \"x\" + innerHeight'>\
                Size</button>";
    let tab = context.open_tab(Some(page)).await.unwrap();
    let button = context.snapshot(&tab).await.unwrap().text;
    let button = button.split("[ref=").nth(1).unwrap();
    let button = button.split(']').next().unwrap().to_owned();
    for round in 0..24_u32 {
        let size = [700.0, 500.0 + f64::from(round)];
        let scale = f64::from(round / 12 + 1);
        let area = clast_browser_engine::Area::Element(button.clone());
        let resize = async {
            tokio::time::sleep(Duration::from_millis(u64::from(round % 12) * 3)).await;
            context.set_view(&tab, size, scale).await.unwrap();
        };
        // The resize can make the capture ask for another try.
        let (_, ()) = tokio::join!(context.screenshot(&tab, &area), resize);
        context.click(&tab, &button).await.unwrap();
        // From the page: the browser hears of a new title a little later.
        let title = context.run_page_script(&tab, "document.title", Duration::from_secs(5));
        let PageScriptValue::Returned(title) = title.await.unwrap().1 else {
            panic!("round {round}: the page has no title");
        };
        assert_eq!(title, format!("{}x{}", size[0], size[1]), "round {round}");
    }
}

/// Each waits for something another one can hold: the size, the picture being
/// taken or the note markers.
#[tokio::test]
async fn screenshots_and_view_sizes_at_once_all_end() {
    use clast_browser_engine::Area;
    let chromium = launch().await;
    let context = chromium.create_context().await.unwrap();
    let page = "data:text/html,<button>Size</button>";
    let tab = context.open_tab(Some(page)).await.unwrap();
    let button = context.snapshot(&tab).await.unwrap().text;
    let button = button.split("[ref=").nth(1).unwrap();
    let element = Area::Element(button.split(']').next().unwrap().to_owned());
    let until = Instant::now() + Duration::from_secs(4);
    // A resize can make a capture ask for another try.
    let clipped = async {
        while Instant::now() < until {
            let _ = context.screenshot(&tab, &element).await;
        }
    };
    let whole = async || {
        while Instant::now() < until {
            let _ = context.screenshot(&tab, &Area::Viewport).await;
        }
    };
    let resized = async {
        for height in (500..700).cycle() {
            if Instant::now() >= until {
                break;
            }
            let size = [700.0, f64::from(height)];
            context.set_view(&tab, size, 2.0).await.unwrap();
        }
    };
    let all = async { tokio::join!(clipped, whole(), whole(), resized) };
    let ended = tokio::time::timeout(Duration::from_secs(14), all).await;
    ended.expect("no call waits for another for ever");
}

/// Chromium changes the page's view for a capture and puts back what it found:
/// two at once leave the view on the element.
#[tokio::test]
async fn an_elements_screenshot_leaves_a_dense_stream_its_view() {
    use clast_browser_engine::Area;
    let chromium = launch().await;
    let context = chromium.create_context().await.unwrap();
    // It paints for a while, so the stream has pictures to take.
    let page = "data:text/html,<h1>Shop</h1><button>Size</button><script>\
                let n = 0; const t = setInterval(() => {\
                  document.body.style.background = ['pink', 'cyan'][n++ % 2];\
                  if (n > 300) { clearInterval(t); document.title = 'done' }\
                }, 10)</script>";
    let open = async || {
        let tab = context.open_tab(Some(page)).await.unwrap();
        context.set_view(&tab, [700.0, 500.0], 2.0).await.unwrap();
        tab
    };
    let done = async |tab: &clast_browser_engine::TabId| {
        while context.tab_info(tab).await.unwrap().title != "done" {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    };
    let (tab, other) = (open().await, open().await);
    let _stream = context.frames(&tab).await.unwrap();
    let button = context.snapshot(&tab).await.unwrap().text;
    let button = button.split("[ref=").nth(1).unwrap();
    let element = Area::Element(button.split(']').next().unwrap().to_owned());
    while context.tab_info(&tab).await.unwrap().title != "done" {
        let _ = context.screenshot(&tab, &element).await;
    }
    done(&other).await;
    let mut shots = Vec::new();
    for tab in [&tab, &other] {
        shots.push(context.screenshot(tab, &Area::Viewport).await.unwrap().png);
    }
    assert!(shots[0] == shots[1], "both tabs show the whole page");
}
