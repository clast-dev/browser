//! The viewport of headless tabs nobody sized (#397): the largest 16:9
//! area of the main screen, at its density, so a page lays out and
//! renders as it would for a person at this machine.

/// A viewport in CSS pixels and the pixels each of them has.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct Viewport {
    pub(crate) size: (u32, u32),
    pub(crate) scale: f64,
}

/// Without a screen: a server, a container, a Mac with its lid closed.
const NO_SCREEN: Viewport = Viewport {
    size: (1280, 720),
    scale: 1.0,
};

/// Call it before the process starts any thread. The first use of Core
/// Graphics sets up parts of the system library that `fork` also uses: a
/// browser started from another thread meanwhile crashed before its exec.
/// So the service reads it once, and a changed main screen counts from the
/// service's next start.
pub(crate) fn headless_viewport() -> Viewport {
    viewport_on(main_screen())
}

/// The viewport for this main screen, or for none.
fn viewport_on(screen: Option<Viewport>) -> Viewport {
    screen
        .and_then(|screen| Some((screen, widescreen(screen.size)?)))
        .map_or(NO_SCREEN, |(screen, size)| Viewport { size, ..screen })
}

/// The largest area of exactly 16:9 within `size`.
fn widescreen((width, height): (u32, u32)) -> Option<(u32, u32)> {
    let unit = (width / 16).min(height / 9);
    (unit > 0).then_some((unit * 16, unit * 9))
}

#[cfg(not(target_os = "macos"))]
fn main_screen() -> Option<Viewport> {
    None
}

/// The main display's size in points and its pixels per point.
#[cfg(target_os = "macos")]
fn main_screen() -> Option<Viewport> {
    use std::ffi::c_void;
    #[link(name = "CoreGraphics", kind = "framework")]
    unsafe extern "C" {
        safe fn CGMainDisplayID() -> u32;
        /// NULL for a display that is gone; released by the caller.
        safe fn CGDisplayCopyDisplayMode(display: u32) -> *mut c_void;
        fn CGDisplayModeGetWidth(mode: *mut c_void) -> usize;
        fn CGDisplayModeGetHeight(mode: *mut c_void) -> usize;
        fn CGDisplayModeGetPixelWidth(mode: *mut c_void) -> usize;
        fn CGDisplayModeRelease(mode: *mut c_void);
    }
    let mode = CGDisplayCopyDisplayMode(CGMainDisplayID());
    if mode.is_null() {
        return None;
    }
    // SAFETY: `mode` is the live mode copied above, released once, last.
    let (width, height, pixels) = unsafe {
        let read = (
            CGDisplayModeGetWidth(mode),
            CGDisplayModeGetHeight(mode),
            CGDisplayModeGetPixelWidth(mode),
        );
        CGDisplayModeRelease(mode);
        read
    };
    if width == 0 {
        return None;
    }
    Some(Viewport {
        size: (width.try_into().ok()?, height.try_into().ok()?),
        scale: (pixels as f64 / width as f64).max(1.0),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_screen_gives_its_largest_16_to_9_area() {
        for (screen, area) in [
            ((2560, 1440), Some((2560, 1440))),
            ((1512, 982), Some((1504, 846))),
            ((3440, 1440), Some((2560, 1440))),
            ((1440, 2560), Some((1440, 810))),
            ((15, 9), None),
        ] {
            assert_eq!(widescreen(screen), area, "{screen:?}");
        }
    }

    /// #611: a detected screen gives its 16:9 area at its density; no
    /// screen, or one too small for 16:9, gives 1280x720 at 1x, never
    /// Chromium's 800x600.
    #[test]
    fn a_detected_or_absent_screen_gives_its_viewport() {
        let retina = Viewport {
            size: (1512, 982),
            scale: 2.0,
        };
        let tiny = Viewport {
            size: (15, 9),
            scale: 2.0,
        };
        for (screen, viewport) in [
            (
                Some(retina),
                Viewport {
                    size: (1504, 846),
                    scale: 2.0,
                },
            ),
            (Some(tiny), NO_SCREEN),
            (None, NO_SCREEN),
        ] {
            assert_eq!(viewport_on(screen), viewport, "{screen:?}");
        }
        assert_eq!(NO_SCREEN.size, (1280, 720));
    }

    #[test]
    fn a_headless_viewport_is_16_to_9_on_any_machine() {
        let Viewport { size, scale } = headless_viewport();
        assert_eq!(size.0 * 9, size.1 * 16, "{size:?}");
        assert!(scale >= 1.0);
    }
}
