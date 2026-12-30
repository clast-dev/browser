//! `settings.toml` in the service's state directory: the settings
//! `clast-browser config` edits. The daemon reads its settings at start.
//! The hosted view reads `view.cursor_ref_actions` for each ref action, and
//! the service reads `view.watch_fps` and `view.drive_fps` for each `watch`.
//! The shell reads `view.agent_open` whenever an agent asks to join or opens
//! its first tab.
//!
//! ```toml
//! [tabs]
//! freeze_after = "60s"        # an idle tab's page stops running; or "off"
//! unload_idle_after = "10m"   # 500ms, 90s, 10m, 24h, 2d, or "off"
//! engine_sleep_after = "2m"      # Chromium exits once no tab is loaded that long
//! max_loaded = 4              # or "off": no cap
//!
//! [sessions]
//! engine = "automatic"        # new workspaces only: chromium, webkit or firefox
//! settle_after = "60m"        # a session no agent is connected to settles
//! keep_settled = "24h"        # a settled mcp_auto session ends; 1h to 30d
//! max_active = 8              # no new session past that many; or "off"
//! max_memory = "4GiB"         # no new session above that memory in use; or "off"
//! update_agents = "on"        # or "off": the app updates connected agents
//!
//! [journal]
//! record = "all"             # or "off"
//! retention = "7d"           # at least 1m
//! max_size = "512MiB"        # bytes, KiB, MiB or GiB
//! full_urls = "off"          # or "on"
//!
//! [newtab]
//! engine = "automatic"        # personal Mac tabs: webkit or chromium
//! scan_ports = "on"           # or "off"
//! port_range = "3000-9999"    # or a list: "3000-3999, 5173, 8000-8099"
//!
//! [view]
//! cursor_ref_actions = "on"  # or "off": show the cursor only for pointer input
//! watch_fps = 5              # frames a second a watched tab sends at most; 1 to 30
//! drive_fps = 60             # the same while the person drives it; 1 to 60
//! agent_open = "show_inactive" # or "notify", "none": an agent's first visible tab
//!
//! [search]
//! engine = "google"           # duckduckgo, bing, brave, kagi, ecosia, or a URL with %s
//! suggest = "on"              # or "off"
//!
//! [history]
//! record_agents = "off"       # or "on": also record agent browsing
//! retention = "90d"           # or "off": keep everything
//! ```
//!
//! The sections are `sessions`, `tabs`, `journal`, `view`, `newtab`,
//! `service`, `search` and `history`. An unknown section or key,
//! or a bad value, is [`Invalid`], naming the key, and the service refuses to start. Each
//! setting comes from its flag, else its environment variable, else the
//! file, else its default ([`resolve`]).

use std::ops::RangeInclusive;
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde::{Deserialize, Serialize};

/// The file's name inside the state directory.
pub const FILE_NAME: &str = "settings.toml";

const SECTIONS: [&str; 8] = [
    "sessions", "tabs", "journal", "view", "newtab", "service", "search", "history",
];

/// Keys an older release wrote that no longer mean anything: a file that
/// has one still loads, without it. `tabs.exit_idle_after` became
/// `tabs.engine_sleep_after`, with a different rule (#939).
const RETIRED: [&str; 1] = ["tabs.exit_idle_after"];

/// One setting.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Key {
    FreezeAfter,
    UnloadIdleAfter,
    EngineSleepAfter,
    MaxLoaded,
    SettleAfter,
    KeepSettled,
    MaxSessions,
    MaxMemory,
    ScanPorts,
    PortRange,
    ServiceExitIdleAfter,
    CursorRefActions,
    WatchFps,
    DriveFps,
    AgentOpen,
    PersonalEngine,
    AgentEngine,
    JournalRecord,
    JournalRetention,
    JournalMaxSize,
    JournalFullUrls,
    AutoAllowJoin,
    UpdateAgents,
    SearchEngine,
    SearchSuggest,
    HistoryRecordAgents,
    HistoryRetention,
}

impl Key {
    pub const ALL: [Key; 27] = [
        Key::FreezeAfter,
        Key::UnloadIdleAfter,
        Key::EngineSleepAfter,
        Key::MaxLoaded,
        Key::SettleAfter,
        Key::KeepSettled,
        Key::MaxSessions,
        Key::MaxMemory,
        Key::ScanPorts,
        Key::PortRange,
        Key::ServiceExitIdleAfter,
        Key::AgentOpen,
        Key::PersonalEngine,
        Key::AgentEngine,
        Key::CursorRefActions,
        Key::WatchFps,
        Key::DriveFps,
        Key::JournalRecord,
        Key::JournalRetention,
        Key::JournalMaxSize,
        Key::JournalFullUrls,
        Key::AutoAllowJoin,
        Key::UpdateAgents,
        Key::SearchEngine,
        Key::SearchSuggest,
        Key::HistoryRecordAgents,
        Key::HistoryRetention,
    ];

