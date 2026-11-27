//! The cursor's timeline: where its tip is and how far through a press, a
//! click's ring and the idle breath it is at a given moment. Input arrives
//! faster than the eye follows, so each event is scheduled on the timeline
//! rather than shown at once: the cursor glides to a point, dips when it
//! gets there and lets the ring go as it springs back. Times are seconds on
//! the caller's monotonic clock; points are in the caller's units.

use crate::Settings;

pub type Point = [f32; 2];
/// `[x, y, width, height]`.
pub type Rect = [f32; 4];

/// The dip takes this long; the spring back [`DIP_OUT`].
const DIP_IN: f64 = 0.07;
const DIP_OUT: f64 = 0.2;
/// A glide takes [`GLIDE_MIN`] plus a second per [`GLIDE_SPEED`] units, at
/// most [`GLIDE_MAX`]. A drag step is followed in [`DRAG_STEP`].
const GLIDE_MIN: f64 = 0.14;
const GLIDE_SPEED: f64 = 2200.0;
const GLIDE_MAX: f64 = 0.4;
const DRAG_STEP: f64 = 0.08;
const FADE_IN: f64 = 0.12;
/// The idle breath starts this long after the cursor came to rest and
/// eases in over [`IDLE_EASE`].
const IDLE_REST: f64 = 1.0;
const IDLE_EASE: f64 = 0.4;
/// The target's outline stays this long after the last event, then fades.
const OUTLINE_HOLD: f64 = 0.6;
const OUTLINE_FADE: f64 = 0.3;

/// The cursor at one moment.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Pose {
    /// The tip.
    pub at: Point,
    /// How far the cursor has shrunk toward its tip (0 at rest).
    pub press: f32,
    /// Seconds since the click's ring started, negative when there is none.
    pub click: f32,
    /// The idle breath's strength, 0 to 1.
    pub idle: f32,
    pub opacity: f32,
    /// The element the pointer acts in, and its outline's opacity.
    pub outline: Option<(Rect, f32)>,
}

#[derive(Debug, Clone, Copy)]
struct Live {
    from: Point,
    to: Point,
    start: f64,
    arrive: f64,
    shown: f64,
    /// When the dip starts, the spring back, and the ring.
    press: Option<f64>,
    release: Option<f64>,
    ring: Option<f64>,
    outline: Option<(Rect, f64)>,
    /// The last event that acted in the outlined element (aim, press, drag,
    /// release). A plain move elsewhere does not keep the outline.
    touched: f64,
}

impl Live {
    fn at(&self, now: f64) -> Point {
        let t = smooth((now - self.start) / (self.arrive - self.start).max(1e-6)) as f32;
        [0, 1].map(|i| self.from[i] + (self.to[i] - self.from[i]) * t)
    }

    /// Since when nothing has moved; `None` while the button is held.
    fn quiet_since(&self) -> Option<f64> {
        match (self.press, self.release) {
            (Some(_), None) => None,
            (_, release) => Some(self.arrive.max(release.map_or(self.shown, |r| r + DIP_OUT))),
        }
    }
}

/// The agent's pointer in one page. Hidden until its first event.
#[derive(Debug, Default)]
pub struct Cursor {
    live: Option<Live>,
}

impl Cursor {
    /// The pointer goes to `to`: the cursor glides there, in `over` seconds
    /// or as long as the distance asks for.
    fn glide(&mut self, to: Point, over: Option<f64>, now: f64) -> &mut Live {
        let live = self.live.get_or_insert(Live {
            from: to,
            to,
            start: now,
            arrive: now,
            shown: now,
            press: None,
            release: None,
            ring: None,
            outline: None,
            touched: now,
        });
        let distance = f64::from((to[0] - live.to[0]).hypot(to[1] - live.to[1]));
        if distance > 0.5 {
            let from = live.at(now);
            let left = f64::from((to[0] - from[0]).hypot(to[1] - from[1]));
            let over = over.unwrap_or((GLIDE_MIN + left / GLIDE_SPEED).min(GLIDE_MAX));
            (live.from, live.to, live.start, live.arrive) = (from, to, now, now + over);
        }
        live
    }

