//! The bar of an element recording: its progress while it runs, then Play,
//! Save and Discard. The clip belongs to the window until the person saves it.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Instant;

use gpui::{
    Context, EventEmitter, Image, ImageFormat, ObjectFit, RenderImage, Task, Window, div, img,
    prelude::*, relative,
};
use gpui_component::{
    ActiveTheme as _, Disableable as _, Sizable as _,
    button::{Button, ButtonVariants as _},
};
use tokio::sync::oneshot;

use super::theme;
use crate::clip::Clip;
use crate::recording::{Feed, Progress, save};

/// A window lower than this puts the buttons of a finished clip first.
const LOW_BELOW: f32 = 240.;

/// Why there is no recording, for the window's error line.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct RecordingFailed(pub String);

/// The window shows it while it [is open](Self::is_open).
#[derive(Default)]
pub(crate) struct RecordingView {
    /// The person has yet to pick the element.
    picking: bool,
    /// Their click in the page picks it from now on.
    armed: bool,
    preview: Option<Arc<RenderImage>>,
    status: String,
    stop: Option<oneshot::Sender<()>>,
    clip: Option<Arc<Clip>>,
    texture: Option<Arc<RenderImage>>,
    playback: Option<Task<()>>,
    saving: bool,
    saved: bool,
}

impl EventEmitter<RecordingFailed> for RecordingView {}

impl RecordingView {
    /// A recording runs, or its clip is still here.
    pub fn is_open(&self) -> bool {
        !self.status.is_empty()
    }

    /// The next click in the page picks the element.
    pub fn is_armed(&self) -> bool {
        self.armed && self.picking && self.is_recording()
    }

    /// The recording runs, or waits for the pick.
    pub fn is_recording(&self) -> bool {
        self.stop.is_some()
    }

    /// Closing the view now would lose what the person recorded.
    pub fn is_unsaved(&self) -> bool {
        self.is_open() && !self.picking && !self.saved
    }

    /// Shows a recording that starts, of an element the person has yet to
    /// pick when it `picks`.
    pub fn begin(&mut self, picks: bool, feed: Feed, cx: &mut Context<Self>) {
        let Feed { stop, mut progress } = feed;
        *self = Self {
            picking: picks,
            status: "Starting recording…".into(),
            stop: Some(stop),
            ..Self::default()
        };
        cx.notify();
        let renderer = cx.svg_renderer();
        cx.spawn(async move |view, cx| {
            while let Some(event) = progress.recv().await {
                if let Progress::Preview(bytes) = event {
                    let renderer = renderer.clone();
                    let preview = cx
                        .background_executor()
                        .spawn(async move {
                            Image::from_bytes(ImageFormat::Png, bytes)
                                .to_image_data(renderer)
                                .ok()
                        })
                        .await;
                    let shown = view.update(cx, |view, cx| {
                        if let Some(old) = std::mem::replace(&mut view.preview, preview) {
                            cx.drop_image(old, None);
                        }
                        cx.notify();
                    });
                    if shown.is_err() {
                        return;
                    }
                    continue;
                }
                let finished = matches!(&event, Progress::Done(..));
                if view.update(cx, |view, cx| view.show(event, cx)).is_err() || finished {
                    return;
                }
            }
            let _ = view.update(cx, |view, cx| {
                view.fail("Recording interrupted by disconnect".into(), cx);
            });
        })
        .detach();
    }

    fn show(&mut self, event: Progress, cx: &mut Context<Self>) {
        match event {
            Progress::Armed if self.stop.is_some() => {
                self.armed = true;
                self.status = "Pick an element to start recording".into();
            }
            Progress::Status(status) if self.stop.is_some() => {
                self.picking = false;
                self.status = status;
            }
            Progress::Armed | Progress::Status(_) | Progress::Preview(_) => {}
            Progress::Done(clip, reason) => {
                if clip.len() == 0 && self.picking && self.stop.is_none() {
                    // The person cancelled the pick.
                    *self = Self::default();
                    return cx.notify();
                }
                if clip.len() == 0 {
                    return self.fail(format!("{reason} · no frames saved"), cx);
                }
                self.drop_preview(cx);
                self.picking = false;
                self.stop = None;
                self.status = format!("{reason} · {} frames · MOV or PNG, no audio", clip.len());
                self.clip = Some(Arc::new(clip));
            }
        }
        cx.notify();
    }

    /// The recording ended with nothing to keep.
    fn fail(&mut self, reason: String, cx: &mut Context<Self>) {
        self.drop_preview(cx);
        *self = Self::default();
        cx.emit(RecordingFailed(reason));
        cx.notify();
    }

    /// Ends the recording. The clip stays, to review.
    pub fn stop(&mut self, cx: &mut Context<Self>) {
        if let Some(stop) = self.stop.take() {
            let _ = stop.send(());
            self.status = "Finishing clip…".into();
            cx.notify();
        }
    }