    /// `section.key`, as the file and `clast-browser config` name it.
    pub fn name(self) -> &'static str {
        match self {
            Key::FreezeAfter => "tabs.freeze_after",
            Key::UnloadIdleAfter => "tabs.unload_idle_after",
            Key::EngineSleepAfter => "tabs.engine_sleep_after",
            Key::MaxLoaded => "tabs.max_loaded",
            Key::SettleAfter => "sessions.settle_after",
            Key::KeepSettled => "sessions.keep_settled",
            Key::MaxSessions => "sessions.max_active",
            Key::MaxMemory => "sessions.max_memory",
            Key::ScanPorts => "newtab.scan_ports",
            Key::PortRange => "newtab.port_range",
            Key::ServiceExitIdleAfter => "service.exit_idle_after",
            Key::CursorRefActions => "view.cursor_ref_actions",
            Key::WatchFps => "view.watch_fps",
            Key::DriveFps => "view.drive_fps",
            Key::AgentOpen => "view.agent_open",
            Key::PersonalEngine => "newtab.engine",
            Key::AgentEngine => "sessions.engine",
            Key::JournalRecord => "journal.record",
            Key::JournalRetention => "journal.retention",
            Key::JournalMaxSize => "journal.max_size",
            Key::JournalFullUrls => "journal.full_urls",
            Key::AutoAllowJoin => "sessions.auto_allow_join",
            Key::UpdateAgents => "sessions.update_agents",
            Key::SearchEngine => "search.engine",
            Key::SearchSuggest => "search.suggest",
            Key::HistoryRecordAgents => "history.record_agents",
            Key::HistoryRetention => "history.retention",
        }
    }

    /// The `clast-browserd` flag that sets it.
    pub fn flag(self) -> Option<&'static str> {
        Some(match self {
            Key::FreezeAfter => "--freeze-after",
            Key::UnloadIdleAfter => "--unload-idle-after",
            Key::EngineSleepAfter => "--engine-sleep-after",
            Key::MaxLoaded => "--max-loaded-tabs",
            Key::SettleAfter => "--session-settle-after",
            Key::KeepSettled => "--session-keep-settled",
            Key::MaxSessions => "--max-sessions",
            Key::MaxMemory => "--max-memory",
            Key::ScanPorts => "--scan-ports",
            Key::PortRange => "--port-range",
            Key::ServiceExitIdleAfter => "--service-exit-idle-after",
            Key::UpdateAgents
            | Key::CursorRefActions
            | Key::WatchFps
            | Key::DriveFps
            | Key::AgentOpen
            | Key::PersonalEngine
            | Key::AgentEngine
            | Key::SearchEngine
            | Key::SearchSuggest
            | Key::HistoryRecordAgents
            | Key::HistoryRetention => return None,
            Key::JournalRecord => "--journal-record",
            Key::JournalRetention => "--journal-retention",
            Key::JournalMaxSize => "--journal-max-size",
            Key::JournalFullUrls => "--journal-full-urls",
            Key::AutoAllowJoin => "--auto-allow-join",
        })
    }

    /// The environment variable that sets it.
    pub fn env(self) -> Option<&'static str> {
        Some(match self {
            Key::FreezeAfter => "CLAST_BROWSER_FREEZE_AFTER",
            Key::UnloadIdleAfter => "CLAST_BROWSER_UNLOAD_IDLE_AFTER",
            Key::EngineSleepAfter => "CLAST_BROWSER_ENGINE_SLEEP_AFTER",
            Key::MaxLoaded => "CLAST_BROWSER_MAX_LOADED_TABS",
            Key::SettleAfter => "CLAST_BROWSER_SESSION_SETTLE_AFTER",
            Key::KeepSettled => "CLAST_BROWSER_SESSION_KEEP_SETTLED",
            Key::MaxSessions => "CLAST_BROWSER_MAX_SESSIONS",
            Key::MaxMemory => "CLAST_BROWSER_MAX_MEMORY",
            Key::ScanPorts => "CLAST_BROWSER_SCAN_PORTS",
            Key::PortRange => "CLAST_BROWSER_PORT_RANGE",
            Key::ServiceExitIdleAfter => "CLAST_BROWSER_SERVICE_EXIT_IDLE_AFTER",
            Key::UpdateAgents
            | Key::CursorRefActions
            | Key::WatchFps
            | Key::DriveFps
            | Key::AgentOpen
            | Key::PersonalEngine
            | Key::AgentEngine
            | Key::SearchEngine
            | Key::SearchSuggest
            | Key::HistoryRecordAgents
            | Key::HistoryRetention => return None,
            Key::JournalRecord => "CLAST_BROWSER_JOURNAL_RECORD",
            Key::JournalRetention => "CLAST_BROWSER_JOURNAL_RETENTION",
            Key::JournalMaxSize => "CLAST_BROWSER_JOURNAL_MAX_SIZE",
            Key::JournalFullUrls => "CLAST_BROWSER_JOURNAL_FULL_URLS",
            Key::AutoAllowJoin => "CLAST_BROWSER_AUTO_ALLOW_JOIN",
        })
    }

    pub fn default_text(self) -> &'static str {
        match self {
            Key::FreezeAfter => "60s",
            Key::UnloadIdleAfter => "10m",
            Key::EngineSleepAfter => "2m",
            Key::MaxLoaded | Key::MaxSessions | Key::MaxMemory => "off",
            Key::SettleAfter => "60m",
            Key::KeepSettled => "24h",
            Key::ScanPorts
            | Key::CursorRefActions
            | Key::AutoAllowJoin
            | Key::UpdateAgents
            | Key::SearchSuggest => "on",
            Key::PortRange => "3000-9999",
            Key::ServiceExitIdleAfter => "30m",
            Key::WatchFps => "5",
            Key::DriveFps => "60",
            Key::AgentOpen => AGENT_OPEN[0],
            Key::PersonalEngine | Key::AgentEngine => "automatic",
            Key::JournalRecord => "all",
            Key::JournalRetention => "7d",
            Key::JournalMaxSize => "512MiB",
            Key::JournalFullUrls | Key::HistoryRecordAgents => "off",
            Key::SearchEngine => "google",
            Key::HistoryRetention => "90d",
        }
    }

    pub fn from_name(name: &str) -> Option<Key> {
        Key::ALL.into_iter().find(|k| k.name() == name)
    }

    /// Checks `text` for this key.
    pub fn parse(self, text: &str) -> Result<Parsed, String> {
        match self {
            Key::FreezeAfter
            | Key::UnloadIdleAfter
            | Key::EngineSleepAfter
            | Key::SettleAfter
            | Key::ServiceExitIdleAfter
            | Key::HistoryRetention => parse_time(text).map(Parsed::Time),
            Key::KeepSettled => match parse_time(text) {
                Ok(Some(d)) if (KEEP_SETTLED_MIN..=KEEP_SETTLED_MAX).contains(&d) => {
                    Ok(Parsed::Time(Some(d)))
                }
                _ => Err(format!("wants a time from 1h to 30d; got {text:?}")),
            },
            Key::MaxLoaded | Key::MaxSessions => parse_count(text).map(Parsed::Count),
            Key::MaxMemory if text == "off" => Ok(Parsed::Memory(None)),
            Key::MaxMemory => parse_bytes(text)
                .map(|bytes| Parsed::Memory(Some(bytes)))
                .map_err(|_| {
                    format!("wants a size in bytes, KiB, MiB or GiB, or off; got {text:?}")
                }),
            Key::WatchFps => parse_fps(text, WATCH_FPS_MAX),
            Key::DriveFps => parse_fps(text, DRIVE_FPS_MAX),
            Key::ScanPorts
            | Key::CursorRefActions
            | Key::JournalFullUrls
            | Key::AutoAllowJoin
            | Key::UpdateAgents
            | Key::SearchSuggest
            | Key::HistoryRecordAgents => match text {
                "on" => Ok(Parsed::Switch(true)),
                "off" => Ok(Parsed::Switch(false)),
                _ => Err(format!("wants on or off; got {text:?}")),
            },
            Key::PortRange => parse_ports(text).map(|_| Parsed::Text),
            Key::JournalRecord => match text {
                "all" => Ok(Parsed::Switch(true)),
                "off" => Ok(Parsed::Switch(false)),
                _ => Err(format!("wants all or off; got {text:?}")),
            },
            Key::JournalRetention => match parse_time(text) {
                Ok(Some(d)) if d >= Duration::from_secs(60) => Ok(Parsed::Time(Some(d))),
                _ => Err(format!("wants a time of at least 1m; got {text:?}")),
            },
            Key::JournalMaxSize => parse_bytes(text).map(Parsed::Bytes),
            Key::SearchEngine => parse_search_engine(text).map(|()| Parsed::Text),
            Key::PersonalEngine | Key::AgentEngine => match text {
                "automatic" | "webkit" | "chromium" => Ok(Parsed::Text),
                "firefox" if self == Key::AgentEngine => Ok(Parsed::Text),
                _ if self == Key::PersonalEngine => {
                    Err(format!("wants automatic, webkit or chromium; got {text:?}"))
                }
                _ => Err(format!(
                    "wants automatic, webkit, chromium or firefox; got {text:?}"
                )),
            },
            Key::AgentOpen if AGENT_OPEN.contains(&text) => Ok(Parsed::Text),
            Key::AgentOpen => Err(format!("wants {}; got {text:?}", AGENT_OPEN.join(", "))),
        }
    }
}