    /// The pointer moved to `to` with no button down.
    pub fn move_to(&mut self, to: Point, now: f64) {
        self.glide(to, None, now);
    }

    /// The pointer is about to act at `to` in the element whose box is
    /// `target`: [`Self::move_to`], with the element outlined.
    /// Returns the time until the glide and initial reveal have finished.
    pub fn aim(&mut self, to: Point, target: Rect, now: f64) -> f64 {
        let live = self.glide(to, None, now);
        let shown = match live.outline {
            Some((rect, shown)) if rect == target => shown,
            _ => now,
        };
        live.outline = Some((target, shown));
        live.touched = now;
        (live.arrive.max(live.shown + FADE_IN) - now).max(GLIDE_MIN)
    }

    /// The button went down at `at`. The dip waits for the glide to arrive.
    pub fn press(&mut self, at: Point, now: f64) {
        let live = self.glide(at, None, now);
        (live.press, live.release, live.ring) = (Some(live.arrive.max(now)), None, None);
        live.touched = now;
    }

    /// The pointer moved to `to` with the button down. A timeline that did
    /// not see the button go down (the cursor was in another page since)
    /// takes it as pressed from now.
    pub fn drag(&mut self, to: Point, now: f64) {
        let held = self.held();
        let live = self.glide(to, Some(DRAG_STEP), now);
        if !held {
            (live.press, live.release, live.ring) = (Some(now), None, None);
        }
        live.touched = now;
    }

    /// The button came up at `at`: the cursor springs back and lets a ring
    /// go. A release that is known before the dip starts is a click, whose
    /// ring starts with the dip, as the body swells before the ring leaves.
    /// Without a button down nothing happens: a late release never shows a
    /// hidden cursor.
    pub fn release(&mut self, at: Point, now: f64) {
        if !self.held() {
            return;
        }
        let live = self.glide(at, Some(DRAG_STEP), now);
        let Some(press) = live.press else { return };
        let (release, ring) = if press > now {
            (press + DIP_IN, press)
        } else {
            let release = now.max(press + DIP_IN);
            (release, release)
        };
        (live.release, live.ring) = (Some(release), Some(ring));
        live.touched = now;
    }

    /// Hides the cursor and forgets its state.
    pub fn clear(&mut self) {
        self.live = None;
    }

    pub fn visible(&self) -> bool {
        self.live.is_some()
    }

    /// Where the pointer last went, whatever the glide still shows.
    pub fn target(&self) -> Option<Point> {
        self.live.map(|live| live.to)
    }

    /// Whether the button is down.
    pub fn held(&self) -> bool {
        self.live
            .is_some_and(|live| live.press.is_some() && live.release.is_none())
    }

    /// The cursor at `now`, `None` while hidden. With `still` (Reduce
    /// Motion) it never breathes.
    pub fn pose(&self, now: f64, settings: &Settings, still: bool) -> Option<Pose> {
        let live = self.live.as_ref()?;
        let motion = &settings.motion;
        let press = live.press.map_or(0.0, |press| {
            let back = live
                .release
                .map_or(0.0, |release| smooth((now - release) / DIP_OUT));
            (smooth((now - press) / DIP_IN) - back).max(0.0)
        });
        let click = live
            .ring
            .map(|ring| now - ring)
            .filter(|c| (0.0..=f64::from(motion.ripple_time)).contains(c))
            .map_or(-1.0, |c| c as f32);
        let idle = match live.quiet_since() {
            Some(quiet) if !still => smooth((now - quiet - IDLE_REST) / IDLE_EASE),
            _ => 0.0,
        };
        let outline = live.outline.and_then(|(rect, shown)| {
            let fade = 1.0 - ((now - live.touched - OUTLINE_HOLD) / OUTLINE_FADE).clamp(0.0, 1.0);
            let opacity = ((now - shown) / FADE_IN).clamp(0.0, 1.0) * fade;
            (opacity > 0.0).then_some((rect, opacity as f32))
        });
        Some(Pose {
            at: live.at(now),
            press: motion.press_dip * press as f32,
            click,
            idle: idle as f32,
            opacity: ((now - live.shown) / FADE_IN).clamp(0.0, 1.0) as f32,
            outline,
        })
    }

