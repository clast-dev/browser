//! Opens the window where it last was and remembers where it is (#409).

use std::path::{Path, PathBuf};
use std::time::Duration;

use gpui::{
    App, Bounds, Context, DisplayId, Subscription, Task, Window, WindowBounds, point, px, size,
};
use objc2_foundation::{NSNumber, NSString};

use super::{Shell, page_slot::chrome_view};
use crate::window_frame::{self, Rect, Saved, Screen};

/// How long after the last move or resize the frame is saved.
const SAVE_AFTER: Duration = Duration::from_millis(500);

/// The frame and screen a new window opens with. Full screen only for a
/// window that takes the `focus`: it would move the person to its Space.
pub(super) fn opening(
    cx: &App,
    state_dir: Option<&Path>,
    focus: bool,
) -> (WindowBounds, Option<DisplayId>) {
    let saved = state_dir.and_then(window_frame::load);
    let mut displays = cx.displays();
    let primary = cx.primary_display().map(|display| display.id());
    displays.sort_by_key(|display| Some(display.id()) != primary);
    let screens: Vec<_> = displays
        .iter()
        .map(|display| {
            let visible = display.visible_bounds();
            Screen {
                id: display.uuid().ok().map(|id| id.to_string()),
                visible: rect(visible),
            }
        })
        .collect();
    let cascade = !cx.windows().is_empty();
    let Some((on, frame)) = window_frame::place(saved.as_ref(), &screens, cascade) else {
        let least = size(px(960.), px(640.));
        return (
            WindowBounds::Windowed(Bounds::centered(None, least, cx)),
            None,
        );
    };
    let [x, y] = frame.origin.map(px);
    let [width, height] = frame.size.map(px);
    let bounds = Bounds::new(point(x, y), size(width, height));
    let bounds = match focus && saved.is_some_and(|saved| saved.fullscreen) {
        true => WindowBounds::Fullscreen(bounds),
        false => WindowBounds::Windowed(bounds),
    };
    (bounds, Some(displays[on].id()))
}

/// The id of the screen the window is on now. [`Window::display`] still
/// names the one before while a move to another screen is reported.
fn screen_id(window: &Window, cx: &App) -> Option<String> {
    let screen = chrome_view(window)?.window()?.screen()?;
    let number = screen
        .deviceDescription()
        .objectForKey(&NSString::from_str("NSScreenNumber"))?
        .downcast::<NSNumber>()
        .ok()?
        .unsignedIntValue();
    let display = cx.find_display(DisplayId::new(number.into()))?;
    display.uuid().ok().map(|id| id.to_string())
}

fn rect(bounds: Bounds<gpui::Pixels>) -> Rect {
    Rect {
        origin: [bounds.origin.x.into(), bounds.origin.y.into()],
        size: [bounds.size.width.into(), bounds.size.height.into()],
    }
}

/// Saves the window's frame a moment after it changes, and at once when the
/// window closes or the app quits.
pub(super) struct Remembered {
    state_dir: PathBuf,
    unsaved: Option<Saved>,
    saving: Option<Task<()>>,
    _changes: Subscription,
    _quit: Subscription,
}

impl Remembered {
    pub(super) fn new(state_dir: PathBuf, window: &mut Window, cx: &mut Context<Shell>) -> Self {
        let changes = cx.observe_window_bounds(window, |shell, window, cx| {
            let Some(remembered) = &mut shell.window_frame else {
                return;
            };
            let bounds = window.window_bounds();
            let frame = rect(bounds.get_bounds());
            remembered.unsaved = Some(Saved {
                screen: screen_id(window, cx),
                origin: Some(frame.origin),
                size: frame.size,
                fullscreen: matches!(bounds, WindowBounds::Fullscreen(_)),
            });
            remembered.saving = Some(cx.spawn(async move |shell, cx| {
                cx.background_executor().timer(SAVE_AFTER).await;
                let _ = shell.update(cx, |shell, _| shell.window_frame.as_mut().map(Self::flush));
            }));
        });
        let quit = cx.on_app_quit(|shell, _| {
            if let Some(remembered) = &mut shell.window_frame {
                remembered.flush();
            }
            async {}
        });
        Self {
            state_dir,
            unsaved: None,
            saving: None,
            _changes: changes,
            _quit: quit,
        }
    }

    fn flush(&mut self) {
        if let Some(saved) = self.unsaved.take()
            && let Err(error) = window_frame::save(&self.state_dir, &saved)
        {
            eprintln!("could not save the window's frame: {error}");
        }
    }
}

impl Drop for Remembered {
    fn drop(&mut self) {
        self.flush();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::sync::mpsc;

    /// A quit or a close inside [`SAVE_AFTER`] still saves the last size.
    #[gpui::test]
    fn a_resize_just_before_the_end_is_kept(cx: &mut gpui::TestAppContext) {
        cx.update(gpui_component::init);
        for quit in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let state_dir = dir.path().to_owned();
            let (actions, _commands) = mpsc::channel(8);
            let window = cx.add_window(move |window, cx| {
                let (_, updates) = mpsc::channel(1);
                Shell::new(window, cx, actions, updates, Some(state_dir))
            });
            cx.simulate_window_resize(window.into(), size(px(1111.), px(777.)));
            assert_eq!(window_frame::load(dir.path()), None, "not saved yet");
            match quit {
                true => cx.quit(),
                false => window
                    .update(cx, |_, window, _| window.remove_window())
                    .unwrap(),
            }
            cx.run_until_parked();
            let saved = window_frame::load(dir.path()).expect("a saved frame");
            assert_eq!(saved.size, [1111., 777.], "quit: {quit}");
        }
    }
}
