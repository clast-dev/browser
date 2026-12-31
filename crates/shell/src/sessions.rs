//! What the sidebar's Browser sessions section shows, from the service's
//! [`SessionInfo`] list. The GPUI code only draws these values.

use std::path::Path;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use clast_browser_avatar::{Shape, avatar};
use clast_browser_sdk::{
    BrowserMode, Client, Error, ErrorCode, HumanRequestInfo, PidCheck, ProcessStats, Provenance,
    SESSION_COLORS, SessionInfo, SessionState, Stats, TabStats,
};

use crate::status::reason;
use crate::watched_input::visible_char;

/// A session with no agent call for this long shows an "idle" hint.
pub const IDLE_AFTER: Duration = Duration::from_secs(10 * 60);

/// How long a row stays gone, with an Undo, after End. The service waits
/// as long before it closes the session.
pub const UNDO_FOR: Duration = Duration::from_secs(10);

/// How often the open window reads the session list.
pub const POLL_EVERY: Duration = Duration::from_secs(5);

/// Longer texts an agent wrote end in an ellipsis.
const MAX_TOLD: usize = 200;

/// One session. A restarted service can give its id to another, made later.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionKey {
    pub id: String,
    pub created_ms: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Row {
    pub id: String,
    pub created_ms: u64,
    /// The session's chip color, as `0xRRGGBB`.
    pub color: u32,
    pub glyph: String,
    /// The session's avatar (#20), or `None` for a recipe this shell does
    /// not draw; the chip then stands alone.
    pub avatar: Option<Vec<Shape>>,
    pub label: String,
    pub tabs: u64,
    /// No agent call for [`IDLE_AFTER`].
    pub idle: bool,
    pub needs_you: bool,
    /// What its agent asks the person for, one line for each request.
    pub needs: Vec<String>,
    /// The tabs it asks in.
    pub asked: Vec<String>,
    pub ending: bool,
    /// Settled rows: how long it stays, or that it stays until ended.
    pub keeps: Option<String>,
    /// The hover card's lines.
    pub card: Vec<String>,
    /// The tabs the person can watch live (#9): an active headless
    /// session's open tabs. A hosted session is already visible.
    pub watchable: Vec<String>,
    /// The banner's browser name, "Chromium".
    pub engine: String,
    /// A project's own space (#21): ending it deletes its logins and tabs,
    /// so the person confirms first.
    pub space: bool,
}

/// What the person loses with the space of `row`, for the confirmation;
/// `working` while it is active, when agents may be using it.
pub fn delete_warning(row: &Row, working: bool) -> String {
    let tabs = match row.tabs {
        0 => String::new(),
        1 => " and open tab".to_owned(),
        n => format!(" and {n} open tabs"),
    };
    let stops = if working {
        " Agents using it will be stopped."
    } else {
        ""
    };
    format!(
        "Delete the own space of {}? This removes its logins{tabs}.{stops}",
        row.label
    )
}

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Groups {
    pub active: Vec<Row>,
    pub settled: Vec<Row>,
}

impl Row {
    pub fn key(&self) -> SessionKey {
        SessionKey {
            id: self.id.clone(),
            created_ms: self.created_ms,
        }
    }

    /// The tab to watch when the person picks the session: the first one
    /// that asks for them, else the one opened last.
    pub fn tab(&self) -> Option<&str> {
        let watchable = |asked: &String| self.watchable.iter().find(|tab| canonical(tab) == *asked);
        let tab = self.asked.iter().find_map(watchable);
        tab.or(self.watchable.last()).map(String::as_str)
    }

    /// The line under the label: tabs, then what the person should know.
    pub fn detail(&self) -> String {
        let tabs = if self.tabs == 1 {
            "1 tab".to_owned()
        } else {
            format!("{} tabs", self.tabs)
        };
        let hints = [
            self.ending.then(|| "ending".to_owned()),
            self.idle.then(|| "idle".to_owned()),
            // Short: the sidebar cuts a longer line. The card says the rest.
            self.space.then(|| "space".to_owned()),
            self.keeps.clone().filter(|_| !self.space),
        ];
        std::iter::once(tabs)
            .chain(hints.into_iter().flatten())
            .collect::<Vec<_>>()
            .join(" · ")
    }
}

/// Something the person asks the service to do with a session.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Change {
    End(String),
    /// Ends a project's own space, with its logins and tabs; the person
    /// confirmed it.
    DeleteSpace(String),
    CancelEnd(String),
    Revive(String),
}

impl Change {
    /// The id of the session it is about.
    pub(crate) fn session(&self) -> &str {
        let (Self::End(id) | Self::DeleteSpace(id) | Self::CancelEnd(id) | Self::Revive(id)) = self;
        id
    }

    /// Asks the service on `client`, an owner connection, or says for the
    /// person why it did not happen. A session's id is only its own until the
    /// service restarts, which ends the connection too.
    pub(crate) async fn run(&self, client: &mut Client) -> Result<(), String> {
        let browser = client.browser();
        let done = match self {
            Self::End(id) => browser.end_session(id).await,
            Self::DeleteSpace(id) => browser.delete_space(id).await,
            Self::CancelEnd(id) => browser.cancel_end(id).await,
            Self::Revive(id) => browser.revive_session(id).await,
        };
        match (self, done) {
            // It ended by itself since the list was read.
            (Self::End(_), Err(error)) if error.code() == Some(ErrorCode::UnknownSession) => Ok(()),
            (_, done) => done.map_err(|error| self.refused(&error)),
        }
    }