/// What `view.agent_open` takes, the default first: what the person sees
/// when an agent opens its first tab in the visible browser. The window
/// without focus and a notification, the notification only, or neither.
pub const AGENT_OPEN: [&str; 3] = ["show_inactive", "notify", "none"];

/// The search engines `search.engine` names; any other value is a URL
/// template.
pub const SEARCH_ENGINES: [&str; 6] = ["google", "duckduckgo", "bing", "brave", "kagi", "ecosia"];

/// A preset, or an http(s) URL with `%s` where the query goes.
fn parse_search_engine(text: &str) -> Result<(), String> {
    let url = text.starts_with("https://") || text.starts_with("http://");
    if SEARCH_ENGINES.contains(&text) || (url && text.contains("%s")) {
        return Ok(());
    }
    Err(format!(
        "wants {} or an http(s) URL with %s for the query; got {text:?}",
        SEARCH_ENGINES.join(", ")
    ))
}

/// The most frames a second `view.watch_fps` allows.
pub const WATCH_FPS_MAX: usize = 30;

/// The most frames a second `view.drive_fps` allows.
pub const DRIVE_FPS_MAX: usize = 60;

fn parse_fps(text: &str, max: usize) -> Result<Parsed, String> {
    match text.parse::<usize>() {
        Ok(n) if (1..=max).contains(&n) => Ok(Parsed::Count(Some(n))),
        _ => Err(format!(
            "wants a whole number from 1 to {max}; got {text:?}"
        )),
    }
}

