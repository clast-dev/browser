//! Named cursor settings: three built-in looks that cannot change, and the
//! person's own, saved in a file next to the settings file.
//!
//! A preset is only values. Using one writes them to the settings file
//! ([`crate::apply_settings`]), so the live cursor and the Settings preview
//! follow it the way they follow a hand edit. Keys this version does not
//! know stay in the presets file and in the settings file when they are
//! written again.

use std::fmt;
use std::path::Path;

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::settings::{Settings, Tint};

/// The longest preset name, in characters.
pub const MAX_NAME: usize = 40;

#[derive(Debug)]
pub enum Error {
    Empty,
    TooLong,
    Taken(String),
    Protected(String),
    Missing(String),
    Io(std::io::Error),
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Empty => write!(f, "Give the preset a name"),
            Self::TooLong => write!(f, "Names are at most {MAX_NAME} characters"),
            Self::Taken(name) => write!(f, "A preset named \"{name}\" exists"),
            Self::Protected(name) => write!(f, "\"{name}\" is built in and cannot change"),
            Self::Missing(name) => write!(f, "There is no preset \"{name}\""),
            Self::Io(error) => error.fmt(f),
        }
    }
}

impl From<std::io::Error> for Error {
    fn from(error: std::io::Error) -> Self {
        Self::Io(error)
    }
}

/// One preset as the list shows it.
#[derive(Debug, Clone, PartialEq)]
pub struct Entry {
    pub name: String,
    pub builtin: bool,
    pub settings: Settings,
}

/// The built-in looks: the default design with a few values moved.
pub fn built_ins() -> Vec<Entry> {
    fn tuned(name: &str, tint: Option<Tint>, changes: &[(&str, &str, f32)]) -> Entry {
        let mut settings = Settings::default();
        for &(group, knob, value) in changes {
            let knob = Settings::knobs()
                .find(|k| k.group == group && k.name == knob)
                .expect("a built-in changes a known knob");
            settings.set(knob, value);
        }
        if let Some(tint) = tint {
            settings.colour.tint = tint;
        }
        Entry {
            name: name.to_owned(),
            builtin: true,
            settings,
        }
    }
    vec![
        tuned(
            "Restrained",
            None,
            &[
                ("visibility", "opacity", 0.85),
                ("visibility", "size_px", 22.),
                ("visibility", "shadow", 0.1),
                ("glass", "density", 0.35),
                ("light", "specular", 0.2),
                ("motion", "idle", 0.4),
                ("motion", "ripple_strength", 0.05),
                ("motion", "ripple_size", 3.),
            ],
        ),
        tuned(
            "Higher contrast",
            Some(Tint([0x1f, 0x6f, 0xff])),
            &[
                ("colour", "colour", 0.7),
                ("glass", "density", 1.2),
                ("glass", "haze", 0.3),
                ("glass", "edge", 0.25),
                ("glass", "rim", 2.),
                ("light", "specular", 0.8),
                ("visibility", "shadow", 0.4),
            ],
        ),
        tuned(
            "Presentation",
            None,
            &[
                ("visibility", "size_px", 40.),
                ("visibility", "shadow", 0.3),
                ("motion", "ripple_size", 10.),
                ("motion", "ripple_strength", 0.3),
                ("motion", "ripple_time", 0.7),
                ("motion", "press_dip", 0.12),
                ("motion", "outline_hold", 1.5),
                ("motion", "glide_speed", 1400.),
            ],
        ),
    ]
}

/// A saved preset. Its settings stay as written, with any keys of another
/// version, until someone saves new values under it.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct Custom {
    name: String,
    #[serde(default)]
    settings: Value,
    #[serde(flatten)]
    other: Map<String, Value>,
}

impl Custom {
    fn entry(&self) -> Option<Entry> {
        let settings = Settings::from_json(&self.settings.to_string()).ok()?;
        Some(Entry {
            name: self.name.clone(),
            builtin: false,
            settings,
        })
    }
}