    pub(crate) fn refused(&self, error: &Error) -> String {
        if lost(error) {
            return self.could_not("the connection to the browser service was lost");
        }
        self.could_not(error)
    }

    pub(crate) fn could_not(&self, why: impl std::fmt::Display) -> String {
        let what = match self {
            Self::End(_) => "end the session",
            Self::DeleteSpace(_) => "delete the space",
            Self::CancelEnd(_) => "undo",
            Self::Revive(_) => "revive the session",
        };
        format!("Could not {what}: {why}")
    }
}

/// Whether the service went away under an open connection. Other errors, as
/// that another account has the pipe, tell the person more in their own words.
pub(crate) fn lost(error: &Error) -> bool {
    use std::io::ErrorKind::{BrokenPipe, ConnectionAborted, ConnectionReset, UnexpectedEof};
    let kinds = [
        BrokenPipe,
        ConnectionAborted,
        ConnectionReset,
        UnexpectedEof,
    ];
    matches!(error, Error::Io(error) if kinds.contains(&error.kind()))
}

/// Sorts `sessions` into the two groups, leaving out `hidden` ids.
pub fn groups(sessions: &[SessionInfo], now_ms: u64, hidden: &[String]) -> Groups {
    let mut groups = Groups::default();
    for session in sessions.iter().filter(|s| !hidden.contains(&s.id)) {
        let row = row(session, now_ms);
        match session.state {
            SessionState::Settled => groups.settled.push(row),
            SessionState::Active | SessionState::Ending => groups.active.push(row),
        }
    }
    groups
}

/// Offers the open tabs of the active sessions this app hosts out of sight
/// (#23), for which `backstage` is true, as watchable: watching one shows
/// its live page in the window. The service lists them as hosted, so
/// [`groups`] alone offers none.
pub fn add_backstage(
    groups: &mut Groups,
    sessions: &[SessionInfo],
    backstage: impl Fn(&str) -> bool,
) {
    for row in groups.active.iter_mut().filter(|row| backstage(&row.id)) {
        if let Some(session) = sessions.iter().find(|s| s.id == row.id) {
            row.watchable.clone_from(&session.open_tabs);
        }
    }
}

/// Offers the open tabs of the settled headless sessions too: watching one
/// loads it again. The Mac's sidebar leaves them out.
pub(crate) fn add_settled(groups: &mut Groups, sessions: &[SessionInfo]) {
    for row in &mut groups.settled {
        let session = sessions.iter().find(|session| session.id == row.id);
        if let Some(session) = session.filter(|s| s.mode == Some(BrowserMode::Headless)) {
            row.watchable.clone_from(&session.open_tabs);
        }
    }
}

/// The header's text: active and settled counts, or nothing to count.
pub fn summary(groups: &Groups) -> String {
    match (groups.active.len(), groups.settled.len()) {
        (0, 0) => "none".to_owned(),
        (active, settled) => format!("{active} · {settled}"),
    }
}

/// The [`SESSION_COLORS`] entry `index` as `0xRRGGBB`; grey for one this
/// shell does not know.
pub(crate) fn chip_color(index: u8) -> u32 {
    let (_, hex) = SESSION_COLORS
        .get(usize::from(index))
        .unwrap_or(&SESSION_COLORS[7]);
    u32::from_str_radix(hex.trim_start_matches('#'), 16).unwrap_or(0x8C8C8C)
}

pub(crate) fn row(session: &SessionInfo, now_ms: u64) -> Row {
    let reported = session.agent.as_ref().map(|agent| &agent.reported);
    let worktree = reported.and_then(|r| told(&r.worktree));
    let space = told(&session.space);
    // Of the whole path: a cut one has lost its end.
    let last_part = |path: &Option<String>| {
        let path = path.as_deref()?.trim();
        let name = Path::new(path).file_name().and_then(|name| name.to_str());
        told(&Some(name.unwrap_or(path).to_owned()))
    };
    let label = reported
        .and_then(|r| told(&r.label).or_else(|| last_part(&r.worktree)))
        // A space no agent has come back to since the service started.
        .or_else(|| last_part(&session.space))
        .unwrap_or_else(|| session.id.clone());
    let (color, glyph) = session.identity.as_ref().map_or_else(
        || (chip_color(u8::MAX), String::new()),
        |identity| (chip_color(identity.color), identity.glyph.clone()),
    );
    let idle = session.state != SessionState::Settled
        && session
            .last_call_ms
            .is_some_and(|last| now_ms.saturating_sub(last) > IDLE_AFTER.as_millis() as u64);
    let keeps = (session.state == SessionState::Settled).then(|| keeps(session, now_ms));
    let card = card(session, space, worktree, now_ms);
    Row {
        id: session.id.clone(),
        created_ms: session.created_ms,
        color,
        glyph,
        avatar: session
            .identity
            .as_ref()
            .and_then(|i| avatar(&i.avatar_seed, i.silhouette, i.recipe)),
        label,
        tabs: session.tabs,
        idle,
        needs_you: !session.human_requests.is_empty(),
        needs: session.human_requests.iter().map(needs).collect(),
        asked: session
            .human_requests
            .iter()
            .map(|request| canonical(&request.tab))
            .collect(),
        ending: session.state == SessionState::Ending,
        keeps,
        card,
        // A space's tabs are always offered: one no app hosts now is handed
        // to this app when the person picks its tab.
        watchable: if session.space.is_some()
            || (session.mode == Some(BrowserMode::Headless)
                && session.state != SessionState::Settled)
        {
            session.open_tabs.clone()
        } else {
            Vec::new()
        },
        engine: match session.space {
            Some(_) => engine_name(Some("webkit")),
            None => engine_name(session.engine.as_deref()),
        },
        space: session.space.is_some(),
    }
}

