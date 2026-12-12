//! GPUI owns hover timing and placement. Its texture sits behind the native
//! page, so paint the chosen hint in a mouse-transparent sibling of the page.
use clast_browser_avatar::{GRID, Ink, Shape};
use gpui::{AnyView, App, Context, Window, canvas, prelude::*, px};
use objc2::{MainThreadMarker, MainThreadOnly, define_class, msg_send, rc::Retained};
use objc2_app_kit::{NSFont, NSLineBreakMode, NSTextField, NSView};
use objc2_foundation::{NSObjectProtocol, NSPoint, NSRect, NSSize, NSString};

use super::address_suggestions::{native_color, set_layer_color};
use super::page_slot::{chrome_view, round_corners, slot_frame};
use super::theme;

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

struct Hint {
    card: Retained<Card>,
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
    label.setFont(Some(&NSFont::systemFontOfSize(13.)));
    label.setTextColor(Some(&native_color(theme::FG)));
    label.setLineBreakMode(NSLineBreakMode::ByWordWrapping);
    label.setMaximumNumberOfLines(0);
    let inset = if avatar.is_some() { 56. } else { 8. };
    let viewport = window.viewport_size();
    let max_width = (f64::from(f32::from(viewport.width)) - inset - 16.).clamp(1., 340.);
    label.setPreferredMaxLayoutWidth(max_width);
    let size = label.sizeThatFits(NSSize::new(max_width, f64::MAX));
    let available = (f64::from(f32::from(viewport.height)) - 20.).max(40.);
    let height = size
        .height
        .ceil()
        .max(if avatar.is_some() { 40. } else { 0. })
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
        let unit = 40. / f64::from(GRID);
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
            _keys: keys,
            _bounds: bounds,
        }
    })
    .into()
}

impl Render for Hint {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        let card = self.card.clone();
        let size = card.frame().size;
        canvas(
            |_, _, _| (),
            move |bounds, (), window, _| {
                let view = card.clone();
                window.on_mouse_event(move |_: &gpui::ScrollEvent, _, _, _| view.setHidden(true));
                if let Some(chrome) = chrome_view(window) {
                    card.setFrame(slot_frame(bounds, chrome.bounds(), chrome.isFlipped()));
                    if card.window().is_none() {
                        chrome.addSubview(&card);
                    }
                }
            },
        )
        .w(px(size.width as f32))
        .h(px(size.height as f32))
    }
}
