//! What the windows on macOS, Linux and Windows draw from one source (#537).
//!
//! Nothing here may depend on the system or on one of the windows;
//! `tests/shared_ui.rs` checks that.
//!
//! A screen is a GPUI view that owns its state and touches no other
//! screen's. It emits an event for what it wants from the service and for
//! closing, and takes the answer through a method. The window subscribes,
//! talks to the service, and decides what opens, closes and goes where.

pub(crate) mod address;
pub(crate) mod history;
pub(crate) mod home;
pub(crate) mod notes;
pub(crate) mod pairing;
pub(crate) mod picture;
pub(crate) mod recording;
pub(crate) mod servers;
pub(crate) mod sessions;
pub(crate) mod settings;
pub(crate) mod sidebar;
pub(crate) mod tabs;
pub(crate) mod theme;
pub(crate) mod toolbar;
pub(crate) mod usage;
pub(crate) mod viewer;

use std::cell::Cell;
use std::rc::Rc;

use gpui::{
    App, Bounds, Edges, InteractiveElement, IntoElement, KeyBinding, NoAction, Pixels,
    ScrollHandle, SharedString, Styled as _, Window, canvas, fill, point, px, rgb, size,
};
use gpui_component::{
    input::{IndentInline, OutdentInline},
    window_paddings,
};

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

/// How far the frame reaches in from each side of the window. The component
/// root draws one where the desktop leaves it to the app, as GNOME does.
pub(crate) fn frame(window: &Window) -> Edges<Pixels> {
    // The root's border comes on top of the padding for its shadow.
    window_paddings(window).map(|side| {
        if *side > px(0.) {
            *side + px(1.)
        } else {
            *side
        }
    })
}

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

/// Whether what the keys chose on a page is in view, for [`reveal`].
#[derive(Default)]
pub(crate) struct InView {
    wanted: Cell<bool>,
    /// Where on the page the last drawing had it, the page's own place, and
    /// whether it was in view.
    drawn: Cell<Option<(Pixels, Bounds<Pixels>, bool)>>,
}

impl InView {
    /// The next drawing brings it into view, or leaves it where it is.
    pub fn want(&self, wanted: bool) {
        self.wanted.set(wanted);
    }

    /// The person is about to move it themself.
    pub fn let_go(&self) {
        self.drawn.set(None);
    }
}

/// Scrolls `page` by as little as brings the element it is drawn over into
/// view, and what is `above` it if there is room for both: when that is
/// wanted, and when something else on the page pushed it out. It leaves the
/// person's own scrolling alone. An element that is higher than the page shows
/// from its top. Unlike [`ScrollHandle::scroll_to_item`] it takes any element
/// in the page, which has to be `relative`.
pub(crate) fn reveal(page: ScrollHandle, kept: Rc<InView>, above: Pixels) -> impl IntoElement {
    canvas(
        move |bounds, window, cx| {
            let (view, offset) = (page.bounds(), page.offset());
            let place = bounds.top() - view.top() - offset.y;
            let least = bounds.size.height.min(view.size.height / 2.);
            let shows = bounds.top() >= view.top() && bounds.top() + least <= view.bottom();
            let before = kept.drawn.replace(Some((place, view, shows)));
            let pushed = before.is_some_and(|(before, page, showed)| {
                // Less than that is rounding.
                let moved = (place - before).abs() > px(1.) || page != view;
                showed && moved && !shows
            });
            if !kept.wanted.replace(false) && !pushed {
                return;
            }
            kept.drawn.set(Some((place, view, true)));
            // An element's border is around what is laid over it.
            let bounds = bounds.dilate(px(1.));
            let fits = bounds.size.height + above <= view.size.height;
            let top = bounds.top() - if fits { above } else { px(0.) };
            let down = (bounds.bottom() - view.bottom()).min(top - view.top());
            let by = if top < view.top() {
                top - view.top()
            } else {
                down.max(px(0.))
            };
            if by != px(0.) {
                // Not before all of this drawing is measured.
                window.defer(cx, move |window, _| {
                    page.set_offset(point(offset.x, offset.y - by));
                    window.refresh();
                });
            }
        },
        |_, (), _, _| {},
    )
    .absolute()
    .inset_0()
}

/// Tab and Shift+Tab leave the text area in `around` instead of indenting.
pub(crate) fn leaves_on_tab<E: InteractiveElement>(around: E) -> E {
    around
        .capture_action(|_: &IndentInline, window, cx| {
            cx.stop_propagation();
            window.focus_next(cx);
        })
        .capture_action(|_: &OutdentInline, window, cx| {
            cx.stop_propagation();
            window.focus_prev(cx);
        })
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

/// Presses and releases each of `keys`: a button acts on the release, which
/// GPUI's own `simulate_keystrokes` leaves out.
#[cfg(test)]
pub(crate) fn press_keys(cx: &mut gpui::VisualTestContext, keys: &'static str) {
    for key in keys.split(' ') {
        cx.simulate_keystrokes(key);
        let keystroke = gpui::Keystroke::parse(key).unwrap();
        cx.simulate_event(gpui::KeyUpEvent { keystroke });
        cx.run_until_parked();
    }
}

#[cfg(test)]
mod tests {
    use gpui::{
        Context, FocusHandle, IntoElement, KeyDownEvent, Render, TestAppContext, div, prelude::*,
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
