//! Draws the cursor offscreen on this machine's GPU. Skipped where there is
//! none (CI's Linux runners).
//!
//! `CLAST_CURSOR_CAPTURE=<dir> cargo test -p clast-browser-cursor --test
//! render` also writes the frames, composited over their pages, as PNGs.

use std::ops::{Deref, DerefMut};
use std::sync::{Mutex, MutexGuard, PoisonError};

use clast_browser_cursor::{Backdrop, Cursor, Pose, Renderer, Scene, Settings};

const SIZE: u32 = 240;

/// A page: sRGB pixels, rows from the top.
fn page(pixel: impl Fn(u32, u32) -> [u8; 3]) -> Vec<u8> {
    (0..SIZE * SIZE)
        .flat_map(|i| {
            let [r, g, b] = pixel(i % SIZE, i / SIZE);
            [r, g, b, 255]
        })
        .collect()
}

fn paper(x: u32, y: u32) -> [u8; 3] {
    // Lines of "text": dark dashes on white.
    if y % 14 < 3 && !(x / 5).is_multiple_of(4) {
        [40, 40, 46]
    } else {
        [247, 247, 245]
    }
}

fn night(x: u32, y: u32) -> [u8; 3] {
    [
        18 + (x / 8) as u8,
        20 + (y / 10) as u8,
        34 + ((x + y) / 12) as u8,
    ]
}

/// What the eye sees: the premultiplied frame over the page.
fn composite(frame: &[u8], page: &[u8]) -> Vec<u8> {
    frame
        .chunks(4)
        .zip(page.chunks(4))
        .flat_map(|(over, under)| {
            let through = 255 - u32::from(over[3]);
            let blend = |c: usize| {
                (u32::from(over[c]) + u32::from(under[c]) * through / 255).min(255) as u8
            };
            [blend(0), blend(1), blend(2), 255]
        })
        .collect()
}

fn save(name: &str, rgba: &[u8]) {
    let Some(dir) = std::env::var_os("CLAST_CURSOR_CAPTURE") else {
        return;
    };
    let path = std::path::Path::new(&dir).join(name);
    let mut encoder = png::Encoder::new(std::fs::File::create(path).unwrap(), SIZE, SIZE);
    encoder.set_color(png::ColorType::Rgba);
    encoder
        .write_header()
        .unwrap()
        .write_image_data(rgba)
        .unwrap();
}

fn pixel(image: &[u8], x: u32, y: u32) -> [u8; 4] {
    let i = ((y * SIZE + x) * 4) as usize;
    image[i..i + 4].try_into().unwrap()
}

