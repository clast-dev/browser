//! The shell's colors, radii and text sizes: copies of Clast's dark tokens,
//! vendored in `fixtures/ui-tokens.css` (`[data-theme='dark']`). A test keeps
//! them equal.

use std::cell::Cell;

use gpui::{App, Fill, Hsla, Pixels, Rgba, px};
use gpui_component::{Size, Theme, ThemeMode};
use objc2::{msg_send, rc::Retained};
use objc2_app_kit::{NSColor, NSView};

pub(super) fn native_color(color: impl Into<gpui::Rgba>) -> Retained<NSColor> {
    let gpui::Rgba { r, g, b, a } = color.into();
    NSColor::colorWithSRGBRed_green_blue_alpha(r.into(), g.into(), b.into(), a.into())
}

pub(super) fn set_layer_color(view: &NSView, color: impl Into<gpui::Rgba>, border: bool) {
    let color = native_color(color).CGColor();
    // SAFETY: These are CALayer setters on a layer-backed view's main thread.
    unsafe {
        let layer: *mut objc2::runtime::AnyObject = msg_send![view, layer];
        if border {
            let _: () = msg_send![layer, setBorderColor: &*color];
            let _: () = msg_send![layer, setBorderWidth: 1_f64];
        } else {
            let _: () = msg_send![layer, setBackgroundColor: &*color];
        }
    }
}

/// A CSS `oklch(L% C H / alpha)` color.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) struct Oklch {
    lightness: f32,
    chroma: f32,
    hue: f32,
    alpha: f32,
}

const fn oklch(lightness_percent: f32, chroma: f32, hue: f32) -> Oklch {
    Oklch {
        lightness: lightness_percent / 100.,
        chroma,
        hue,
        alpha: 1.,
    }
}

pub(super) const fn translucent(color: Oklch, alpha: f32) -> Oklch {
    Oklch { alpha, ..color }
}

pub(super) const BG: Oklch = oklch(14., 0.006, 270.);
pub(super) const SURFACE: Oklch = oklch(18.5, 0.006, 270.);
pub(super) const SURFACE_2: Oklch = oklch(23.5, 0.006, 270.);
pub(super) const SURFACE_3: Oklch = oklch(29., 0.007, 270.);
pub(super) const FG: Oklch = oklch(95., 0.004, 270.);
pub(super) const FG_2: Oklch = oklch(72., 0.008, 270.);
pub(super) const FG_3: Oklch = oklch(62., 0.01, 270.);
pub(super) const LINE: Oklch = oklch(26., 0.006, 270.);
pub(super) const LINE_STRONG: Oklch = oklch(33., 0.007, 270.);
const ACCENT: Oklch = oklch(96., 0.004, 270.);
const ACCENT_HOVER: Oklch = oklch(90., 0.005, 270.);
const ACCENT_ACTIVE: Oklch = oklch(84., 0.006, 270.);
const ACCENT_FG: Oklch = oklch(14., 0.006, 270.);
const RING: Oklch = oklch(70., 0.16, 255.);
pub(super) const POSITIVE: Oklch = oklch(70., 0.16, 155.);
const WARNING: Oklch = oklch(78., 0.16, 75.);
pub(super) const NEGATIVE: Oklch = oklch(55., 0.19, 25.);
pub(super) const INFO: Oklch = oklch(68., 0.16, 255.);
const INFO_SOFT: Oklch = translucent(INFO, 0.16);

pub(super) const RADIUS_XS: Pixels = px(4.);
pub(super) const RADIUS_SM: Pixels = px(8.);
pub(super) const RADIUS_MD: Pixels = px(10.);
pub(super) const TEXT_XS: f32 = 11.;
pub(super) const TEXT_SM: f32 = 12.;
const TEXT_MD: f32 = 13.;

thread_local! {
    /// The shell's UI is built on one thread, in places without an `App`.
    static INTERFACE_SIZE: Cell<u32> = const { Cell::new(100) };
}

/// The size of the shell's own UI, in percent.
pub(super) fn interface_size() -> u32 {
    INTERFACE_SIZE.get()
}

pub(super) fn scale() -> f32 {
    interface_size() as f32 / 100.
}

/// A length of the shell's own UI, given for an interface size of 100%.
pub(super) fn ui(points: f32) -> Pixels {
    px(points * scale())
}

/// gpui-component's switches come in fixed sizes only.
pub(super) fn switch_size() -> Size {
    match interface_size() {
        ..=80 => Size::Small,
        125.. => Size::Large,
        _ => Size::Medium,
    }
}

/// Resizes every window's UI. gpui-component takes the size of its controls
/// from the theme's font size.
pub(super) fn set_interface_size(percent: u32, cx: &mut App) {
    INTERFACE_SIZE.set(percent);
    Theme::update(cx, |theme| theme.font_size = ui(TEXT_MD));
    cx.refresh_windows();
}

impl From<Oklch> for Rgba {
    /// Björn Ottosson's OKLab to linear sRGB matrices, then the sRGB curve.
    fn from(color: Oklch) -> Self {
        let (sin, cos) = color.hue.to_radians().sin_cos();
        let (a, b) = (color.chroma * cos, color.chroma * sin);
        let l = color.lightness;
        let l_ = (l + 0.396_337_78 * a + 0.215_803_76 * b).powi(3);
        let m_ = (l - 0.105_561_346 * a - 0.063_854_17 * b).powi(3);
        let s_ = (l - 0.089_484_18 * a - 1.291_485_5 * b).powi(3);
        let encode = |linear: f32| {
            let linear = linear.clamp(0., 1.);
            if linear <= 0.003_130_8 {
                12.92 * linear
            } else {
                1.055 * linear.powf(1. / 2.4) - 0.055
            }
        };
        Rgba {
            r: encode(4.076_741_7 * l_ - 3.307_711_6 * m_ + 0.230_969_94 * s_),
            g: encode(-1.268_438 * l_ + 2.609_757_4 * m_ - 0.341_319_38 * s_),
            b: encode(-0.004_196_086_3 * l_ - 0.703_418_6 * m_ + 1.707_614_7 * s_),
            a: color.alpha,
        }
    }
}

