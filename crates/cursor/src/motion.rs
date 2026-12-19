//! The cursor's timeline: where its tip is and how far through a press, a
//! click's ring and the idle breath it is at a given moment. Input arrives
//! faster than the eye follows, so each event is scheduled on the timeline
//! rather than shown at once: the cursor glides to a point, dips when it
//! gets there and lets the ring go as it springs back. Times are seconds on
//! the caller's monotonic clock; points are in the caller's units. How long
//! each step takes is in the settings' [`Motion`] group.

use crate::{Motion, Settings};

pub type Point = [f32; 2];
/// `[x, y, width, height]`.
pub type Rect = [f32; 4];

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
    /// When the fade out started: the cursor is gone for its events.
    hidden: Option<f64>,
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
    /// The tip at `now`; with `still` (Reduce Motion) it is already there.
    fn at(&self, now: f64, still: bool) -> Point {
        if still {
            return self.to;
        }
        let t = smooth(ramp(now - self.start, self.arrive - self.start)) as f32;
        [0, 1].map(|i| self.from[i] + (self.to[i] - self.from[i]) * t)
    }

    /// Since when nothing has moved; `None` while the button is held.
    fn quiet_since(&self, motion: &Motion) -> Option<f64> {
        match (self.press, self.release) {
            (Some(_), None) => None,
            (_, release) => Some(
                self.arrive
                    .max(release.map_or(self.shown, |r| r + f64::from(motion.dip_out))),
            ),
        }
    }
}

impl Motion {
    /// How long a glide over `distance` points takes, in seconds.
    pub fn glide_time(&self, distance: f64) -> f64 {
        (f64::from(self.glide_min) + distance / f64::from(self.glide_speed))
            .min(f64::from(self.glide_max))
    }
}

/// The agent's pointer in one page. Hidden until its first event.
#[derive(Debug, Default)]
pub struct Cursor {
    live: Option<Live>,
    /// The timings new events are scheduled with.
    motion: Motion,
}

impl Cursor {
    /// Schedules later events with `motion`'s timings, as read from the
    /// settings file. What is already on the timeline keeps its times.
    pub fn tune(&mut self, motion: &Motion) {
        self.motion = *motion;
    }

    /// The live timeline, unless it is fading out.
    fn shown(&self) -> Option<&Live> {
        self.live.as_ref().filter(|live| live.hidden.is_none())
    }

