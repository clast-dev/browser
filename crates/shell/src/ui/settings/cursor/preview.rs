//! The live preview over the cursor's settings (#411): four sample pages,
//! each with one cursor that repeats a scripted action, drawn by the
//! renderer the real cursor uses. No page, screenshot permission or
//! connection to a browser workspace is involved.

use std::sync::Arc;
use std::time::Instant;

use clast_browser_cursor::{Backdrop, Renderer, Scene, Settings};
use gpui::{Bounds, MouseButton, Pixels, RenderImage, canvas};

use super::*;
use crate::cursor_preview::{Moment, PAGE, PAGES, Page, parked};

/// A longer gap between two frames is time the preview was not shown.
const MAX_STEP: f64 = 0.1;
/// How long a round shows the setting being changed before it may start
/// over at that point.
const PHASE: f64 = 1.2;

#[derive(Clone, Copy, PartialEq)]
struct Frame {
    settings: Settings,
    size: [u32; 2],
    scale: f32,
    round: usize,
    moment: Moment,
    /// Seconds played so far, the idle breath's phase.
    time: f64,
    moving: bool,
}

/// What the page under the cursor depends on: the size, the scale, the round
/// and the moment's `done` and `moved`.
type Background = ([u32; 2], f32, usize, f32, [f32; 2]);

struct Painter {
    renderer: Renderer,
    /// Each round's page before and after its action, as RGBA.
    pictures: Vec<[Vec<u8>; 2]>,
    background: Vec<u8>,
    shown: Option<Background>,
}

fn picture(png: &[u8]) -> Result<Vec<u8>, String> {
    let broken = |error: png::DecodingError| error.to_string();
    let mut reader = png::Decoder::new(std::io::Cursor::new(png))
        .read_info()
        .map_err(broken)?;
    let mut rgb = vec![
        0;
        reader
            .output_buffer_size()
            .ok_or("a sample page is too large")?
    ];
    let info = reader.next_frame(&mut rgb).map_err(broken)?;
    if (info.width, info.height, info.color_type) != (PAGE[0] * 2, PAGE[1] * 2, png::ColorType::Rgb)
    {
        return Err("a sample page has the wrong size".into());
    }
    Ok(rgb
        .as_chunks::<3>()
        .0
        .iter()
        .flat_map(|[r, g, b]| [*r, *g, *b, 255])
        .collect())
}

impl Painter {
    fn new(page: &Page) -> Result<Self, String> {
        Ok(Self {
            renderer: Renderer::new()?,
            pictures: page
                .rounds
                .iter()
                .map(|round| Ok([picture(round.before)?, picture(round.after)?]))
                .collect::<Result<_, String>>()?,
            background: vec![],
            shown: None,
        })
    }

    /// The page at this moment, in the target's pixels.
    fn compose(&self, page: &Page, frame: &Frame) -> Vec<u8> {
        let [w, h] = frame.size;
        let round = &page.rounds[frame.round];
        let pictures = &self.pictures[frame.round];
        let pixel = |side: usize, [x, y]: [f32; 2]| -> [u8; 4] {
            let x = ((x * 2.) as u32).min(PAGE[0] * 2 - 1);
            let y = ((y * 2.) as u32).min(PAGE[1] * 2 - 1);
            let at = ((y * PAGE[0] * 2 + x) * 4) as usize;
            pictures[side][at..at + 4].try_into().expect("four bytes")
        };
        (0..h)
            .flat_map(|y| (0..w).map(move |x| [x, y]))
            .flat_map(|at| {
                let at = at.map(|v| (v as f32 + 0.5) / frame.scale);
                let (side, from) = round.source(&frame.moment, at);
                pixel(side, from)
            })
            .collect()
    }

