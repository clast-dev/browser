//! The settings view's model: its sections and the rows each shows, over
//! `settings.toml` and `agent-cursor.json` in the service's state directory.
//! The files stay the source of truth: every read goes to them, and every
//! write goes through the same checks as `clast-browser config set`.

use std::path::{Path, PathBuf};

use clast_browser_cursor::presets::{self, Library};
use clast_browser_cursor::{
    Knob, Settings as CursorSettings, Snapshot, Tint, apply_settings, reset_settings,
    restore_settings, snapshot_settings, write_settings,
};
use clast_browser_sdk::settings::{self, Key, Setting, Source};

use crate::{AGENT_CURSOR_FILE, AGENT_CURSOR_PRESETS_FILE};

pub(crate) const LOGIN_LABEL: &str = "Start at login";
pub(crate) const LOGIN_HINT: &str = "Choose what starts when you log in";
pub(crate) const SIZE_LABEL: &str = "Interface size";
pub(crate) const SIZE_HINT: &str = "⌃⌘+ larger · ⌃⌘− smaller · ⌃⌘0 reset";
pub(crate) const AGENT_APPS_LABEL: &str = "Agent apps";
pub(crate) const AGENT_APPS_HINT: &str =
    "Connect Claude Code, Codex or Antigravity to this browser";
pub(crate) const TINT_LABEL: &str = "Tint";
pub(crate) const TINT_HINT: &str = "Hex colour, e.g. #8ccaff. Clear to reset.";

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Section {
    #[default]
    Tabs,
    Appearance,
    Sessions,
    Agents,
    Journal,
    NewTab,
    Search,
    Service,
    AgentCursor,
    Profile,
    Passwords,
    Import,
    Updates,
}

impl Section {
    pub const ALL: [Section; 13] = [
        Section::Tabs,
        Section::Appearance,
        Section::Sessions,
        Section::Agents,
        Section::Journal,
        Section::NewTab,
        Section::Search,
        Section::Service,
        Section::AgentCursor,
        Section::Profile,
        Section::Passwords,
        Section::Import,
        Section::Updates,
    ];

    pub fn label(self) -> &'static str {
        match self {
            Section::Tabs => "Tabs",
            Section::Appearance => "Appearance",
            Section::Sessions => "Sessions",
            Section::Agents => "Agents",
            Section::Journal => "Journal",
            Section::NewTab => "New tab",
            Section::Search => "Search",
            Section::Service => "Service",
            Section::AgentCursor => "Agent cursor",
            Section::Profile => "Profile",
            Section::Passwords => "Passwords",
            Section::Import => "Import",
            Section::Updates => "Updates",
        }
    }

    pub fn description(self) -> &'static str {
        match self {
            Section::Tabs => "Choose engines for new tabs and workspaces, and manage idle tabs.",
            Section::Appearance => "How the browser's own controls look. Pages keep their size.",
            Section::Sessions => {
                "How long an agent session lives once no agent is connected, and the limits for new ones."
            }
            Section::Agents => "How agents join this window and how their actions show.",
            Section::Journal => "What the browser records of agent actions, and for how long.",
            Section::NewTab => "The local dev servers a new tab lists.",
            Section::Search => "Where the address bar sends text that is not an address.",
            Section::Service => {
                "What starts when you log in, and when the service stops on its own."
            }
            Section::AgentCursor => {
                "The glass cursor shown while an agent points. Changes apply to the next cursor."
            }
            Section::Profile => profile_description(true),
            Section::Passwords => {
                "Logins the browser saved for sites, kept in your macOS Keychain. Showing a password asks macOS to confirm it's you."
            }
            Section::Import => "Bring cookies and saved passwords from another browser.",
            Section::Updates => "Whether a newer build of this browser's channel is out.",
        }
    }

    /// The `settings.toml` keys it shows; none for the agent cursor.
    pub fn keys(self) -> &'static [Key] {
        match self {
            Section::Tabs => &[
                Key::PersonalEngine,
                Key::AgentEngine,
                Key::FreezeAfter,
                Key::UnloadIdleAfter,
                Key::EngineSleepAfter,
                Key::MaxLoaded,
            ],
            Section::Sessions => &[
                Key::SettleAfter,
                Key::KeepSettled,
                Key::MaxSessions,
                Key::MaxMemory,
            ],
            Section::Agents => &[
                Key::UpdateAgents,
                Key::AutoAllowJoin,
                Key::AgentOpen,
                Key::CursorRefActions,
                Key::WatchFps,
                Key::DriveFps,
            ],
            Section::Journal => &[
                Key::JournalRecord,
                Key::JournalRetention,
                Key::JournalMaxSize,
                Key::JournalFullUrls,
            ],
            Section::NewTab => &[Key::ScanPorts, Key::PortRange],
            Section::Search => &[Key::SearchEngine],
            Section::Service => &[Key::ServiceExitIdleAfter],
            Section::Appearance
            | Section::AgentCursor
            | Section::Profile
            | Section::Passwords
            | Section::Import
            | Section::Updates => &[],
        }
    }
}

