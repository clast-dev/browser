//! GPUI owns hover timing. Its texture sits behind the native
//! page, so paint the chosen hint in a mouse-transparent sibling of the page.
use clast_browser_avatar::{GRID, Ink, Shape};
use gpui::{
    AnyView, App, Context, Div, ElementId, SharedString, Stateful, Window, canvas, div, prelude::*,
    px,
};
use objc2::{MainThreadMarker, MainThreadOnly, define_class, msg_send, rc::Retained};
use objc2_app_kit::{NSFont, NSLineBreakMode, NSTextField, NSView, NSWindowOrderingMode};
use objc2_foundation::{NSObjectProtocol, NSPoint, NSRect, NSSize, NSString};

use super::page_slot::{chrome_view, round_corners, slot_frame};
use super::theme;
use super::theme::{native_color, set_layer_color};

define_class!(
    // SAFETY: NSView supports subclassing and is used only on the main thread.
    #[unsafe(super(NSView))]
    #[name = "ClastSidebarHint"]
    #[thread_kind = MainThreadOnly]
    struct Card;
    unsafe impl NSObjectProtocol for Card {}
    impl Card {
        #[unsafe(method_id(hitTest:))]
        fn hit_test(&self, _: NSPoint) -> Option<Retained<NSView>> { None }
    }
);

/// Where a hint sits.
#[derive(Clone, Copy)]
pub(super) enum Place {
    /// Beside the sidebar, whose trailing edge this is.
    Sidebar(f32),
    /// Under the toolbar, at the pointer.
    Toolbar,
    /// At the pointer.
    Pointer,
}

/// `child` with a hint on hover that stays above a native page. A
/// [`Button`](gpui_component::button::Button)'s own tooltip is drawn under
/// it, so a button that can sit beside a page goes in here instead.
pub(super) fn hinted(
    id: impl Into<ElementId>,
    text: impl Into<SharedString>,
    place: Place,
    child: impl IntoElement,
) -> Stateful<Div> {
    let text = text.into();
    div()
        .id(id)
        .flex_shrink_0()
        .tooltip(move |window, cx| build(&text, None, place, window, cx))
        .child(child)
}

struct Hint {
    card: Retained<Card>,
    place: Place,
    _keys: gpui::Subscription,
    _bounds: gpui::Subscription,
}

impl Drop for Hint {
    fn drop(&mut self) {
        self.card.removeFromSuperview();
    }
}