/// The presets file's content.
#[derive(Debug, Default, Clone, Serialize, Deserialize)]
pub struct Library {
    /// The preset last used; the settings may have moved since.
    #[serde(default)]
    active: Option<String>,
    #[serde(default)]
    presets: Vec<Custom>,
    #[serde(flatten)]
    other: Map<String, Value>,
}

fn same(a: &str, b: &str) -> bool {
    a.to_lowercase() == b.to_lowercase()
}

impl Library {
    /// Built-ins first, then the saved ones in the order saved. A saved
    /// preset this version cannot read is kept in the file, not listed.
    pub fn entries(&self) -> Vec<Entry> {
        let mut entries = built_ins();
        entries.extend(self.presets.iter().filter_map(Custom::entry));
        entries
    }

    pub fn find(&self, name: &str) -> Option<Entry> {
        self.entries().into_iter().find(|e| same(&e.name, name))
    }

    /// The preset last used, if it still exists.
    pub fn active(&self) -> Option<Entry> {
        self.find(self.active.as_deref()?)
    }

    pub fn activate(&mut self, name: &str) -> Result<(), Error> {
        let entry = self.find(name).ok_or_else(|| Error::Missing(name.into()))?;
        self.active = Some(entry.name);
        Ok(())
    }

    /// The name as it will be kept, or why it cannot be. A name equal to
    /// another's apart from case is taken, built-ins included; `renaming`
    /// is the preset whose own name is free.
    fn checked(&self, name: &str, renaming: Option<&str>) -> Result<String, Error> {
        let name = name.trim();
        if name.is_empty() {
            return Err(Error::Empty);
        }
        if name.chars().count() > MAX_NAME {
            return Err(Error::TooLong);
        }
        let free = |other: &str| renaming.is_some_and(|own| same(own, other));
        let taken = built_ins()
            .iter()
            .map(|e| e.name.as_str())
            .any(|n| same(n, name))
            || self
                .presets
                .iter()
                .any(|p| same(&p.name, name) && !free(&p.name));
        if taken {
            return Err(Error::Taken(name.to_owned()));
        }
        Ok(name.to_owned())
    }

    /// Saves `settings` under a new name and makes it the active preset.
    pub fn add(&mut self, name: &str, settings: &Settings) -> Result<String, Error> {
        let name = self.checked(name, None)?;
        self.presets.push(Custom {
            name: name.clone(),
            settings: settings.to_value(),
            other: Map::new(),
        });
        self.active = Some(name.clone());
        Ok(name)
    }

    /// Copies a preset as "`name` copy", "`name` copy 2", ... The copy is
    /// not made active.
    pub fn duplicate(&mut self, name: &str) -> Result<String, Error> {
        let entry = self.find(name).ok_or_else(|| Error::Missing(name.into()))?;
        let stem: String = entry.name.chars().take(MAX_NAME - 8).collect();
        let copy = (1..)
            .map(|n| match n {
                1 => format!("{stem} copy"),
                n => format!("{stem} copy {n}"),
            })
            .find(|candidate| self.checked(candidate, None).is_ok())
            .expect("an unused name exists");
        let source = self.presets.iter().find(|p| same(&p.name, &entry.name));
        let custom = Custom {
            name: copy.clone(),
            settings: source.map_or_else(|| entry.settings.to_value(), |p| p.settings.clone()),
            other: source.map(|p| p.other.clone()).unwrap_or_default(),
        };
        self.presets.push(custom);
        Ok(copy)
    }

    fn position(&self, name: &str) -> Result<usize, Error> {
        if built_ins().iter().any(|e| same(&e.name, name)) {
            return Err(Error::Protected(name.to_owned()));
        }
        self.presets
            .iter()
            .position(|p| same(&p.name, name))
            .ok_or_else(|| Error::Missing(name.to_owned()))
    }

    pub fn rename(&mut self, from: &str, to: &str) -> Result<String, Error> {
        let at = self.position(from)?;
        let to = self.checked(to, Some(from))?;
        let was = std::mem::replace(&mut self.presets[at].name, to.clone());
        if self.active.as_deref().is_some_and(|a| same(a, &was)) {
            self.active = Some(to.clone());
        }
        Ok(to)
    }