#[cfg(any(target_os = "macos", test))]
pub(crate) fn import_summary(
    imported: usize,
    // Saved logins an import left as they were.
    kept: Option<usize>,
    skipped: &[clast_browser_import::Skipped],
    // Skips found after reading: (count, reason).
    dropped: &[(usize, &str)],
) -> String {
    use clast_browser_import::SkipReason;

    let reasons = [
        (SkipReason::Partitioned, "partitioned"),
        (SkipReason::UnsupportedEncryption, "unsupported encryption"),
        (SkipReason::Undecryptable, "could not decrypt"),
        (SkipReason::NeverSaved, "never saved"),
    ];
    let mut counts: Vec<_> = reasons
        .into_iter()
        .filter_map(|(reason, label)| {
            let count = skipped.iter().filter(|item| item.reason == reason).count();
            (count > 0).then(|| format!("{count} {label}"))
        })
        .collect();
    for &(count, label) in dropped {
        if count > 0 {
            counts.push(format!("{count} {label}"));
        }
    }
    let total = skipped.len() + dropped.iter().map(|(count, _)| count).sum::<usize>();
    let mut summary = format!("Imported {imported}. ");
    if let Some(kept) = kept {
        summary.push_str(&format!("Kept {kept}. "));
    }
    summary.push_str(&format!("Skipped {total}"));
    if !counts.is_empty() {
        summary.push_str(&format!(" ({})", counts.join(", ")));
    }
    summary.push('.');
    summary
}

#[cfg(test)]
#[test]
fn cookie_import_counts_each_skip_reason_without_showing_cookie_names() {
    use clast_browser_import::{SkipReason, Skipped};

    let skipped = [
        SkipReason::Partitioned,
        SkipReason::UnsupportedEncryption,
        SkipReason::Partitioned,
        SkipReason::Undecryptable,
    ]
    .map(|reason| Skipped {
        item: "fixture cookie".into(),
        reason,
    });
    assert_eq!(
        import_summary(
            4,
            None,
            &skipped,
            &[
                (2, "expired"),
                (0, "duplicate"),
                (1, "WebKit could not keep")
            ]
        ),
        "Imported 4. Skipped 7 (2 partitioned, 1 unsupported encryption, 1 could not decrypt, 2 expired, 1 WebKit could not keep)."
    );
    assert_eq!(import_summary(0, None, &[], &[]), "Imported 0. Skipped 0.");
    assert_eq!(
        import_summary(
            2,
            Some(1),
            &skipped[3..],
            &[(1, "not a website"), (0, "duplicate")]
        ),
        "Imported 2. Kept 1. Skipped 2 (1 could not decrypt, 1 not a website)."
    );
}

/// What the Profile section says: your windows share one profile on macOS 14
/// and later, which has the persistent stores it keeps it in.
pub fn profile_description(available: bool) -> &'static str {
    if available {
        "Your windows share one browser profile: a sign-in in one window holds in the others."
    } else {
        "Profile features need macOS 14 or later, so each window starts signed out."
    }
}

pub fn key_label(key: Key) -> &'static str {
    match key {
        Key::FreezeAfter => "Freeze idle tabs after",
        Key::UnloadIdleAfter => "Sleep idle tabs after",
        Key::EngineSleepAfter => "Let the browser sleep after",
        Key::MaxLoaded => "Most loaded tabs",
        Key::SettleAfter => "Settle unattended sessions after",
        Key::KeepSettled => "End settled sessions after",
        Key::MaxSessions => "Most sessions at once",
        Key::MaxMemory => "Start no session above this memory",
        Key::AutoAllowJoin => "Let agents join without asking",
        Key::UpdateAgents => "Update connected agents with the app",
        Key::AgentOpen => "When an agent opens a visible tab",
        Key::PersonalEngine => "Personal tab engine",
        Key::AgentEngine => "New agent workspace engine",
        Key::CursorRefActions => "Show the cursor for clicks, typing and fills",
        Key::WatchFps => "Frames a second for a watched tab",
        Key::DriveFps => "Frames a second for a tab you drive",
        Key::JournalRecord => "Record agent actions",
        Key::JournalRetention => "Keep records for",
        Key::JournalMaxSize => "Largest journal size",
        Key::JournalFullUrls => "Record full URLs",
        Key::ScanPorts => "List local dev servers",
        Key::PortRange => "Ports to scan",
        Key::ServiceExitIdleAfter => "Stop the service when unused after",
        Key::SearchEngine => "Search engine",
        Key::SearchSuggest => "Show search suggestions",
        Key::HistoryRecordAgents => "Record agent browsing in history",
        Key::HistoryRetention => "Keep history for",
    }
}

