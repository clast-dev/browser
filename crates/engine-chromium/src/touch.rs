//! One finger on a tab with touch on (#622): taps, swipes and a finger held
//! across calls, sent as CDP touch events. Chromium makes the page's pointer,
//! compatibility mouse and `click` events of them, and scrolls, as it does on
//! a touch screen. Its own way to turn mouse events into touches
//! (`Emulation.setEmitTouchEventsForMouse`) never answers a press.

use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use clast_browser_engine::geometry::interpolate;
use clast_browser_engine::{EngineError, Pointer, Result, Touch};
use serde_json::{Value, json};

use crate::pointer::{Button, parsed};
use crate::{Shared, Tab, Undo, engine, keys, lock_button, lock_held};

pub(crate) const METHOD: &str = "Input.dispatchTouchEvent";

/// How long a swipe rests at its end, once before and once after it repeats
/// its last point. Chromium then takes the finger as stopped, so the page
/// scrolls by the path and not on from there. On a busy machine one rest
/// alone still let 1 of 16 swipes run on, by hundreds of pixels.
const REST: Duration = Duration::from_millis(50);

/// The farthest a swipe moves at once, in CSS pixels, but for its path's own
/// points. Chromium takes about 32 ms per touch move, so with a mouse drag's
/// short steps a swipe is too slow for a page that looks for a flick.
const STRIDE: f64 = 32.0;

/// The moves of a swipe along `path`, every point of it included.
fn strides(path: &[[f64; 2]]) -> Vec<[f64; 2]> {
    let mut last = path[0];
    let mut moves = interpolate(path);
    moves.retain(|point| {
        let far = (point[0] - last[0]).hypot(point[1] - last[1]) >= STRIDE;
        let keep = far || path.contains(point);
        if keep {
            last = *point;
        }
        keep
    });
    moves
}

/// One event of the finger, at `at` unless it leaves the screen.
pub(crate) fn event(kind: &str, at: Option<[f64; 2]>, modifiers: u8) -> Value {
    let points: Vec<_> = at.iter().map(|[x, y]| json!({ "x": x, "y": y })).collect();
    json!({ "type": kind, "touchPoints": points, "modifiers": modifiers })
}

impl Tab {
    pub(crate) fn has_touch(&self) -> bool {
        self.device.lock().unwrap_or_else(|e| e.into_inner()).touch == Some(Touch::On)
    }
}

impl Shared {
    /// Whether a finger does `pointer`; the mouse still turns its wheel. What
    /// is down stays what it was when touch changes meanwhile.
    pub(crate) fn finger(&self, tab: &Tab, pointer: &Pointer) -> Result<bool> {
        let held = {
            let button = lock_button(tab);
            button.down.then_some(button.touch)
        };
        if !held.unwrap_or_else(|| tab.has_touch()) {
            return Ok(false);
        }
        match pointer {
            Pointer::Wheel(..) | Pointer::ScrollIntoView => Ok(false),
            Pointer::Hover(_) => Err(EngineError::NeedsMouse("a finger cannot hover")),
            Pointer::Move(_) if held.is_none() => Err(EngineError::NeedsMouse(
                "a finger moves only while it is down: send down first",
            )),
            _ => Ok(true),
        }
    }

    /// Does `pointer` with a finger at `points`, already checked and placed in
    /// the viewport.
    pub(crate) async fn touch(
        &self,
        tab: &Tab,
        pointer: &Pointer,
        points: &[[f64; 2]],
    ) -> Result<()> {
        let held = keys::modifiers(&lock_held(tab));
        let first = points[0];
        let send = |kind, at| self.call(tab, METHOD, event(kind, at, held));
        match pointer {
            Pointer::Click(_) => self.press_at(tab, first).await,
            Pointer::Down(_) => {
                // Recorded before the touch, as a button's press is.
                *lock_button(tab) = Button {
                    down: true,
                    at: first,
                    touch: true,
                };
                let down = send("touchStart", Some(first)).await;
                if down.is_err() {
                    lock_button(tab).down = false;
                    let cancel = event("touchCancel", None, held);
                    let _ = self.release_input(tab, METHOD, cancel).await;
                }
                down.map(drop)
            }
            Pointer::Move(_) => {
                lock_button(tab).at = first;
                send("touchMove", Some(first)).await.map(drop)
            }
            Pointer::Up(_) => {
                let moved = std::mem::replace(&mut lock_button(tab).at, first) != first;
                if moved {
                    send("touchMove", Some(first)).await?;
                }
                // Down in the record until it was sent, as for a button.
                let sent = AtomicBool::new(false);
                let lifted = self
                    .unless_dialog(tab, async {
                        sent.store(true, Ordering::Relaxed);
                        self.call_input(tab, METHOD, event("touchEnd", None, held))
                            .await
                            .map_err(engine)
                    })
                    .await;
                if sent.into_inner() && matches!(lifted, Ok(_) | Err(EngineError::DialogOpened(_)))
                {
                    lock_button(tab).down = false;
                }
                lifted.map(drop)
            }
            Pointer::Drag(_) => {
                let rest = || tokio::time::sleep(REST);
                self.swipe(tab, points, held, rest).await
            }
            Pointer::Hover(_) | Pointer::Wheel(..) | Pointer::ScrollIntoView => Ok(()),
        }
    }

    /// Unlike a mouse drag it goes on when the element moves: a swipe that
    /// scrolls moves it by design. `rest` is awaited for each rest at its end.
    pub(crate) async fn swipe<R: Future<Output = ()>>(
        &self,
        tab: &Tab,
        points: &[[f64; 2]],
        held: u8,
        rest: impl Fn() -> R,
    ) -> Result<()> {
        let revision = tab.revision.get();
        let mut events = self.cdp.subscribe();
        // A call dropped midway cancels the touch, so nothing is tapped.
        let cancel = Undo::new(&self.cdp, tab, METHOD, event("touchCancel", None, held));
        let send = |kind, at| self.call(tab, METHOD, event(kind, at, held));
        let moves = async {
            send("touchStart", Some(points[0])).await?;
            let strides = strides(points);
            let last = points.last().copied();
            let rests = [(true, last), (true, None)];
            let steps = strides.into_iter().map(|at| (false, Some(at)));
            for (rests, at) in steps.chain(rests) {
                if rests {
                    rest().await;
                }
                let moved = match at {
                    Some(at) => send("touchMove", Some(at)).await.map(drop),
                    None => Ok(()),
                };
                if tab.revision.get() != revision {
                    return Ok(false);
                }
                moved?;
            }
            Ok(true)
        };
        if !moves.await? {
            parsed(&mut events, tab).await;
            drop(cancel);
            return Err(EngineError::Interrupted(
                "the page navigated to another document during the swipe; it stopped after \
                 the event in flight and the touch was cancelled. Take a new snapshot before \
                 retrying (input: cdp)"
                    .into(),
            ));
        }
        // A dialog that is open by now keeps the lift from being sent: the
        // guard then goes with it and cancels the touch after the dialog.
        self.unless_dialog(tab, async move {
            cancel.disarm();
            self.call_input(tab, METHOD, event("touchEnd", None, held))
                .await
                .map_err(engine)
        })
        .await
        .map(drop)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_swipe_keeps_its_corners_and_takes_long_strides() {
        let path = [[0.0, 0.0], [0.0, 100.0], [5.0, 100.0], [5.0, 0.0]];
        let moves = strides(&path);
        for corner in &path[1..] {
            assert!(moves.contains(corner), "{corner:?} is not in {moves:?}");
        }
        assert_eq!(moves.last(), path.last());
        assert_eq!(moves.len(), 7, "{moves:?}");
    }
}
