use clast_browser_cursor::{Cursor, Point, Pose, Settings};

/// Reconstruct from elapsed time so a delayed frame never queues input or
/// changes the path. Only this local timeline receives pointer events.
pub(crate) fn sample(settings: &Settings, at: Point, elapsed: Option<f64>, reduced: bool) -> Pose {
    let mut cursor = Cursor::default();
    cursor.tune(&settings.motion);
    let mut now = 0.;
    if let Some(time) = elapsed.filter(|_| !reduced) {
        now = time;
        cursor.move_to([12., 16.], -1.);
        let arrival = cursor.aim(at, [at[0] - 34., at[1] - 15., 68., 30.], 0.);
        let down = arrival + 0.32;
        if time >= down {
            cursor.press(at, down);
        }
        if time >= down + 0.16 {
            cursor.release(at, down + 0.16);
        }
    } else {
        cursor.move_to(at, -1.);
    }
    cursor
        .pose(now, settings, reduced || elapsed.is_none())
        .expect("visible preview")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn replay_moves_hovers_clicks_and_respects_reduced_motion() {
        let settings = Settings::default();
        let at = [270., 50.];
        let pose = |time, reduced| sample(&settings, at, Some(time), reduced);
        assert_ne!(pose(0., false).at, at);
        assert!(pose(0.35, false).outline.is_some());
        assert!(pose(0.95, false).click >= 0.);
        assert_eq!(pose(0., true).at, at);
        assert!(pose(0.95, true).click < 0.);
        assert_eq!(sample(&settings, at, None, false).at, at);
    }

    #[test]
    fn preview_uses_custom_glide_timing_and_stays_in_points() {
        let mut settings = Settings::default();
        let at = [500., 120.];
        let standard = sample(&settings, at, Some(0.25), false);
        settings.motion.glide_speed = 9000.;
        let fast = sample(&settings, at, Some(0.25), false);
        assert!(fast.at[0] > standard.at[0]);
        for corner in [[0., 0.], [0., 120.], [500., 0.], at] {
            assert_eq!(sample(&settings, corner, None, false).at, corner);
        }
    }
}