pub fn key_hint(key: Key) -> &'static str {
    match key {
        Key::FreezeAfter
        | Key::UnloadIdleAfter
        | Key::EngineSleepAfter
        | Key::SettleAfter
        | Key::ServiceExitIdleAfter
        | Key::HistoryRetention => "500ms, 90s, 10m, 24h or off",
        Key::KeepSettled => "From 1h to 30d",
        Key::JournalRetention => "At least 1m, like 7d",
        Key::JournalMaxSize => "Bytes, KiB, MiB or GiB",
        Key::MaxLoaded | Key::MaxSessions => "A whole number, or off",
        // WebKit runs in the app, which the limit does not count.
        Key::MaxMemory if cfg!(target_os = "macos") => "Like 4GiB, or off. WebKit is not counted",
        Key::MaxMemory => "Like 4GiB, or off",
        Key::WatchFps => "From 1 to 30",
        Key::DriveFps => "From 1 to 60",
        Key::AgentOpen => "show_inactive, notify or none",
        Key::PersonalEngine => "Automatic uses WebKit. Chromium has a separate profile.",
        Key::AgentEngine => "Flags and environment override this. Firefox requires Linux.",
        Key::UpdateAgents => "Agents an older build connected",
        Key::AutoAllowJoin => "Also into your signed-in windows. Agents already in stay",
        Key::CursorRefActions
        | Key::JournalFullUrls
        | Key::ScanPorts
        | Key::SearchSuggest
        | Key::HistoryRecordAgents => "on or off",
        Key::JournalRecord => "all or off",
        Key::PortRange => "Ports and ranges, like 8080 or 3000-3999",
        Key::SearchEngine => "Searches address bar text that is not an address",
    }
}

/// How the engine rows name a value of theirs.
pub(crate) fn engine_label(value: &str) -> &'static str {
    match value {
        "webkit" => "WebKit",
        "chromium" => "Chromium",
        "firefox" => "Firefox",
        _ => "Automatic",
    }
}

/// The values a switch writes, on then off; `None` for a text field.
pub fn switch_values(key: Key) -> Option<(&'static str, &'static str)> {
    match key {
        Key::AutoAllowJoin
        | Key::UpdateAgents
        | Key::CursorRefActions
        | Key::JournalFullUrls
        | Key::ScanPorts
        | Key::SearchSuggest
        | Key::HistoryRecordAgents => Some(("on", "off")),
        Key::JournalRecord => Some(("all", "off")),
        _ => None,
    }
}

/// Whether the running service picks a file change up without a restart.
/// The service reads `settings.toml` at start; the hosted view reads
/// `view.cursor_ref_actions` for each ref action, the service
/// `view.watch_fps` and `view.drive_fps` for each watch and
/// `sessions.auto_allow_join` for each join, and the shell
/// `search.engine` for each search, `view.agent_open` for each agent and
/// `sessions.update_agents` at each start.
pub fn applies_live(key: Key) -> bool {
    matches!(
        key,
        Key::CursorRefActions
            | Key::WatchFps
            | Key::DriveFps
            | Key::AgentOpen
            | Key::UpdateAgents
            | Key::AutoAllowJoin
            | Key::SearchEngine
            | Key::PersonalEngine
            | Key::AgentEngine
    )
}

/// When a saved value counts, as its row says.
pub(crate) fn applies(key: Key) -> &'static str {
    match key {
        // A tab that is watched already keeps its rate.
        Key::WatchFps | Key::DriveFps => "applies to the next watch",
        Key::UpdateAgents => "applies at the next app start",
        _ if applies_live(key) => "applies at once",
        _ => "needs a restart",
    }
}