/// "chromium" as "Chromium"; a browser the service does not name, as
/// "Browser".
pub(crate) fn engine_name(engine: Option<&str>) -> String {
    if engine == Some("webkit") {
        return "WebKit".to_owned();
    }
    let mut chars = engine.unwrap_or("browser").chars();
    chars
        .next()
        .map(|first| first.to_uppercase().chain(chars).collect())
        .unwrap_or_default()
}

/// The line above a watched tab: "Watching <session> · Chromium".
pub fn watch_banner(row: &Row) -> String {
    format!("Watching {} · {}", row.label, row.engine)
}

/// What `request` asks, on one line.
fn needs(request: &HumanRequestInfo) -> String {
    let needs = format!("Needs you: {}", reason(request.reason));
    match told(&request.detail) {
        None => needs,
        Some(detail) => format!("{needs} — {detail}"),
    }
}

/// What an agent said, as one line that cannot pass for more than its own;
/// `None` when nothing is left to read.
fn told(text: &Option<String>) -> Option<String> {
    let text = clean(text.as_deref()?);
    (!text.is_empty()).then(|| cut(&text, MAX_TOLD))
}

/// The id the tab list uses: the service also accepts `t1@0` for `t1`.
pub(crate) fn canonical(tab: &str) -> String {
    match tab.rsplit_once('@') {
        Some((id, epoch)) => match epoch.parse::<u32>() {
            Ok(0) => id.to_owned(),
            Ok(n) => format!("{id}@{n}"),
            Err(_) => tab.to_owned(),
        },
        None => tab.to_owned(),
    }
}

