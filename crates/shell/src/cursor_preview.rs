//! What the cursor preview in Settings shows (#411): sample pages and the
//! scripted action a cursor repeats on each, through the same timeline as a
//! live agent's cursor.

use clast_browser_cursor::{Cursor, Motion, Point, Pose, Rect, Settings};

/// What a sample agent does on its page, over and over.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum Act {
    /// Appears, goes to both points and fades out.
    Move,
    Click,
    Type,
    Fill,
    Drag,
}

/// One sample agent's action, in its page's points.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Script {
    pub act: Act,
    /// Where the cursor rests between two rounds.
    pub home: Point,
    pub at: Point,
    /// The element at `at`, outlined as for an agent's action.
    pub target: Rect,
    /// Where a drag ends, and a move's second stop.
    pub to: Point,
}

#[derive(Clone, Copy, Debug)]
enum Step {
    Aim,
    Move(Point),
    Press,
    Drag(Point),
    Release(Point),
    Hide,
}

/// One moment of a [`Script`].
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct Moment {
    /// `None` while the cursor is faded out.
    pub pose: Option<Pose>,
    /// How much of the action the page shows, 0 to 1: typed text, the
    /// filled field or the pressed button.
    pub done: f32,
    /// How far the dragged element is from its place.
    pub moved: Point,
}

const START: f64 = 0.4;
const HELD: f64 = 0.12;
const TYPING: f64 = 1.4;
const DRAG_STEPS: u8 = 24;
const DRAG_TIME: f64 = 1.;
/// How many times wider a real page is than the Move sample. A glide there
/// takes as long as on the real page, or its settings would not show.
const WIDER: f32 = 8.;

struct Plan {
    steps: Vec<(f64, Step)>,
    /// When the page starts and stops showing the action.
    done: (f64, f64),
    /// When the cursor has come to its last rest.
    quiet: f64,
    length: f64,
}

/// The part of a round that shows a setting.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct Phase {
    pub from: f64,
    /// The moment that shows it without motion.
    pub still: f64,
    /// When the round is over.
    pub end: f64,
}

impl Script {
    /// The timings this act runs with.
    fn motion(&self, motion: &Motion) -> Motion {
        let mut motion = *motion;
        if self.act == Act::Move {
            motion.glide_speed /= WIDER;
        }
        motion
    }

    fn apply(&self, cursor: &mut Cursor, step: Step, now: f64) -> f64 {
        match step {
            Step::Aim => return cursor.aim(self.at, self.target, now),
            Step::Move(to) => cursor.move_to(to, now),
            Step::Press => cursor.press(self.at, now),
            Step::Drag(to) => cursor.drag(to, now),
            Step::Release(at) => cursor.release(at, now),
            Step::Hide => cursor.hide(now),
        }
        0.
    }

    /// The cursor as a round starts: resting at home, or not there yet.
    fn cursor(&self, motion: &Motion) -> Cursor {
        let mut cursor = Cursor::default();
        cursor.tune(&self.motion(motion));
        if self.act != Act::Move {
            cursor.move_to(self.home, -60.);
        }
        cursor
    }