    fn draw(&mut self, page: &Page, frame: Frame) -> RenderImage {
        let Frame {
            settings,
            size: [w, h],
            scale,
            round,
            moment,
            ..
        } = frame;
        let clip = [0., 0., w as f32, h as f32];
        let shown = (frame.size, scale, round, moment.done, moment.moved);
        if self.shown != Some(shown) {
            self.shown = Some(shown);
            self.background = self.compose(page, &frame);
            self.renderer.set_backdrop(Some(Backdrop {
                rect: clip,
                width: w,
                height: h,
                rgba: self.background.clone(),
            }));
        }
        let mut pixels = match moment.pose {
            None => vec![0; self.background.len()],
            Some(mut pose) => {
                pose.at = pose.at.map(|v| v * scale);
                pose.outline = pose
                    .outline
                    .map(|(rect, opacity)| (rect.map(|v| v * scale), opacity));
                let scene = Scene {
                    time: frame.time,
                    pose,
                    scale,
                    clip,
                };
                if frame.moving {
                    self.renderer.image(w, h, &scene, &settings)
                } else {
                    self.renderer.still_image(w, h, &scene, &settings)
                }
            }
        };
        for (pixel, bg) in pixels
            .as_chunks_mut::<4>()
            .0
            .iter_mut()
            .zip(self.background.as_chunks::<4>().0)
        {
            let remaining = 255 - u16::from(pixel[3]);
            for c in 0..3 {
                pixel[c] = pixel[c].saturating_add((u16::from(bg[c]) * remaining / 255) as u8);
            }
            pixel.swap(0, 2);
            pixel[3] = 255;
        }
        RenderImage::new([image::Frame::new(
            image::RgbaImage::from_raw(w, h, pixels).unwrap(),
        )])
    }
}

#[derive(Default)]
struct Tile {
    painter: Option<Painter>,
    image: Option<Arc<RenderImage>>,
    last: Option<Frame>,
    busy: bool,
    bounds: Option<Bounds<Pixels>>,
    /// Whether the page is scrolled into view, also while another window
    /// covers it.
    in_view: bool,
    round: usize,
    /// Seconds into the round.
    clock: f64,
    played: f64,
    ticked: Option<Instant>,
    /// Where the person put the cursor, in the page's points.
    parked: Option<[f32; 2]>,
    /// Without motion, whether the clock names the picture to show.
    probed: bool,
}

pub(super) struct Preview {
    tiles: [Tile; PAGES.len()],
    error: Option<String>,
    paused: bool,
    dragging: Option<usize>,
    /// Whether the person asked the system for less motion.
    reduced: fn() -> bool,
    reduce_motion: bool,
}

impl Preview {
    /// What tile `index` last drew: the settings, the cursor's place and,
    /// while it plays, the time in its round.
    pub(super) fn drawn(&self, index: usize) -> Option<(Settings, Option<[f32; 2]>, Option<f64>)> {
        let tile = self.tiles.get(index)?;
        let frame = tile.last?;
        let at = frame.moment.pose.map(|pose| pose.at);
        Some((frame.settings, at, frame.moving.then_some(tile.clock)))
    }

    pub(super) fn new(reduced: fn() -> bool, window: &Window, cx: &mut Context<Self>) -> Self {
        cx.on_release_in(window, |preview, window, cx| {
            for tile in &mut preview.tiles {
                if let Some(texture) = tile.image.take() {
                    cx.drop_image(texture, Some(window));
                }
            }
        })
        .detach();
        let error: Option<String> = None;
        // Unit tests run side by side, and some Vulkan loaders crash when two
        // threads start a renderer (#830). The native test `settings_view` draws.
        #[cfg(test)]
        let error = error.or(Some("unit tests draw no pages".to_owned()));
        Self {
            tiles: Default::default(),
            error,
            paused: false,
            dragging: None,
            reduced,
            reduce_motion: reduced(),
        }
    }

    pub(super) fn refresh_motion(&mut self) -> bool {
        let current = (self.reduced)();
        let changed = self.reduce_motion != current;
        self.reduce_motion = current;
        changed
    }

    /// Whether a tile should be moving but has not been drawn lately, as
    /// after the window was covered.
    pub(super) fn stalled(&self) -> bool {
        !self.paused
            && !self.reduce_motion
            && self.tiles.iter().any(|tile| {
                tile.parked.is_none()
                    && tile.in_view
                    && !tile.busy
                    && tile
                        .ticked
                        .is_some_and(|at| at.elapsed().as_secs_f64() > MAX_STEP)
            })
    }

    fn idle(&self) -> bool {
        self.paused || self.tiles.iter().any(|tile| tile.parked.is_some())
    }

    fn toggle(&mut self) {
        if self.idle() {
            self.paused = false;
            for tile in &mut self.tiles {
                tile.parked = None;
            }
        } else {
            self.paused = true;
        }
    }

    fn park(&mut self, index: usize, point: gpui::Point<Pixels>) {
        let tile = &mut self.tiles[index];
        if let Some(bounds) = tile.bounds {
            let delta = point - bounds.origin;
            tile.parked = Some([
                f32::from(delta.x).clamp(0., f32::from(bounds.size.width)),
                f32::from(delta.y).clamp(0., f32::from(bounds.size.height)),
            ]);
        }
    }