    /// Seconds until the picture next changes: 0 while something moves,
    /// [`IDLE_FRAME`] while the cursor only breathes, infinite when it is
    /// hidden or holds still for good.
    pub fn next_frame(&self, now: f64, settings: &Settings, still: bool) -> f64 {
        let Some(live) = &self.live else {
            return f64::INFINITY;
        };
        let fade_out = live.touched + OUTLINE_HOLD;
        // The spans during which the picture changes.
        let spans = [
            Some((live.start, live.arrive)),
            Some((live.shown, live.shown + FADE_IN)),
            live.press.map(|press| (press, press + DIP_IN)),
            live.release.map(|release| (release, release + DIP_OUT)),
            live.ring
                .map(|ring| (ring, ring + f64::from(settings.motion.ripple_time))),
            live.outline.map(|(_, shown)| (shown, shown + FADE_IN)),
            live.outline.map(|_| (fade_out, fade_out + OUTLINE_FADE)),
        ];
        let mut wait = f64::INFINITY;
        for (from, until) in spans.into_iter().flatten() {
            if now < from {
                wait = wait.min(from - now);
            } else if now < until {
                return 0.0;
            }
        }
        match live.quiet_since() {
            Some(quiet) if !still && settings.motion.idle > 0.0 => {
                wait.min((quiet + IDLE_REST - now).max(IDLE_FRAME))
            }
            _ => wait,
        }
    }
}

/// The idle breath is drawn at 30 frames a second.
pub const IDLE_FRAME: f64 = 1.0 / 30.0;