    /// The events of one round, at the times the settings lead to.
    fn plan(&self, motion: &Motion) -> Plan {
        let motion = &self.motion(motion);
        let seconds = |value: f32| f64::from(value);
        let glide =
            |a: Point, b: Point| motion.glide_time(f64::from((b[0] - a[0]).hypot(b[1] - a[1])));
        let rest = seconds(motion.idle_rest) + seconds(motion.idle_ease) + 0.6;
        let mut steps = Vec::new();
        if self.act == Act::Move {
            let second = START + seconds(motion.fade_in) + 0.5;
            let third = second + glide(self.home, self.at) + 0.5;
            let quiet = third + glide(self.at, self.to);
            let hide = quiet + rest;
            steps.extend([
                (START, Step::Move(self.home)),
                (second, Step::Move(self.at)),
                (third, Step::Move(self.to)),
                (hide, Step::Hide),
            ]);
            return Plan {
                steps,
                done: (0., 0.),
                quiet,
                length: hide + seconds(motion.fade_out) + 0.4,
            };
        }
        steps.push((START, Step::Aim));
        let arrival = START + self.apply(&mut self.cursor(motion), Step::Aim, START);
        let (done, last, end) = match self.act {
            Act::Move => unreachable!("planned above"),
            Act::Click => {
                let release = arrival + HELD.max(seconds(motion.dip_in));
                steps.push((arrival, Step::Press));
                steps.push((release, Step::Release(self.at)));
                ((arrival, arrival), self.at, release)
            }
            Act::Type => ((arrival, arrival + TYPING), self.at, arrival + TYPING),
            Act::Fill => ((arrival, arrival), self.at, arrival),
            Act::Drag => {
                steps.push((arrival, Step::Press));
                let from = arrival + seconds(motion.dip_in) + HELD;
                for n in 1..=DRAG_STEPS {
                    let part = f32::from(n) / f32::from(DRAG_STEPS);
                    let on_the_way = [0, 1].map(|i| self.at[i] + (self.to[i] - self.at[i]) * part);
                    let time = from + DRAG_TIME * f64::from(part);
                    steps.push((time, Step::Drag(on_the_way)));
                }
                let release = from + DRAG_TIME + seconds(motion.drag_step) + HELD;
                steps.push((release, Step::Release(self.to)));
                ((release, release), self.to, release)
            }
        };
        // The ring and the outline end before the cursor leaves.
        let shown = seconds(motion.ripple_time)
            .max(seconds(motion.dip_out))
            .max(seconds(motion.outline_hold) + seconds(motion.outline_fade));
        let back = end + shown + 0.3;
        let quiet = back + glide(last, self.home);
        steps.push((back, Step::Move(self.home)));
        Plan {
            steps,
            done,
            quiet,
            length: quiet + rest,
        }
    }

    /// The round at `time` seconds, or `None` once it is over. It is built
    /// from the elapsed time alone, so a late frame never shifts it.
    pub(crate) fn at(&self, settings: &Settings, time: f64) -> Option<Moment> {
        let plan = self.plan(&settings.motion);
        if time >= plan.length {
            return None;
        }
        let mut cursor = self.cursor(&settings.motion);
        for (at, step) in plan.steps.iter().take_while(|(at, _)| *at <= time) {
            self.apply(&mut cursor, *step, *at);
        }
        let pose = cursor.pose(time, settings, false);
        let (from, until) = plan.done;
        let done = if until <= 0. || time < from {
            0.
        } else if time >= until {
            1.
        } else {
            ((time - from) / (until - from)) as f32
        };
        let moved = match pose {
            Some(pose) if self.act == Act::Drag && cursor.held() => {
                [pose.at[0] - self.at[0], pose.at[1] - self.at[1]]
            }
            _ if self.act == Act::Drag && done > 0. => {
                [self.to[0] - self.at[0], self.to[1] - self.at[1]]
            }
            _ => [0., 0.],
        };
        Some(Moment { pose, done, moved })
    }