#[test]
fn the_glass_is_drawn_over_a_transparent_surface() {
    let Some(mut renderer) = renderer() else {
        return;
    };
    let settings = Settings::default();
    let mut cursor = Cursor::default();
    // The tip at (60, 60), 6x so that features are many pixels wide.
    cursor.move_to([60.0, 60.0], 0.0);
    let clip = [0.0, 0.0, SIZE as f32, SIZE as f32];
    let scene = |cursor: &Cursor, time: f64| Scene {
        time,
        pose: cursor.pose(time, &settings, false).unwrap(),
        scale: 6.0,
        clip,
    };

    // Lighting alone: clear outside, glass inside, a faint shadow around.
    let resting = scene(&cursor, 0.5);
    let frame = renderer.image(SIZE, SIZE, &resting, &settings);
    assert_eq!(frame.len(), (SIZE * SIZE * 4) as usize);
    assert_eq!(pixel(&frame, 230, 30), [0; 4], "far from the cursor");
    assert_eq!(pixel(&frame, 30, 200), [0; 4], "left of the tail");
    let body = pixel(&frame, 110, 110);
    assert!(body[3] > 20, "the body shows: {body:?}");
    assert!(body[2] >= body[0], "and is bluish: {body:?}");
    for (name, under) in [("paper", page(paper)), ("night", page(night))] {
        save(&format!("lighting-{name}.png"), &composite(&frame, &under));
    }

    // Nothing is drawn outside the page.
    let clipped = Scene {
        clip: [0.0, 0.0, 100.0, SIZE as f32],
        ..scene(&cursor, 0.5)
    };
    let frame = renderer.image(SIZE, SIZE, &clipped, &settings);
    assert_eq!(pixel(&frame, 110, 110), [0; 4]);
    assert!(pixel(&frame, 90, 110)[3] > 20);

    for (name, under) in [("paper", page(paper)), ("night", page(night))] {
        // With the page's pixels: where the page is what the backdrop
        // says, the eye sees the page through the middle of the glass and
        // the page itself outside it.
        renderer.set_backdrop(Some(Backdrop {
            rect: clip,
            width: SIZE,
            height: SIZE,
            rgba: under.clone(),
        }));
        let mut frame = Vec::new();
        // The backdrop eases in over a few frames.
        for step in 0..30 {
            frame = renderer.image(
                SIZE,
                SIZE,
                &scene(&cursor, 0.5 + f64::from(step) / 60.0),
                &settings,
            );
        }
        let seen = composite(&frame, &under);
        save(&format!("backdrop-{name}.png"), &seen);
        assert_eq!(pixel(&frame, 230, 30), [0; 4], "{name}: clear outside");
        let (glass, bare) = (pixel(&seen, 110, 110), pixel(&under, 110, 110));
        if name == "paper" {
            // Over a light page the middle clears; over a dark one it lifts.
            assert!(
                (0..3).all(|c| glass[c] < bare[c] && bare[c] - glass[c] < 90),
                "the middle is clear, a little darker: {glass:?} over {bare:?}"
            );
        } else {
            assert!(
                (0..3).all(|c| glass[c] > bare[c]),
                "the body lifts: {glass:?} over {bare:?}"
            );
        }
        renderer.set_backdrop(None);
        // Back to lighting alone before the next page.
        for step in 0..30 {
            renderer.image(
                SIZE,
                SIZE,
                &scene(&cursor, 1.0 + f64::from(step) / 60.0),
                &settings,
            );
        }
    }

    // A click: pressed, the cursor shrinks toward its tip; released, a ring
    // leaves it.
    cursor.press([60.0, 60.0], 2.0);
    let pressed = scene(&cursor, 2.07);
    assert!(pressed.pose.press > 0.0);
    let frame = renderer.image(SIZE, SIZE, &pressed, &settings);
    save("pressed-paper.png", &composite(&frame, &page(paper)));
    cursor.release([60.0, 60.0], 2.5);
    let ringing = scene(&cursor, 2.7);
    assert!(ringing.pose.click > 0.0);
    let ring = renderer.image(SIZE, SIZE, &ringing, &settings);
    save("ring-night.png", &composite(&ring, &page(night)));
    let rest = renderer.image(SIZE, SIZE, &scene(&cursor, 4.0), &settings);
    let lit = |image: &[u8]| image.chunks(4).filter(|p| p[3] > 2).count();
    assert!(lit(&ring) > lit(&rest), "the ring reaches past the body");

    // The target's outline is a thin line on its box.
    cursor.aim([60.0, 60.0], [20.0, 150.0, 200.0, 60.0], 5.0);
    let frame = renderer.image(SIZE, SIZE, &scene(&cursor, 5.3), &settings);
    save("outline-paper.png", &composite(&frame, &page(paper)));
    assert!(pixel(&frame, 200, 151)[3] > 60, "on the box's edge");
    assert_eq!(pixel(&frame, 200, 180)[3], 0, "not inside it");
}

/// The program's only renderer until it is dropped.
///
/// Vulkan's loader up to at least 1.4.309 (Debian 13) crashes when a device is
/// created or destroyed while another thread uses one, of any instance: it
/// reads its list of devices under another lock than it changes it
/// (KhronosGroup/Vulkan-Loader#2018, #830 here).
struct Alone {
    // Dropped first, still under the lock.
    renderer: Renderer,
    _lock: MutexGuard<'static, ()>,
}