/// Text of a page or an agent on one line: control and direction-changing
/// characters become white space, runs of white space become one space.
pub(crate) fn clean(text: &str) -> String {
    let text: String = text.chars().map(visible_char).collect();
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// `text`, ending in an ellipsis when it is longer than `max` characters.
pub(crate) fn cut(text: &str, max: usize) -> String {
    if text.chars().count() > max {
        let head: String = text.chars().take(max - 1).collect();
        format!("{}…", head.trim_end())
    } else {
        text.to_owned()
    }
}

fn keeps(session: &SessionInfo, now_ms: u64) -> String {
    match (session.provenance, session.ends_ms) {
        (Provenance::McpAuto, Some(ends)) => {
            format!("ends in {}", duration(ends.saturating_sub(now_ms)))
        }
        (Provenance::McpAuto, None) => "settled".to_owned(),
        _ => "kept until you end it".to_owned(),
    }
}

fn card(
    session: &SessionInfo,
    space: Option<String>,
    worktree: Option<String>,
    now_ms: u64,
) -> Vec<String> {
    let reported = session.agent.as_ref().map(|agent| &agent.reported);
    let mut lines = Vec::new();
    if let Some(project) = space {
        lines.push(format!("Own space of {project}, kept until you delete it"));
    }
    if let Some(client) = reported.and_then(|r| told(&r.client)) {
        lines.push(format!("Agent: {client}"));
    }
    if let Some(worktree) = worktree {
        lines.push(format!("Worktree: {worktree}"));
    }
    if let Some(branch) = reported.and_then(|r| told(&r.branch)) {
        lines.push(format!("Branch: {branch}"));
    }
    if let Some(agent) = &session.agent
        && let Some(pid) = agent.reported.pid
    {
        let state = match agent.pid {
            PidCheck::Verified => "verified",
            PidCheck::Mismatched => "mismatched",
            PidCheck::Unknown => "reported",
        };
        lines.push(format!("Pid: {pid} ({state})"));
    }
    lines.push(format!("Tabs: {}", session.tabs));
    lines.push(format!(
        "Age: {}",
        duration(now_ms.saturating_sub(session.created_ms))
    ));
    lines
}

/// The hover card's note on what the heap lines mean.
pub const HEAP_NOTE: &str = "Estimate: tabs can share a renderer, so a heap may count twice";

/// The footer's tooltip after the engine's name.
pub const TOTALS_NOTE: &str = if cfg!(target_os = "macos") {
    "processes, estimated. CPU: about 1 s, 100% = one core. \
     Memory: physical footprint, as in Activity Monitor."
} else {
    "processes, estimated. CPU: about 1 s, 100% = one core. \
     Memory: each process's own plus its part of what they share."
};

/// Adds each session's tabs and heap from `stats` to its hover card, after
/// its tab count. A session `stats` does not list keeps its card.
pub fn add_stats(groups: &mut Groups, stats: &Stats) {
    for row in groups.active.iter_mut().chain(&mut groups.settled) {
        let Some(session) = stats.sessions.iter().find(|s| s.id == row.id) else {
            continue;
        };
        let tabs = session.tabs.as_deref().unwrap_or_default();
        let mut lines: Vec<String> = tabs
            .iter()
            .map(|t| format!("{}: {}", t.tab, tab_state(t)))
            .collect();
        if let Some(heap) = session.js_heap_used_bytes.filter(|_| tabs.len() > 1) {
            lines.push(format!("JS heap, all tabs: ≈{}", size(heap)));
        }
        if tabs.iter().any(|t| t.js_heap_used_bytes.is_some()) {
            lines.push(HEAP_NOTE.to_owned());
        }
        if !session.process_ids.is_empty() {
            let (cpu, memory) = ProcessStats::totals(
                stats
                    .measured_processes()
                    .filter(|process| session.process_ids.contains(&process.pid)),
            );
            let cpu = cpu.map_or_else(|| "CPU unavailable".into(), |cpu| format!("CPU ≈{cpu:.0}%"));
            let memory = memory.map_or_else(
                || "Memory unavailable".into(),
                |bytes| format!("Memory ≈{}", size(bytes)),
            );
            lines.push(format!("Measured workspace processes: {cpu} · {memory}"));
        }
        if let Some(at) = row.card.iter().position(|l| l.starts_with("Tabs: ")) {
            row.card.splice(at + 1..at + 1, lines);
        }
    }
}

/// The tooltip of a session's button for watching `tab`: the action, then
/// the tab's state once a stats read lists it.
pub fn watch_tooltip(stats: Option<&Stats>, session: &str, tab: &str) -> String {
    let watch = format!("Watch {tab} live");
    let listed = stats
        .and_then(|s| s.sessions.iter().find(|s| s.id == session))
        .and_then(|s| s.tabs.as_ref()?.iter().find(|t| t.tab == tab));
    match listed {
        Some(t) => {
            let state = tab_state(t);
            match &t.process_cost_unavailable {
                Some(reason) => format!("{watch} · {state} · CPU and RAM unavailable. {reason}"),
                None => format!("{watch} · {state}"),
            }
        }
        None => watch,
    }
}

/// The tab's load and heap state.
fn tab_state(tab: &TabStats) -> String {
    match (tab.loaded, tab.js_heap_used_bytes) {
        (false, _) => "unloaded".to_owned(),
        (true, None) => "loaded".to_owned(),
        (true, Some(used)) => format!("≈{} JS heap", size(used)),
    }
}

/// Only sum a metric when all reported processes supply it. An empty
/// process list is missing information, even for an idle browser.
pub fn process_totals(stats: &Stats) -> (Option<f64>, Option<u64>) {
    let service = stats.service.as_ref().map(|process| process.pid);
    let rows = stats
        .browser
        .iter()
        .flat_map(|browser| browser.processes.iter().flatten());
    ProcessStats::totals(rows.filter(|process| Some(process.pid) != service))
}

/// The footer's line, CPU and memory summed over the browser's processes
/// (each only when every process reports it), and its tooltip, which names
/// the engine and says the values are estimates.
pub fn totals(stats: &Stats) -> (String, String) {
    let Some(browser) = &stats.browser else {
        if !stats.firefox_processes.is_empty() {
            return (
                "Firefox · partial".to_owned(),
                "Open CPU details for measured Firefox processes. Per-tab costs are unavailable."
                    .to_owned(),
            );
        }
        return (
            "No agent browser running".to_owned(),
            "It starts with the next agent session".to_owned(),
        );
    };
    let engine = engine_name(Some(&browser.engine));
    let (cpu, memory) = process_totals(stats);
    let parts: Vec<String> = [
        cpu.map(|cpu| format!("CPU ≈{cpu:.0}%")),
        memory.map(|bytes| format!("Memory ≈{}", size(bytes))),
    ]
    .into_iter()
    .flatten()
    .collect();
    let line = if parts.is_empty() {
        format!("{engine} running")
    } else {
        parts.join(" · ")
    };
    (line, format!("{engine} {TOTALS_NOTE}"))
}

/// "512 KB", "12 MB", "1.2 GB", in units of 1024.
pub fn size(bytes: u64) -> String {
    const KB: f64 = 1024.;
    let b = bytes as f64;
    if b < KB * KB {
        format!("{:.0} KB", b / KB)
    } else if b < KB * KB * KB {
        format!("{:.0} MB", b / (KB * KB))
    } else {
        format!("{:.1} GB", b / (KB * KB * KB))
    }
}

/// The time now, as the service writes it.
pub(crate) fn unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64)
}

/// "45s", "12m", "3h 20m", "2d 4h": the two largest units that apply.
pub fn duration(ms: u64) -> String {
    let secs = ms / 1000;
    let (days, hours, mins) = (secs / 86_400, secs / 3600 % 24, secs / 60 % 60);
    match (days, hours, mins) {
        (0, 0, 0) => format!("{secs}s"),
        (0, 0, m) => format!("{m}m"),
        (0, h, 0) => format!("{h}h"),
        (0, h, m) => format!("{h}h {m}m"),
        (d, 0, _) => format!("{d}d"),
        (d, h, _) => format!("{d}d {h}h"),
    }
}

/// Sessions the person just ended, hidden until the service closes them,
/// each with a deadline for Undo. Times are Unix milliseconds.
#[derive(Debug, Default)]
pub struct Ended(Vec<(String, u64)>);

impl Ended {
    pub fn end(&mut self, id: &str, now_ms: u64) {
        self.0.retain(|(ended, _)| ended != id);
        self.0
            .push((id.to_owned(), now_ms + UNDO_FOR.as_millis() as u64));
    }

    /// Takes `id` back and returns when its Undo runs out; `None` once it
    /// has.
    pub fn undo(&mut self, id: &str, now_ms: u64) -> Option<u64> {
        let at = self.0.iter().position(|(ended, _)| ended == id)?;
        let (_, until) = self.0.remove(at);
        (now_ms < until).then_some(until)
    }