const KEEP_SETTLED_MIN: Duration = Duration::from_secs(3600);
const KEEP_SETTLED_MAX: Duration = Duration::from_secs(30 * 86400);

/// A checked value.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Parsed {
    /// `None`: never.
    Time(Option<Duration>),
    /// `None`: no cap.
    Count(Option<usize>),
    Switch(bool),
    Bytes(u64),
    /// Bytes; `None`: no limit.
    Memory(Option<u64>),
    /// Checked; the setting's own text is the value ([`parse_ports`] reads
    /// a port list's).
    Text,
}

/// A positive size: bytes, or with `KiB`, `MiB` or `GiB`.
pub fn parse_bytes(text: &str) -> Result<u64, String> {
    let split = text
        .find(|c: char| !c.is_ascii_digit())
        .unwrap_or(text.len());
    let (n, unit) = text.split_at(split);
    let factor = match unit {
        "" | "B" => 1,
        "KiB" => 1 << 10,
        "MiB" => 1 << 20,
        "GiB" => 1 << 30,
        _ => 0,
    };
    n.parse::<u64>()
        .ok()
        .and_then(|n| n.checked_mul(factor))
        .filter(|&bytes| bytes > 0)
        .ok_or_else(|| format!("wants a positive size in bytes, KiB, MiB or GiB; got {text:?}"))
}

#[cfg(test)]
mod journal_tests {
    use super::*;

    #[test]
    fn agent_open_takes_three_values() {
        for value in AGENT_OPEN {
            let file = File::parse(&format!("[view]\nagent_open = '{value}'\n")).unwrap();
            let (setting, _) = resolve(Key::AgentOpen, None, None, &file).unwrap();
            assert_eq!(
                (setting.value.as_str(), setting.source),
                (value, Source::File)
            );
        }
        let bad = File::parse("[view]\nagent_open = 'show'\n").unwrap_err();
        assert_eq!(bad.key, "view.agent_open");
        assert_eq!(Key::AgentOpen.default_text(), "show_inactive");
    }

    #[test]
    fn journal_settings_validate_and_follow_precedence() {
        let file = File::parse("[journal]\nrecord = 'off'\nmax_size = 2048\n").unwrap();
        for (flag, env, expected, source) in [
            (Some("2MiB"), Some("10KiB"), 2 << 20, Source::Flag),
            (None, Some("10KiB"), 10 << 10, Source::Env),
            (None, None, 2048, Source::File),
        ] {
            let (setting, parsed) = resolve(Key::JournalMaxSize, flag, env, &file).unwrap();
            assert_eq!((setting.source, parsed), (source, Parsed::Bytes(expected)));
        }
        assert!(Key::JournalMaxSize.parse("0").is_err());
        assert!(
            Key::JournalMaxSize
                .parse("18446744073709551615GiB")
                .is_err()
        );
        assert!(Key::JournalRetention.parse("59s").is_err());
        assert!(Key::JournalRetention.parse("off").is_err());
        assert!(Key::JournalRecord.parse("on").is_err());
        assert!(Key::JournalFullUrls.parse("all").is_err());
    }
}

/// The ports a list such as `3000-3999, 5173, 8000-8099` names, ascending
/// and without overlaps, so each port comes once.
pub fn parse_ports(text: &str) -> Result<Vec<RangeInclusive<u16>>, String> {
    let item = |item: &str| {
        let (start, end) = item.split_once('-').unwrap_or((item, item));
        let (start, end): (u16, u16) = (start.trim().parse().ok()?, end.trim().parse().ok()?);
        (start > 0 && start <= end).then_some(start..=end)
    };
    let mut ranges = text
        .split(',')
        .map(|part| item(part.trim()))
        .collect::<Option<Vec<_>>>()
        .ok_or_else(|| {
            format!("wants TCP ports or ascending ranges like 3000-3999, 5173; got {text:?}")
        })?;
    ranges.sort_by_key(|range| *range.start());
    let mut merged: Vec<RangeInclusive<u16>> = Vec::new();
    for range in ranges {
        match merged.last_mut() {
            Some(last) if range.start() <= last.end() => {
                *last = *last.start()..=*last.end().max(range.end());
            }
            _ => merged.push(range),
        }
    }
    Ok(merged)
}

/// `500ms`, `90s`, `10m`, `24h`, `2d` → that duration; `off` → never.
pub fn parse_time(text: &str) -> Result<Option<Duration>, String> {
    let bad = || format!("wants a time like 500ms, 90s, 10m, 24h or 2d, or off; got {text:?}");
    if text == "off" {
        return Ok(None);
    }
    let split = text
        .find(|c: char| !c.is_ascii_digit())
        .unwrap_or(text.len());
    let (n, unit) = text.split_at(split);
    let n: u64 = n.parse().map_err(|_| bad())?;
    let d = match unit {
        "ms" => Duration::from_millis(n),
        "s" => Duration::from_secs(n),
        "m" => Duration::from_secs(n.checked_mul(60).ok_or_else(bad)?),
        "h" => Duration::from_secs(n.checked_mul(3600).ok_or_else(bad)?),
        "d" => Duration::from_secs(n.checked_mul(86400).ok_or_else(bad)?),
        _ => return Err(bad()),
    };
    if d.is_zero() {
        return Err(bad());
    }
    Ok(Some(d))
}