impl Deref for Alone {
    type Target = Renderer;

    fn deref(&self) -> &Renderer {
        &self.renderer
    }
}

impl DerefMut for Alone {
    fn deref_mut(&mut self) -> &mut Renderer {
        &mut self.renderer
    }
}

fn renderer() -> Option<Alone> {
    static LOCK: Mutex<()> = Mutex::new(());
    // A test that failed says nothing about the next one.
    let lock = LOCK.lock().unwrap_or_else(PoisonError::into_inner);
    let renderer = Renderer::new()
        .inspect_err(|error| eprintln!("SKIP cursor render test: {error}"))
        .ok()?;
    Some(Alone {
        renderer,
        _lock: lock,
    })
}

fn at_rest(at: [f32; 2]) -> Pose {
    Pose {
        at,
        press: 0.0,
        click: -1.0,
        idle: 0.0,
        opacity: 1.0,
        outline: None,
    }
}

#[test]
fn a_cached_still_matches_a_fresh_draw_after_a_fast_move() {
    let Some(mut renderer) = renderer() else {
        return;
    };
    let settings = Settings::default();
    let clip = [0., 0., SIZE as f32, SIZE as f32];
    renderer.set_backdrop(Some(Backdrop {
        rect: clip,
        width: SIZE,
        height: SIZE,
        rgba: page(|x, _| if x < SIZE / 2 { [10; 3] } else { [245; 3] }),
    }));
    let scene = |x, time| Scene {
        time,
        pose: at_rest([x, 80.]),
        scale: 1.,
        clip,
    };
    let light = scene(165., 1.);
    let fresh = renderer.image(SIZE, SIZE, &light, &settings);
    renderer.image(SIZE, SIZE, &scene(45., 2.), &settings);
    let moved = renderer.still_image(SIZE, SIZE, &scene(165., 2.001), &settings);
    assert!(
        fresh == moved,
        "the cached still kept the previous band’s tone"
    );
}

#[test]
fn without_its_backdrop_the_glass_is_lighting_alone_at_once() {
    let Some(mut renderer) = renderer() else {
        return;
    };
    let settings = Settings::default();
    let clip = [0.0, 0.0, SIZE as f32, SIZE as f32];
    let scene = |time| Scene {
        time,
        pose: at_rest([60.0, 60.0]),
        scale: 6.0,
        clip,
    };
    let lighting = renderer.image(SIZE, SIZE, &scene(0.0), &settings);
    renderer.set_backdrop(Some(Backdrop {
        rect: clip,
        width: SIZE,
        height: SIZE,
        rgba: page(night),
    }));
    renderer.image(SIZE, SIZE, &scene(1.0), &settings);
    let refracting = renderer.image(SIZE, SIZE, &scene(2.0), &settings);
    assert!(refracting != lighting, "the backdrop shows");
    // The page went: no frame fades out of pixels that are nowhere now.
    renderer.set_backdrop(None);
    let after = renderer.image(SIZE, SIZE, &scene(2.0), &settings);
    assert!(after == lighting, "lighting alone, in the next frame");
    // Pixels without rows are no backdrop, and no GPU error.
    renderer.set_backdrop(Some(Backdrop {
        rect: clip,
        width: 1,
        height: 0,
        rgba: Vec::new(),
    }));
    let after = renderer.image(SIZE, SIZE, &scene(3.0), &settings);
    assert!(after == lighting);
}

