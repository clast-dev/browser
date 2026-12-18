//! Where the browser window opens (#409): where it last was, or sized to
//! the screen on a first start. Lengths are points, and a position is
//! relative to the top left corner of its screen.

use std::path::Path;

use serde_json::{Value, json};

const WINDOW_FILE: &str = "shell-window";

/// The least a first start gives the window, where the screen has the room.
const LEAST: [f32; 2] = [960., 640.];

/// The share of the screen's visible width and height a first start takes.
const SHARE: f32 = 0.7;

/// How far a window opens from the one already there.
const CASCADE: f32 = 25.;

#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct Rect {
    pub(crate) origin: [f32; 2],
    pub(crate) size: [f32; 2],
}

/// A window's frame as it is saved.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Saved {
    /// The screen's id, the same after a restart.
    pub(crate) screen: Option<String>,
    /// Without one the window is centered.
    pub(crate) origin: Option<[f32; 2]>,
    /// In full screen, what the window returns to.
    pub(crate) size: [f32; 2],
    pub(crate) fullscreen: bool,
}

/// A connected screen; `visible` leaves out the menu bar and the Dock.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Screen {
    pub(crate) id: Option<String>,
    pub(crate) visible: Rect,
}

/// The frame last saved in the service's state directory; `None` before
/// the first one, or when it cannot be read.
pub(crate) fn load(state_dir: &Path) -> Option<Saved> {
    let text = std::fs::read_to_string(state_dir.join(WINDOW_FILE)).ok()?;
    let value: Value = serde_json::from_str(&text).ok()?;
    let pair = |key: &str| {
        let [a, b] = value.get(key)?.as_array()?.as_slice() else {
            return None;
        };
        let pair = [a.as_f64()? as f32, b.as_f64()? as f32];
        pair.iter().all(|n| n.is_finite()).then_some(pair)
    };
    Some(Saved {
        screen: value
            .get("screen")
            .and_then(Value::as_str)
            .map(str::to_owned),
        origin: pair("origin"),
        size: pair("size").filter(|size| size.iter().all(|side| *side >= 1.))?,
        fullscreen: value.get("fullscreen") == Some(&Value::Bool(true)),
    })
}

pub(crate) fn save(state_dir: &Path, saved: &Saved) -> std::io::Result<()> {
    let value = json!({
        "screen": saved.screen,
        "origin": saved.origin,
        "size": saved.size,
        "fullscreen": saved.fullscreen,
    });
    // Replaced in one step: a start never reads half a frame.
    let part = state_dir.join(format!("{WINDOW_FILE}.part"));
    std::fs::write(&part, format!("{value}\n"))?;
    std::fs::rename(part, state_dir.join(WINDOW_FILE))
}

/// The index in `screens`, main screen first, of the one the window opens
/// on, and its frame there. `None` without a screen.
pub(crate) fn place(
    saved: Option<&Saved>,
    screens: &[Screen],
    cascade: bool,
) -> Option<(usize, Rect)> {
    let on = saved
        .and_then(|saved| saved.screen.as_ref())
        .and_then(|id| screens.iter().position(|s| s.id.as_ref() == Some(id)))
        .unwrap_or(0);
    let visible = screens.get(on)?.visible;
    let size = saved.map_or_else(
        || [0, 1].map(|axis| (visible.size[axis] * SHARE).round().max(LEAST[axis])),
        |saved| saved.size,
    );
    let size = [0, 1].map(|axis| size[axis].min(visible.size[axis]));
    let origin = [0, 1].map(|axis| {
        let room = visible.size[axis] - size[axis];
        let offset = match saved.and_then(|saved| saved.origin) {
            Some(origin) => origin[axis] - visible.origin[axis],
            None => (room / 2.).round(),
        };
        let offset = offset + if cascade { CASCADE } else { 0. };
        visible.origin[axis] + offset.clamp(0., room)
    });
    Some((on, Rect { origin, size }))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn screen(id: &str, size: [f32; 2]) -> Screen {
        // The menu bar takes the top 30 points.
        Screen {
            id: Some(id.into()),
            visible: Rect {
                origin: [0., 30.],
                size: [size[0], size[1] - 30.],
            },
        }
    }

    fn saved(screen: &str, origin: [f32; 2], size: [f32; 2]) -> Saved {
        Saved {
            screen: Some(screen.into()),
            origin: Some(origin),
            size,
            fullscreen: false,
        }
    }

    #[test]
    fn a_first_start_is_sized_to_the_screen_and_centered() {
        let placed = |size| place(None, &[screen("a", size)], false).unwrap().1;
        assert_eq!(
            placed([2560., 1440.]),
            Rect {
                origin: [384., 242.],
                size: [1792., 987.]
            }
        );
        // A 13-inch screen: proportional, never under the least size.
        assert_eq!(placed([1440., 900.]).size, [1008., 640.]);
        // A screen smaller than the least size is filled.
        assert_eq!(
            placed([800., 600.]),
            Rect {
                origin: [0., 30.],
                size: [800., 570.]
            }
        );
    }

    #[test]
    fn a_window_returns_to_its_screen_and_frame() {
        let screens = [
            screen("main", [1440., 900.]),
            screen("desk", [2560., 1440.]),
        ];
        let was = saved("desk", [700., 200.], [1500., 1100.]);
        assert_eq!(
            place(Some(&was), &screens, false),
            Some((
                1,
                Rect {
                    origin: [700., 200.],
                    size: [1500., 1100.]
                }
            ))
        );
    }

    #[test]
    fn a_window_of_a_missing_or_smaller_screen_is_fully_visible() {
        let main = screen("main", [1440., 900.]);
        for was in [
            saved("gone", [700., 200.], [1500., 1100.]),
            saved("main", [1300., 850.], [1000., 700.]),
            saved("main", [-500., -40.], [1000., 700.]),
        ] {
            let (on, rect) = place(Some(&was), std::slice::from_ref(&main), false).unwrap();
            assert_eq!(on, 0);
            for axis in [0, 1] {
                let end = rect.origin[axis] + rect.size[axis];
                assert!(
                    rect.origin[axis] >= main.visible.origin[axis]
                        && end <= main.visible.origin[axis] + main.visible.size[axis],
                    "{was:?} -> {rect:?}"
                );
            }
        }
        assert_eq!(place(None, &[], false), None);
    }

    #[test]
    fn another_window_opens_beside_the_last() {
        let was = saved("a", [100., 100.], [1000., 700.]);
        let (_, rect) = place(Some(&was), &[screen("a", [2560., 1440.])], true).unwrap();
        assert_eq!((rect.origin, rect.size), ([125., 125.], [1000., 700.]));
    }

    #[test]
    fn a_frame_survives_the_file_and_a_broken_file_is_none() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(load(dir.path()), None);
        let mut was = saved("a", [100.5, 100.], [1000., 700.]);
        was.fullscreen = true;
        save(dir.path(), &was).unwrap();
        assert_eq!(load(dir.path()), Some(was));
        for broken in ["", "{}", r#"{"size":[0,10]}"#, r#"{"size":["a",1]}"#] {
            std::fs::write(dir.path().join(WINDOW_FILE), broken).unwrap();
            assert_eq!(load(dir.path()), None, "{broken}");
        }
        std::fs::write(dir.path().join(WINDOW_FILE), r#"{"size":[960,640]}"#).unwrap();
        let sized = load(dir.path()).unwrap();
        assert_eq!((sized.origin, sized.size), (None, [960., 640.]));
    }
}