    /// Drops the clip.
    pub fn discard(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.drop_preview(cx);
        self.release(window, cx);
        *self = Self::default();
        cx.notify();
    }

    fn drop_preview(&mut self, cx: &mut Context<Self>) {
        if let Some(preview) = self.preview.take() {
            cx.drop_image(preview, None);
        }
    }

    fn release(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(texture) = self.texture.take() {
            cx.drop_image(texture, Some(window));
        }
    }

    fn play(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(clip) = self.clip.clone() else {
            return;
        };
        let renderer = cx.svg_renderer();
        self.playback = Some(cx.spawn_in(window, async move |view, cx| {
            let start = Instant::now();
            let mut first = None;
            for (bytes, at) in clip.frames() {
                let due = at.saturating_sub(*first.get_or_insert(at));
                let image = Image::from_bytes(ImageFormat::Png, bytes.to_vec());
                let renderer = renderer.clone();
                let decoded = cx
                    .background_executor()
                    .spawn(async move { image.to_image_data(renderer).ok() })
                    .await;
                cx.background_executor()
                    .timer(due.saturating_sub(start.elapsed()))
                    .await;
                let shown = view.update_in(cx, |view, window, cx| {
                    view.release(window, cx);
                    view.texture = decoded;
                    cx.notify();
                });
                if shown.is_err() {
                    break;
                }
            }
        }));
    }