#[test]
fn a_page_that_moves_takes_its_backdrop_along() {
    let Some(mut renderer) = renderer() else {
        return;
    };
    let settings = Settings::default();
    let scene = |time, at| Scene {
        time,
        pose: at_rest(at),
        scale: 3.0,
        clip: [0.0, 0.0, SIZE as f32, SIZE as f32],
    };
    let side = SIZE as f32;
    renderer.set_backdrop(Some(Backdrop {
        rect: [0.0, 0.0, side, side],
        width: SIZE,
        height: SIZE,
        rgba: page(paper),
    }));
    let before = renderer.image(SIZE, SIZE, &scene(0.0, [60.0, 60.0]), &settings);
    // The page is 24 pixels further right and down in the target, as when
    // an inspector docks beside it: the cursor with it, and the pixels.
    const BY: u32 = 24;
    let moved = [BY as f32, BY as f32, side, side];
    assert!(renderer.move_backdrop(moved));
    assert!(!renderer.move_backdrop(moved), "it is there already");
    let after = renderer.image(SIZE, SIZE, &scene(1.0, [84.0, 84.0]), &settings);
    // The same picture, 24 pixels on: the glass bends the same text.
    let shows = before.chunks(4).filter(|pixel| pixel[3] > 20).count();
    assert!(shows > 200, "the glass shows: {shows} pixels");
    for (x, y) in (0..SIZE - BY).flat_map(|y| (0..SIZE - BY).map(move |x| (x, y))) {
        let (was, is) = (pixel(&before, x, y), pixel(&after, x + BY, y + BY));
        assert!(
            (0..4).all(|c| was[c].abs_diff(is[c]) <= 1),
            "at ({x}, {y}): {was:?} is now {is:?}"
        );
    }
    renderer.set_backdrop(None);
    assert!(!renderer.move_backdrop(moved), "no pixels to move");
}

#[test]
fn the_widest_shadow_fades_out_whole() {
    let Some(mut renderer) = renderer() else {
        return;
    };
    // The widest shadow the settings take, cast to the right.
    let mut settings = Settings::default();
    settings.light.light_angle = 180.0;
    settings.visibility.shadow = 0.8;
    settings.visibility.shadow_blur = 5.0;
    settings.visibility.shadow_offset = 4.0;
    settings.motion.ripple_size = 2.0;
    // 3 pixels a unit, the tip at (30, 100): the body's centroid is at
    // (56, 126) and its right edge 12 units from there.
    let scene = Scene {
        time: 0.0,
        pose: at_rest([30.0, 100.0]),
        scale: 3.0,
        clip: [0.0, 0.0, SIZE as f32, SIZE as f32],
    };
    let frame = renderer.image(SIZE, SIZE, &scene, &settings);
    save("widest-shadow.png", &composite(&frame, &page(paper)));
    // The row through the centroid, from 20 units right of it, where only
    // the wide layer is left, to the picture's edge.
    let row: Vec<u8> = (116..SIZE).map(|x| pixel(&frame, x, 126)[3]).collect();
    assert!(row[0] > 8, "the shadow shows: {row:?}");
    assert_eq!(row.last(), Some(&0), "and ends: {row:?}");
    assert!(
        row.windows(2).all(|pair| pair[0].abs_diff(pair[1]) <= 2),
        "without an edge: {row:?}"
    );
}

#[test]
fn a_ring_from_the_tip_is_drawn_whole() {
    let Some(mut renderer) = renderer() else {
        return;
    };
    let mut settings = Settings::default();
    settings.motion.ripple_center = 1.0;
    settings.motion.ripple_size = 2.0;
    settings.motion.ripple_strength = 1.5;
    // Halfway through the ring, 3 pixels a unit, the tip at (150, 150).
    let scene = Scene {
        time: 0.0,
        pose: Pose {
            click: settings.motion.ripple_time / 2.0,
            ..at_rest([150.0, 150.0])
        },
        scale: 3.0,
        clip: [0.0, 0.0, SIZE as f32, SIZE as f32],
    };
    let frame = renderer.image(SIZE, SIZE, &scene, &settings);
    save("ring-from-the-tip.png", &composite(&frame, &page(night)));
    // The ring is about 14 units from the tip by now. Its arc on the far
    // side of the tip is the part farthest from the body.
    let far = pixel(&frame, 120, 120);
    let near = pixel(&frame, 180, 120);
    assert!(near[3] > 20, "the ring shows beside the body: {near:?}");
    assert!(far[3] > 20, "and beyond the tip: {far:?}");
}
