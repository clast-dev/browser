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
    Control,
    TooManyCopies(String),
    /// The file could not be read, or set aside; it was left as it is.
    Unsafe(String),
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
            Self::Control => write!(f, "Names cannot contain line breaks or control characters"),
            Self::TooManyCopies(name) => write!(f, "\"{name}\" has too many copies"),
            Self::Unsafe(reason) => write!(f, "The presets file was left unchanged: {reason}"),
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
            assert_eq!(
                settings.get(knob),
                value,
                "{name} keeps {group}.{}",
                knob.name
            );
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
        entries.extend(self.readable().map(|(_, entry)| entry));
        entries
    }

    /// The saved presets this version can read, with their place in the
    /// file. The others take no part in names, lookups or edits; they stay
    /// in the file as they are.
    fn readable(&self) -> impl Iterator<Item = (usize, Entry)> + '_ {
        self.presets
            .iter()
            .enumerate()
            .filter_map(|(at, p)| Some((at, p.entry()?)))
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
        if name.chars().any(char::is_control) {
            return Err(Error::Control);
        }
        let free = |other: &str| renaming.is_some_and(|own| same(own, other));
        let taken = built_ins()
            .iter()
            .map(|e| e.name.as_str())
            .any(|n| same(n, name))
            || self
                .readable()
                .any(|(_, p)| same(&p.name, name) && !free(&p.name));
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

    /// Replaces a saved preset's values with `settings` and makes it the
    /// active preset.
    pub fn replace(&mut self, name: &str, settings: &Settings) -> Result<(), Error> {
        let at = self.position(name)?;
        self.presets[at].settings = settings.to_value();
        self.active = Some(self.presets[at].name.clone());
        Ok(())
    }

    /// Makes `name` the active preset when it still exists, else none.
    pub fn restore_active(&mut self, name: Option<&str>) {
        match name.and_then(|n| self.find(n)) {
            Some(entry) => self.active = Some(entry.name),
            None => self.active = None,
        }
    }

    /// Copies a preset as "`name` copy", "`name` copy 2", ... The copy is
    /// not made active.
    pub fn duplicate(&mut self, name: &str) -> Result<String, Error> {
        let entry = self.find(name).ok_or_else(|| Error::Missing(name.into()))?;
        // Room for " copy 999" keeps every candidate within MAX_NAME.
        let stem: String = entry.name.chars().take(MAX_NAME - 9).collect();
        let stem = stem.trim_end();
        let taken: Vec<String> = self.entries().into_iter().map(|e| e.name).collect();
        let copy = (1..=999)
            .map(|n| match n {
                1 => format!("{stem} copy"),
                n => format!("{stem} copy {n}"),
            })
            .find(|candidate| !taken.iter().any(|t| same(t, candidate)))
            .ok_or_else(|| Error::TooManyCopies(entry.name.clone()))?;
        self.checked(&copy, None)?;
        let source = self
            .readable()
            .find(|(_, p)| same(&p.name, &entry.name))
            .map(|(at, _)| &self.presets[at]);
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
        self.readable()
            .find(|(_, p)| same(&p.name, name))
            .map(|(at, _)| at)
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
/// is not valid JSON is renamed to `*.corrupt-<seconds>.json` (with a
/// counter when that name is taken), so nothing is lost, and the notice
/// says what happened. A file that cannot be read, or cannot be set aside,
/// is an error: it must not be replaced.
fn read(path: &Path) -> Result<(Library, Option<String>), Error> {
    let text = match std::fs::read_to_string(path) {
        Ok(text) => text,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Ok((Library::default(), None));
        }
        Err(error) => return Err(Error::Unsafe(error.to_string())),
    };
    match serde_json::from_str(&text) {
        Ok(library) => Ok((library, None)),
        Err(error) => {
            let seconds = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_secs());
            let kept = (0..100)
                .map(|n| match n {
                    0 => path.with_extension(format!("corrupt-{seconds}.json")),
                    n => path.with_extension(format!("corrupt-{seconds}-{n}.json")),
                })
                .find(|kept| !kept.exists())
                .ok_or_else(|| Error::Unsafe(format!("could not read it ({error})")))?;
            std::fs::rename(path, &kept).map_err(|moved| {
                Error::Unsafe(format!(
                    "could not read it ({error}) or set it aside ({moved})"
                ))
            })?;
            let note = format!(
                "The presets file could not be read ({error}). It is kept as {}.",
                kept.file_name().unwrap_or_default().to_string_lossy()
            );
            Ok((Library::default(), Some(note)))
        }
    }
}

/// What the Settings view shows: the library, and a notice when the file
/// was set aside or could not be read. An unreadable file shows as empty
/// here; [`update`] refuses to write over it.
pub fn load(path: &Path) -> (Library, Option<String>) {
    if !path.exists() {
        return (Library::default(), None);
    }
    locked(path, || read(path))
        .unwrap_or_else(|error| (Library::default(), Some(error.to_string())))
}

/// Runs `body` holding the presets lock, so a corrupt file is set aside by
/// one reader only and never after another window saved a new library.
fn locked<T>(path: &Path, body: impl FnOnce() -> Result<T, Error>) -> Result<T, Error> {
    let lock = std::fs::File::create(path.with_extension("json.lock"))?;
    lock.lock()?;
    body()
}