impl From<Oklch> for Hsla {
    fn from(color: Oklch) -> Self {
        Rgba::from(color).into()
    }
}

impl From<Oklch> for Fill {
    fn from(color: Oklch) -> Self {
        Hsla::from(color).into()
    }
}

/// Switch gpui-component to dark mode and give its controls Clast's colors.
pub(super) fn install(cx: &mut App) {
    Theme::change(ThemeMode::Dark, None, cx);
    Theme::update(cx, |theme| {
        theme.font_size = ui(TEXT_MD);
        theme.radius = RADIUS_SM;
        theme.background = BG.into();
        theme.foreground = FG.into();
        theme.border = LINE.into();
        theme.input = LINE_STRONG.into();
        theme.ring = RING.into();
        theme.caret = FG.into();
        theme.selection = INFO_SOFT.into();
        theme.muted = SURFACE.into();
        theme.muted_foreground = FG_3.into();
        theme.accent = SURFACE_2.into();
        theme.accent_foreground = FG.into();
        theme.popover = SURFACE.into();
        theme.popover_foreground = FG.into();
        theme.primary = ACCENT.into();
        theme.primary_hover = ACCENT_HOVER.into();
        theme.primary_active = ACCENT_ACTIVE.into();
        theme.primary_foreground = ACCENT_FG.into();
        theme.secondary = SURFACE_2.into();
        theme.secondary_hover = SURFACE_3.into();
        theme.secondary_active = SURFACE_3.into();
        theme.secondary_foreground = FG.into();
        theme.danger = NEGATIVE.into();
        theme.danger_foreground = FG.into();
        theme.success = POSITIVE.into();
        theme.warning = WARNING.into();
        theme.info = INFO.into();
        theme.title_bar = BG.into();
        theme.title_bar_border = LINE.into();
        theme.scrollbar = gpui::transparent_black();
        theme.scrollbar_thumb = SURFACE_3.into();
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    const TOKENS: &str = include_str!("../../../../fixtures/ui-tokens.css");

    fn dark_block() -> &'static str {
        let start = TOKENS
            .find("[data-theme='dark'] {")
            .expect("dark token block");
        let block = &TOKENS[start..];
        &block[..block.find('}').unwrap()]
    }

    fn declaration<'a>(css: &'a str, name: &str) -> &'a str {
        let start = css
            .find(&format!("\t--{name}:"))
            .unwrap_or_else(|| panic!("--{name} in tokens.css"));
        let value = &css[start + name.len() + 4..];
        value[..value.find(';').unwrap()].trim()
    }

    fn parse_oklch(value: &str) -> Oklch {
        let inner = value
            .strip_prefix("oklch(")
            .and_then(|value| value.strip_suffix(')'))
            .unwrap_or_else(|| panic!("{value} is an oklch color"));
        let (channels, alpha) = inner.split_once('/').unwrap_or((inner, "1"));
        let channels: Vec<&str> = channels.split_whitespace().collect();
        let [lightness, chroma, hue] = channels[..] else {
            panic!("{value} has three channels");
        };
        translucent(
            oklch(
                lightness.trim_end_matches('%').parse().unwrap(),
                chroma.parse().unwrap(),
                hue.parse().unwrap(),
            ),
            alpha.trim().parse().unwrap(),
        )
    }

    #[test]
    fn colors_match_the_dark_tokens() {
        let dark = dark_block();
        for (name, color) in [
            ("bg", BG),
            ("surface", SURFACE),
            ("surface-2", SURFACE_2),
            ("surface-3", SURFACE_3),
            ("fg", FG),
            ("fg-2", FG_2),
            ("fg-3", FG_3),
            ("line", LINE),
            ("line-strong", LINE_STRONG),
            ("accent", ACCENT),
            ("accent-hover", ACCENT_HOVER),
            ("accent-active", ACCENT_ACTIVE),
            ("accent-fg", ACCENT_FG),
            ("ring", RING),
            ("positive", POSITIVE),
            ("warning", WARNING),
            ("negative", NEGATIVE),
            ("info", INFO),
            ("info-soft", INFO_SOFT),
        ] {
            assert_eq!(parse_oklch(declaration(dark, name)), color, "--{name}");
        }
    }

    #[test]
    fn radii_and_text_sizes_match_the_tokens() {
        for (name, size) in [
            ("radius-xs", RADIUS_XS),
            ("radius-sm", RADIUS_SM),
            ("radius-md", RADIUS_MD),
            ("text-xs", px(TEXT_XS)),
            ("text-sm", px(TEXT_SM)),
            ("text-md", px(TEXT_MD)),
        ] {
            let value = declaration(TOKENS, name);
            assert_eq!(format!("{}px", f32::from(size)), value, "--{name}");
        }
    }

    #[test]
    fn oklch_converts_to_srgb() {
        // CSS Color 4 reference points: white and sRGB red.
        for (color, [r, g, b]) in [
            (oklch(100., 0., 0.), [1., 1., 1.]),
            (oklch(62.796, 0.257_67, 29.2339), [1., 0., 0.]),
        ] {
            let rgba = Rgba::from(color);
            for (channel, expected) in [(rgba.r, r), (rgba.g, g), (rgba.b, b)] {
                assert!((channel - expected).abs() < 0.01, "{color:?} is {rgba:?}");
            }
        }
    }
}