/// What the card with the rows of `keys` says about their file.
pub(crate) fn saved_note(state_dir: &Path, keys: &[Key]) -> String {
    let file = settings::path(state_dir);
    let note = format!(
        "Saved in {}, the file clast-browser config edits.",
        file.display()
    );
    if keys.iter().all(|&key| applies_live(key)) {
        return note;
    }
    format!("{note} The browser service reads it when it starts.")
}

/// A `settings.toml` key as the view shows it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ServiceRow {
    pub key: Key,
    /// The file's value, else the default.
    pub value: String,
    /// What the running service uses instead, and why.
    pub pending: Option<String>,
}

/// A row for every key, in [`Key::ALL`]'s order. `running` is the
/// service's effective settings, when it answered.
pub fn service_rows(
    state_dir: &Path,
    running: Option<&[Setting]>,
) -> Result<Vec<ServiceRow>, String> {
    let file = settings::File::read(state_dir).map_err(|e| e.to_string())?;
    let shown = settings::from_file(&file);
    Ok(Key::ALL
        .iter()
        .map(|&key| {
            let value = shown
                .iter()
                .find(|s| s.key == key.name())
                .map_or(key.default_text(), |s| s.value.as_str())
                .to_owned();
            let live = running.and_then(|all| all.iter().find(|s| s.key == key.name()));
            let pending = live.and_then(|live| match live.source {
                Source::Flag => Some(format!(
                    "{} {} overrides this",
                    key.flag().unwrap_or(key.name()),
                    live.value
                )),
                Source::Env => Some(format!(
                    "{}={} overrides this",
                    key.env().unwrap_or(key.name()),
                    live.value
                )),
                _ if live.value != value && !applies_live(key) => Some(format!(
                    "Applies when the service restarts; it uses {} now",
                    live.value
                )),
                _ => None,
            });
            ServiceRow {
                key,
                value,
                pending,
            }
        })
        .collect())
}

/// Writes `key = text` to `settings.toml`, as `clast-browser config set`
/// does. The error is that command's message, and the file then stays as
/// it was.
pub fn set_service(state_dir: &Path, key: Key, text: &str) -> Result<(), String> {
    settings::set(state_dir, key.name(), text.trim()).map_err(|e| e.to_string())
}

/// The ports and ranges `newtab.port_range` lists, as they were written.
pub fn port_items(value: &str) -> Vec<&str> {
    value.split(',').map(str::trim).collect()
}

fn ports(state_dir: &Path) -> Result<String, String> {
    let file = settings::File::read(state_dir).map_err(|e| e.to_string())?;
    let value = file.get(Key::PortRange);
    Ok(value.unwrap_or(Key::PortRange.default_text()).to_owned())
}

/// Adds a port or a range, or several, to the list, without those it has.
/// One inside a listed range is added: removing that range then narrows
/// the scan to it.
pub fn add_ports(state_dir: &Path, text: &str) -> Result<(), String> {
    let text = text.trim();
    settings::parse_ports(text)
        .map_err(|_| "Enter a port from 1 to 65535 or a range, like 8080 or 3000-3999")?;
    let value = ports(state_dir)?;
    let mut items = port_items(&value);
    let before = items.len();
    for item in port_items(text) {
        // `80` and `80-80` are one entry.
        let same = |listed: &&str| settings::parse_ports(listed) == settings::parse_ports(item);
        if !items.iter().any(same) {
            items.push(item);
        }
    }
    if items.len() == before {
        return Err(format!("{text} is already in the list"));
    }
    set_service(state_dir, Key::PortRange, &items.join(", "))
}

/// Takes one item, as [`port_items`] gives it, off the list. The last one
/// stays: the list is never empty, and the scan has its own switch.
pub fn remove_ports(state_dir: &Path, item: &str) -> Result<(), String> {
    let value = ports(state_dir)?;
    let mut items = port_items(&value);
    if let Some(at) = items.iter().position(|listed| *listed == item)
        && items.len() > 1
    {
        items.remove(at);
        set_service(state_dir, Key::PortRange, &items.join(", "))?;
    }
    Ok(())
}

pub fn cursor_path(state_dir: &Path) -> PathBuf {
    state_dir.join(AGENT_CURSOR_FILE)
}