    /// The part of a round that shows the motion setting `name`; `None`
    /// when this act does not show it.
    pub(crate) fn phase(&self, name: &str, settings: &Settings) -> Option<Phase> {
        let plan = self.plan(&settings.motion);
        let usual = Motion::default();
        let seconds = |value: f32| f64::from(value);
        let first = |wanted: fn(&Step) -> bool| {
            let step = plan.steps.iter().find(|(_, step)| wanted(step));
            step.map(|(at, _)| *at)
        };
        let release = || first(|step| matches!(step, Step::Release(_)));
        // The outline's time runs from the last event in the element.
        let touched = || {
            first(|step| matches!(step, Step::Aim)).map(|aim| release().map_or(aim, |r| r.max(aim)))
        };
        // Where the setting starts to show, and how long after that its
        // usual value is about halfway: more or less of it looks different.
        let (from, half) = match name {
            "glide_min" | "glide_speed" | "glide_max" if self.act == Act::Move => {
                (plan.steps.get(1)?.0, 0.15)
            }
            "glide_min" | "glide_speed" | "glide_max" => (START, 0.1),
            "drag_step" => (first(|step| matches!(step, Step::Drag(_)))?, 0.1),
            "press_dip" | "dip_in" => (
                first(|step| matches!(step, Step::Press))?,
                seconds(usual.dip_in) / 2.,
            ),
            "dip_out" => (release()?, seconds(usual.dip_out) / 2.),
            "fade_in" if self.act == Act::Move => (START, seconds(usual.fade_in) / 2.),
            "fade_out" => (
                first(|step| matches!(step, Step::Hide))?,
                seconds(usual.fade_out) / 2.,
            ),
            "outline_hold" => (
                touched()?,
                seconds(usual.outline_hold) + seconds(usual.outline_fade) / 2.,
            ),
            "outline_fade" => (
                touched()? + seconds(settings.motion.outline_hold),
                seconds(usual.outline_fade) / 2.,
            ),
            "idle_rest" => (
                plan.quiet,
                seconds(usual.idle_rest) + seconds(usual.idle_ease) / 2.,
            ),
            "idle_ease" => (
                plan.quiet + seconds(settings.motion.idle_rest),
                seconds(usual.idle_ease) / 2.,
            ),
            "idle" | "idle_speed" | "drift" => (
                plan.quiet + seconds(settings.motion.idle_rest),
                seconds(settings.motion.idle_ease) + 0.1,
            ),
            name if name.starts_with("ripple_") => (release()?, 0.1),
            _ => return None,
        };
        Some(Phase {
            from: (from - 0.05).max(0.),
            still: (from + half).min(plan.length - 0.01),
            end: plan.length,
        })
    }

    /// The picture without motion: the cursor at the element, the action
    /// done.
    pub(crate) fn still(&self, settings: &Settings) -> Moment {
        let mut cursor = Cursor::default();
        cursor.tune(&settings.motion);
        let at = if matches!(self.act, Act::Move | Act::Drag) {
            self.to
        } else {
            self.at
        };
        cursor.move_to(at, -60.);
        Moment {
            pose: cursor.pose(0., settings, true),
            done: if self.act == Act::Move { 0. } else { 1. },
            moved: if self.act == Act::Drag {
                [self.to[0] - self.at[0], self.to[1] - self.at[1]]
            } else {
                [0., 0.]
            },
        }
    }
}

/// A sample page's size in points; its pictures have two pixels a point.
pub(crate) const PAGE: [u32; 2] = [288, 112];

/// One action on a page, with the page's pictures before and after it.
pub(crate) struct Round {
    pub script: Script,
    pub before: &'static [u8],
    pub after: &'static [u8],
}

impl Round {
    /// Which picture (0 before, 1 after) the page shows at `point` at this
    /// moment, and the point in it.
    pub(crate) fn source(&self, moment: &Moment, point: Point) -> (usize, Point) {
        let Script { act, target, .. } = self.script;
        let inside = |[x, y]: Point| {
            (target[0]..target[0] + target[2]).contains(&x)
                && (target[1]..target[1] + target[3]).contains(&y)
        };
        match act {
            Act::Drag => {
                // The card, wherever it is, over the board without it.
                let card = [point[0] - moment.moved[0], point[1] - moment.moved[1]];
                if inside(card) { (0, card) } else { (1, point) }
            }
            Act::Type => {
                let typed = point[0] < target[0] + target[2] * moment.done;
                (
                    usize::from(moment.done > 0. && inside(point) && typed),
                    point,
                )
            }
            Act::Move | Act::Click | Act::Fill => (usize::from(moment.done > 0.), point),
        }
    }
}

pub(crate) struct Page {
    pub caption: &'static str,
    pub rounds: &'static [Round],
}

impl Page {
    /// The round, and the part of it, that shows the motion setting `name`.
    pub(crate) fn phase(&self, name: &str, settings: &Settings) -> Option<(usize, Phase)> {
        self.rounds
            .iter()
            .enumerate()
            .find_map(|(index, round)| Some((index, round.script.phase(name, settings)?)))
    }
}

/// The cursor held still at `at`, where the person put it.
pub(crate) fn parked(at: Point, settings: &Settings) -> Moment {
    let mut cursor = Cursor::default();
    cursor.tune(&settings.motion);
    cursor.move_to(at, -60.);
    Moment {
        pose: cursor.pose(0., settings, true),
        done: 0.,
        moved: [0., 0.],
    }
}

