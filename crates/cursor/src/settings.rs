//! Every knob of the cursor's look and motion. The JSON shape is the design
//! lab's "Copy settings" output, so its output pastes straight into the
//! settings file (`docs/agent-cursor.md`); the defaults are the approved
//! "merge5" design.

use std::path::{Path, PathBuf};
use std::time::SystemTime;

use serde::{Deserialize, Deserializer};

/// The glass tint, `"#rrggbb"` in JSON.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Tint(pub [u8; 3]);

impl std::str::FromStr for Tint {
    type Err = String;

    fn from_str(text: &str) -> Result<Self, String> {
        let hex = text.strip_prefix('#').unwrap_or(text);
        let digits = hex.len() == 6 && hex.bytes().all(|b| b.is_ascii_hexdigit());
        match u32::from_str_radix(hex, 16) {
            Ok(n) if digits => Ok(Self([(n >> 16) as u8, (n >> 8) as u8, n as u8])),
            _ => Err(format!("tint {text:?} is not #rrggbb")),
        }
    }
}

impl std::fmt::Display for Tint {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let [r, g, b] = self.0;
        write!(f, "#{r:02x}{g:02x}{b:02x}")
    }
}

impl<'de> Deserialize<'de> for Tint {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        String::deserialize(deserializer)?
            .parse()
            .map_err(serde::de::Error::custom)
    }
}

/// One number of the settings, as the file names it (`group.name`).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Knob {
    pub group: &'static str,
    pub name: &'static str,
    /// The field's doc comment; empty for some.
    pub doc: &'static str,
    pub default: f32,
    pub min: f32,
    pub max: f32,
}