    /// Takes each page to where its round shows the motion setting `name`,
    /// unless it is there already. A placed cursor there goes on, as it
    /// would not show the change.
    pub(super) fn show(&mut self, name: &str, settings: &Settings) {
        let held = self.paused || self.reduce_motion;
        for (tile, page) in self.tiles.iter_mut().zip(&PAGES) {
            let Some((round, phase)) = page.phase(name, settings) else {
                continue;
            };
            tile.parked = None;
            let until = phase.end.min(phase.from + PHASE);
            let there = tile.round == round && (phase.from..until).contains(&tile.clock);
            if held || !there {
                let clock = if held { phase.still } else { phase.from };
                (tile.round, tile.clock, tile.probed) = (round, clock, true);
            }
        }
    }

    /// Moves tile `index`'s clock to now and returns what it shows.
    fn step(&mut self, index: usize, settings: &Settings) -> (Moment, bool) {
        let (paused, still) = (self.paused, self.reduce_motion);
        let (tile, page) = (&mut self.tiles[index], &PAGES[index]);
        let now = Instant::now();
        let gap = tile
            .ticked
            .replace(now)
            .map_or(0., |before| (now - before).as_secs_f64());
        let script = &page.rounds[tile.round].script;
        if let Some(at) = tile.parked {
            return (parked(at, settings), false);
        }
        if still && !tile.probed {
            return (script.still(settings), false);
        }
        if !paused && !still {
            tile.clock += gap.min(MAX_STEP);
            tile.played += gap.min(MAX_STEP);
        }
        if let Some(moment) = script.at(settings, tile.clock) {
            return (moment, !still);
        }
        tile.clock = 0.;
        tile.round = (tile.round + 1) % page.rounds.len();
        let script = &page.rounds[tile.round].script;
        let start = script.at(settings, 0.);
        (start.unwrap_or_else(|| script.still(settings)), !still)
    }

    fn request(
        &mut self,
        index: usize,
        settings: Settings,
        (size, scale): ([u32; 2], f32),
        window: &Window,
        cx: &mut Context<Self>,
    ) {
        if self.tiles[index].busy || self.error.is_some() {
            return;
        }
        let (moment, moving) = self.step(index, &settings);
        let tile = &mut self.tiles[index];
        let frame = Frame {
            settings,
            size,
            scale,
            round: tile.round,
            moment,
            time: tile.played,
            moving,
        };
        // A playing cursor that holds still has nothing new to draw, and
        // its clock must still go on.
        if tile.last == Some(frame) {
            return;
        }
        tile.busy = true;
        let painter = tile.painter.take();
        let job = cx.background_spawn(async move {
            let page = &PAGES[index];
            let mut painter = painter.map_or_else(|| Painter::new(page), Ok)?;
            let image = painter.draw(page, frame);
            Ok::<_, String>((painter, image))
        });
        cx.spawn_in(window, async move |preview, cx| {
            let result = job.await;
            let _ = preview.update_in(cx, |preview, window, cx| {
                let tile = &mut preview.tiles[index];
                tile.busy = false;
                match result {
                    Ok((painter, image)) => {
                        tile.painter = Some(painter);
                        tile.last = Some(frame);
                        if let Some(old) = tile.image.replace(Arc::new(image)) {
                            cx.drop_image(old, Some(window));
                        }
                    }
                    Err(error) => preview.error = Some(error),
                }
                cx.notify();
            });
        })
        .detach();
    }
}

/// The settings the controls show, saved or not yet.
pub(super) fn shown(ui: &CursorUi, mut settings: Settings, cx: &gpui::App) -> Settings {
    for (knob, slider) in &ui.sliders {
        settings.set(knob, slider.read(cx).value().start());
    }
    let text = ui.tint.read(cx).value();
    if text.trim().is_empty() {
        settings.colour.tint = Settings::default().colour.tint;
    } else if let Ok(tint) = text.trim().parse() {
        settings.colour.tint = tint;
    }
    settings
}

/// Stops all motion, or lets every cursor go on with its script.
pub(super) fn play_button(ui: &CursorUi, cx: &mut Context<SettingsView>) -> Button {
    let preview = ui.preview.clone();
    let state = preview.read(cx);
    Button::new("cursor-play")
        .small()
        .label(if state.idle() { "Play" } else { "Pause" })
        .disabled(state.reduce_motion && !state.idle())
        .on_click(move |_, _, cx| {
            preview.update(cx, |preview, cx| {
                preview.toggle();
                cx.notify();
            });
        })
}

