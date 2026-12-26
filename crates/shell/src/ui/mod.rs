//! What the windows on macOS, Linux and Windows draw from one source (#537).
//!
//! Nothing here may depend on the system or on one of the windows;
//! `tests/shared_ui.rs` checks that.
//!
//! A screen is a GPUI view that owns its state and touches no other
//! screen's. It emits an event for what it wants from the service and for
//! closing, and takes the answer through a method. The window subscribes,
//! talks to the service, and decides what opens, closes and goes where.

pub(crate) mod history;
pub(crate) mod pairing;
pub(crate) mod recording;
pub(crate) mod sessions;
pub(crate) mod settings;
pub(crate) mod theme;
pub(crate) mod usage;

use gpui::{
    AnyView, App, Bounds, InteractiveElement as _, IntoElement, KeyBinding, NoAction,
    ParentElement as _, ScrollHandle, SharedString, Styled as _, Window, canvas, div, fill, point,
    px, rgb, size,
};
use gpui_component::tooltip::Tooltip;

// The default asset source embeds only the component library's own icons.
gpui_kit_assets::icon_assets!(
    HeaderIcons,
    [
        ALargeSmall,
        Activity,
        Bot,
        CircleArrowDown,
        Download,
        Hand,
        House,
        KeyRound,
        Lock,
        MousePointer2,
        PanelsTopLeft,
        RotateCcw,
        ScrollText,
        Server,
        SquareMousePointer,
        StickyNote,
        User,
        Users,
        Video
    ]
);

/// The component icons plus the ones the shell's header adds. Register it
/// with the application instead of `gpui_kit_assets::Assets`.
pub struct ShellAssets;

impl gpui::AssetSource for ShellAssets {
    fn load(&self, path: &str) -> gpui::Result<Option<std::borrow::Cow<'static, [u8]>>> {
        if let Some(bytes) = HeaderIcons.load(path)? {
            return Ok(Some(bytes));
        }
        gpui_kit_assets::Assets.load(path)
    }

    fn list(&self, path: &str) -> gpui::Result<Vec<SharedString>> {
        let mut paths = gpui_kit_assets::Assets.list(path)?;
        paths.extend(HeaderIcons.list(path)?);
        paths.sort();
        paths.dedup();
        Ok(paths)
    }
}

/// The key context of a view that takes every key itself, as one that sends
/// them to a web page does. The component library binds Tab, Shift-Tab, Copy
/// and, in a debug build, an inspector's keys for the whole window, and a
/// binding goes before a view's `on_key_down`.
pub(crate) const RAW_KEYS: &str = "RawKeys";

/// Shows how far `scroll` is, at the right edge of the `relative` element
/// around what scrolls. It takes no clicks.
pub(crate) fn scrollbar(scroll: ScrollHandle) -> impl IntoElement {
    canvas(
        |_, _, _| {},
        move |bounds, (), window, _| {
            let max = scroll.max_offset().y;
            let height = bounds.size.height;
            if max > px(0.) && height > px(0.) {
                let thumb = (height * (height / (height + max))).clamp(px(12.).min(height), height);
                let y = bounds.top() + (height - thumb) * (-scroll.offset().y / max);
                let thumb = Bounds::new(point(bounds.left(), y), size(bounds.size.width, thumb));
                window.paint_quad(fill(thumb, rgb(0x9bb7d5)));
            }
        },
    )
    .absolute()
    .top_0()
    .right(px(2.))
    .h_full()
    .w(px(4.))
}

/// A tooltip that stays inside the window. Text the window is too low for
/// ends in an ellipsis.
pub(crate) fn hint(text: SharedString, window: &mut Window, cx: &mut App) -> AnyView {
    /// What the library's tooltip adds around its text, in rem.
    const AROUND: gpui::Size<f32> = size(2.6, 1.9);
    let hint = move |window: &mut Window, _: &mut App| {
        let (size, rem) = (window.viewport_size(), window.rem_size());
        // As GPUI draws it: many lines would add up what it rounds.
        let line = window.pixel_snap(rem * 1.25);
        let lines = (size.height - rem * AROUND.height) / line;
        div()
            .debug_selector(|| "hint".to_owned())
            .max_w(theme::ui(360.).min(size.width - rem * AROUND.width))
            .line_height(line)
            .line_clamp((lines as usize).max(1))
            .text_ellipsis()
            .child(text.clone())
    };
    Tooltip::element(hint).build(window, cx)
}

/// Sets the component library up in the shell's colors. Call it once, before
/// the first window.
pub(crate) fn init(cx: &mut App) {
    gpui_component::init(cx);
    theme::install(cx);
    cx.bind_keys(
        ["tab", "shift-tab", "ctrl-c", "cmd-c", "ctrl-shift-i"]
            .map(|keys| KeyBinding::new(keys, NoAction, Some(RAW_KEYS))),
    );
}

#[cfg(test)]
mod tests {
    use gpui::{
        Context, FocusHandle, IntoElement, KeyDownEvent, Render, TestAppContext, Window, div,
        prelude::*,
    };
    use gpui_component::Root;

    use super::*;

    struct Page {
        focus: FocusHandle,
        keys: Vec<String>,
    }

    impl Render for Page {
        fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
            div()
                .size_full()
                .key_context(RAW_KEYS)
                .track_focus(&self.focus)
                .on_key_down(cx.listener(|page, event: &KeyDownEvent, _, _| {
                    page.keys.push(event.keystroke.key.clone());
                }))
        }
    }

    #[gpui::test]
    fn a_view_that_takes_raw_keys_gets_the_ones_the_root_binds(cx: &mut TestAppContext) {
        cx.update(init);
        let mut page = None;
        let (_, window) = cx.add_window_view(|window, cx| {
            let view = cx.new(|cx| {
                let focus = cx.focus_handle();
                focus.focus(window, cx);
                Page {
                    focus,
                    keys: Vec::new(),
                }
            });
            page = Some(view.clone());
            Root::new(view, window, cx)
        });
        window.simulate_keystrokes("tab shift-tab ctrl-c cmd-c ctrl-shift-i a");
        let keys = window.read(|cx| page.unwrap().read(cx).keys.clone());
        assert_eq!(keys, ["tab", "tab", "c", "c", "i", "a"]);
    }
}