/// The cursor's settings as the file gives them; a missing file means the
/// defaults, a broken one is an error naming it.
pub fn cursor_settings(state_dir: &Path) -> Result<CursorSettings, String> {
    let path = cursor_path(state_dir);
    match std::fs::read_to_string(&path) {
        Ok(json) => {
            CursorSettings::from_json(&json).map_err(|e| format!("{}: {e}", path.display()))
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(CursorSettings::default()),
        Err(e) => Err(format!("{}: {e}", path.display())),
    }
}

/// Sets one knob, to three decimals as the design lab writes them; `None`
/// returns it to its default.
pub fn set_knob(state_dir: &Path, knob: &Knob, value: Option<f32>) -> Result<(), String> {
    let value = value.map(|v| (f64::from(v.clamp(knob.min, knob.max)) * 1000.).round() / 1000.);
    write_settings(
        &cursor_path(state_dir),
        knob.group,
        knob.name,
        value.map(Into::into),
    )
    .map_err(|e| e.to_string())
}

/// Sets the glass tint from `#rrggbb`; an empty text returns the default.
pub fn set_tint(state_dir: &Path, text: &str) -> Result<(), String> {
    let text = text.trim();
    let tint = (!text.is_empty())
        .then(|| text.parse::<Tint>())
        .transpose()?;
    write_settings(
        &cursor_path(state_dir),
        "colour",
        "tint",
        tint.map(|t| t.to_string().into()),
    )
    .map_err(|e| e.to_string())
}

pub fn presets_path(state_dir: &Path) -> PathBuf {
    state_dir.join(AGENT_CURSOR_PRESETS_FILE)
}

/// The saved presets, and a notice when the file had to be set aside.
pub fn cursor_presets(state_dir: &Path) -> (Library, Option<String>) {
    presets::load(&presets_path(state_dir))
}

/// Runs `change` on the presets file. The notice says a corrupt file was
/// set aside on the way.
fn change_presets(
    state_dir: &Path,
    change: impl FnOnce(&mut Library) -> Result<(), presets::Error>,
) -> Result<Option<String>, String> {
    presets::update(&presets_path(state_dir), change)
        .map(|((), notice)| notice)
        .map_err(|e| e.to_string())
}

/// Makes the preset the cursor's settings: its values go to
/// `agent-cursor.json`, other keys there stay.
pub fn use_preset(state_dir: &Path, name: &str) -> Result<Option<String>, String> {
    change_presets(state_dir, |library| {
        let entry = library
            .find(name)
            .ok_or_else(|| presets::Error::Missing(name.to_owned()))?;
        apply_settings(&cursor_path(state_dir), &entry.settings)?;
        library.activate(&entry.name)
    })
}

/// Saves the cursor's current settings under a new name.
pub fn save_preset(state_dir: &Path, name: &str) -> Result<Option<String>, String> {
    let current = cursor_settings(state_dir)?;
    change_presets(state_dir, |library| library.add(name, &current).map(drop))
}

/// Saves the cursor's current settings over a saved preset.
pub fn update_preset(state_dir: &Path, name: &str) -> Result<Option<String>, String> {
    let current = cursor_settings(state_dir)?;
    change_presets(state_dir, |library| library.replace(name, &current))
}

pub fn duplicate_preset(state_dir: &Path, name: &str) -> Result<Option<String>, String> {
    change_presets(state_dir, |library| library.duplicate(name).map(drop))
}

pub fn rename_preset(state_dir: &Path, from: &str, to: &str) -> Result<Option<String>, String> {
    change_presets(state_dir, |library| library.rename(from, to).map(drop))
}

pub fn delete_preset(state_dir: &Path, name: &str) -> Result<Option<String>, String> {
    change_presets(state_dir, |library| library.delete(name))
}

/// Brings every default back; saved presets stay.
pub fn restore_cursor_defaults(state_dir: &Path) -> Result<Option<String>, String> {
    change_presets(state_dir, |library| {
        reset_settings(&cursor_path(state_dir))?;
        library.deactivate();
        Ok(())
    })
}

/// The cursor's values and active preset from before a preset was used or
/// the defaults came back, so one step can be undone.
#[derive(Debug, Clone, PartialEq)]
pub struct Undo {
    values: Snapshot,
    active: Option<String>,
}

/// What to keep before a change that replaces the cursor's values. `None`
/// when the file cannot be read; that change then reports its own error.
pub fn undo_point(state_dir: &Path, library: &Library) -> Option<Undo> {
    Some(Undo {
        values: snapshot_settings(&cursor_path(state_dir)).ok()?,
        active: library.active().map(|e| e.name),
    })
}

/// Puts back the values and active preset of the undo point; keys the
/// settings file has beyond the cursor's own stay as they are.
pub fn undo_cursor(state_dir: &Path, undo: &Undo) -> Result<Option<String>, String> {
    change_presets(state_dir, |library| {
        restore_settings(&cursor_path(state_dir), &undo.values)?;
        library.restore_active(undo.active.as_deref());
        Ok(())
    })
}

/// The cursor groups in the file's order, with their headings.
pub const CURSOR_GROUPS: [(&str, &str); 5] = [
    ("glass", "Glass"),
    ("colour", "Colour"),
    ("light", "Light"),
    ("visibility", "Visibility"),
    ("motion", "Motion"),
];

/// `spec_width` → `Spec width`.
pub fn knob_label(knob: &Knob) -> String {
    let name = knob.name.strip_suffix("_px").unwrap_or(knob.name);
    let mut label = name.replace('_', " ");
    if let Some(first) = label.get_mut(..1) {
        first.make_ascii_uppercase();
    }
    label
}

#[cfg(test)]
mod tests {
    use super::*;

    fn running(key: Key, value: &str, source: Source) -> Setting {
        Setting {
            key: key.name().into(),
            value: value.into(),
            source,
        }
    }

    #[test]
    fn two_presets_survive_a_restart_and_switch_the_cursor_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = cursor_path(dir.path());
        std::fs::write(&path, r#"{ "future": { "kept": 1 } }"#).unwrap();
        set_knob(
            dir.path(),
            CursorSettings::knobs()
                .find(|k| k.name == "size_px")
                .unwrap(),
            Some(40.),
        )
        .unwrap();
        save_preset(dir.path(), "Big").unwrap();
        use_preset(dir.path(), "Restrained").unwrap();
        save_preset(dir.path(), "Small").unwrap();
        // A restart reads the same files.
        let (library, notice) = cursor_presets(dir.path());
        assert!(notice.is_none());
        assert_eq!(library.active().unwrap().name, "Small");
        use_preset(dir.path(), "big").unwrap();
        assert_eq!(cursor_settings(dir.path()).unwrap().visibility.size_px, 40.);
        assert!(std::fs::read_to_string(&path).unwrap().contains("future"));
        assert!(save_preset(dir.path(), "SMALL").is_err());
        delete_preset(dir.path(), "Big").unwrap();
        assert_eq!(cursor_settings(dir.path()).unwrap().visibility.size_px, 40.);
        assert!(cursor_presets(dir.path()).0.active().is_none());
        restore_cursor_defaults(dir.path()).unwrap();
        assert_eq!(
            cursor_settings(dir.path()).unwrap(),
            CursorSettings::default()
        );
    }

    #[test]
    fn update_and_undo_put_values_and_the_active_preset_back() {
        let dir = tempfile::tempdir().unwrap();
        let size = |dir: &Path| cursor_settings(dir).unwrap().visibility.size_px;
        let knob = CursorSettings::knobs()
            .find(|k| k.name == "size_px")
            .unwrap();
        std::fs::write(cursor_path(dir.path()), r#"{ "future": { "kept": 1 } }"#).unwrap();
        set_knob(dir.path(), knob, Some(30.)).unwrap();
        save_preset(dir.path(), "Mine").unwrap();
        set_knob(dir.path(), knob, Some(31.)).unwrap();
        update_preset(dir.path(), "Mine").unwrap();
        assert_eq!(
            cursor_presets(dir.path())
                .0
                .find("Mine")
                .unwrap()
                .settings
                .visibility
                .size_px,
            31.
        );
        assert!(update_preset(dir.path(), "Restrained").is_err());

        set_knob(dir.path(), knob, Some(35.)).unwrap();
        let point = undo_point(dir.path(), &cursor_presets(dir.path()).0).unwrap();
        use_preset(dir.path(), "Presentation").unwrap();
        assert_eq!(size(dir.path()), 40.);
        undo_cursor(dir.path(), &point).unwrap();
        assert_eq!(size(dir.path()), 35.);
        assert_eq!(cursor_presets(dir.path()).0.active().unwrap().name, "Mine");

        let point = undo_point(dir.path(), &cursor_presets(dir.path()).0).unwrap();
        restore_cursor_defaults(dir.path()).unwrap();
        assert!(cursor_presets(dir.path()).0.active().is_none());
        undo_cursor(dir.path(), &point).unwrap();
        assert_eq!(size(dir.path()), 35.);
        assert_eq!(cursor_presets(dir.path()).0.active().unwrap().name, "Mine");
        let text = std::fs::read_to_string(cursor_path(dir.path())).unwrap();
        assert!(text.contains("future"), "{text}");
    }

    #[test]
    fn the_profile_section_says_why_it_is_unavailable_before_macos_14() {
        let before = profile_description(false);
        assert!(before.contains("macOS 14"), "{before}");
        assert!(!before.contains('\n'), "one line");
        assert_ne!(before, profile_description(true));
        assert!(Section::Profile.keys().is_empty());
    }

    #[test]
    fn every_service_key_has_one_section() {
        let mut shown: Vec<_> = Section::ALL.iter().flat_map(|s| s.keys()).collect();
        // Their rows come with address-bar suggestions and the history view.
        shown.extend(&[
            Key::SearchSuggest,
            Key::HistoryRecordAgents,
            Key::HistoryRetention,
        ]);
        shown.sort_by_key(|k| k.name());
        let mut all: Vec<_> = Key::ALL.iter().collect();
        all.sort_by_key(|k| k.name());
        assert_eq!(shown, all);
    }

    #[test]
    fn ports_are_added_to_and_removed_from_the_list() {
        let dir = tempfile::tempdir().unwrap();
        let state = dir.path();
        let listed = || {
            let file = settings::File::read(state).unwrap();
            file.get(Key::PortRange).map(str::to_owned)
        };
        // The first change keeps the default it adds to.
        add_ports(state, " 80 ").unwrap();
        assert_eq!(listed().as_deref(), Some("3000-9999, 80"));
        add_ports(state, "9000-10000,443").unwrap();
        assert_eq!(listed().as_deref(), Some("3000-9999, 80, 9000-10000, 443"));

        for (text, why) in [
            ("80", "already in the list"),
            ("80-80, 3000-9999", "already in the list"),
            ("70000", "Enter a port"),
            ("web", "Enter a port"),
        ] {
            let error = add_ports(state, text).unwrap_err();
            assert!(error.contains(why), "{text}: {error}");
        }
        for item in ["3000-9999", "9000-10000", "5173", "80"] {
            remove_ports(state, item).unwrap();
        }
        assert_eq!(listed().as_deref(), Some("443"));
        remove_ports(state, "443").unwrap();
        assert_eq!(listed().as_deref(), Some("443"), "never empty");
    }

    /// The default's only entry cannot be removed, so narrowing it starts
    /// with the narrower one.
    #[test]
    fn the_default_ports_can_be_narrowed() {
        let dir = tempfile::tempdir().unwrap();
        let state = dir.path();
        add_ports(state, "3000-3999, 5173, 3000-3999").unwrap();
        remove_ports(state, "3000-9999").unwrap();
        assert_eq!(ports(state).unwrap(), "3000-3999, 5173");
    }

    #[test]
    fn a_switch_writes_only_values_its_key_accepts() {
        for key in Key::ALL {
            if let Some((on, off)) = switch_values(key) {
                assert!(key.parse(on).is_ok() && key.parse(off).is_ok(), "{key:?}");
                assert!(
                    [on, off].contains(&key.default_text()),
                    "{key:?} defaults to a value its switch can show"
                );
            }
        }
        let live: Vec<_> = Key::ALL.into_iter().filter(|&k| applies_live(k)).collect();
        assert_eq!(
            live,
            [
                Key::AgentOpen,
                Key::PersonalEngine,
                Key::AgentEngine,
                Key::CursorRefActions,
                Key::WatchFps,
                Key::DriveFps,
                Key::AutoAllowJoin,
                Key::UpdateAgents,
                Key::SearchEngine
            ]
        );
    }

    #[test]
    fn a_row_and_its_card_say_the_same_about_a_restart() {
        for key in Key::ALL {
            let row = applies(key) == "needs a restart";
            assert_eq!(row, !applies_live(key), "{key:?}");
        }
        for key in [Key::WatchFps, Key::DriveFps] {
            assert_eq!(applies(key), "applies to the next watch");
        }
        assert_eq!(applies(Key::UpdateAgents), "applies at the next app start");
        let starts = |section: Section| {
            let note = saved_note(Path::new("state"), section.keys());
            assert!(note.contains(settings::FILE_NAME), "{note}");
            note.contains("when it starts")
        };
        assert!(!starts(Section::Agents) && !starts(Section::Search));
        assert!(starts(Section::Tabs) && starts(Section::Service));
    }

    #[test]
    fn a_change_writes_the_file_keeps_its_comments_and_config_reads_it() {
        let dir = tempfile::tempdir().unwrap();
        let state = dir.path();
        let path = settings::path(state);
        std::fs::write(
            &path,
            "# mine\n[tabs]\nunload_idle_after = \"5m\" # short\n",
        )
        .unwrap();

        set_service(state, Key::MaxLoaded, " 6 ").unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(
            text.contains("# mine") && text.contains("# short"),
            "{text}"
        );
        // What `clast-browser config get` shows with no service running.
        let file = settings::File::read(state).unwrap();
        let shown = settings::from_file(&file);
        let max = shown.iter().find(|s| s.key == "tabs.max_loaded").unwrap();
        assert_eq!((max.value.as_str(), max.source), ("6", Source::File));

        let rows = service_rows(state, None).unwrap();
        let tabs = rows
            .iter()
            .filter(|r| Section::Tabs.keys().contains(&r.key));
        let values: Vec<_> = tabs.map(|r| r.value.as_str()).collect();
        assert_eq!(values, ["60s", "5m", "2m", "6", "automatic", "automatic"]);
    }

    #[test]
    fn new_engines_are_saved_separately_and_need_no_restart() {
        let dir = tempfile::tempdir().unwrap();
        let state = dir.path();
        let running = settings::from_file(&settings::File::read(state).unwrap());
        set_service(state, Key::PersonalEngine, "chromium").unwrap();
        set_service(state, Key::AgentEngine, "webkit").unwrap();
        let rows = service_rows(state, Some(&running)).unwrap();
        for (key, value) in [
            (Key::PersonalEngine, "chromium"),
            (Key::AgentEngine, "webkit"),
        ] {
            let row = rows.iter().find(|r| r.key == key).unwrap();
            assert_eq!(row.value, value);
            assert!(row.pending.is_none());
            assert!(!Section::Search.keys().contains(&key));
        }
    }

    #[test]
    fn an_invalid_value_is_refused_with_the_config_message() {
        let dir = tempfile::tempdir().unwrap();
        let state = dir.path();
        let path = settings::path(state);
        std::fs::write(&path, "[tabs]\nmax_loaded = 4 # cap\n").unwrap();
        let error = set_service(state, Key::MaxLoaded, "0").unwrap_err();
        let config = settings::set(state, "tabs.max_loaded", "0").unwrap_err();
        assert_eq!(error, config.to_string());
        assert!(
            error.starts_with("config_invalid: tabs.max_loaded: "),
            "{error}"
        );
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            "[tabs]\nmax_loaded = 4 # cap\n"
        );
    }

    #[test]
    fn a_value_the_service_does_not_use_yet_says_so() {
        let dir = tempfile::tempdir().unwrap();
        let state = dir.path();
        set_service(state, Key::MaxLoaded, "4").unwrap();
        let live = [
            running(Key::UnloadIdleAfter, "10m", Source::Default),
            running(Key::EngineSleepAfter, "1m", Source::Env),
            running(Key::MaxLoaded, "off", Source::Default),
        ];
        let rows = service_rows(state, Some(&live)).unwrap();
        let pending: Vec<_> = rows.iter().map(|r| r.pending.as_deref()).collect();
        assert_eq!(
            pending[..5],
            [
                None,
                None,
                Some("CLAST_BROWSER_ENGINE_SLEEP_AFTER=1m overrides this"),
                Some("Applies when the service restarts; it uses off now"),
                None,
            ],
            "a key the service did not report shows no note"
        );
    }

    #[test]
    fn a_knob_is_written_rounded_and_reset_to_its_default() {
        let dir = tempfile::tempdir().unwrap();
        let state = dir.path();
        let knob = CursorSettings::knobs()
            .find(|k| k.name == "size_px")
            .unwrap();
        set_knob(state, knob, Some(40.123_456)).unwrap();
        assert_eq!(cursor_settings(state).unwrap().get(knob), 40.123);
        set_knob(state, knob, Some(999.)).unwrap();
        assert_eq!(cursor_settings(state).unwrap().get(knob), knob.max);
        set_knob(state, knob, None).unwrap();
        assert_eq!(cursor_settings(state).unwrap(), CursorSettings::default());

        set_tint(state, "#102030").unwrap();
        assert_eq!(
            cursor_settings(state).unwrap().colour.tint,
            Tint([16, 32, 48])
        );
        assert!(set_tint(state, "blue").is_err());
        set_tint(state, "").unwrap();
        assert_eq!(cursor_settings(state).unwrap(), CursorSettings::default());
        assert_eq!(knob_label(knob), "Size");
    }
}