    /// The pointer goes to `to`: the cursor glides there, in `over` seconds
    /// or as long as the distance asks for. A cursor that is fading out
    /// appears anew at `to`.
    fn glide(&mut self, to: Point, over: Option<f64>, now: f64) -> &mut Live {
        if self.shown().is_none() {
            self.live = None;
        }
        let motion = self.motion;
        let live = self.live.get_or_insert(Live {
            from: to,
            to,
            start: now,
            arrive: now,
            shown: now,
            hidden: None,
            press: None,
            release: None,
            ring: None,
            outline: None,
            touched: now,
        });
        let distance = f64::from((to[0] - live.to[0]).hypot(to[1] - live.to[1]));
        if distance > 0.5 {
            let from = live.at(now, false);
            let left = f64::from((to[0] - from[0]).hypot(to[1] - from[1]));
            let over = over.unwrap_or(motion.glide_time(left));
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
        let (fade_in, glide_min) = (
            f64::from(self.motion.fade_in),
            f64::from(self.motion.glide_min),
        );
        let live = self.glide(to, None, now);
        let shown = match live.outline {
            Some((rect, shown)) if rect == target => shown,
            _ => now,
        };
        live.outline = Some((target, shown));
        live.touched = now;
        (live.arrive.max(live.shown + fade_in) - now).max(glide_min)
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
        let step = f64::from(self.motion.drag_step);
        let live = self.glide(to, Some(step), now);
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
        let (step, dip_in) = (
            f64::from(self.motion.drag_step),
            f64::from(self.motion.dip_in),
        );
        let live = self.glide(at, Some(step), now);
        let Some(press) = live.press else { return };
        let (release, ring) = if press > now {
            (press + dip_in, press)
        } else {
            let release = now.max(press + dip_in);
            (release, release)
        };
        (live.release, live.ring) = (Some(release), Some(ring));
        live.touched = now;
    }

    /// The cursor fades out from `now`. For its events it is gone at once:
    /// it is not [`Self::visible`], its button is up and the next event
    /// shows it anew.
    pub fn hide(&mut self, now: f64) {
        if let Some(live) = &mut self.live
            && live.hidden.is_none()
        {
            live.hidden = Some(now);
        }
    }

    /// Hides the cursor at once and forgets its state.
    pub fn clear(&mut self) {
        self.live = None;
    }

    pub fn visible(&self) -> bool {
        self.shown().is_some()
    }

    /// Where the pointer last went, whatever the glide still shows.
    pub fn target(&self) -> Option<Point> {
        self.shown().map(|live| live.to)
    }

    /// Whether the button is down.
    pub fn held(&self) -> bool {
        self.shown()
            .is_some_and(|live| live.press.is_some() && live.release.is_none())
    }

    /// The cursor at `now`, `None` while hidden. With `still` (Reduce
    /// Motion) it jumps instead of gliding and never breathes; it still
    /// fades in and out.
    pub fn pose(&self, now: f64, settings: &Settings, still: bool) -> Option<Pose> {
        let live = self.live.as_ref()?;
        let motion = &settings.motion;
        let seconds = |value: f32| f64::from(value);
        let fading = live.hidden.map_or(1.0, |hidden| {
            1.0 - ramp(now - hidden, seconds(motion.fade_out))
        });
        if fading <= 0.0 {
            return None;
        }
        let press = live.press.map_or(0.0, |press| {
            let back = live.release.map_or(0.0, |release| {
                smooth(ramp(now - release, seconds(motion.dip_out)))
            });
            (smooth(ramp(now - press, seconds(motion.dip_in))) - back).max(0.0)
        });
        let click = live
            .ring
            .map(|ring| now - ring)
            .filter(|c| (0.0..=seconds(motion.ripple_time)).contains(c))
            .map_or(-1.0, |c| c as f32);
        let idle = match live.quiet_since(motion) {
            Some(quiet) if !still => smooth(ramp(
                now - quiet - seconds(motion.idle_rest),
                seconds(motion.idle_ease),
            )),
            _ => 0.0,
        };
        // A fade in cut short by a hide stops where it was, and the fade
        // out starts from there: a hidden cursor never brightens.
        let revealed = live.hidden.map_or(now, |hidden| now.min(hidden));
        let fade_in = |since: f64| ramp(revealed - since, seconds(motion.fade_in));
        let outline = live.outline.and_then(|(rect, shown)| {
            let fade = 1.0
                - ramp(
                    now - live.touched - seconds(motion.outline_hold),
                    seconds(motion.outline_fade),
                );
            let opacity = fade_in(shown) * fade * fading;
            (opacity > 0.0).then_some((rect, opacity as f32))
        });
        Some(Pose {
            at: live.at(now, still),
            press: motion.press_dip * press as f32,
            click,
            idle: idle as f32,
            opacity: (fade_in(live.shown) * fading) as f32,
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
        let motion = &settings.motion;
        let seconds = |value: f32| f64::from(value);
        if let Some(hidden) = live.hidden {
            return if now < hidden + seconds(motion.fade_out) {
                0.0
            } else {
                f64::INFINITY
            };
        }
        let fade_in = seconds(motion.fade_in);
        let fade_out = live.touched + seconds(motion.outline_hold);
        // The spans during which the picture changes.
        let spans = [
            (!still).then_some((live.start, live.arrive)),
            Some((live.shown, live.shown + fade_in)),
            live.press
                .map(|press| (press, press + seconds(motion.dip_in))),
            live.release
                .map(|release| (release, release + seconds(motion.dip_out))),
            live.ring
                .map(|ring| (ring, ring + seconds(motion.ripple_time))),
            live.outline.map(|(_, shown)| (shown, shown + fade_in)),
            live.outline
                .map(|_| (fade_out, fade_out + seconds(motion.outline_fade))),
        ];
        let mut wait = f64::INFINITY;
        for (from, until) in spans.into_iter().flatten() {
            if now < from {
                wait = wait.min(from - now);
            } else if now < until {
                return 0.0;
            }
        }
        match live.quiet_since(motion) {
            Some(quiet) if !still && motion.idle > 0.0 => {
                wait.min((quiet + seconds(motion.idle_rest) - now).max(IDLE_FRAME))
            }
            _ => wait,
        }
    }
}

/// The idle breath is drawn at 30 frames a second.
pub const IDLE_FRAME: f64 = 1.0 / 30.0;

/// How far `elapsed` seconds are through a span of `span`, 0 to 1. A span
/// of 0 is over as soon as it starts.
fn ramp(elapsed: f64, span: f64) -> f64 {
    if span > 0.0 {
        (elapsed / span).clamp(0.0, 1.0)
    } else if elapsed >= 0.0 {
        1.0
    } else {
        0.0
    }
}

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

    /// A default timing, in seconds.
    fn default(timing: fn(&Motion) -> f32) -> f64 {
        f64::from(timing(&Motion::default()))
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
    fn two_clicks_far_apart_are_one_continuous_move() {
        let mut cursor = Cursor::default();
        let first = [40.0, 40.0, 100.0, 30.0];
        let second = [900.0, 600.0, 100.0, 30.0];
        let wait = cursor.aim([90.0, 55.0], first, 0.0);
        cursor.press([90.0, 55.0], wait);
        cursor.release([90.0, 55.0], wait + 0.01);
        // The next ref action, while the first click's spring back runs.
        let start = wait + 0.05;
        let wait = cursor.aim([950.0, 615.0], second, start);
        assert!(wait > default(|m| m.glide_min), "{wait}");
        // Drawn at 60 frames a second, the tip never jumps: no frame covers
        // more than a fifth of the way, and it only ever goes forward.
        let (mut last, mut frame) = (pose(&cursor, start).at, start);
        assert_eq!(last, [90.0, 55.0]);
        while frame < start + wait {
            frame += 1.0 / 60.0;
            let at = pose(&cursor, frame).at;
            let step = (at[0] - last[0]).hypot(at[1] - last[1]);
            assert!(step < 0.2 * 860.0_f32.hypot(560.0), "a jump of {step}");
            assert!(at[0] >= last[0] && at[1] >= last[1], "{last:?} -> {at:?}");
            last = at;
        }
        assert_eq!(last, [950.0, 615.0]);
        assert_eq!(pose(&cursor, frame).opacity, 1.0, "no fade between them");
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
        let arrive = 1.0 + default(|m| m.glide_min) + 440.0 / default(|m| m.glide_speed);
        let dip_in = default(|m| m.dip_in);
        let before = pose(&cursor, arrive - 0.01);
        assert_eq!((before.press, before.click), (0.0, -1.0), "still gliding");
        let dipped = pose(&cursor, arrive + dip_in);
        assert_eq!(dipped.press, Settings::default().motion.press_dip);
        assert!((dipped.click - dip_in as f32).abs() < 1e-4, "{dipped:?}");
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
        assert_eq!(pose(&cursor, 3.0 + default(|m| m.dip_out)).press, 0.0);
    }

    #[test]
    fn a_drag_that_starts_a_timeline_is_pressed_and_rings_on_release() {
        let mut cursor = Cursor::default();
        // The press was shown in a timeline that is gone.
        cursor.drag([50.0, 50.0], 1.0);
        assert!(cursor.held());
        assert_eq!(
            pose(&cursor, 1.0 + default(|m| m.dip_in)).press,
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
    fn with_reduce_motion_it_jumps() {
        let settings = Settings::default();
        let mut cursor = Cursor::default();
        cursor.move_to([0.0, 0.0], 0.0);
        cursor.move_to([800.0, 400.0], 1.0);
        let still = cursor.pose(1.0, &settings, true).unwrap();
        assert_eq!(still.at, [800.0, 400.0], "there at once");
        assert_eq!(still.opacity, 1.0);
        assert_eq!(pose(&cursor, 1.0).at, [0.0, 0.0], "glides without it");
        // Nothing left to draw once it is there.
        assert_eq!(cursor.next_frame(1.0, &settings, true), f64::INFINITY);
        assert_eq!(cursor.next_frame(1.0, &settings, false), 0.0);
        // It still fades rather than pops.
        cursor.hide(2.0);
        let fading = cursor.pose(2.05, &settings, true).unwrap().opacity;
        assert!(fading > 0.0 && fading < 1.0, "{fading}");
    }

    #[test]
    fn hiding_fades_it_out_and_the_next_event_fades_it_in_anew() {
        let settings = Settings::default();
        let fade_out = default(|m| m.fade_out);
        let mut cursor = Cursor::default();
        cursor.aim([40.0, 40.0], [20.0, 30.0, 200.0, 40.0], 0.0);
        cursor.press([40.0, 40.0], 0.5);
        cursor.hide(1.0);
        // Gone for events at once, the button with it.
        assert!(!cursor.visible() && !cursor.held());
        assert_eq!(cursor.target(), None);
        cursor.release([40.0, 40.0], 1.01);
        // Drawn while it fades, where it was.
        let mut last = 1.0;
        for step in 0..10 {
            let now = 1.0 + fade_out * f64::from(step) / 10.0;
            let pose = pose(&cursor, now);
            assert_eq!(pose.at, [40.0, 40.0]);
            assert!(pose.opacity <= last, "{now}: {} after {last}", pose.opacity);
            last = pose.opacity;
            assert_eq!(cursor.next_frame(now, &settings, false), 0.0);
        }
        assert!(last > 0.0 && last < 0.2, "{last}");
        assert!(cursor.pose(1.0 + fade_out, &settings, false).is_none());
        assert_eq!(
            cursor.next_frame(1.0 + fade_out, &settings, false),
            f64::INFINITY
        );

        // The next event shows a new cursor where it goes, fading in.
        cursor.move_to([300.0, 200.0], 1.05);
        let new = pose(&cursor, 1.05);
        assert_eq!((new.at, new.opacity, new.press), ([300.0, 200.0], 0.0, 0.0));
        assert_eq!(new.outline, None);
        assert!(cursor.visible());
    }

    #[test]
    fn hidden_while_it_fades_in_it_only_fades_out() {
        let mut cursor = Cursor::default();
        cursor.aim([40.0, 40.0], [20.0, 30.0, 200.0, 40.0], 0.0);
        cursor.hide(0.02);
        let mut last = pose(&cursor, 0.02).opacity;
        assert!(last > 0.0 && last < 1.0, "{last}");
        for step in 1..10 {
            let now = 0.02 + f64::from(step) * 0.015;
            let pose = pose(&cursor, now);
            assert!(pose.opacity <= last, "{now}: {} after {last}", pose.opacity);
            last = pose.opacity;
        }
    }

    #[test]
    fn timings_follow_the_settings_file_without_a_restart() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("agent-cursor.json");
        let mut file = crate::SettingsFile::new(Some(path.clone()));
        let mut cursor = Cursor::default();
        file.poll();
        cursor.tune(&file.settings().motion);
        cursor.move_to([0.0, 0.0], 0.0);
        cursor.move_to([100.0, 0.0], 1.0);
        let settings = *file.settings();
        assert_eq!(cursor.pose(1.5, &settings, false).unwrap().at, [100.0, 0.0]);

        std::fs::write(
            &path,
            r#"{ "motion": { "glide_min": 2, "glide_max": 2, "fade_out": 1 } }"#,
        )
        .unwrap();
        assert!(file.poll());
        cursor.tune(&file.settings().motion);
        let settings = *file.settings();
        cursor.move_to([200.0, 0.0], 2.0);
        let midway = cursor.pose(3.0, &settings, false).unwrap().at[0];
        assert!(
            midway > 100.0 && midway < 200.0,
            "a two second glide: {midway}"
        );
        assert_eq!(cursor.pose(4.0, &settings, false).unwrap().at, [200.0, 0.0]);
        cursor.hide(5.0);
        let fading = cursor.pose(5.5, &settings, false).unwrap().opacity;
        assert!((fading - 0.5).abs() < 1e-6, "a one second fade: {fading}");
    }

    #[test]
    fn timings_of_zero_are_instant() {
        let mut settings = Settings::default();
        for timing in [
            &mut settings.motion.glide_min,
            &mut settings.motion.glide_max,
            &mut settings.motion.fade_in,
            &mut settings.motion.fade_out,
            &mut settings.motion.outline_fade,
        ] {
            *timing = 0.0;
        }
        let mut cursor = Cursor::default();
        cursor.tune(&settings.motion);
        cursor.aim([0.0, 0.0], [0.0, 0.0, 10.0, 10.0], 0.0);
        cursor.move_to([500.0, 0.0], 1.0);
        let at_once = cursor.pose(1.0, &settings, false).unwrap();
        assert_eq!((at_once.at, at_once.opacity), ([500.0, 0.0], 1.0));
        cursor.hide(2.0);
        assert!(cursor.pose(2.0, &settings, false).is_none());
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