macro_rules! page {
    ($name:literal) => {
        include_bytes!(concat!("../assets/cursor-preview/", $name, ".png"))
    };
}

/// Everything the cursors act on is in the left 188 points, which the
/// narrowest window still shows.
pub(crate) const PAGES: [Page; 4] = [
    Page {
        caption: "Type and fill",
        rounds: &[
            Round {
                script: Script {
                    act: Act::Type,
                    home: [160., 8.],
                    at: [112., 46.],
                    target: [58., 34., 120., 24.],
                    to: [112., 46.],
                },
                before: page!("form-empty"),
                after: page!("form-name"),
            },
            Round {
                script: Script {
                    act: Act::Fill,
                    home: [160., 8.],
                    at: [112., 80.],
                    target: [58., 68., 120., 24.],
                    to: [112., 80.],
                },
                before: page!("form-name"),
                after: page!("form-full"),
            },
        ],
    },
    Page {
        caption: "Click",
        rounds: &[Round {
            script: Script {
                act: Act::Click,
                home: [152., 76.],
                at: [66., 50.],
                target: [12., 36., 88., 28.],
                to: [66., 50.],
            },
            before: page!("dash-off"),
            after: page!("dash-on"),
        }],
    },
    Page {
        caption: "Move",
        rounds: &[Round {
            script: Script {
                act: Act::Move,
                home: [24., 22.],
                at: [112., 66.],
                target: [0., 0., 0., 0.],
                to: [146., 20.],
            },
            before: page!("hills"),
            after: page!("hills"),
        }],
    },
    Page {
        caption: "Drag",
        rounds: &[Round {
            script: Script {
                act: Act::Drag,
                home: [150., 84.],
                at: [60., 50.],
                target: [16., 36., 68., 24.],
                to: [148., 50.],
            },
            before: page!("board-card"),
            after: page!("board-gap"),
        }],
    },
];

#[cfg(test)]
mod tests {
    use super::*;

    const ACTS: [Act; 5] = [Act::Move, Act::Click, Act::Type, Act::Fill, Act::Drag];

    fn script(act: Act) -> Script {
        Script {
            act,
            home: [230., 130.],
            at: [60., 50.],
            target: [20., 38., 90., 24.],
            to: [200., 70.],
        }
    }

    fn round(act: Act, settings: &Settings) -> Vec<Moment> {
        (0..)
            .map(|n| f64::from(n) / 60.)
            .map_while(|time| script(act).at(settings, time))
            .collect()
    }

    #[test]
    fn each_act_shows_what_an_agents_action_shows() {
        let settings = Settings::default();
        for act in ACTS {
            let round = round(act, &settings);
            let poses = || round.iter().filter_map(|moment| moment.pose);
            assert_eq!(
                poses().any(|p| p.click >= 0.),
                matches!(act, Act::Click | Act::Drag)
            );
            assert_eq!(
                poses().any(|p| p.press > 0.),
                matches!(act, Act::Click | Act::Drag)
            );
            assert_eq!(
                poses().any(|p| p.outline.is_some()),
                act != Act::Move,
                "{act:?}"
            );
            assert_eq!(round.iter().any(|m| m.pose.is_none()), act == Act::Move);
            assert!(
                poses().any(|p| p.idle > 0.9),
                "{act:?} rests long enough to breathe"
            );
            assert_eq!(round[0].done, 0.);
            assert_eq!(round.last().unwrap().done > 0., act != Act::Move);
            let partly = round.iter().any(|m| m.done > 0.2 && m.done < 0.8);
            assert_eq!(partly, act == Act::Type);
        }
    }

    #[test]
    fn a_round_ends_where_the_next_one_starts() {
        let settings = Settings::default();
        for act in ACTS {
            let round = round(act, &settings);
            let (first, last) = (round[0].pose, round.last().unwrap().pose);
            assert_eq!(first.map(|p| p.at), last.map(|p| p.at), "{act:?}");
            assert_eq!(first.map(|p| p.opacity), last.map(|p| p.opacity), "{act:?}");
            for pair in round.windows(2) {
                let (Some(a), Some(b)) = (pair[0].pose, pair[1].pose) else {
                    continue;
                };
                let step = (b.at[0] - a.at[0]).hypot(b.at[1] - a.at[1]);
                assert!(step < 40., "{act:?} jumps {step} points in a frame");
            }
        }
    }

