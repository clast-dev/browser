//! The capture viewer in the Mac window. It covers the native page and takes
//! the keys until it closes.

use gpui::{
    App, AppContext as _, Context, Entity, FocusHandle, Focusable as _, Subscription, Window, px,
};

use super::{Shell, focus_chrome, settings, sidebar};
use crate::ui::viewer::{CaptureViewer, Captures, ViewerClosed};

pub(super) struct OpenViewer {
    pub(super) view: Entity<CaptureViewer>,
    /// The thumbnail that gets the focus back.
    origin: FocusHandle,
    _closed: Subscription,
}

/// State observed by the native window tests after dispatching real input.
impl Shell {
    #[doc(hidden)]
    pub fn note_viewer_label(&self, cx: &App) -> Option<&'static str> {
        Some(self.viewer.as_ref()?.view.read(cx).label())
    }

    #[doc(hidden)]
    pub fn note_viewer_split(&self, cx: &App) -> Option<f32> {
        self.viewer.as_ref()?.view.read(cx).split()
    }

    #[doc(hidden)]
    pub fn note_viewer_grip(&self, cx: &App) -> Option<(f32, f32)> {
        self.viewer.as_ref()?.view.read(cx).grip()
    }

    #[doc(hidden)]
    pub fn note_viewer_zoom(&self, cx: &App) -> Option<f32> {
        self.viewer.as_ref()?.view.read(cx).zoom()
    }
}

impl Shell {
    pub(super) fn open_viewer(
        &mut self,
        title: String,
        captures: Captures,
        after: bool,
        origin: FocusHandle,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.viewer.is_some() || !captures.has(after) {
            return;
        }
        self.dismiss_address_suggestions(cx);
        self.page_should_have_focus = false;
        self.focus_page_on_mount = false;
        focus_chrome(window);
        let view = cx.new(|cx| {
            CaptureViewer::new(
                title,
                captures,
                after,
                settings::reduce_motion(),
                px(sidebar::TRAFFIC_LIGHTS_END),
                cx,
            )
        });
        view.focus_handle(cx).focus(window, cx);
        let closed = cx.subscribe_in(&view, window, |shell, _, _: &ViewerClosed, window, cx| {
            shell.close_viewer(window, cx);
        });
        self.viewer = Some(OpenViewer {
            view,
            origin,
            _closed: closed,
        });
        cx.notify();
    }

    pub(super) fn close_viewer(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(OpenViewer { view, origin, .. }) = self.viewer.take() {
            view.update(cx, |view, cx| view.release(window, cx));
            origin.focus(window, cx);
            cx.notify();
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use gpui::{Image, ImageFormat, TestAppContext};
    use tokio::sync::mpsc;

    use super::*;

    #[gpui::test]
    fn the_window_opens_only_a_capture_it_has_and_takes_the_focus_back(cx: &mut TestAppContext) {
        cx.update(crate::ui::init);
        let (shell, cx) = cx.add_window_view(|window, cx| {
            let (actions, _) = mpsc::channel(1);
            let (_, updates) = mpsc::channel(1);
            Shell::new(window, cx, actions, updates, None)
        });
        let mut png = Vec::new();
        png::Encoder::new(&mut png, 2, 1)
            .write_header()
            .unwrap()
            .write_image_data(&[0, 255])
            .unwrap();
        let image = Arc::new(Image::from_bytes(ImageFormat::Png, png));
        let open = |after, cx: &mut gpui::VisualTestContext| {
            cx.update(|window, cx| {
                shell.update(cx, |shell, cx| {
                    let captures = Captures::new([Some(image.clone()), None], Ok(()));
                    let origin = shell.focus.clone();
                    shell.open_viewer("Note".into(), captures, after, origin, window, cx);
                })
            });
            cx.run_until_parked();
            cx.read(|cx| shell.read(cx).note_viewer_label(cx))
        };
        assert_eq!(open(true, cx), None, "the answer has no image");
        assert!(!Captures::new([None, None], Err("Missing geometry")).has(false));
        assert_eq!(open(false, cx), Some("Before"));
        let focused = |cx: &mut gpui::VisualTestContext| {
            cx.update(|window, cx| shell.read(cx).focus.is_focused(window))
        };
        assert!(!focused(cx));
        cx.simulate_keystrokes("escape");
        cx.run_until_parked();
        cx.read(|cx| assert!(shell.read(cx).viewer.is_none()));
        assert!(focused(cx));
    }
}