    /// Deletes a saved preset. When it was the active one, the settings
    /// stay as they are and no preset is active.
    pub fn delete(&mut self, name: &str) -> Result<(), Error> {
        let at = self.position(name)?;
        let gone = self.presets.remove(at);
        if self.active.as_deref().is_some_and(|a| same(a, &gone.name)) {
            self.active = None;
        }
        Ok(())
    }

    /// No preset is active, as after restoring the defaults.
    pub fn deactivate(&mut self) {
        self.active = None;
    }
}

/// Reads the presets file. A missing file is an empty library. A file that
/// is not valid is renamed to `*.corrupt-<seconds>.json`, so nothing is
/// lost, and the notice says what happened.
pub fn load(path: &Path) -> (Library, Option<String>) {
    let text = match std::fs::read_to_string(path) {
        Ok(text) => text,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return (Library::default(), None);
        }
        Err(error) => return (Library::default(), Some(format!("Presets: {error}"))),
    };
    match serde_json::from_str(&text) {
        Ok(library) => (library, None),
        Err(error) => {
            let seconds = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_secs());
            let kept = path.with_extension(format!("corrupt-{seconds}.json"));
            let moved = std::fs::rename(path, &kept).is_ok();
            let note = if moved {
                format!(
                    "The presets file could not be read ({error}). It is kept as {}.",
                    kept.file_name().unwrap_or_default().to_string_lossy()
                )
            } else {
                format!("The presets file could not be read ({error}).")
            };
            (Library::default(), Some(note))
        }
    }
}