/// A whole number of at least 1, or `off`.
pub fn parse_count(text: &str) -> Result<Option<usize>, String> {
    if text == "off" {
        return Ok(None);
    }
    text.parse()
        .ok()
        .filter(|&n: &usize| n > 0)
        .map(Some)
        .ok_or_else(|| format!("wants a whole number of at least 1, or off; got {text:?}"))
}

/// Where an effective value came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Source {
    Flag,
    Env,
    File,
    Default,
}

impl Source {
    pub fn as_str(self) -> &'static str {
        match self {
            Source::Flag => "flag",
            Source::Env => "env",
            Source::File => "file",
            Source::Default => "default",
        }
    }
}

/// A setting's effective value and its source, as the service reports it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Setting {
    pub key: String,
    pub value: String,
    pub source: Source,
}

/// `config_invalid`: `key` is the setting, flag or variable at fault.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Invalid {
    pub key: String,
    pub reason: String,
}

impl std::fmt::Display for Invalid {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "config_invalid: {}: {}", self.key, self.reason)
    }
}

impl std::error::Error for Invalid {}

fn invalid(key: impl Into<String>, reason: impl Into<String>) -> Invalid {
    Invalid {
        key: key.into(),
        reason: reason.into(),
    }
}

/// The checked values a settings file holds.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct File {
    values: Vec<(Key, String)>,
}

impl File {
    pub fn get(&self, key: Key) -> Option<&str> {
        self.values
            .iter()
            .find(|(k, _)| *k == key)
            .map(|(_, v)| v.as_str())
    }

    /// Checks a file's text: TOML, known sections and keys, good values.
    pub fn parse(text: &str) -> Result<File, Invalid> {
        let doc: toml_edit::DocumentMut = text
            .parse()
            .map_err(|e: toml_edit::TomlError| invalid(FILE_NAME, e.message()))?;
        let mut values = Vec::new();
        for (section, item) in doc.iter() {
            if !SECTIONS.contains(&section) {
                return Err(invalid(section, "unknown section"));
            }
            let table = item
                .as_table_like()
                .ok_or_else(|| invalid(section, "wants a table, like [tabs]"))?;
            for (name, item) in table.iter() {
                let full = format!("{section}.{name}");
                // A file written before a key was retired still loads.
                if RETIRED.contains(&full.as_str()) {
                    continue;
                }
                let key = Key::from_name(&full).ok_or_else(|| invalid(&full, "unknown key"))?;
                let text = match item.as_value() {
                    Some(toml_edit::Value::String(s)) => s.value().clone(),
                    Some(toml_edit::Value::Integer(n)) => n.value().to_string(),
                    _ => return Err(invalid(&full, "wants a string or a whole number")),
                };
                key.parse(&text).map_err(|reason| invalid(&full, reason))?;
                values.push((key, text));
            }
        }
        Ok(File { values })
    }

    /// `state_dir`'s file; none is an empty file.
    pub fn read(state_dir: &Path) -> Result<File, Invalid> {
        let path = path(state_dir);
        match std::fs::read_to_string(&path) {
            Ok(text) => File::parse(&text),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(File::default()),
            Err(e) => Err(invalid(path.display().to_string(), e.to_string())),
        }
    }
}

pub fn path(state_dir: &Path) -> PathBuf {
    state_dir.join(FILE_NAME)
}

/// The effective value of `key`: the flag's text, else the variable's,
/// else the file's, else the default. A bad flag or variable is
/// [`Invalid`] under its own name.
pub fn resolve(
    key: Key,
    flag: Option<&str>,
    env: Option<&str>,
    file: &File,
) -> Result<(Setting, Parsed), Invalid> {
    let (text, source, named) = if let Some((text, name)) = flag.zip(key.flag()) {
        (text, Source::Flag, name)
    } else if let Some((text, name)) = env.zip(key.env()) {
        (text, Source::Env, name)
    } else if let Some(text) = file.get(key) {
        (text, Source::File, key.name())
    } else {
        (key.default_text(), Source::Default, key.name())
    };
    let parsed = key.parse(text).map_err(|reason| invalid(named, reason))?;
    let setting = Setting {
        key: key.name().to_owned(),
        value: text.to_owned(),
        source,
    };
    Ok((setting, parsed))
}

/// What a file and the defaults give, without flags or variables: what
/// `clast-browser config` shows when no service runs.
pub fn from_file(file: &File) -> Vec<Setting> {
    Key::ALL
        .into_iter()
        .map(|key| match resolve(key, None, None, file) {
            Ok((setting, _)) => setting,
            Err(_) => unreachable!("File::parse checked every value"),
        })
        .collect()
}

#[derive(Debug)]
pub enum SetError {
    Invalid(Invalid),
    Io(std::io::Error),
}

impl std::fmt::Display for SetError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            SetError::Invalid(e) => e.fmt(f),
            SetError::Io(e) => e.fmt(f),
        }
    }
}

impl std::error::Error for SetError {}