pub(super) fn build(
    text: &str,
    avatar: Option<(&[Shape], u32)>,
    place: Place,
    window: &mut Window,
    cx: &mut App,
) -> AnyView {
    let Some(mtm) = MainThreadMarker::new().filter(|_| chrome_view(window).is_some()) else {
        return gpui_component::tooltip::Tooltip::new(text.to_owned()).build(window, cx);
    };
    // SAFETY: Card inherits NSView's designated initializer.
    let card: Retained<Card> =
        unsafe { msg_send![mtm.alloc::<Card>(), initWithFrame: NSRect::ZERO] };
    round_corners(&card, 8.);
    set_layer_color(&card, theme::SURFACE_2, false);
    set_layer_color(&card, theme::LINE_STRONG, true);
    let label = NSTextField::wrappingLabelWithString(&NSString::from_str(text), mtm);
    let scale = f64::from(theme::scale());
    let font = NSFont::systemFontOfSize(13. * scale);
    label.setFont(Some(&font));
    label.setTextColor(Some(&native_color(theme::FG)));
    label.setLineBreakMode(NSLineBreakMode::ByWordWrapping);
    label.setMaximumNumberOfLines(0);
    let inset = if avatar.is_some() {
        40. * scale + 16.
    } else {
        8.
    };
    let viewport = window.viewport_size();
    let edge = match place {
        Place::Sidebar(edge) => edge,
        Place::Toolbar | Place::Pointer => 0.,
    };
    let remaining = f64::from(f32::from(viewport.width) - edge) - inset - 26.;
    let max_width = remaining.clamp(100., 340. * scale);
    label.setPreferredMaxLayoutWidth(max_width);
    let size = label.sizeThatFits(NSSize::new(max_width, f64::MAX));
    let available = (f64::from(f32::from(viewport.height)) - 20.).max(40.);
    if size.height > available {
        let line = (font.ascender() - font.descender() + font.leading()).ceil();
        label.setMaximumNumberOfLines((available / line).floor().max(1.) as isize);
        label.setLineBreakMode(NSLineBreakMode::ByTruncatingTail);
    }
    let height = size
        .height
        .ceil()
        .max(if avatar.is_some() { 40. * scale } else { 0. })
        .min(available)
        + 16.;
    // Leave room for NSTextField's line fragment padding on both edges.
    let width = size.width.ceil().min(max_width) + inset + 14.;
    card.setFrameSize(NSSize::new(width, height));
    label.setFrame(NSRect::new(
        NSPoint::new(inset, 8.),
        NSSize::new(width - inset - 8., height - 16.),
    ));
    card.addSubview(&label);
    if let Some((shapes, color)) = avatar {
        let unit = 40. * scale / f64::from(GRID);
        for shape in shapes {
            let frame = NSRect::new(
                NSPoint::new(
                    8. + unit * f64::from(shape.x),
                    height - 8. - unit * f64::from(shape.y + shape.h),
                ),
                NSSize::new(unit * f64::from(shape.w), unit * f64::from(shape.h)),
            );
            let part = NSView::initWithFrame(mtm.alloc(), frame);
            round_corners(&part, unit * f64::from(shape.radius));
            let fill = match shape.ink {
                Ink::Session => gpui::rgb(color),
                Ink::Body => theme::BG.into(),
                Ink::Eye => theme::FG.into(),
            };
            set_layer_color(&part, fill, false);
            card.addSubview(&part);
        }
    }
    let id = window.window_handle().window_id();
    cx.new(|cx| {
        let view = card.clone();
        let keys = cx.intercept_keystrokes(move |_, window, _| {
            if window.window_handle().window_id() == id {
                view.setHidden(true);
            }
        });
        let bounds =
            cx.observe_window_bounds(window, |hint: &mut Hint, _, _| hint.card.setHidden(true));
        Hint {
            card,
            place,
            _keys: keys,
            _bounds: bounds,
        }
    })
    .into()
}

impl Render for Hint {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        let card = self.card.clone();
        let place = self.place;
        let size = card.frame().size;
        canvas(
            |_, _, _| (),
            move |mut bounds, (), window, _| {
                let view = card.clone();
                window.on_mouse_event(move |_: &gpui::ScrollEvent, _, _, _| view.setHidden(true));
                if let Some(chrome) = chrome_view(window) {
                    let last_x = window.viewport_size().width - bounds.size.width - px(4.);
                    let x = match place {
                        Place::Sidebar(edge) => px(edge + 8.).min(last_x),
                        Place::Toolbar | Place::Pointer => bounds.origin.x.min(last_x - px(8.)),
                    };
                    bounds.origin.x = x.max(px(0.));
                    if matches!(place, Place::Toolbar) {
                        bounds.origin.y = theme::ui(super::sidebar::TOOLBAR_HEIGHT) + px(4.);
                    }
                    card.setFrame(slot_frame(bounds, chrome.bounds(), chrome.isFlipped()));
                    if chrome.subviews().lastObject().as_deref() != Some(&*card) {
                        // A row's hint lives on while a button in the row
                        // shows its own: only the one painted stays.
                        for other in chrome.subviews().iter() {
                            if other.downcast_ref::<Card>().is_some() {
                                other.removeFromSuperview();
                            }
                        }
                        chrome.addSubview_positioned_relativeTo(
                            &card,
                            NSWindowOrderingMode::Above,
                            None,
                        );
                    }
                }
            },
        )
        .w(px(size.width as f32))
        .h(px(size.height as f32))
    }
}