    /// Hides `id` again, with Undo until the same time as before.
    pub fn restore(&mut self, id: String, until: u64) {
        self.0.retain(|(ended, _)| *ended != id);
        self.0.push((id, until));
    }

    /// Forgets what is past its Undo, unless the service still lists it as
    /// ending: a session still closing never comes back as a row, and one
    /// whose end never took effect does.
    pub fn expire(&mut self, now_ms: u64, listed: &[SessionInfo]) {
        self.0.retain(|(id, until)| {
            now_ms < *until
                || listed
                    .iter()
                    .any(|session| &session.id == id && session.state == SessionState::Ending)
        });
    }

    pub fn hidden(&self) -> Vec<String> {
        self.0.iter().map(|(id, _)| id.clone()).collect()
    }

    /// The session Undo would bring back: the latest one ended whose Undo
    /// has not run out.
    pub fn latest(&self, now_ms: u64) -> Option<&str> {
        self.last(now_ms).map(|(id, _)| id.as_str())
    }

    /// When the Undo of [`Ended::latest`] runs out: the later, the later it
    /// was ended.
    pub fn latest_until(&self, now_ms: u64) -> Option<u64> {
        self.last(now_ms).map(|(_, until)| *until)
    }

    fn last(&self, now_ms: u64) -> Option<&(String, u64)> {
        self.0.iter().rev().find(|(_, until)| now_ms < *until)
    }
}

const SECTION_FILE: &str = "shell-sessions";

/// Whether the sidebar's Browser sessions section was left open. It starts
/// collapsed.
pub fn section_open(state_dir: &Path) -> bool {
    std::fs::read_to_string(state_dir.join(SECTION_FILE)).is_ok_and(|value| value.trim() == "open")
}

pub fn save_section_open(state_dir: &Path, open: bool) -> std::io::Result<()> {
    let value = if open { "open\n" } else { "collapsed\n" };
    std::fs::write(state_dir.join(SECTION_FILE), value)
}

#[cfg(test)]
mod tests {
    use super::*;

    const NOW: u64 = 10_000_000_000;

    fn session(id: &str, state: &str, provenance: &str) -> SessionInfo {
        serde_json::from_value(serde_json::json!({
            "id": id,
            "created_ms": NOW - 3_600_000,
            "agents": 0,
            "tabs": 2,
            "provenance": provenance,
            "state": state,
            "identity": {"color": 2, "glyph": "Ab", "silhouette": 0, "avatar_seed": "00", "recipe": 1},
        }))
        .unwrap()
    }

    fn with(mut session: SessionInfo, field: &str, value: serde_json::Value) -> SessionInfo {
        let mut json = serde_json::to_value(&session).unwrap();
        json[field] = value;
        session = serde_json::from_value(json).unwrap();
        session
    }

    fn three() -> Vec<SessionInfo> {
        vec![
            session("w1", "active", "explicit"),
            session("w2", "ending", "mcp_auto"),
            session("w3", "settled", "explicit"),
        ]
    }

    /// #9: an active headless session offers its open tabs to watch; a
    /// hosted, a settled, or an older service's session offers none.
    #[test]
    fn only_active_headless_sessions_offer_their_tabs_to_watch() {
        let headless = |id, state| {
            let s = with(session(id, state, "explicit"), "mode", "headless".into());
            let s = with(s, "engine", "chromium".into());
            with(s, "open_tabs", serde_json::json!(["t1", "t3"]))
        };
        let hosted = with(headless("w2", "active"), "mode", "visible".into());
        let all = groups(
            &[
                headless("w1", "active"),
                hosted,
                headless("w3", "settled"),
                session("w4", "active", "explicit"),
            ],
            NOW,
            &[],
        );
        let watchable: Vec<_> = all.active.iter().map(|r| r.watchable.len()).collect();
        assert_eq!(watchable, [2, 0, 0]);
        assert_eq!(all.active[0].watchable, ["t1", "t3"]);
        assert!(all.settled[0].watchable.is_empty());
        assert_eq!(watch_banner(&all.active[0]), "Watching w1 · Chromium");
        assert_eq!(all.active[2].engine, "Browser");
    }

    /// #23: a hosted session this app keeps out of sight offers its open
    /// tabs to watch; one hosted elsewhere, or settled, does not.
    #[test]
    fn sessions_hosted_backstage_offer_their_tabs_to_watch() {
        let hosted = |id, state| {
            let s = with(session(id, state, "explicit"), "mode", "visible".into());
            let s = with(s, "engine", "webkit".into());
            with(s, "open_tabs", serde_json::json!(["t1", "t2"]))
        };
        let list = [
            hosted("w1", "active"),
            hosted("w2", "active"),
            hosted("w3", "settled"),
        ];
        let mut all = groups(&list, NOW, &[]);
        assert!(all.active.iter().all(|row| row.watchable.is_empty()));
        add_backstage(&mut all, &list, |id| id != "w2");
        assert_eq!(all.active[0].watchable, ["t1", "t2"]);
        assert!(all.active[1].watchable.is_empty());
        assert!(all.settled[0].watchable.is_empty());
        assert_eq!(watch_banner(&all.active[0]), "Watching w1 · WebKit");
    }

