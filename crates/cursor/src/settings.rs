//! Every knob of the cursor's look and motion. The JSON shape is the design
//! lab's "Copy settings" output, so its output pastes straight into the
//! settings file (`docs/agent-cursor.md`); the defaults are the approved
//! "merge5" design.

use std::path::PathBuf;
use std::time::SystemTime;

use serde::{Deserialize, Deserializer};

/// The glass tint, `"#rrggbb"` in JSON.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Tint(pub [u8; 3]);

impl<'de> Deserialize<'de> for Tint {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let text = String::deserialize(deserializer)?;
        let hex = text.strip_prefix('#').unwrap_or(&text);
        let digits = hex.len() == 6 && hex.bytes().all(|b| b.is_ascii_hexdigit());
        match u32::from_str_radix(hex, 16) {
            Ok(n) if digits => Ok(Self([(n >> 16) as u8, (n >> 8) as u8, n as u8])),
            _ => Err(serde::de::Error::custom(format!(
                "tint {text:?} is not #rrggbb"
            ))),
        }
    }
}

/// Declares one settings group: each number with its default and the range
/// it is clamped to (the lab's slider range). A bracketed field is kept as
/// read. Missing keys take the default; unknown keys are ignored.
macro_rules! group {
    (
        $(#[$meta:meta])*
        $Group:ident {
            $([$other:ident: $Other:ty = $other_default:expr],)?
            $($(#[$doc:meta])* $field:ident = $default:literal in $min:literal..=$max:literal,)*
        }
    ) => {
        $(#[$meta])*
        #[derive(Debug, Clone, Copy, PartialEq, Deserialize)]
        #[serde(default)]
        pub struct $Group {
            $(pub $other: $Other,)?
            $($(#[$doc])* pub $field: f32,)*
        }

        impl Default for $Group {
            fn default() -> Self {
                Self { $($other: $other_default,)? $($field: $default,)* }
            }
        }

        impl $Group {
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
    Glass {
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
    Colour {
        [tint: Tint = Tint([0x8c, 0xca, 0xff])],
        /// Tint strength: 0 is neutral smoke, 1 the full tint.
        colour = 0.38 in 0.0..=1.0,
        /// Saturation of the page seen through the glass.
        saturation = 1.05 in 0.0..=2.0,
    }
}

group! {
    Light {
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
    Visibility {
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
    Motion {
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