    fn save(&mut self, cx: &mut Context<Self>) {
        let Some(clip) = self.clip.clone() else {
            return;
        };
        let Some(home) = std::env::home_dir().filter(|home| *home != PathBuf::new()) else {
            self.status = "Home folder unavailable".into();
            cx.notify();
            return;
        };
        let path = cx.prompt_for_new_path(&home, Some("Element.mov"));
        self.saving = true;
        cx.notify();
        cx.spawn(async move |view, cx| {
            let result = match path.await {
                Ok(Ok(Some(path))) => Some(
                    cx.background_executor()
                        .spawn(async move { save(&path, &clip) })
                        .await,
                ),
                Ok(Ok(None)) => None,
                _ => Some(Err("Could not open Save dialog".into())),
            };
            let _ = view.update(cx, |view, cx| {
                view.saving = false;
                match result {
                    Some(Ok(())) => {
                        view.saved = true;
                        view.status = "Clip saved".into();
                    }
                    Some(Err(reason)) => view.status = reason,
                    None => {}
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// What it says, how many frames the clip has, and whether it plays.
    pub fn test_state(&self) -> (&str, usize, bool) {
        (
            &self.status,
            self.clip.as_ref().map_or(0, |clip| clip.len()),
            self.texture.is_some(),
        )
    }
}

impl Render for RecordingView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        // One line leaves a low window a page to click in.
        let one_line = self.clip.is_none();
        let status = div()
            .flex_1()
            .min_w(theme::ui(120.))
            // The live picture wraps out of sight where it has no room.
            .when(one_line, |line| {
                line.flex()
                    .flex_wrap()
                    .gap_2()
                    .h(theme::ui(24.))
                    .line_height(theme::ui(24.))
                    .overflow_hidden()
            })
            .child(
                div()
                    .flex_1()
                    .min_w(theme::ui(120.))
                    .when(one_line, |status| status.truncate())
                    .child(self.status.clone()),
            )
            .when_some(self.preview.clone(), |line, preview| {
                line.child(
                    img(preview)
                        .debug_selector(|| "preview".to_owned())
                        .w(theme::ui(88.))
                        .h(theme::ui(24.))
                        .object_fit(ObjectFit::Contain),
                )
            });
        let bar = div()
            .debug_selector(|| "recording-bar".to_owned())
            .flex_none()
            .flex()
            // The buttons go under the status in a narrow window.
            .flex_wrap()
            .items_center()
            .gap_2()
            .px_3()
            .py_2()
            .bg(cx.theme().muted)
            .text_color(theme::FG)
            .text_sm();
        if self.clip.is_none() {
            return bar.child(status).when(self.is_recording(), |bar| {
                bar.when(!self.picking, |bar| {
                    bar.child(div().text_color(cx.theme().danger).child("● REC"))
                })
                .child(
                    Button::new("stop-clip")
                        .debug_selector(|| "stop-clip".to_owned())
                        .small()
                        .label(if self.picking { "Cancel" } else { "Stop" })
                        .on_click(cx.listener(|view, _, _, cx| view.stop(cx))),
                )
            });
        }
        let buttons = [
            Button::new("play-clip")
                .debug_selector(|| "play-clip".to_owned())
                .small()
                .label("Play")
                .on_click(cx.listener(|view, _, window, cx| view.play(window, cx))),
            Button::new("save-clip")
                .debug_selector(|| "save-clip".to_owned())
                .small()
                .primary()
                .label("Save…")
                .disabled(self.saving)
                .on_click(cx.listener(|view, _, _, cx| view.save(cx))),
            Button::new("discard-clip")
                .debug_selector(|| "discard-clip".to_owned())
                .small()
                .label("Discard")
                .disabled(self.saving)
                .on_click(cx.listener(|view, _, window, cx| view.discard(window, cx))),
        ];
        let height = window.viewport_size().height;
        let playing = self.texture.clone().map(|texture| {
            img(texture)
                .debug_selector(|| "playing".to_owned())
                .object_fit(ObjectFit::Contain)
        });
        if height < theme::ui(LOW_BELOW) {
            // What does not fit scrolls out of view: rather the words than a
            // button or the picture.
            return bar
                .children(buttons)
                .children(
                    playing.map(|picture| picture.flex_1().min_w(theme::ui(42.)).h(theme::ui(24.))),
                )
                .child(status.flex_basis(relative(1.)));
        }
        let picture = theme::ui(128.).min(height * 0.5 - theme::ui(80.));
        bar.child(status)
            .children(playing.map(|playing| playing.w(picture * 1.75).h(picture)))
            .children(buttons)
    }
}

#[cfg(test)]
mod tests {
    use std::{cell::RefCell, rc::Rc};

    use gpui::{Entity, TestAppContext, VisualTestContext};
    use gpui_component::Root;

    use super::*;
    use crate::recording::{Recorder, channel, tests::clip};

    type Failures = Rc<RefCell<Vec<RecordingFailed>>>;

    fn open(cx: &mut TestAppContext) -> (Entity<RecordingView>, Failures, &mut VisualTestContext) {
        cx.update(crate::ui::init);
        let failures = Failures::default();
        let heard = failures.clone();
        let mut opened = None;
        let (_, window) = cx.add_window_view(|window, cx| {
            let view = cx.new(|_| RecordingView::default());
            cx.subscribe(&view, move |_, _, event: &RecordingFailed, _| {
                heard.borrow_mut().push(event.clone());
            })
            .detach();
            opened = Some(view.clone());
            Root::new(view, window, cx)
        });
        (opened.unwrap(), failures, window)
    }

    fn begin(
        view: &Entity<RecordingView>,
        picks: bool,
        window: &mut VisualTestContext,
    ) -> Recorder {
        let (recorder, feed) = channel();
        view.update(window, |view, cx| view.begin(picks, feed, cx));
        recorder
    }

    #[gpui::test]
    fn a_stopped_recording_leaves_a_clip_until_it_is_discarded(cx: &mut TestAppContext) {
        let (view, failures, window) = open(cx);
        let recorder = begin(&view, true, window);
        view.update(window, |view, cx| {
            assert!(!view.is_armed() && !view.is_unsaved());
            view.show(Progress::Armed, cx);
            assert!(view.is_armed() && !view.is_unsaved());
            view.show(Progress::Status("Recording · 1 s / 60 s".into()), cx);
            assert!(view.is_recording() && !view.is_armed() && view.is_unsaved());
            view.stop(cx);
            assert!(!view.is_recording() && view.is_unsaved());
            // A sample that was on its way changes nothing.
            view.show(Progress::Status("Recording · 2 s / 60 s".into()), cx);
            assert_eq!(view.test_state().0, "Finishing clip…");
            view.show(Progress::Done(clip(), "Stopped".into()), cx);
            let (status, frames, playing) = view.test_state();
            assert_eq!(status, "Stopped · 2 frames · MOV or PNG, no audio");
            assert_eq!((frames, playing), (2, false));
            assert!(view.is_unsaved());
        });
        window.update(|window, cx| view.update(cx, |view, cx| view.discard(window, cx)));
        assert!(!window.read(|cx| view.read(cx).is_open()));
        assert_eq!(*failures.borrow(), []);
        drop(recorder);
    }

    #[gpui::test]
    fn the_bar_leaves_a_low_window_room_for_the_page(cx: &mut TestAppContext) {
        let (view, _, window) = open(cx);
        window.simulate_resize(gpui::size(gpui::px(420.), gpui::px(260.)));
        let _recorder = begin(&view, true, window);
        window.update(|window, cx| {
            view.update(cx, |view, cx| {
                view.show(Progress::Done(clip(), "Stopped".into()), cx);
                view.play(window, cx);
            });
        });
        window.run_until_parked();
        assert!(window.read(|cx| view.read(cx).test_state().2), "it plays");
        let bar = window.debug_bounds("recording-bar").unwrap();
        assert!(bar.size.height <= gpui::px(110.), "{bar:?}");
    }

    #[gpui::test]
    fn a_recording_takes_one_row_and_shows_its_picture_where_it_fits(cx: &mut TestAppContext) {
        let (view, _, window) = open(cx);
        let _recorder = begin(&view, true, window);
        view.update(window, |view, cx| {
            view.show(Progress::Status("Recording · 60 s / 60 s".into()), cx);
            let png = clip().frames().next().unwrap().0.to_vec();
            let png = Image::from_bytes(ImageFormat::Png, png);
            view.preview = Some(png.to_image_data(cx.svg_renderer()).unwrap());
        });
        for (width, percent, fits) in [
            (420., 80, true),
            (420., 100, true),
            (420., 150, false),
            (640., 150, true),
        ] {
            window.simulate_resize(gpui::size(gpui::px(width), gpui::px(260.)));
            window.update(|_, cx| theme::set_interface_size(percent, cx));
            window.run_until_parked();
            let bar = window.debug_bounds("recording-bar").unwrap();
            let stop = window.debug_bounds("stop-clip").unwrap();
            let preview = window.debug_bounds("preview").unwrap();
            let at = format!("{width} at {percent}%: {bar:?} {stop:?} {preview:?}");
            assert!(bar.size.height <= theme::ui(48.), "{at}");
            assert!(stop.right() <= bar.right(), "{at}");
            assert!(preview.right() <= stop.left(), "{at}");
            assert_eq!(preview.bottom() <= bar.bottom(), fits, "{at}");
            assert!(fits || preview.top() >= stop.bottom(), "{at}");
        }
        window.update(|_, cx| theme::set_interface_size(100, cx));
    }

    #[gpui::test]
    fn a_low_window_shows_a_finished_clip_and_its_buttons_above_the_words(cx: &mut TestAppContext) {
        let (view, _, window) = open(cx);
        let _recorder = begin(&view, true, window);
        window.update(|window, cx| {
            view.update(cx, |view, cx| {
                view.show(Progress::Done(clip(), "Stopped".into()), cx);
                view.play(window, cx);
            });
        });
        // The window's toolbar leaves at least this much to the bar.
        for (percent, room) in [(100, 130.), (110, 120.), (125, 108.), (150, 80.)] {
            window.simulate_resize(gpui::size(gpui::px(420.), gpui::px(260.)));
            window.update(|_, cx| theme::set_interface_size(percent, cx));
            for status in [
                "Stopped · 2 frames · MOV or PNG, no audio",
                "Choose a new file name. File exists (os error 17)",
            ] {
                view.update(window, |view, cx| {
                    view.status = status.into();
                    cx.notify();
                });
                window.run_until_parked();
                let bar = window.debug_bounds("recording-bar").unwrap();
                for part in ["play-clip", "save-clip", "discard-clip", "playing"] {
                    let bounds = window.debug_bounds(part).unwrap_or_else(|| {
                        panic!("no {part} at {percent}%");
                    });
                    let at = format!("{part} at {percent}%: {bounds:?} in {bar:?}");
                    assert!(bounds.bottom() - bar.top() <= gpui::px(room), "{at}");
                    assert!(bounds.right() <= bar.right(), "{at}");
                    assert!(bounds.size.height >= theme::ui(19.), "{at}");
                }
            }
        }
        window.update(|_, cx| theme::set_interface_size(100, cx));
    }

    #[gpui::test]
    fn a_recording_without_frames_closes_and_says_why(cx: &mut TestAppContext) {
        let (view, failures, window) = open(cx);
        let _recorder = begin(&view, true, window);
        view.update(window, |view, cx| {
            view.show(Progress::Done(Clip::default(), "Page changed".into()), cx);
            assert!(!view.is_open());
        });
        assert_eq!(
            *failures.borrow(),
            [RecordingFailed("Page changed · no frames saved".into())]
        );
    }

    #[gpui::test]
    fn a_cancelled_pick_closes_the_bar_without_an_error(cx: &mut TestAppContext) {
        let (view, failures, window) = open(cx);
        let _recorder = begin(&view, true, window);
        view.update(window, |view, cx| {
            view.show(Progress::Armed, cx);
            view.stop(cx);
            view.show(Progress::Done(Clip::default(), "Stopped".into()), cx);
            assert!(!view.is_open());
        });
        assert_eq!(*failures.borrow(), []);
    }

    #[gpui::test]
    fn a_recorder_that_goes_away_closes_the_bar(cx: &mut TestAppContext) {
        let (view, failures, window) = open(cx);
        drop(begin(&view, false, window));
        window.run_until_parked();
        assert!(!window.read(|cx| view.read(cx).is_open()));
        assert_eq!(
            *failures.borrow(),
            [RecordingFailed(
                "Recording interrupted by disconnect".into()
            )]
        );
    }
}