/// What a click on a page does, and why nothing moves.
pub(super) fn hint(ui: &CursorUi, cx: &Context<SettingsView>) -> AnyElement {
    let state = ui.preview.read(cx);
    let text = if state.tiles.iter().any(|tile| tile.parked.is_some()) {
        "Play lets the placed cursor go on."
    } else if state.reduce_motion {
        "Reduce Motion is on. Click a page to place its cursor."
    } else {
        "Click a page to place its cursor."
    };
    div()
        .min_w_0()
        .truncate()
        .text_size(theme::ui(theme::TEXT_XS))
        .text_color(theme::FG_2)
        .child(text)
        .into_any_element()
}

pub(super) fn panel(
    ui: &CursorUi,
    settings: Settings,
    cx: &mut Context<SettingsView>,
) -> AnyElement {
    if let Some(error) = &ui.preview.read(cx).error {
        return problem(format!("Preview unavailable: {error}"));
    }
    let settings = shown(ui, settings, cx);
    let mut rows = div().flex().flex_col().gap_2();
    for row in 0..PAGES.len() / 2 {
        rows = rows.child(
            div()
                .flex()
                .gap_2()
                .children([0, 1].map(|column| tile(ui, row * 2 + column, settings, cx))),
        );
    }
    rows.into_any_element()
}

fn tile(
    ui: &CursorUi,
    index: usize,
    settings: Settings,
    cx: &mut Context<SettingsView>,
) -> AnyElement {
    let preview = ui.preview.clone();
    let image = preview.read(cx).tiles[index].image.clone();
    let loading = image.is_none();
    let handle = preview.clone();
    let area = canvas(
        move |bounds, window, cx| {
            let in_view = window.content_mask().bounds.intersects(&bounds);
            let visible = window.is_visible() && in_view;
            let scale = window.scale_factor();
            window.defer(cx, move |window, cx| {
                handle.update(cx, |preview, cx| {
                    preview.tiles[index].bounds = Some(bounds);
                    preview.tiles[index].in_view = in_view;
                    let [w, h] = [f32::from(bounds.size.width), f32::from(bounds.size.height)];
                    if !visible || w <= 0. || h <= 0. {
                        return;
                    }
                    let size = [w, h].map(|side| (side * scale).round().max(1.) as u32);
                    preview.request(index, settings, (size, scale), window, cx);
                });
            });
        },
        move |bounds, _, window, _| {
            if let Some(image) = image {
                let corners = gpui::Corners::all(theme::RADIUS_SM);
                let _ = window.paint_image(bounds, bounds, corners, image, 0, false);
            }
        },
    )
    .size_full();
    let [down, drag, up, out] = [(); 4].map(|()| preview.clone());
    div()
        .id(("cursor-page", index))
        .relative()
        .flex_1()
        .min_w_0()
        // The pages are pictures of this size.
        .max_w(px(PAGE[0] as f32))
        .h(px(PAGE[1] as f32))
        .rounded(theme::RADIUS_SM)
        .overflow_hidden()
        .when(loading, |tile| {
            tile.bg(theme::BG).child(
                div()
                    .absolute()
                    .top_2()
                    .left_2()
                    .text_color(theme::FG_2)
                    .child("Preparing preview…"),
            )
        })
        .child(area)
        // Above the picture, so the dark page keeps an edge.
        .child(
            div()
                .absolute()
                .inset_0()
                .rounded(theme::RADIUS_SM)
                .border_1()
                .border_color(theme::LINE_STRONG),
        )
        .child(
            div()
                .absolute()
                .right(px(5.))
                .bottom(px(5.))
                .px(px(5.))
                .rounded(theme::RADIUS_XS)
                .bg(theme::BG)
                .text_size(theme::ui(theme::TEXT_XS))
                .text_color(theme::FG_2)
                .child(PAGES[index].caption),
        )
        .on_mouse_down(MouseButton::Left, move |event, _, cx| {
            down.update(cx, |preview, cx| {
                preview.dragging = Some(index);
                preview.park(index, event.position);
                cx.notify();
            });
        })
        .on_mouse_up(MouseButton::Left, move |_, _, cx| {
            up.update(cx, |preview, _| preview.dragging = None);
        })
        .on_mouse_up_out(MouseButton::Left, move |_, _, cx| {
            out.update(cx, |preview, _| preview.dragging = None);
        })
        .on_mouse_move(move |event, _, cx| {
            if event.pressed_button == Some(MouseButton::Left)
                && drag.read(cx).dragging == Some(index)
            {
                drag.update(cx, |preview, cx| {
                    preview.park(index, event.position);
                    cx.notify();
                });
            }
        })
        .into_any_element()
}