    #[test]
    fn the_dragged_element_stays_under_the_cursor_and_ends_at_its_place() {
        let script = script(Act::Drag);
        let round = round(Act::Drag, &Settings::default());
        let held = round
            .iter()
            .filter(|m| m.pose.is_some_and(|p| p.press > 0.) && m.done == 0.);
        for moment in held {
            let at = moment.pose.unwrap().at;
            assert!((at[0] - script.at[0] - moment.moved[0]).abs() < 0.01);
        }
        assert_eq!(round.last().unwrap().moved, [140., 20.]);
        assert_eq!(script.still(&Settings::default()).moved, [140., 20.]);
    }

    #[test]
    fn every_motion_setting_changes_a_round() {
        let default = Settings::default();
        let rounds = |settings: &Settings| ACTS.map(|act| round(act, settings));
        let before = rounds(&default);
        // The ring's and the breath's look come from the shader, which gets
        // every setting in each frame.
        let drawn = [
            "idle",
            "idle_speed",
            "drift",
            "ripple_bend",
            "ripple_hug",
            "ripple_size",
            "ripple_width",
            "ripple_strength",
            "ripple_center",
        ];
        let knobs: Vec<_> = Settings::knobs().filter(|k| k.group == "motion").collect();
        assert!(!knobs.is_empty());
        for knob in knobs {
            let mut settings = default;
            let value = settings.get(knob);
            settings.set(knob, if value > knob.min { knob.min } else { knob.max });
            if rounds(&settings) == before {
                assert!(drawn.contains(&knob.name), "{} changes nothing", knob.name);
            }
        }
    }

    #[test]
    fn extreme_settings_still_finish_a_round() {
        let ends: [fn(&clast_browser_cursor::Knob) -> f32; 2] = [|k| k.min, |k| k.max];
        for pick in ends {
            let mut settings = Settings::default();
            for knob in Settings::knobs() {
                settings.set(knob, pick(knob));
            }
            for act in ACTS {
                let seconds = round(act, &settings).len() as f32 / 60.;
                assert!((1. ..40.).contains(&seconds), "{act:?} takes {seconds} s");
            }
        }
    }

    /// The settings the shader reads: a [`Moment`] does not tell them apart.
    fn only_drawn(name: &str) -> bool {
        matches!(name, "idle" | "idle_speed" | "drift")
            || (name.starts_with("ripple_") && name != "ripple_time")
    }

    #[test]
    fn more_or_less_of_a_motion_setting_shows_on_a_page() {
        let default = Settings::default();
        for knob in Settings::knobs().filter(|knob| knob.group == "motion") {
            let usual = default.get(knob);
            for value in [knob.min, knob.max].into_iter().filter(|v| *v != usual) {
                let mut settings = default;
                settings.set(knob, value);
                let mut shown = PAGES.iter().filter_map(|page| {
                    let (round, phase) = page.phase(knob.name, &settings)?;
                    Some((&page.rounds[round].script, phase))
                });
                let differs = shown.any(|(script, phase)| {
                    let moments = |settings: &Settings, from: f64| {
                        let times = (0..72).map(move |n| from + f64::from(n) / 60.);
                        times
                            .map(|time| script.at(settings, time))
                            .collect::<Vec<_>>()
                    };
                    assert!(phase.from < phase.end && phase.still < phase.end);
                    // Without motion, one picture has to tell them apart.
                    let before = script.phase(knob.name, &default).unwrap();
                    let still = script.at(&settings, phase.still);
                    assert!(still.is_some(), "{} = {value} shows nothing", knob.name);
                    moments(&settings, phase.from) != moments(&default, before.from)
                        && still != script.at(&default, before.still)
                });
                assert!(
                    differs || only_drawn(knob.name) || knob.name == "ripple_time",
                    "{} = {value} looks as usual",
                    knob.name
                );
            }
        }
        assert_eq!(script(Act::Type).phase("drag_step", &default), None);
    }