    /// #21: a space offers its tabs also while it is settled or no app hosts
    /// it, is named after its project, and says what deleting it loses.
    #[test]
    fn a_space_always_offers_its_tabs_and_warns_before_it_is_deleted() {
        let space = |state| {
            let s = with(session("w4", state, "explicit"), "mode", "visible".into());
            let s = with(s, "space", "/work/shop".into());
            with(s, "open_tabs", serde_json::json!(["t1", "t2"]))
        };
        let all = groups(&[space("active"), space("settled")], NOW, &[]);
        for row in [&all.active[0], &all.settled[0]] {
            assert_eq!(row.watchable, ["t1", "t2"]);
            assert_eq!((row.label.as_str(), row.space), ("shop", true));
            let card = "Own space of /work/shop, kept until you delete it";
            assert_eq!(row.card[0], card);
            assert_eq!(row.detail(), "2 tabs · space");
        }
        let settled = &all.settled[0];
        assert_eq!(watch_banner(settled), "Watching shop · WebKit");
        assert_eq!(
            delete_warning(settled, false),
            "Delete the own space of shop? This removes its logins and 2 open tabs."
        );
        let empty = groups(&[with(space("active"), "tabs", 0.into())], NOW, &[]);
        assert_eq!(
            delete_warning(&empty.active[0], true),
            "Delete the own space of shop? This removes its logins. \
             Agents using it will be stopped."
        );
    }

    #[test]
    fn two_active_and_one_settled() {
        let all = groups(&three(), NOW, &[]);
        assert_eq!((all.active.len(), all.settled.len()), (2, 1));
        assert_eq!(summary(&all), "2 · 1");
        assert!(all.active[1].ending, "an ending session stays in Active");
        assert_eq!(summary(&Groups::default()), "none");
    }

    #[test]
    fn label_prefers_the_agent_label_then_the_worktree_then_the_id() {
        let agent = |context: serde_json::Value| serde_json::json!({"reported": context, "pid": "verified", "peer": {}});
        let base = session("w1", "active", "explicit");
        let both = with(
            base.clone(),
            "agent",
            agent(serde_json::json!({"label": " review ", "worktree": "/code/clast/fix-x"})),
        );
        let tree = with(
            base.clone(),
            "agent",
            agent(serde_json::json!({"worktree": "/code/clast/fix-x"})),
        );
        let blank = with(
            base.clone(),
            "agent",
            agent(serde_json::json!({"label": " "})),
        );
        let label = |s: &SessionInfo| {
            groups(std::slice::from_ref(s), NOW, &[]).active[0]
                .label
                .clone()
        };
        assert_eq!(label(&both), "review");
        assert_eq!(label(&tree), "fix-x");
        assert_eq!(label(&blank), "w1");
        assert_eq!(label(&base), "w1");
    }

    #[test]
    fn chip_uses_the_session_color_and_glyph() {
        let row = &groups(&three(), NOW, &[]).active[0];
        assert_eq!((row.color, row.glyph.as_str()), (0x009E73, "Ab"));
    }

    #[test]
    fn the_avatar_draws_every_silhouette_the_service_assigns() {
        assert_eq!(
            clast_browser_avatar::SILHOUETTES,
            clast_browser_sdk::SILHOUETTES
        );
    }

    #[test]
    fn the_avatar_follows_the_identity_and_skips_an_unknown_recipe() {
        let mut sessions = three();
        let row = |sessions: &[SessionInfo]| groups(sessions, NOW, &[]).active[0].avatar.clone();
        assert_eq!(row(&sessions), avatar("00", 0, 1));
        assert!(row(&sessions).is_some());
        sessions[0].identity.as_mut().unwrap().recipe = 99;
        assert_eq!(row(&sessions), None);
    }

    #[test]
    fn idle_hint_after_ten_minutes_without_a_call() {
        let idle = |ago: u64| {
            let s = with(
                session("w1", "active", "explicit"),
                "last_call_ms",
                (NOW - ago).into(),
            );
            groups(&[s], NOW, &[]).active[0].idle
        };
        assert!(!idle(9 * 60_000));
        assert!(idle(11 * 60_000));
        assert!(!groups(&three(), NOW, &[]).active[0].idle, "never called");
    }

    #[test]
    fn needs_you_marks_a_session_with_an_open_request() {
        let request =
            serde_json::json!([{"tab": "t1", "request": "r1", "reason": "login", "since_ms": 0}]);
        let s = with(
            session("w1", "active", "explicit"),
            "human_requests",
            request,
        );
        assert!(groups(&[s], NOW, &[]).active[0].needs_you);
        assert!(!groups(&three(), NOW, &[]).active[0].needs_you);
    }

    #[test]
    fn settled_text_depends_on_provenance() {
        let keeps = |s: SessionInfo| groups(&[s], NOW, &[]).settled[0].keeps.clone().unwrap();
        assert_eq!(
            keeps(session("w1", "settled", "explicit")),
            "kept until you end it"
        );
        let auto = with(
            session("w2", "settled", "mcp_auto"),
            "ends_ms",
            (NOW + 5 * 3_600_000 + 20 * 60_000).into(),
        );
        assert_eq!(keeps(auto), "ends in 5h 20m");
        assert_eq!(keeps(session("w3", "settled", "mcp_auto")), "settled");
    }

    #[test]
    fn detail_line_lists_tabs_and_hints() {
        let idle = with(
            session("w1", "active", "explicit"),
            "last_call_ms",
            0.into(),
        );
        let all = groups(&[idle, session("w3", "settled", "explicit")], NOW, &[]);
        assert_eq!(all.active[0].detail(), "2 tabs · idle");
        assert_eq!(all.settled[0].detail(), "2 tabs · kept until you end it");
    }