/// Sets `name` to `text` in `state_dir`'s file, keeping its other keys and
/// comments. The file is replaced in one rename, and only when the value
/// and the rest of the file are valid; otherwise it is left as it was.
pub fn set(state_dir: &Path, name: &str, text: &str) -> Result<(), SetError> {
    let key =
        Key::from_name(name).ok_or_else(|| SetError::Invalid(invalid(name, "unknown key")))?;
    let parsed = key
        .parse(text)
        .map_err(|reason| SetError::Invalid(invalid(name, reason)))?;
    let path = path(state_dir);
    let old = match std::fs::read_to_string(&path) {
        Ok(old) => old,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(e) => return Err(SetError::Io(e)),
    };
    File::parse(&old).map_err(SetError::Invalid)?;
    let mut doc: toml_edit::DocumentMut = old.parse().expect("checked by File::parse");
    let (section, field) = name.split_once('.').expect("every key has a section");
    if !doc.contains_key(section) {
        doc.insert(section, toml_edit::table());
    }
    let mut value = match parsed {
        Parsed::Count(Some(n)) => toml_edit::value(i64::try_from(n).unwrap_or(i64::MAX)),
        _ => toml_edit::value(text),
    };
    // A comment after the old value stays after the new one.
    if let (Some(old), Some(new)) = (
        doc[section].get(field).and_then(toml_edit::Item::as_value),
        value.as_value_mut(),
    ) {
        *new.decor_mut() = old.decor().clone();
    }
    doc[section][field] = value;
    let new = doc.to_string();
    File::parse(&new).map_err(SetError::Invalid)?;
    write_atomically(state_dir, &path, &new).map_err(SetError::Io)
}