/// Declares one settings group: each number with its default and the range
/// it is clamped to (the lab's slider range). A bracketed field is kept as
/// read. Missing keys take the default; unknown keys are ignored.
macro_rules! group {
    (
        $(#[$meta:meta])*
        $Group:ident $json:literal {
            $([$other:ident: $Other:ty = $other_default:expr],)?
            $($(#[doc = $doc:literal])* $field:ident = $default:literal in $min:literal..=$max:literal,)*
        }
    ) => {
        $(#[$meta])*
        #[derive(Debug, Clone, Copy, PartialEq, Deserialize)]
        #[serde(default)]
        pub struct $Group {
            $(pub $other: $Other,)?
            $($(#[doc = $doc])* pub $field: f32,)*
        }

        impl Default for $Group {
            fn default() -> Self {
                Self { $($other: $other_default,)? $($field: $default,)* }
            }
        }

        impl $Group {
            const KNOBS: &[Knob] = &[$(Knob {
                group: $json,
                name: stringify!($field),
                doc: concat!($($doc,)* ""),
                default: $default,
                min: $min,
                max: $max,
            },)*];

            fn get(&self, name: &str) -> Option<f32> {
                match name {
                    $(stringify!($field) => Some(self.$field),)*
                    _ => None,
                }
            }

            fn set(&mut self, name: &str, value: f32) {
                match name {
                    $(stringify!($field) => self.$field = value,)*
                    _ => return,
                }
                self.clamp();
            }

            fn clamp(&mut self) {
                $(self.$field = if self.$field.is_finite() {
                    self.$field.clamp($min, $max)
                } else {
                    $default
                };)*
            }
        }
    };
}

group! {
    /// Units: "u" is a cursor unit, 1/26 of the cursor's box.
    Glass "glass" {
        /// Inward shift of the page at the rim (u).
        refraction = 3.4 in 0.0..=8.0,
        /// Width of the curved profile (u).
        bevel = 6.0 in 0.5..=7.0,
        /// Blur of the page under the rim (u).
        frost = 0.5 in 0.0..=4.0,
        /// Absorption: the glass's colour over a light page.
        density = 0.5 in 0.0..=2.5,
        /// Scatter: the glass's presence over a dark page.
        haze = 0.13 in 0.0..=1.0,
        /// Extra darkening in the last unit before the rim.
        edge = 0.12 in 0.0..=0.4,
        /// Extra absorption and scatter toward the rim.
        rim = 1.35 in 0.0..=2.5,
    }
}

group! {
    Colour "colour" {
        [tint: Tint = Tint([0x8c, 0xca, 0xff])],
        /// Tint strength: 0 is neutral smoke, 1 the full tint.
        colour = 0.38 in 0.0..=1.0,
        /// Saturation of the page seen through the glass.
        saturation = 1.05 in 0.0..=2.0,
    }
}

group! {
    Light "light" {
        /// Direction the light comes from, in degrees (screen space, y down).
        light_angle = -122.0 in -180.0..=180.0,
        /// Rim highlight.
        specular = 0.35 in 0.0..=2.0,
        /// How far the rim highlight feathers inward (u).
        spec_width = 2.8 in 0.2..=4.0,
        /// Density on the flank facing the light.
        shade = 0.5 in 0.0..=2.0,
        /// Glow on the far side.
        caustic = 0.6 in 0.0..=2.0,
        /// Soft light along the lit shoulder.
        glint = 0.19 in 0.0..=0.6,
    }
}

group! {
    Visibility "visibility" {
        opacity = 1.0 in 0.0..=1.0,
        /// The cursor's box, in points.
        size_px = 26.0 in 14.0..=48.0,
        shadow = 0.16 in 0.0..=0.8,
        /// Shadow blur (u).
        shadow_blur = 1.5 in 0.1..=5.0,
        /// Shadow offset away from the light (u).
        shadow_offset = 1.0 in 0.0..=4.0,
        /// 0 keeps one fixed look, 1 follows the page's brightness.
        adapt = 1.0 in 0.0..=1.0,
        /// Lift of the body over a saturated page.
        lift = 0.18 in 0.0..=0.6,
        /// How much the middle clears over a light page.
        clear = 0.75 in 0.0..=1.0,
        /// Lifts dark text under the glass toward the page's tone.
        veil = 0.3 in 0.0..=1.0,
        /// Lift of the body over a mid-grey or dark page.
        dark_lift = 0.125 in 0.0..=0.6,
    }
}

group! {
    Motion "motion" {
        /// Idle breathing: 0 holds still.
        idle = 1.0 in 0.0..=3.0,
        idle_speed = 1.0 in 0.1..=3.0,
        /// Idle sway of what the glass shows (u).
        drift = 0.6 in 0.0..=1.5,
        /// How much the click's ring bends the page.
        ripple_bend = 0.6 in 0.0..=2.0,
        /// How much the body swells before the ring leaves it.
        ripple_hug = 0.75 in 0.0..=1.0,
        /// How far the ring travels past the body (u).
        ripple_size = 4.0 in 2.0..=20.0,
        /// The ring's lifetime, in seconds.
        ripple_time = 0.4 in 0.2..=1.5,
        /// The ring's width (u).
        ripple_width = 3.0 in 0.3..=4.0,
        ripple_strength = 0.085 in 0.0..=1.5,
        /// Where the ring is centred: 0 the body, 1 the tip.
        ripple_center = 0.0 in 0.0..=1.0,
        /// How far the cursor shrinks toward its tip while pressed.
        press_dip = 0.07 in 0.0..=0.25,
        /// The shortest glide between two points, in seconds.
        glide_min = 0.14 in 0.0..=1.0,
        /// Points per second a glide covers beyond its shortest time.
        glide_speed = 2200.0 in 200.0..=10000.0,
        /// The longest glide, in seconds.
        glide_max = 0.4 in 0.0..=2.0,
        /// How long the cursor takes to follow one drag step, in seconds.
        drag_step = 0.08 in 0.0..=0.5,
        /// The dip on press, in seconds.
        dip_in = 0.07 in 0.01..=0.5,
        /// The spring back on release, in seconds.
        dip_out = 0.2 in 0.01..=1.0,
        /// The fade in on first appearance, in seconds.
        fade_in = 0.12 in 0.0..=1.0,
        /// The fade out when the cursor is cleared, in seconds.
        fade_out = 0.15 in 0.0..=1.0,
        /// How long the target's outline stays after the last event, in seconds.
        outline_hold = 0.6 in 0.0..=3.0,
        /// The outline's fade out, in seconds.
        outline_fade = 0.3 in 0.0..=1.0,
        /// How long the cursor rests before it starts to breathe, in seconds.
        idle_rest = 1.0 in 0.0..=5.0,
        /// How long the breath takes to ease in, in seconds.
        idle_ease = 0.4 in 0.01..=2.0,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Default, Deserialize)]
#[serde(default)]
pub struct Settings {
    pub glass: Glass,
    pub colour: Colour,
    pub light: Light,
    pub visibility: Visibility,
    pub motion: Motion,
}

impl Settings {
    /// Reads the settings file's text. Numbers are clamped to their range.
    pub fn from_json(json: &str) -> Result<Self, serde_json::Error> {
        let mut settings: Self = serde_json::from_str(json)?;
        settings.glass.clamp();
        settings.colour.clamp();
        settings.light.clamp();
        settings.visibility.clamp();
        settings.motion.clamp();
        Ok(settings)
    }

    /// Every number, group by group in the file's order.
    pub fn knobs() -> impl Iterator<Item = &'static Knob> {
        [
            Glass::KNOBS,
            Colour::KNOBS,
            Light::KNOBS,
            Visibility::KNOBS,
            Motion::KNOBS,
        ]
        .into_iter()
        .flatten()
    }

    /// The value of one of [`Self::knobs`].
    pub fn get(&self, knob: &Knob) -> f32 {
        let value = match knob.group {
            "glass" => self.glass.get(knob.name),
            "colour" => self.colour.get(knob.name),
            "light" => self.light.get(knob.name),
            "visibility" => self.visibility.get(knob.name),
            "motion" => self.motion.get(knob.name),
            _ => None,
        };
        value.unwrap_or(knob.default)
    }

    /// Applies a slider value in memory using the same limits as file loading.
    pub fn set(&mut self, knob: &Knob, value: f32) {
        match knob.group {
            "glass" => self.glass.set(knob.name, value),
            "colour" => self.colour.set(knob.name, value),
            "light" => self.light.set(knob.name, value),
            "visibility" => self.visibility.set(knob.name, value),
            "motion" => self.motion.set(knob.name, value),
            _ => {}
        }
    }

    /// Every value as the file writes it: numbers to three decimals, the
    /// tint as `#rrggbb`.
    pub fn edits(&self) -> Vec<(&'static str, &'static str, serde_json::Value)> {
        let mut edits: Vec<_> = Self::knobs()
            .map(|knob| {
                let value = (f64::from(self.get(knob)) * 1000.).round() / 1000.;
                (knob.group, knob.name, value.into())
            })
            .collect();
        edits.insert(
            Glass::KNOBS.len(),
            ("colour", "tint", self.colour.tint.to_string().into()),
        );
        edits
    }

    /// The settings as the file's JSON object.
    pub fn to_value(&self) -> serde_json::Value {
        let mut root = serde_json::Map::new();
        for (group, name, value) in self.edits() {
            root.entry(group)
                .or_insert_with(|| serde_json::Map::new().into())
                .as_object_mut()
                .expect("a group is an object")
                .insert(name.to_owned(), value);
        }
        root.into()
    }

    /// The shader's `Params`: 10 vec4s, read by name in `glass.wgsl`.
    /// `opacity` scales the cursor's own.
    pub(crate) fn pack(&self, opacity: f32) -> [[f32; 4]; 10] {
        let (g, c, l, v, m) = (
            &self.glass,
            &self.colour,
            &self.light,
            &self.visibility,
            &self.motion,
        );
        let [r, green, b] = c.tint.0.map(|channel| f32::from(channel) / 255.0);
        [
            [g.refraction, g.bevel, g.frost, g.density],
            [g.haze, c.colour, g.edge, c.saturation],
            [r, green, b, l.light_angle.to_radians()],
            [l.specular, l.spec_width, l.shade, l.caustic],
            [
                v.opacity * opacity,
                v.shadow,
                v.shadow_blur,
                v.shadow_offset,
            ],
            [v.adapt, m.idle, m.idle_speed, m.ripple_size],
            [
                m.ripple_time,
                m.ripple_width,
                m.ripple_strength,
                m.ripple_center,
            ],
            [m.press_dip, g.rim, l.glint, v.lift],
            [m.drift, m.ripple_bend, v.clear, v.veil],
            [v.dark_lift, m.ripple_hug, 0.0, 0.0],
        ]
    }
}

/// One key of the settings file: `None` removes it.
type Edit = (&'static str, &'static str, Option<serde_json::Value>);

/// Sets `group.name` in the settings file at `path`, keeping its other keys;
/// `None` removes the key, which brings its default back. The file is
/// replaced in one rename. A file that is not a JSON object is left as it
/// was and is an `InvalidData` error.
///
/// Writers take an exclusive lock on `<path>.lock` from the read to the
/// rename, so two processes editing different keys keep both edits.
pub fn write(
    path: &Path,
    group: &'static str,
    name: &'static str,
    value: Option<serde_json::Value>,
) -> std::io::Result<()> {
    write_all(path, vec![(group, name, value)])
}

/// Writes every value of `settings` to the file, keeping the keys this
/// version does not know.
pub fn apply(path: &Path, settings: &Settings) -> std::io::Result<()> {
    write_all(
        path,
        settings
            .edits()
            .into_iter()
            .map(|(group, name, value)| (group, name, Some(value)))
            .collect(),
    )
}

/// Removes every known key from the file, which brings back the defaults,
/// and keeps the others.
pub fn reset(path: &Path) -> std::io::Result<()> {
    write_all(
        path,
        Settings::default()
            .edits()
            .into_iter()
            .map(|(group, name, _)| (group, name, None))
            .collect(),
    )
}

/// The file's known keys as they were, for [`restore`]: a key the file did
/// not have is `None`.
#[derive(Debug, Clone, PartialEq)]
pub struct Snapshot(Vec<Edit>);

/// Takes the file's known keys. Keys this version does not know are not in
/// it, so restoring leaves them as they are then.
pub fn snapshot(path: &Path) -> std::io::Result<Snapshot> {
    let root = match std::fs::read_to_string(path) {
        Ok(text) => serde_json::from_str::<serde_json::Value>(&text)
            .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => serde_json::Value::Null,
        Err(error) => return Err(error),
    };
    Ok(Snapshot(
        Settings::default()
            .edits()
            .into_iter()
            .map(|(group, name, _)| {
                (
                    group,
                    name,
                    root.get(group).and_then(|g| g.get(name)).cloned(),
                )
            })
            .collect(),
    ))
}

/// Puts the known keys back as [`snapshot`] found them.
pub fn restore(path: &Path, snapshot: &Snapshot) -> std::io::Result<()> {
    write_all(path, snapshot.0.clone())
}

fn write_all(path: &Path, edits: Vec<Edit>) -> std::io::Result<()> {
    let lock = std::fs::File::create(path.with_extension("json.lock"))?;
    lock.lock()?;
    write_locked(path, edits)
}

fn write_locked(path: &Path, edits: Vec<Edit>) -> std::io::Result<()> {
    use serde_json::{Map, Value};
    let bad = |reason: String| {
        std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!("{}: {reason}", path.display()),
        )
    };
    let mut root = match std::fs::read_to_string(path) {
        Ok(text) => match serde_json::from_str(&text) {
            Ok(Value::Object(root)) => root,
            Ok(_) => return Err(bad("not a JSON object".into())),
            Err(error) => return Err(bad(error.to_string())),
        },
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Map::new(),
        Err(error) => return Err(error),
    };
    let before = root.clone();
    for (group, name, value) in edits {
        let section = match root.get_mut(group) {
            Some(Value::Object(section)) => section,
            Some(_) => return Err(bad(format!("{group} is not an object"))),
            None if value.is_none() => continue,
            None => root
                .entry(group)
                .or_insert_with(|| Value::Object(Map::new()))
                .as_object_mut()
                .expect("inserted an object"),
        };
        match value {
            Some(value) => {
                section.insert(name.to_owned(), value);
            }
            None => {
                section.remove(name);
                if section.is_empty() {
                    root.remove(group);
                }
            }
        }
    }
    if root == before {
        return Ok(());
    }
    let text = serde_json::to_string_pretty(&root).map_err(|e| bad(e.to_string()))? + "\n";
    let tmp = path.with_extension(format!("json.{}.tmp", std::process::id()));
    std::fs::write(&tmp, text)
        .and_then(|()| std::fs::rename(&tmp, path))
        .inspect_err(|_| {
            let _ = std::fs::remove_file(&tmp);
        })
}

/// The settings file: read when it appears or changes, so an edit shows
/// without a restart.
#[derive(Debug, Default)]
pub struct SettingsFile {
    path: Option<PathBuf>,
    /// The file's modification time when last read; `None` for no file.
    read: Option<SystemTime>,
    /// The file could not be looked at on the last poll (reported once).
    unreadable: bool,
    settings: Settings,
}

impl SettingsFile {
    /// The defaults, until [`Self::poll`] reads `path`. Without a path the
    /// defaults stay.
    pub fn new(path: Option<PathBuf>) -> Self {
        Self {
            path,
            ..Self::default()
        }
    }

    pub fn settings(&self) -> &Settings {
        &self.settings
    }

    /// Reads the file if it changed since the last poll and returns whether
    /// the settings did. A file that cannot be read as settings is reported
    /// on standard error once and the last good settings stay; a file that
    /// is gone means the defaults.
    pub fn poll(&mut self) -> bool {
        let Some(path) = &self.path else {
            return false;
        };
        // Only a file that is gone means the defaults; one that cannot be
        // looked at right now (permissions, I/O) keeps what was read.
        // A failure here is retried on the next poll (the modification time
        // is not taken as read) and reported once.
        let read = std::fs::metadata(path)
            .and_then(|file| file.modified())
            .map(Some)
            .or_else(|error| match error.kind() {
                std::io::ErrorKind::NotFound => Ok(None),
                _ => Err(error),
            })
            .and_then(|modified| {
                if modified == self.read {
                    return Ok(None);
                }
                let json = modified
                    .map(|_| std::fs::read_to_string(path))
                    .transpose()?;
                Ok(Some((modified, json)))
            });
        let (modified, json) = match read {
            Ok(Some(read)) => read,
            Ok(None) => {
                self.unreadable = false;
                return false;
            }
            Err(error) => {
                if !self.unreadable {
                    eprintln!(
                        "clast-browser: agent cursor settings {}: {error}; keeping the last good settings",
                        path.display()
                    );
                }
                self.unreadable = true;
                return false;
            }
        };
        self.unreadable = false;
        self.read = modified;
        let settings = match json {
            None => Ok(Settings::default()),
            Some(json) => Settings::from_json(&json).map_err(|e| e.to_string()),
        };
        match settings {
            Ok(settings) => {
                let changed = settings != self.settings;
                self.settings = settings;
                changed
            }
            Err(error) => {
                eprintln!(
                    "clast-browser: agent cursor settings {}: {error}; keeping the last good settings",
                    path.display()
                );
                false
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_file_is_read_again_when_it_changes() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("agent-cursor.json");
        let mut file = SettingsFile::new(Some(path.clone()));
        assert!(!file.poll(), "no file: the defaults");
        assert_eq!(*file.settings(), Settings::default());

        // Each write gets its own modification time.
        let write = |json: &str, age: u64| {
            std::fs::write(&path, json).unwrap();
            let time = SystemTime::now() - std::time::Duration::from_secs(age);
            std::fs::File::options()
                .write(true)
                .open(&path)
                .unwrap()
                .set_modified(time)
                .unwrap();
        };
        write(r#"{ "visibility": { "size_px": 40 } }"#, 30);
        assert!(file.poll());
        assert_eq!(file.settings().visibility.size_px, 40.0);
        assert!(!file.poll(), "unchanged");

        // A broken file keeps the last good settings.
        write(r#"{ "visibility": { "size_px": "#, 20);
        assert!(!file.poll());
        assert_eq!(file.settings().visibility.size_px, 40.0);

        write(r#"{ "visibility": { "size_px": 20 } }"#, 10);
        assert!(file.poll());
        assert_eq!(file.settings().visibility.size_px, 20.0);

        std::fs::remove_file(&path).unwrap();
        assert!(file.poll(), "gone: back to the defaults");
        assert_eq!(*file.settings(), Settings::default());
        assert!(!SettingsFile::new(None).poll());
    }

    #[cfg(unix)]
    #[test]
    fn a_file_that_cannot_be_looked_at_keeps_the_last_settings() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let sub = dir.path().join("state");
        std::fs::create_dir(&sub).unwrap();
        let path = sub.join("agent-cursor.json");
        std::fs::write(&path, r#"{ "visibility": { "size_px": 40 } }"#).unwrap();
        let mut file = SettingsFile::new(Some(path));
        assert!(file.poll());

        // Without search permission on its directory the file's metadata
        // fails with something other than "not found".
        std::fs::set_permissions(&sub, std::fs::Permissions::from_mode(0o000)).unwrap();
        let polled = file.poll();
        std::fs::set_permissions(&sub, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert!(!polled);
        assert_eq!(file.settings().visibility.size_px, 40.0, "not the defaults");
    }

    #[cfg(unix)]
    #[test]
    fn a_file_that_cannot_be_read_yet_loads_once_it_can() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("agent-cursor.json");
        std::fs::write(&path, r#"{ "visibility": { "size_px": 40 } }"#).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o000)).unwrap();
        let mut file = SettingsFile::new(Some(path.clone()));
        let polled = file.poll();
        // Access comes back without the file changing: same mtime.
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
        assert!(!polled);
        assert_eq!(*file.settings(), Settings::default());
        assert!(file.poll(), "read on the next poll");
        assert_eq!(file.settings().visibility.size_px, 40.0);
    }

    /// The design lab's final "Copy settings" output (round 5, "merge5").
    const MERGE5: &str = r##"{
  "design": "merge5",
  "glass": { "refraction": 3.400, "bevel": 6.000, "frost": 0.500, "density": 0.500, "haze": 0.130, "edge": 0.120, "rim": 1.350 },
  "colour": { "tint": "#8ccaff", "colour": 0.380, "saturation": 1.050 },
  "light": { "light_angle": -122.000, "specular": 0.350, "spec_width": 2.800, "shade": 0.500, "caustic": 0.600, "glint": 0.190 },
  "visibility": { "opacity": 1.000, "size_px": 26.000, "shadow": 0.160, "shadow_blur": 1.500, "shadow_offset": 1.000, "adapt": 1.000, "lift": 0.180, "clear": 0.750, "veil": 0.300, "dark_lift": 0.125 },
  "motion": { "idle": 1.000, "idle_speed": 1.000, "drift": 0.600, "ripple_bend": 0.600, "ripple_hug": 0.750, "ripple_size": 4.000, "ripple_time": 0.400, "ripple_width": 3.000, "ripple_strength": 0.085, "ripple_center": 0.000, "press_dip": 0.070 }
}"##;

    #[test]
    fn the_defaults_are_the_approved_design() {
        assert_eq!(Settings::from_json(MERGE5).unwrap(), Settings::default());
        assert_eq!(Settings::from_json("{}").unwrap(), Settings::default());
    }

    #[test]
    fn missing_and_unknown_keys_fall_back_to_the_defaults() {
        let settings = Settings::from_json(
            r##"{ "glass": { "frost": 2, "sparkle": 9 }, "colour": { "tint": "#102030" }, "extra": {} }"##,
        )
        .unwrap();
        assert_eq!(settings.glass.frost, 2.0);
        assert_eq!(settings.glass.refraction, Glass::default().refraction);
        assert_eq!(settings.colour.tint, Tint([0x10, 0x20, 0x30]));
        assert_eq!(settings.colour.colour, Colour::default().colour);
        assert_eq!(settings.motion, Motion::default());
    }

    #[test]
    fn numbers_are_clamped_to_their_range() {
        let settings = Settings::from_json(
            r#"{ "visibility": { "size_px": 4000, "opacity": -1 }, "motion": { "ripple_time": 0, "idle": 1e39 } }"#,
        )
        .unwrap();
        assert_eq!(settings.visibility.size_px, 48.0);
        assert_eq!(settings.visibility.opacity, 0.0);
        assert_eq!(settings.motion.ripple_time, 0.2);
        assert_eq!(settings.motion.idle, Motion::default().idle, "not finite");
    }

    #[test]
    fn preview_values_round_trip_for_every_slider() {
        let mut settings = Settings::default();
        for knob in Settings::knobs() {
            let value = if knob.default == knob.min {
                knob.max
            } else {
                knob.min
            };
            settings.set(knob, value);
            assert_eq!(settings.get(knob), value);
        }
    }

    #[test]
    fn every_knob_reads_its_own_field() {
        let knobs: Vec<_> = Settings::knobs().collect();
        assert_eq!(knobs.len(), 48);
        let defaults = Settings::default();
        for knob in &knobs {
            assert_eq!(
                defaults.get(knob),
                knob.default,
                "{}.{}",
                knob.group,
                knob.name
            );
            assert!(knob.min <= knob.default && knob.default <= knob.max);
        }
        let size = knobs.iter().find(|k| k.name == "size_px").unwrap();
        assert_eq!(size.doc.trim(), "The cursor's box, in points.");
        let settings = Settings::from_json(r#"{ "visibility": { "size_px": 40 } }"#).unwrap();
        assert_eq!(settings.get(size), 40.0);
    }

    #[test]
    fn a_write_keeps_the_other_keys_and_a_removal_brings_the_default_back() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("agent-cursor.json");
        write(&path, "glass", "frost", None).unwrap();
        assert!(!path.exists(), "removing from no file writes none");

        std::fs::write(&path, r#"{ "design": "mine", "glass": { "bevel": 2 } }"#).unwrap();
        write(&path, "glass", "frost", Some(1.5.into())).unwrap();
        write(&path, "colour", "tint", Some("#102030".into())).unwrap();
        let read = || Settings::from_json(&std::fs::read_to_string(&path).unwrap()).unwrap();
        let settings = read();
        assert_eq!(settings.glass.frost, 1.5);
        assert_eq!(settings.glass.bevel, 2.0);
        assert_eq!(settings.colour.tint, Tint([0x10, 0x20, 0x30]));
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.contains(r#""design": "mine""#), "{text}");

        write(&path, "colour", "tint", None).unwrap();
        assert_eq!(read().colour, Colour::default());
        assert!(!std::fs::read_to_string(&path).unwrap().contains("colour"));

        std::fs::write(&path, "[1]").unwrap();
        let error = write(&path, "glass", "frost", Some(1.into())).unwrap_err();
        assert_eq!(error.kind(), std::io::ErrorKind::InvalidData);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "[1]");
        let mut names: Vec<_> = std::fs::read_dir(dir.path())
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        names.sort();
        assert_eq!(
            names,
            ["agent-cursor.json", "agent-cursor.json.lock"],
            "no temporary file left"
        );
    }

    #[test]
    fn writers_of_different_keys_keep_each_others_edits() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("agent-cursor.json");
        let names = ["frost", "bevel", "density", "haze"];
        std::thread::scope(|scope| {
            for (i, name) in names.into_iter().enumerate() {
                let path = &path;
                scope.spawn(move || {
                    for round in 0..25 {
                        let value = f64::from(u32::try_from(i * 100 + round).unwrap());
                        write(path, "glass", name, Some(value.into())).unwrap();
                    }
                });
            }
        });
        let text = std::fs::read_to_string(&path).unwrap();
        let root: serde_json::Value = serde_json::from_str(&text).unwrap();
        for (i, name) in names.into_iter().enumerate() {
            let expected = f64::from(u32::try_from(i * 100 + 24).unwrap());
            assert_eq!(root["glass"][name].as_f64(), Some(expected), "{text}");
        }
    }

    #[test]
    fn the_tint_follows_the_glass_knobs_in_the_edits() {
        let mut settings = Settings::default();
        settings.colour.tint = Tint([1, 2, 3]);
        let edits = settings.edits();
        let names: Vec<_> = edits.iter().map(|(g, n, _)| (*g, *n)).collect();
        let knobs: Vec<_> = Settings::knobs().map(|k| (k.group, k.name)).collect();
        let at = Glass::KNOBS.len();
        assert_eq!(names[at], ("colour", "tint"));
        assert_eq!(edits[at].2, "#010203");
        let mut without = names.clone();
        without.remove(at);
        assert_eq!(without, knobs);
        assert_eq!(names.len(), knobs.len() + 1);
    }

    #[test]
    fn a_write_that_changes_nothing_writes_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("agent-cursor.json");
        reset(&path).unwrap();
        assert!(!path.exists(), "resetting no file creates none");

        let mut settings = Settings::default();
        settings.visibility.size_px = 33.;
        apply(&path, &settings).unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        let stamp = std::fs::metadata(&path).unwrap().modified().unwrap();
        std::thread::sleep(std::time::Duration::from_millis(20));
        apply(&path, &settings).unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), text);
        assert_eq!(std::fs::metadata(&path).unwrap().modified().unwrap(), stamp);
    }

    #[test]
    fn a_snapshot_restores_known_keys_and_leaves_unknown_ones() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("agent-cursor.json");
        std::fs::write(&path, r#"{ "glass": { "frost": 2, "sparkle": 1 } }"#).unwrap();
        let before = snapshot(&path).unwrap();
        let mut settings = Settings::default();
        settings.visibility.size_px = 40.;
        apply(&path, &settings).unwrap();
        std::fs::write(
            &path,
            std::fs::read_to_string(&path)
                .unwrap()
                .replace("\"sparkle\": 1", "\"sparkle\": 5"),
        )
        .unwrap();
        restore(&path, &before).unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        let read = Settings::from_json(&text).unwrap();
        assert_eq!(read.glass.frost, 2.);
        assert_eq!(
            read.visibility.size_px,
            Settings::default().visibility.size_px
        );
        assert!(!text.contains("visibility"), "{text}");
        assert!(text.contains("\"sparkle\": 5"), "{text}");
        assert!(snapshot(&dir.path().join("none.json")).unwrap() == snapshot_of_defaults());
    }

    fn snapshot_of_defaults() -> Snapshot {
        Snapshot(
            Settings::default()
                .edits()
                .into_iter()
                .map(|(g, n, _)| (g, n, None))
                .collect(),
        )
    }

    #[test]
    fn a_tint_reads_and_prints_as_hex() {
        assert_eq!("#8ccaff".parse(), Ok(Tint([0x8c, 0xca, 0xff])));
        assert_eq!(Tint([0x8c, 0xca, 0xff]).to_string(), "#8ccaff");
        assert!("8cca".parse::<Tint>().is_err());
    }

    #[test]
    fn a_broken_file_is_an_error() {
        for broken in [
            "{ \"glass\": ",
            r#"{ "glass": { "frost": "a lot" } }"#,
            r#"{ "colour": { "tint": "blue" } }"#,
            r##"{ "colour": { "tint": "#12345" } }"##,
        ] {
            assert!(Settings::from_json(broken).is_err(), "{broken}");
        }
    }
}