    #[test]
    fn the_breath_and_the_ring_are_there_when_their_settings_show() {
        let mut settings = Settings::default();
        for rest in [0., 1., 5.] {
            settings.motion.idle_rest = rest;
            for act in ACTS {
                let pose = |name| {
                    let phase = script(act).phase(name, &settings)?;
                    script(act).at(&settings, phase.still)?.pose
                };
                assert_eq!(pose("idle").unwrap().idle, 1., "{act:?} after {rest} s");
                if matches!(act, Act::Click | Act::Drag) {
                    assert!(pose("ripple_size").unwrap().click > 0.);
                }
            }
        }
    }

    #[test]
    fn the_outline_setting_shows_a_fading_outline() {
        let settings = Settings::default();
        for act in [Act::Click, Act::Type, Act::Fill, Act::Drag] {
            for name in ["outline_hold", "outline_fade"] {
                let phase = script(act).phase(name, &settings).unwrap();
                let pose = script(act).at(&settings, phase.still).unwrap().pose;
                let opacity = pose.unwrap().outline.unwrap().1;
                assert!((0.2..0.8).contains(&opacity), "{act:?} {name}: {opacity}");
            }
        }
    }

    #[test]
    fn a_placed_cursor_stands_where_it_was_put() {
        let moment = parked([40., 30.], &Settings::default());
        assert_eq!(moment.pose.unwrap().at, [40., 30.]);
        assert_eq!(moment.done, 0.);
    }

    #[test]
    fn every_picture_has_two_pixels_a_point() {
        for round in PAGES.iter().flat_map(|page| page.rounds) {
            for picture in [round.before, round.after] {
                let side = |at: usize| u32::from_be_bytes(picture[at..at + 4].try_into().unwrap());
                assert_eq!([side(16), side(20)], PAGE.map(|points| points * 2));
            }
        }
    }

    #[test]
    fn the_pages_show_every_action_where_the_narrowest_window_shows_it() {
        let acts: Vec<_> = PAGES.iter().flat_map(|page| page.rounds).collect();
        for act in ACTS {
            assert!(acts.iter().any(|round| round.script.act == act), "{act:?}");
        }
        for round in acts {
            let Script {
                home,
                at,
                target,
                to,
                ..
            } = round.script;
            for [x, y] in [home, at, to, [target[0] + target[2], target[1] + target[3]]] {
                assert!((0. ..=188.).contains(&x) && (0. ..=112.).contains(&y));
            }
        }
        let settings = Settings::default();
        for knob in Settings::knobs().filter(|knob| knob.group == "motion") {
            assert!(
                PAGES
                    .iter()
                    .any(|page| page.phase(knob.name, &settings).is_some()),
                "no page shows {}",
                knob.name
            );
        }
        for page in &PAGES {
            let homes: Vec<_> = page.rounds.iter().map(|round| round.script.home).collect();
            assert!(
                homes.windows(2).all(|pair| pair[0] == pair[1]),
                "{}",
                page.caption
            );
        }
    }

    #[test]
    fn the_page_changes_only_where_the_action_is() {
        let moment = |done, moved| Moment {
            pose: None,
            done,
            moved,
        };
        let typing = &PAGES[0].rounds[0];
        assert_eq!(typing.source(&moment(0., [0.; 2]), [60., 40.]).0, 0);
        assert_eq!(typing.source(&moment(0.5, [0.; 2]), [60., 40.]).0, 1);
        assert_eq!(typing.source(&moment(0.5, [0.; 2]), [170., 40.]).0, 0);
        assert_eq!(typing.source(&moment(1., [0.; 2]), [60., 80.]).0, 0);
        let drag = &PAGES[3].rounds[0];
        assert_eq!(
            drag.source(&moment(0., [88., 0.]), [120., 40.]),
            (0, [32., 40.])
        );
        assert_eq!(
            drag.source(&moment(0., [88., 0.]), [20., 40.]),
            (1, [20., 40.])
        );
    }
}