/// Changes the presets file: reads it, runs `change` and writes the result
/// in one rename, all under a lock so two windows keep each other's edits.
pub fn update<T>(
    path: &Path,
    change: impl FnOnce(&mut Library) -> Result<T, Error>,
) -> Result<T, Error> {
    let lock = std::fs::File::create(path.with_extension("json.lock"))?;
    lock.lock()?;
    let (mut library, _) = load(path);
    let result = change(&mut library)?;
    library.other.entry("version").or_insert(1.into());
    let text = serde_json::to_string_pretty(&library)
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?
        + "\n";
    let tmp = path.with_extension(format!("json.{}.tmp", std::process::id()));
    std::fs::write(&tmp, text)
        .and_then(|()| std::fs::rename(&tmp, path))
        .inspect_err(|_| {
            let _ = std::fs::remove_file(&tmp);
        })?;
    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn loud() -> Settings {
        let mut settings = Settings::default();
        settings.visibility.size_px = 44.;
        settings.colour.tint = Tint([1, 2, 3]);
        settings
    }

    #[test]
    fn built_ins_are_distinct_and_in_range() {
        let entries = built_ins();
        assert_eq!(entries.len(), 3);
        for (i, a) in entries.iter().enumerate() {
            assert_ne!(a.settings, Settings::default(), "{}", a.name);
            for b in &entries[i + 1..] {
                assert_ne!(a.settings, b.settings);
            }
        }
    }

    #[test]
    fn a_saved_preset_round_trips_through_the_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("presets.json");
        update(&path, |lib| lib.add("Demo", &loud())).unwrap();
        let (library, notice) = load(&path);
        assert!(notice.is_none());
        let entry = library.active().unwrap();
        assert_eq!(entry.name, "Demo");
        assert_eq!(entry.settings, loud());
    }

    #[test]
    fn names_are_trimmed_and_collisions_ignore_case_and_cover_built_ins() {
        let mut library = Library::default();
        assert_eq!(library.add("  Demo ", &loud()).unwrap(), "Demo");
        assert!(matches!(library.add("demo", &loud()), Err(Error::Taken(_))));
        assert!(matches!(
            library.add("RESTRAINED", &loud()),
            Err(Error::Taken(_))
        ));
        assert!(matches!(library.add("   ", &loud()), Err(Error::Empty)));
        let long = "x".repeat(MAX_NAME + 1);
        assert!(matches!(library.add(&long, &loud()), Err(Error::TooLong)));
    }

    #[test]
    fn built_ins_cannot_be_renamed_or_deleted_but_can_be_duplicated() {
        let mut library = Library::default();
        assert!(matches!(
            library.rename("Restrained", "Quiet"),
            Err(Error::Protected(_))
        ));
        assert!(matches!(
            library.delete("Presentation"),
            Err(Error::Protected(_))
        ));
        assert_eq!(library.duplicate("Restrained").unwrap(), "Restrained copy");
        assert_eq!(
            library.duplicate("Restrained").unwrap(),
            "Restrained copy 2"
        );
        assert_eq!(
            library.find("restrained copy").unwrap().settings,
            library.find("Restrained").unwrap().settings
        );
    }

    #[test]
    fn rename_keeps_the_active_mark_and_may_change_case_only() {
        let mut library = Library::default();
        library.add("Demo", &loud()).unwrap();
        assert_eq!(library.rename("Demo", "DEMO").unwrap(), "DEMO");
        library.add("Other", &loud()).unwrap();
        assert!(matches!(
            library.rename("Other", "demo"),
            Err(Error::Taken(_))
        ));
        library.activate("DEMO").unwrap();
        library.rename("DEMO", "Talk").unwrap();
        assert_eq!(library.active().unwrap().name, "Talk");
    }

    #[test]
    fn deleting_the_active_preset_leaves_none_active() {
        let mut library = Library::default();
        library.add("Demo", &loud()).unwrap();
        library.delete("Demo").unwrap();
        assert!(library.active().is_none());
        assert!(matches!(library.delete("Demo"), Err(Error::Missing(_))));
    }

    #[test]
    fn keys_from_another_version_survive_a_rewrite() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("presets.json");
        std::fs::write(
            &path,
            r##"{ "version": 7, "future": [1],
                  "presets": [ { "name": "Old", "badge": "x",
                                 "settings": { "glass": { "frost": 2, "sparkle": 9 } } },
                               { "name": "Odd", "settings": { "colour": { "tint": "nope" } } } ] }"##,
        )
        .unwrap();
        update(&path, |lib| {
            assert_eq!(lib.find("Old").unwrap().settings.glass.frost, 2.);
            lib.add("New", &loud()).map(drop)
        })
        .unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        for kept in ["\"version\": 7", "future", "badge", "sparkle", "Odd", "New"] {
            assert!(text.contains(kept), "{kept} lost in {text}");
        }
        assert!(load(&path).0.find("Odd").is_none());
    }

    #[test]
    fn a_corrupt_file_is_set_aside_and_replaced_by_an_empty_library() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("presets.json");
        std::fs::write(&path, "{ \"presets\": [").unwrap();
        let (library, notice) = load(&path);
        assert!(library.entries().len() == 3);
        assert!(notice.unwrap().contains("corrupt"));
        assert!(!path.exists());
        let kept: Vec<_> = std::fs::read_dir(dir.path())
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .filter(|n| n.contains("corrupt"))
            .collect();
        assert_eq!(kept.len(), 1);
        update(&path, |lib| lib.add("Demo", &loud()).map(drop)).unwrap();
        assert!(load(&path).0.find("Demo").is_some());
    }

    #[test]
    fn using_a_preset_keeps_unknown_settings_and_restoring_defaults_removes_known_ones() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("agent-cursor.json");
        std::fs::write(
            &path,
            r#"{ "glass": { "frost": 3, "sparkle": 9 }, "future": { "a": 1 } }"#,
        )
        .unwrap();
        crate::settings::apply(&path, &loud()).unwrap();
        let settings = Settings::from_json(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(settings, loud());
        crate::settings::reset(&path).unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.contains("sparkle") && text.contains("future"));
        assert_eq!(Settings::from_json(&text).unwrap(), Settings::default());
        assert!(!text.contains("frost"));
    }
}