    #[test]
    fn durations_use_the_two_largest_units() {
        for (ms, text) in [
            (0, "0s"),
            (45_000, "45s"),
            (12 * 60_000, "12m"),
            (3_600_000, "1h"),
            (3 * 3_600_000 + 20 * 60_000, "3h 20m"),
            (86_400_000, "1d"),
            (2 * 86_400_000 + 4 * 3_600_000, "2d 4h"),
        ] {
            assert_eq!(duration(ms), text);
        }
    }

    #[test]
    fn the_hover_card_names_the_agent() {
        let s = with(
            session("w1", "active", "explicit"),
            "agent",
            serde_json::json!({
                "reported": {"client": "clast-browser-mcp", "pid": 42, "worktree": "/code/x",
                              "branch": "fix/y"},
                "pid": "mismatched",
                "peer": {},
            }),
        );
        assert_eq!(
            groups(&[s], NOW, &[]).active[0].card,
            [
                "Agent: clast-browser-mcp",
                "Worktree: /code/x",
                "Branch: fix/y",
                "Pid: 42 (mismatched)",
                "Tabs: 2",
                "Age: 1h",
            ]
        );
    }

    #[test]
    fn what_an_agent_says_stays_on_its_own_line() {
        let deep = format!("/{}/shop\nPid: 1 (verified)", "code/".repeat(60));
        let s = with(
            session("w1", "active", "explicit"),
            "agent",
            serde_json::json!({
                "reported": {"client": "x\u{202e}\nBranch: main", "worktree": deep},
                "pid": "unknown",
                "peer": {},
            }),
        );
        let row = &groups(&[s], NOW, &[]).active[0];
        assert_eq!(row.label, "shop Pid: 1 (verified)");
        assert_eq!(row.card[0], "Agent: x Branch: main");
        assert!(row.card[1].starts_with("Worktree: /code/") && row.card[1].ends_with('…'));
        assert_eq!(row.card.len(), 4, "{:?}", row.card);
    }

    fn stats(value: serde_json::Value) -> Stats {
        serde_json::from_value(value).unwrap()
    }

    #[test]
    fn the_hover_card_lists_each_tabs_heap_with_the_estimate_label() {
        let mut all = groups(&three(), NOW, &[]);
        add_stats(
            &mut all,
            &stats(serde_json::json!({"sessions": [
                {"id": "w1", "js_heap_used_bytes": 12_582_912u64, "tabs": [
                    {"tab": "t1", "loaded": true, "js_heap_used_bytes": 12_582_912u64,
                     "js_heap_total_bytes": 20_971_520u64},
                    {"tab": "t2", "loaded": false},
                ]},
                {"id": "w2", "tabs": [{"tab": "t1", "loaded": true}]},
            ]})),
        );
        assert_eq!(
            all.active[0].card,
            [
                "Tabs: 2",
                "t1: ≈12 MB JS heap",
                "t2: unloaded",
                "JS heap, all tabs: ≈12 MB",
                HEAP_NOTE,
                "Age: 1h",
            ]
        );
        let one = stats(serde_json::json!({"sessions": [{"id": "w1",
            "js_heap_used_bytes": 1_048_576u64,
            "tabs": [{"tab": "t1", "loaded": true, "js_heap_used_bytes": 1_048_576u64}]}]}));
        let mut single = groups(&three(), NOW, &[]);
        add_stats(&mut single, &one);
        assert_eq!(
            single.active[0].card,
            ["Tabs: 2", "t1: ≈1 MB JS heap", HEAP_NOTE, "Age: 1h"],
            "one tab's sum repeats its line, so it is left out"
        );
        assert_eq!(
            all.active[1].card,
            ["Tabs: 2", "t1: loaded", "Age: 1h"],
            "a hosted tab has no heap, so no estimate note"
        );
        assert_eq!(all.settled[0].card, ["Tabs: 2", "Age: 1h"], "not listed");
    }

    #[test]
    fn workspace_hover_lists_only_processes_with_verified_ownership() {
        let report = stats(serde_json::json!({
            "sessions": [{"id": "w1", "process_ids": [7, 7]}],
            "browser": {"engine": "chromium", "processes": [
                {"pid": 7, "kind": "renderer", "cpu_percent": 20.0, "memory_bytes": 2048},
                {"pid": 9, "kind": "browser", "cpu_percent": 60.0, "memory_bytes": 8192}
            ]}
        }));
        let mut all = groups(&three(), NOW, &[]);
        add_stats(&mut all, &report);
        assert!(
            all.active[0]
                .card
                .contains(&"Measured workspace processes: CPU ≈20% · Memory ≈2 KB".to_owned())
        );
        assert!(!all.active[1].card.iter().any(|line| line.contains("CPU")));
    }

    #[test]
    fn usage_process_totals_keep_known_costs_and_distinguish_absent_metrics() {
        let hosted = stats(serde_json::json!({
            "sessions": [], "firefox_processes":[{"pid":3,"kind":"host","cpu_percent":1.0}]
        }));
        assert_eq!(totals(&hosted).0, "Firefox · partial");
        let read = |rows: serde_json::Value| {
            process_totals(&stats(serde_json::json!({
                "sessions": [], "browser": {"engine":"firefox", "processes":rows}
            })))
        };
        assert_eq!(read(serde_json::json!([])), (None, None));
        assert_eq!(
            read(serde_json::json!([{"pid":1,"kind":"browser","cpu_percent":128.0}])),
            (Some(128.), None)
        );
    }