fn write_atomically(state_dir: &Path, path: &Path, text: &str) -> std::io::Result<()> {
    use std::io::Write;
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(state_dir)?;
    }
    #[cfg(not(unix))]
    std::fs::create_dir_all(state_dir)?;
    let tmp = state_dir.join(format!(".{FILE_NAME}.{}.tmp", std::process::id()));
    let written = std::fs::File::create(&tmp).and_then(|mut f| {
        f.write_all(text.as_bytes())?;
        f.sync_all()
    });
    match written.and_then(|()| std::fs::rename(&tmp, path)) {
        Ok(()) => Ok(()),
        Err(e) => {
            let _ = std::fs::remove_file(&tmp);
            Err(e)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn engine_defaults_are_independent_and_limited_to_supported_choices() {
        let file =
            File::parse("[newtab]\nengine = 'chromium'\n[sessions]\nengine = 'firefox'").unwrap();
        let personal = Key::from_name("newtab.engine").unwrap();
        let agent = Key::from_name("sessions.engine").unwrap();
        assert_eq!(file.get(personal), Some("chromium"));
        assert_eq!(file.get(agent), Some("firefox"));
        assert!(personal.parse("firefox").is_err());
        for key in [personal, agent] {
            assert_eq!(key.default_text(), "automatic");
            for value in ["automatic", "webkit", "chromium"] {
                assert!(key.parse(value).is_ok());
            }
            assert!(key.parse("google").is_err());
        }
    }

    #[test]
    fn a_file_with_a_retired_key_still_loads() {
        let file = File::parse("[tabs]\nexit_idle_after = '30m'\nmax_loaded = 2\n").unwrap();
        assert_eq!(file.get(Key::MaxLoaded), Some("2"));
    }

    #[test]
    fn session_limits_take_a_number_or_a_size_or_off() {
        let file = File::parse("[sessions]\nmax_active = 2\nmax_memory = '4GiB'\n").unwrap();
        for (key, flag, env, expected, source) in [
            (
                Key::MaxSessions,
                Some("4"),
                Some("3"),
                Parsed::Count(Some(4)),
                Source::Flag,
            ),
            (
                Key::MaxSessions,
                None,
                Some("3"),
                Parsed::Count(Some(3)),
                Source::Env,
            ),
            (
                Key::MaxSessions,
                None,
                None,
                Parsed::Count(Some(2)),
                Source::File,
            ),
            (
                Key::MaxMemory,
                Some("off"),
                Some("1GiB"),
                Parsed::Memory(None),
                Source::Flag,
            ),
            (
                Key::MaxMemory,
                None,
                Some("1GiB"),
                Parsed::Memory(Some(1 << 30)),
                Source::Env,
            ),
            (
                Key::MaxMemory,
                None,
                None,
                Parsed::Memory(Some(4 << 30)),
                Source::File,
            ),
        ] {
            let (setting, parsed) = resolve(key, flag, env, &file).unwrap();
            assert_eq!((setting.source, parsed), (source, expected), "{key:?}");
        }
        for (key, unlimited) in [
            (Key::MaxSessions, Parsed::Count(None)),
            (Key::MaxMemory, Parsed::Memory(None)),
        ] {
            assert_eq!(key.parse(key.default_text()), Ok(unlimited));
            for bad in ["0", "-1", "many", ""] {
                assert!(key.parse(bad).is_err(), "{key:?} {bad:?}");
            }
        }
        let bad = File::parse("[sessions]\nmax_memory = 'much'\n").unwrap_err();
        assert_eq!(bad.key, "sessions.max_memory");
        assert_eq!(
            bad.reason,
            "wants a size in bytes, KiB, MiB or GiB, or off; got \"much\""
        );
    }

    #[test]
    fn times_take_a_unit_or_off() {
        let parse = |s: &str| parse_time(s);
        assert_eq!(parse("500ms"), Ok(Some(Duration::from_millis(500))));
        assert_eq!(parse("90s"), Ok(Some(Duration::from_secs(90))));
        assert_eq!(parse("10m"), Ok(Some(Duration::from_secs(600))));
        assert_eq!(parse("24h"), Ok(Some(Duration::from_secs(86400))));
        assert_eq!(parse("2d"), Ok(Some(Duration::from_secs(2 * 86400))));
        assert_eq!(parse("off"), Ok(None));
        for bad in [
            "",
            "10",
            "0s",
            "0h",
            "1w",
            "s",
            "-1s",
            "307445734561825861m",
            "5124095576030432h",
            "213503982334602d",
        ] {
            assert!(parse(bad).is_err(), "{bad:?} accepted");
        }
    }

    #[test]
    fn settled_sessions_are_kept_from_an_hour_to_thirty_days() {
        let keep = |s: &str| Key::KeepSettled.parse(s);
        assert_eq!(keep("1h"), Ok(Parsed::Time(Some(KEEP_SETTLED_MIN))));
        assert_eq!(keep("30d"), Ok(Parsed::Time(Some(KEEP_SETTLED_MAX))));
        for bad in ["59m", "31d", "off", "soon"] {
            assert!(keep(bad).is_err(), "{bad:?} accepted");
        }
    }

    #[test]
    fn a_tab_cap_is_a_whole_number_of_at_least_one_or_off() {
        assert_eq!(parse_count("1"), Ok(Some(1)));
        assert_eq!(parse_count("12"), Ok(Some(12)));
        assert_eq!(parse_count("off"), Ok(None));
        for bad in ["", "0", "-1", "2.5", "two"] {
            assert!(parse_count(bad).is_err(), "{bad:?} accepted");
        }
    }

    #[test]
    fn each_level_wins_over_the_levels_below_it() {
        let key = Key::UnloadIdleAfter;
        let file = File::parse("[tabs]\nunload_idle_after = \"3m\"\n").unwrap();
        let empty = File::default();
        let pick = |flag, env, file: &File| {
            let (setting, parsed) = resolve(key, flag, env, file).unwrap();
            (setting.value, setting.source, parsed)
        };
        let secs = |n| Parsed::Time(Some(Duration::from_secs(n)));
        assert_eq!(
            pick(Some("1s"), Some("2s"), &file),
            ("1s".into(), Source::Flag, secs(1))
        );
        assert_eq!(
            pick(None, Some("2s"), &file),
            ("2s".into(), Source::Env, secs(2))
        );
        assert_eq!(
            pick(None, None, &file),
            ("3m".into(), Source::File, secs(180))
        );
        assert_eq!(
            pick(None, None, &empty),
            ("10m".into(), Source::Default, secs(600))
        );
    }

    #[test]
    fn a_bad_flag_or_variable_is_named() {
        let file = File::default();
        let flag = resolve(Key::MaxLoaded, Some("0"), None, &file).unwrap_err();
        assert_eq!(flag.key, "--max-loaded-tabs");
        let env = resolve(Key::EngineSleepAfter, None, Some("soon"), &file).unwrap_err();
        assert_eq!(env.key, "CLAST_BROWSER_ENGINE_SLEEP_AFTER");
    }

    #[test]
    fn newtab_settings_validate_and_resolve() {
        let scan = Key::ScanPorts;
        let range = Key::PortRange;
        let file = File::parse("[newtab]\nscan_ports = \"off\"\nport_range = \"1-65535\"").unwrap();
        let pick = |key, flag, env, file: &File| {
            let (setting, parsed) = resolve(key, flag, env, file).unwrap();
            (setting.source, parsed)
        };
        assert_eq!(
            pick(scan, None, None, &File::default()),
            (Source::Default, Parsed::Switch(true))
        );
        assert_eq!(
            pick(scan, None, None, &file),
            (Source::File, Parsed::Switch(false))
        );
        assert_eq!(
            pick(scan, None, Some("on"), &file),
            (Source::Env, Parsed::Switch(true))
        );
        assert_eq!(
            pick(scan, Some("off"), Some("on"), &file),
            (Source::Flag, Parsed::Switch(false))
        );
        assert_eq!(
            pick(range, None, None, &File::default()),
            (Source::Default, Parsed::Text)
        );
        assert_eq!(
            pick(range, None, Some("5173, 8000-8099"), &file),
            (Source::Env, Parsed::Text)
        );
        assert!(scan.parse("true").is_err());
    }

    #[test]
    fn a_port_list_names_each_port_once() {
        let ends = |text: &str| -> Vec<(u16, u16)> {
            let ranges = parse_ports(text).unwrap();
            ranges.iter().map(|r| (*r.start(), *r.end())).collect()
        };
        // A file from before lists, and a single port as a whole number.
        for (file, ports) in [("\"1-65535\"", (1, 65535)), ("8080", (8080, 8080))] {
            let file = File::parse(&format!("[newtab]\nport_range = {file}\n")).unwrap();
            assert_eq!(ends(file.get(Key::PortRange).unwrap()), [ports]);
        }
        for (text, ports) in [
            ("8080-8080", &[(8080, 8080)][..]),
            (
                "8000-8099, 5173,3000-3999",
                &[(3000, 3999), (5173, 5173), (8000, 8099)],
            ),
            // Overlapping, contained and repeated.
            (
                "3000-4000, 3500-4500, 3600, 9000, 9000",
                &[(3000, 4500), (9000, 9000)],
            ),
            ("65535, 1-65535", &[(1, 65535)]),
        ] {
            assert_eq!(ends(text), ports, "{text}");
        }
        for bad in [
            "",
            ",",
            "3000,",
            "0",
            "0-3000",
            "65536",
            "9000-3000",
            "3-4-5",
            "-5",
            "3000 5173",
            "3000, web",
        ] {
            assert!(Key::PortRange.parse(bad).is_err(), "{bad:?} accepted");
        }
    }

    #[test]
    fn search_and_history_settings_validate_and_default() {
        let empty = File::default();
        let value = |key| resolve(key, None, None, &empty).unwrap();
        assert_eq!(value(Key::SearchEngine).1, Parsed::Text);
        assert_eq!(value(Key::SearchEngine).0.value, "google");
        assert_eq!(value(Key::SearchSuggest).1, Parsed::Switch(true));
        assert_eq!(value(Key::HistoryRecordAgents).1, Parsed::Switch(false));
        let days = |n: u64| Parsed::Time(Some(Duration::from_secs(n * 86400)));
        assert_eq!(value(Key::HistoryRetention).1, days(90));
        assert_eq!(Key::HistoryRetention.parse("off"), Ok(Parsed::Time(None)));

        for good in SEARCH_ENGINES.into_iter().chain([
            "https://search.example/?q=%s",
            "http://localhost:8888/search?q=%s",
        ]) {
            assert_eq!(Key::SearchEngine.parse(good), Ok(Parsed::Text), "{good}");
        }
        for bad in [
            "",
            "Google",
            "yahoo",
            "https://search.example/?q=",
            "search.example/?q=%s",
            "javascript:%s",
        ] {
            assert!(Key::SearchEngine.parse(bad).is_err(), "{bad:?} accepted");
        }
        assert!(Key::SearchSuggest.parse("yes").is_err());
        assert!(Key::HistoryRecordAgents.parse("all").is_err());
        assert!(Key::HistoryRetention.parse("forever").is_err());
    }

    #[test]
    fn a_file_names_the_key_it_cannot_take() {
        for (text, key) in [
            (
                "[tabs]\nunload_idle_atfer = \"1m\"\n",
                "tabs.unload_idle_atfer",
            ),
            ("[tabs]\nmax_loaded = 0\n", "tabs.max_loaded"),
            (
                "[tabs]\nengine_sleep_after = 5\n",
                "tabs.engine_sleep_after",
            ),
            (
                "[tabs]\nengine_sleep_after = true\n",
                "tabs.engine_sleep_after",
            ),
            ("[sessions]\nanything = 1\n", "sessions.anything"),
            ("[search]\nengine = \"yahoo\"\n", "search.engine"),
            ("[history]\nretention = \"forever\"\n", "history.retention"),
            ("[colors]\n", "colors"),
            ("tabs = 1\n", "tabs"),
            ("[tabs\n", FILE_NAME),
        ] {
            let e = File::parse(text).unwrap_err();
            assert_eq!(e.key, key, "{text:?}: {e}");
            assert!(e.to_string().starts_with("config_invalid: "), "{e}");
        }
        let file = File::parse("[sessions]\n[tabs]\nmax_loaded = 4\n[view]\n").unwrap();
        assert_eq!(file.get(Key::MaxLoaded), Some("4"));
        assert_eq!(File::parse("").unwrap(), File::default());
    }

    #[test]
    fn set_keeps_the_rest_of_the_file_and_refuses_bad_values() {
        let dir = tempfile::tempdir().unwrap();
        let state = dir.path().join("state");
        set(&state, "tabs.max_loaded", "4").unwrap();
        let read = || std::fs::read_to_string(path(&state)).unwrap();
        assert_eq!(read(), "[tabs]\nmax_loaded = 4\n");

        std::fs::write(path(&state), "# mine\n[tabs]\nmax_loaded = 4 # cap\n").unwrap();
        set(&state, "tabs.unload_idle_after", "90s").unwrap();
        let text = read();
        assert!(text.contains("# mine") && text.contains("# cap"), "{text}");
        let file = File::parse(&text).unwrap();
        assert_eq!(file.get(Key::UnloadIdleAfter), Some("90s"));
        assert_eq!(file.get(Key::MaxLoaded), Some("4"));

        // The changed key keeps its own comment and spacing too.
        set(&state, "tabs.max_loaded", "6").unwrap();
        assert!(read().contains("max_loaded = 6 # cap\n"), "{}", read());

        let before = read();
        for (key, value, named) in [
            ("tabs.max_loaded", "0", "tabs.max_loaded"),
            ("tabs.engine_sleep_after", "1w", "tabs.engine_sleep_after"),
            ("tabs.nope", "1", "tabs.nope"),
        ] {
            match set(&state, key, value) {
                Err(SetError::Invalid(e)) => assert_eq!(e.key, named),
                other => panic!("{key} = {value}: {other:?}"),
            }
            assert_eq!(read(), before);
        }
        let names: Vec<_> = std::fs::read_dir(&state)
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert_eq!(names, [FILE_NAME], "no temporary file left");
    }
}
