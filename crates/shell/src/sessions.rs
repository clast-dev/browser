//! What the sidebar's Browser sessions section shows, from the service's
//! [`SessionInfo`] list. The GPUI code only draws these values.

use std::path::Path;
use std::time::Duration;

use clast_browser_avatar::{Shape, avatar};
use clast_browser_sdk::{
    BrowserMode, PidCheck, Provenance, SESSION_COLORS, SessionInfo, SessionState,
};

/// A session with no agent call for this long shows an "idle" hint.
pub const IDLE_AFTER: Duration = Duration::from_secs(10 * 60);

/// How long a row stays gone, with an Undo, after End. The service waits
/// as long before it closes the session.
pub const UNDO_FOR: Duration = Duration::from_secs(10);

/// How often the open window reads the session list.
pub const POLL_EVERY: Duration = Duration::from_secs(5);

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Row {
    pub id: String,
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
}

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Groups {
    pub active: Vec<Row>,
    pub settled: Vec<Row>,
}

impl Row {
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
            self.keeps.clone(),
        ];
        std::iter::once(tabs)
            .chain(hints.into_iter().flatten())
            .collect::<Vec<_>>()
            .join(" · ")
    }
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

/// The header's text: active and settled counts, or nothing to count.
pub fn summary(groups: &Groups) -> String {
    match (groups.active.len(), groups.settled.len()) {
        (0, 0) => "none".to_owned(),
        (active, settled) => format!("{active} · {settled}"),
    }
}

fn row(session: &SessionInfo, now_ms: u64) -> Row {
    let reported = session.agent.as_ref().map(|agent| &agent.reported);
    let name = |text: &Option<String>| {
        text.as_deref()
            .map(str::trim)
            .filter(|text| !text.is_empty())
            .map(str::to_owned)
    };
    let worktree = reported.and_then(|r| name(&r.worktree));
    let worktree_name = worktree.as_deref().map(|path| {
        Path::new(path)
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or(path)
            .to_owned()
    });
    let label = reported
        .and_then(|r| name(&r.label))
        .or(worktree_name)
        .unwrap_or_else(|| session.id.clone());
    let (color, glyph) = session.identity.as_ref().map_or_else(
        || (SESSION_COLORS[7].1, String::new()),
        |identity| {
            let hex = SESSION_COLORS
                .get(usize::from(identity.color))
                .unwrap_or(&SESSION_COLORS[7])
                .1;
            (hex, identity.glyph.clone())
        },
    );
    let idle = session.state != SessionState::Settled
        && session
            .last_call_ms
            .is_some_and(|last| now_ms.saturating_sub(last) > IDLE_AFTER.as_millis() as u64);
    let keeps = (session.state == SessionState::Settled).then(|| keeps(session, now_ms));
    let card = card(session, reported, worktree.as_deref(), now_ms);
    Row {
        id: session.id.clone(),
        color: u32::from_str_radix(color.trim_start_matches('#'), 16).unwrap_or(0x8C8C8C),
        glyph,
        avatar: session
            .identity
            .as_ref()
            .and_then(|i| avatar(&i.avatar_seed, i.silhouette, i.recipe)),
        label,
        tabs: session.tabs,
        idle,
        needs_you: !session.human_requests.is_empty(),
        ending: session.state == SessionState::Ending,
        keeps,
        card,
        watchable: if session.mode == Some(BrowserMode::Headless)
            && session.state != SessionState::Settled
        {
            session.open_tabs.clone()
        } else {
            Vec::new()
        },
        engine: engine_name(session.engine.as_deref()),
    }
}

/// "chromium" as "Chromium"; a browser the service does not name, as
/// "Browser".
fn engine_name(engine: Option<&str>) -> String {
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
    reported: Option<&clast_browser_sdk::AgentContext>,
    worktree: Option<&str>,
    now_ms: u64,
) -> Vec<String> {
    let mut lines = Vec::new();
    if let Some(client) = reported.and_then(|r| r.client.as_deref()) {
        lines.push(format!("Agent: {client}"));
    }
    if let Some(worktree) = worktree {
        lines.push(format!("Worktree: {worktree}"));
    }
    if let Some(branch) = reported.and_then(|r| r.branch.as_deref()) {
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

    /// Takes `id` back; false once its Undo has run out.
    pub fn undo(&mut self, id: &str, now_ms: u64) -> bool {
        let Some(at) = self.0.iter().position(|(ended, _)| ended == id) else {
            return false;
        };
        let (_, until) = self.0.remove(at);
        now_ms < until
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
        self.0
            .iter()
            .rev()
            .find(|(_, until)| now_ms < *until)
            .map(|(id, _)| id.as_str())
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
    fn end_hides_the_row_and_undo_brings_it_back_within_ten_seconds() {
        let mut ended = Ended::default();
        ended.end("w1", NOW);
        let shown = |ended: &Ended| groups(&three(), NOW, &ended.hidden()).active.len();
        assert_eq!(shown(&ended), 1);
        assert_eq!(ended.latest(NOW), Some("w1"));
        assert!(ended.undo("w1", NOW + 9_000));
        assert_eq!(shown(&ended), 2);
        assert_eq!(ended.latest(NOW), None);

        ended.end("w1", NOW);
        assert!(!ended.undo("w1", NOW + 10_000), "too late");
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