/// Changes the presets file: reads it, runs `change` and writes the result
/// in one rename, all under a lock so two windows keep each other's edits.
/// Returns the change's result and a notice when a corrupt file was set
/// aside on the way. A file that cannot be read or set aside is an error
/// and stays as it is.
pub fn update<T>(
    path: &Path,
    change: impl FnOnce(&mut Library) -> Result<T, Error>,
) -> Result<(T, Option<String>), Error> {
    locked(path, || {
        let (mut library, notice) = read(path)?;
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
        Ok((result, notice))
    })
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
    fn built_ins_differ_from_the_defaults_and_each_other() {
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
    fn an_unreadable_file_is_never_written_over() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("presets.json");
        std::fs::create_dir(&path).unwrap();
        assert!(matches!(
            update(&path, |lib| lib.add("Demo", &loud()).map(drop)),
            Err(Error::Unsafe(_))
        ));
        assert!(path.is_dir());
        std::fs::remove_dir(&path).unwrap();
        std::fs::write(&path, [0xff, 0xfe, b'x']).unwrap();
        assert!(update(&path, |lib| lib.add("Demo", &loud()).map(drop)).is_err());
        assert_eq!(std::fs::read(&path).unwrap(), [0xff, 0xfe, b'x']);
    }

    #[cfg(unix)]
    #[test]
    fn a_corrupt_file_that_cannot_be_set_aside_is_left_alone() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let sub = dir.path().join("state");
        std::fs::create_dir(&sub).unwrap();
        let path = sub.join("presets.json");
        std::fs::write(&path, "{ broken").unwrap();
        // The lock file must exist first; then the directory stops renames.
        let lock = sub.join("presets.json.lock");
        std::fs::write(&lock, "").unwrap();
        std::fs::set_permissions(&sub, std::fs::Permissions::from_mode(0o500)).unwrap();
        let result = update(&path, |lib| lib.add("Demo", &loud()).map(drop));
        std::fs::set_permissions(&sub, std::fs::Permissions::from_mode(0o700)).unwrap();
        if std::fs::write(sub.join("probe"), "").is_ok() {
            // Running with rights that ignore directory modes (root).
            return;
        }
        assert!(result.is_err());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "{ broken");
    }

    #[test]
    fn two_corrupt_files_in_one_second_are_both_kept_and_update_reports_it() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("presets.json");
        let mut notices = Vec::new();
        for text in ["{ one", "{ two"] {
            std::fs::write(&path, text).unwrap();
            let ((), notice) = update(&path, |_| Ok(())).unwrap();
            notices.extend(notice);
        }
        assert_eq!(notices.len(), 2);
        let mut kept: Vec<String> = std::fs::read_dir(dir.path())
            .unwrap()
            .map(|e| std::fs::read_to_string(e.unwrap().path()).unwrap_or_default())
            .filter(|text| text.starts_with("{ "))
            .collect();
        kept.sort();
        assert_eq!(kept, ["{ one", "{ two"]);
    }

    #[test]
    fn names_with_control_characters_are_rejected() {
        let mut library = Library::default();
        for bad in ["a\nb", "a\tb", "a\u{7}b"] {
            assert!(
                matches!(library.add(bad, &loud()), Err(Error::Control)),
                "{bad:?}"
            );
        }
        assert_eq!(library.add("a\n", &loud()).unwrap(), "a");
    }

    #[test]
    fn copies_of_a_long_name_fit_and_stop_at_a_limit() {
        let mut library = Library::default();
        let long = "x".repeat(MAX_NAME);
        library.add(&long, &loud()).unwrap();
        for _ in 0..12 {
            let copy = library.duplicate(&long).unwrap();
            assert!(copy.chars().count() <= MAX_NAME, "{copy}");
        }
        // Names up to the 999th copy taken: the next duplicate says so.
        let stem = "x".repeat(MAX_NAME - 9);
        for n in 13..=999 {
            library.presets.push(Custom {
                name: format!("{stem} copy {n}"),
                settings: loud().to_value(),
                other: Map::new(),
            });
        }
        assert!(matches!(
            library.duplicate(&long),
            Err(Error::TooManyCopies(_))
        ));
    }

    #[test]
    fn an_unreadable_saved_preset_takes_no_name_and_survives_edits() {
        let mut library: Library = serde_json::from_str(
            r#"{ "presets": [ { "name": "Odd", "settings": { "colour": { "tint": "nope" } } } ] }"#,
        )
        .unwrap();
        assert!(library.find("Odd").is_none());
        assert_eq!(library.add("odd", &loud()).unwrap(), "odd");
        library.rename("odd", "Even").unwrap();
        library.delete("Even").unwrap();
        let text = serde_json::to_string(&library).unwrap();
        assert!(text.contains("Odd") && text.contains("nope"), "{text}");
    }

    #[test]
    fn replace_changes_values_of_a_saved_preset_only() {
        let mut library = Library::default();
        library.add("Demo", &Settings::default()).unwrap();
        library.replace("Demo", &loud()).unwrap();
        assert_eq!(library.find("Demo").unwrap().settings, loud());
        assert!(matches!(
            library.replace("Restrained", &loud()),
            Err(Error::Protected(_))
        ));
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