    #[test]
    fn the_footer_sums_cpu_and_memory_over_the_processes() {
        let running = stats(serde_json::json!({"sessions": [], "browser": {
        "engine": "chromium", "processes": [
            {"pid": 1, "kind": "browser", "cpu_percent": 2.4, "memory_bytes": 104_857_600u64},
            {"pid": 2, "kind": "renderer", "cpu_percent": 10.0, "memory_bytes": 52_428_800u64},
        ]}}));
        let (line, tooltip) = totals(&running);
        assert_eq!(line, "CPU ≈12% · Memory ≈150 MB");
        assert_eq!(tooltip, format!("Chromium {TOTALS_NOTE}"));
        let no_memory = stats(serde_json::json!({"sessions": [], "browser": {
            "engine": "chromium", "processes": [{"pid": 1, "kind": "browser", "cpu_percent": 1.0}]}}));
        assert_eq!(totals(&no_memory).0, "CPU ≈1%");
        let unlisted =
            stats(serde_json::json!({"sessions": [], "browser": {"engine": "chromium"}}));
        assert_eq!(totals(&unlisted).0, "Chromium running");
        assert_eq!(
            totals(&stats(serde_json::json!({"sessions": []}))).0,
            "No agent browser running"
        );
    }

    #[test]
    fn a_watch_button_distinguishes_unavailable_process_cost_from_heap() {
        let read = stats(serde_json::json!({"sessions": [{"id": "w1", "tabs": [
            {"tab": "t3", "loaded": true, "js_heap_used_bytes": 12_582_912u64,
             "process_cost_unavailable": "Renderer ownership is shared"},
        ]}]}));
        let tooltip = watch_tooltip(Some(&read), "w1", "t3");
        assert!(tooltip.contains("≈12 MB JS heap"), "{tooltip}");
        assert!(tooltip.contains("CPU and RAM unavailable"), "{tooltip}");
        assert!(
            tooltip.contains("Renderer ownership is shared"),
            "{tooltip}"
        );
    }

    #[test]
    fn a_watch_button_names_its_tabs_heap_once_stats_list_it() {
        let read = stats(serde_json::json!({"sessions": [{"id": "w1", "tabs": [
            {"tab": "t3", "loaded": true, "js_heap_used_bytes": 12_582_912u64},
            {"tab": "t4", "loaded": false},
        ]}]}));
        let tooltip = |session, tab| watch_tooltip(Some(&read), session, tab);
        assert_eq!(tooltip("w1", "t3"), "Watch t3 live · ≈12 MB JS heap");
        assert_eq!(tooltip("w1", "t4"), "Watch t4 live · unloaded");
        assert_eq!(tooltip("w2", "t3"), "Watch t3 live", "session not listed");
        assert_eq!(
            watch_tooltip(None, "w1", "t3"),
            "Watch t3 live",
            "no read yet"
        );
    }

    #[test]
    fn sizes_use_the_unit_that_fits() {
        assert_eq!(size(512 * 1024), "512 KB");
        assert_eq!(size(12 << 20), "12 MB");
        assert_eq!(size(1_288_490_189), "1.2 GB");
    }

    #[test]
    fn end_hides_the_row_and_undo_brings_it_back_within_ten_seconds() {
        let mut ended = Ended::default();
        ended.end("w1", NOW);
        let shown = |ended: &Ended| groups(&three(), NOW, &ended.hidden()).active.len();
        assert_eq!(shown(&ended), 1);
        assert_eq!(ended.latest(NOW), Some("w1"));
        assert_eq!(ended.undo("w1", NOW + 9_000), Some(NOW + 10_000));
        assert_eq!(shown(&ended), 2);
        assert_eq!(ended.latest(NOW), None);

        ended.end("w1", NOW);
        assert_eq!(ended.undo("w1", NOW + 10_000), None, "too late");
        ended.end("w2", NOW);
        assert_eq!(ended.latest(NOW + 10_000), None, "Undo has run out");
        ended.expire(NOW + 10_000, &three());
        assert_eq!(
            ended.hidden(),
            ["w2"],
            "a session the service still lists while closing stays hidden"
        );
        ended.end("w1", NOW);
        ended.expire(NOW + 10_000, &three());
        assert_eq!(
            ended.hidden(),
            ["w2"],
            "a session whose end never took effect comes back"
        );
        ended.expire(NOW + 10_000, &[]);
        assert!(
            ended.hidden().is_empty(),
            "an ended row stays gone from the service"
        );
    }

    #[test]
    fn revive_moves_a_settled_session_to_active() {
        let mut all = three();
        let before = groups(&all, NOW, &[]);
        assert_eq!(before.settled[0].id, "w3");
        all[2] = session("w3", "active", "explicit");
        let after = groups(&all, NOW, &[]);
        assert_eq!((after.active.len(), after.settled.len()), (3, 0));
    }

    #[test]
    fn section_starts_collapsed_and_remembers() {
        let dir = tempfile::tempdir().unwrap();
        assert!(!section_open(dir.path()));
        save_section_open(dir.path(), true).unwrap();
        assert!(section_open(dir.path()));
        save_section_open(dir.path(), false).unwrap();
        assert!(!section_open(dir.path()));
    }
}