/// Cubic ease in and out.
fn smooth(x: f64) -> f64 {
    let t = x.clamp(0.0, 1.0);
    if t < 0.5 {
        4.0 * t * t * t
    } else {
        1.0 - (-2.0 * t + 2.0).powi(3) / 2.0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pose(cursor: &Cursor, now: f64) -> Pose {
        cursor.pose(now, &Settings::default(), false).unwrap()
    }

    #[test]
    fn it_appears_where_the_pointer_first_goes_and_glides_from_there() {
        let mut cursor = Cursor::default();
        assert!(!cursor.visible());
        assert!(cursor.pose(0.0, &Settings::default(), false).is_none());
        cursor.move_to([100.0, 50.0], 1.0);
        assert_eq!(pose(&cursor, 1.0).at, [100.0, 50.0]);
        assert_eq!(pose(&cursor, 1.0).opacity, 0.0);
        assert_eq!(pose(&cursor, 1.5).opacity, 1.0);
        cursor.move_to([300.0, 50.0], 2.0);
        let midway = pose(&cursor, 2.1).at[0];
        assert!(midway > 100.0 && midway < 300.0, "{midway}");
        assert_eq!(pose(&cursor, 2.5).at, [300.0, 50.0]);
        assert_eq!(cursor.target(), Some([300.0, 50.0]));
    }

    #[test]
    fn a_click_dips_on_arrival_and_lets_one_ring_go() {
        let mut cursor = Cursor::default();
        cursor.move_to([0.0, 0.0], 0.0);
        // Move, press and release arrive within milliseconds of each other.
        cursor.move_to([440.0, 0.0], 1.0);
        cursor.press([440.0, 0.0], 1.004);
        assert!(cursor.held());
        cursor.release([440.0, 0.0], 1.008);
        assert!(!cursor.held());
        let arrive = 1.0 + GLIDE_MIN + 440.0 / GLIDE_SPEED;
        let before = pose(&cursor, arrive - 0.01);
        assert_eq!((before.press, before.click), (0.0, -1.0), "still gliding");
        let dipped = pose(&cursor, arrive + DIP_IN);
        assert_eq!(dipped.press, Settings::default().motion.press_dip);
        assert!((dipped.click - DIP_IN as f32).abs() < 1e-4, "{dipped:?}");
        let after = pose(&cursor, arrive + 1.0);
        assert_eq!((after.press, after.click), (0.0, -1.0));
    }

    #[test]
    fn a_drag_stays_pressed_until_its_release() {
        let mut cursor = Cursor::default();
        cursor.press([10.0, 10.0], 0.0);
        for step in 1..=10 {
            cursor.drag([10.0 + 20.0 * step as f32, 10.0], 0.1 * f64::from(step));
        }
        let carried = pose(&cursor, 1.05);
        assert!(cursor.held());
        assert_eq!(carried.press, Settings::default().motion.press_dip);
        assert_eq!(carried.click, -1.0, "no ring before the release");
        assert_eq!(carried.idle, 0.0);
        assert!(carried.at[0] > 150.0, "{carried:?}");
        cursor.release([210.0, 10.0], 3.0);
        assert!(!cursor.held());
        assert!(pose(&cursor, 3.1).click > 0.0, "the ring leaves on release");
        assert_eq!(pose(&cursor, 3.0 + DIP_OUT).press, 0.0);
    }

    #[test]
    fn a_drag_that_starts_a_timeline_is_pressed_and_rings_on_release() {
        let mut cursor = Cursor::default();
        // The press was shown in a timeline that is gone.
        cursor.drag([50.0, 50.0], 1.0);
        assert!(cursor.held());
        assert_eq!(
            pose(&cursor, 1.0 + DIP_IN).press,
            Settings::default().motion.press_dip
        );
        cursor.release([50.0, 50.0], 2.0);
        assert!(!cursor.held());
        assert!(pose(&cursor, 2.1).click > 0.0, "the ring leaves on release");
    }

    #[test]
    fn it_breathes_only_at_rest_and_never_when_asked_to_hold_still() {
        let settings = Settings::default();
        let mut cursor = Cursor::default();
        cursor.move_to([0.0, 0.0], 0.0);
        assert_eq!(pose(&cursor, 0.5).idle, 0.0);
        assert_eq!(pose(&cursor, 2.0).idle, 1.0);
        assert_eq!(cursor.pose(2.0, &settings, true).unwrap().idle, 0.0);
        // Frames: at once while it fades in, none until the breath starts,
        // then at the idle rate; none at all when it holds still for good.
        assert_eq!(cursor.next_frame(0.05, &settings, false), 0.0);
        assert!((cursor.next_frame(0.5, &settings, false) - 0.5).abs() < 1e-9);
        assert_eq!(cursor.next_frame(5.0, &settings, false), IDLE_FRAME);
        assert_eq!(cursor.next_frame(5.0, &settings, true), f64::INFINITY);
        cursor.clear();
        assert_eq!(cursor.next_frame(5.0, &settings, false), f64::INFINITY);
    }

    #[test]
    fn the_target_is_outlined_while_the_pointer_acts_in_it() {
        let settings = Settings::default();
        let mut cursor = Cursor::default();
        let target = [20.0, 30.0, 200.0, 40.0];
        cursor.aim([40.0, 40.0], target, 0.0);
        assert_eq!(pose(&cursor, 0.0).outline, None, "fades in");
        assert_eq!(pose(&cursor, 0.3).outline, Some((target, 1.0)));
        assert!(cursor.next_frame(0.3, &settings, false) > 0.0, "holds");
        assert_eq!(pose(&cursor, 2.0).outline, None, "fades out");
        // Another event in the same element keeps it without a new fade in.
        cursor.aim([60.0, 40.0], target, 2.0);
        assert_eq!(pose(&cursor, 2.0).outline, Some((target, 1.0)));
    }

    #[test]
    fn moving_elsewhere_lets_the_outline_fade() {
        let mut cursor = Cursor::default();
        let target = [20.0, 30.0, 200.0, 40.0];
        cursor.aim([40.0, 40.0], target, 0.0);
        // Plain moves keep coming, away from the element.
        for step in 1..=20 {
            let t = f64::from(step) * 0.1;
            cursor.move_to([400.0 + t as f32 * 10.0, 300.0], t);
        }
        assert_eq!(pose(&cursor, 2.0).outline, None, "faded, not kept alive");
    }

    #[test]
    fn clearing_hides_it_and_forgets_the_press() {
        let mut cursor = Cursor::default();
        cursor.press([5.0, 5.0], 0.0);
        cursor.clear();
        assert!(!cursor.visible() && !cursor.held());
        assert_eq!(cursor.target(), None);
        // A release that outlived the clear shows nothing.
        cursor.release([5.0, 5.0], 1.0);
        assert!(!cursor.visible());
    }
}
