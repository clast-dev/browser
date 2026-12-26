//! The agent's recent actions on each hosted tab and how each one ended,
//! for the app's per-tab action log. Entries name the action, never the
//! text an agent typed or the page's content.

use std::collections::{HashMap, VecDeque};
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Instant;

use clast_browser_sdk::ErrorCode;
use clast_browser_sdk::host::{HostOp, MouseEvent};

/// How many actions each tab keeps; older ones drop off.
const ACTIONS_KEPT: usize = 50;

/// One agent action as the action log shows it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgentAction {
    /// What the agent did, such as `Click` or `Type 5 characters`.
    pub action: String,
    /// `None` when the action succeeded; otherwise why it failed.
    pub failure: Option<String>,
    /// The same action repeated in a row this many times, at least 1.
    pub count: u32,
}

/// A tab's recent agent actions, oldest first.
#[derive(Default)]
struct Log {
    actions: VecDeque<AgentAction>,
    last: Option<Instant>,
}

/// Each tab's recent agent actions.
#[derive(Default)]
pub(crate) struct ActionLog {
    tabs: Mutex<HashMap<String, Log>>,
    recorded: AtomicU64,
}

impl ActionLog {
    /// Records `op`'s outcome in `tab`'s log; `false` when the log shows no
    /// such operation (reads the service makes for itself, tab lifecycle).
    /// What an agent does in the tab counts as use of it, shown or not.
    pub(crate) fn record(&self, tab: &str, op: &HostOp, failure: Option<ErrorCode>) -> bool {
        let action = describe(op);
        if action.is_some() || uses_unshown(op) {
            let mut tabs = self.tabs.lock().unwrap();
            tabs.entry(tab.to_owned()).or_default().last = Some(Instant::now());
        }
        let Some(action) = action else {
            return false;
        };
        // A file's chunks show only when one is refused: then no upload follows.
        if matches!(op, HostOp::UploadChunk { .. }) && failure.is_none() {
            return false;
        }
        let failure = failure.map(failure_text);
        let mut tabs = self.tabs.lock().unwrap();
        self.recorded.fetch_add(1, Ordering::Relaxed);
        let log = &mut tabs.entry(tab.to_owned()).or_default().actions;
        if let Some(last) = log.back_mut()
            && last.action == action
            && last.failure == failure
        {
            last.count = last.count.saturating_add(1);
            return true;
        }
        if log.len() == ACTIONS_KEPT {
            log.pop_front();
        }
        log.push_back(AgentAction {
            action,
            failure,
            count: 1,
        });
        true
    }

    /// `tab`'s actions, newest first.
    pub(crate) fn recent(&self, tab: &str) -> Vec<AgentAction> {
        self.tabs
            .lock()
            .unwrap()
            .get(tab)
            .map(|log| log.actions.iter().rev().cloned().collect())
            .unwrap_or_default()
    }

    /// When an agent last acted on `tab`.
    pub(crate) fn last(&self, tab: &str) -> Option<Instant> {
        self.tabs.lock().unwrap().get(tab)?.last
    }

    /// How many actions were recorded in any tab so far.
    pub(crate) fn recorded(&self) -> u64 {
        self.recorded.load(Ordering::Relaxed)
    }

    pub(crate) fn forget(&self, tab: &str) {
        self.tabs.lock().unwrap().remove(tab);
    }
}

/// Agent operations the log does not name that still mean an agent works in
/// the tab: a sleep would drop what they filled in, or the refs they read.
fn uses_unshown(op: &HostOp) -> bool {
    matches!(
        op,
        HostOp::Snapshot { .. }
            | HostOp::Mouse { .. }
            | HostOp::BindLogin { .. }
            | HostOp::FillLogin { .. }
    )
}

/// Whether an agent acts in the page with `op`, so what the page asks for
/// next is for the agent.
#[cfg(target_os = "macos")]
pub(crate) fn acts(op: &HostOp) -> bool {
    match op {
        HostOp::Mouse { .. } | HostOp::FillLogin { .. } => true,
        HostOp::Screenshot { .. } | HostOp::SelectTab => false,
        op => describe(op).is_some(),
    }
}

/// The log's name for an agent operation, or `None` for one it skips.
fn describe(op: &HostOp) -> Option<String> {
    let text = match op {
        HostOp::Navigate { url } => format!("Go to {}", short_url(url)),
        HostOp::Back => "Go back".into(),
        HostOp::Forward => "Go forward".into(),
        HostOp::Reload => "Reload".into(),
        HostOp::Click { .. } => "Click".into(),
        HostOp::Type { text, .. } => format!("Type {}", characters(text)),
        HostOp::Fill { text, .. } => format!("Fill in {}", characters(text)),
        HostOp::Paste { text, .. } => format!("Paste {}", characters(text)),
        HostOp::Press { key, .. } => format!("Press {key}"),
        HostOp::KeyDown { key } => format!("Hold {key}"),
        HostOp::KeyUp { key } => format!("Let go of {key}"),
        HostOp::SelectOption { .. } => "Choose an option".into(),
        HostOp::UploadChunk { count, .. } => upload(*count),
        HostOp::Upload { files, .. } => upload(files.len()),
        HostOp::AnswerDialog { accept: true, .. } => "Accept a dialog".into(),
        HostOp::AnswerDialog { accept: false, .. } => "Dismiss a dialog".into(),
        HostOp::Screenshot { .. } => "Take a screenshot".into(),
        HostOp::SelectTab => "Show this tab".into(),
        HostOp::Mouse { event } => match event {
            // A drag moves in many small steps; its press and release say enough.
            MouseEvent::Move { .. } => return None,
            MouseEvent::Down { .. } => "Press the pointer".into(),
            MouseEvent::Up { .. } => "Release the pointer".into(),
            MouseEvent::Wheel { .. } => "Scroll".into(),
        },
        _ => return None,
    };
    Some(text)
}

fn upload(files: usize) -> String {
    match files {
        1 => "Upload 1 file".into(),
        n => format!("Upload {n} files"),
    }
}

fn characters(text: &str) -> String {
    match text.chars().count() {
        1 => "1 character".into(),
        n => format!("{n} characters"),
    }
}

/// The URL without its scheme, query or fragment, which may carry secrets,
/// or an opaque URL's data (`data:text/html,…` as `data:text/html`).
fn short_url(url: &str) -> String {
    const LONGEST: usize = 80;
    let (rest, cut) = match url.split_once("://") {
        Some((_, rest)) => (rest, &['?', '#'][..]),
        None => (url, &['?', '#', ','][..]),
    };
    let end = rest.find(cut).unwrap_or(rest.len());
    let short = rest[..end].trim_end_matches('/');
    match short.char_indices().nth(LONGEST) {
        Some((at, _)) => format!("{}…", &short[..at]),
        None => short.to_owned(),
    }
}

/// `StaleRevision` as `stale revision`.
fn failure_text(code: ErrorCode) -> String {
    let mut text = String::new();
    for c in format!("{code:?}").chars() {
        if c.is_uppercase() && !text.is_empty() {
            text.push(' ');
        }
        text.extend(c.to_lowercase());
    }
    text
}

#[cfg(test)]
mod tests {
    use clast_browser_sdk::host::HostFile;

    use super::*;

    fn click() -> HostOp {
        HostOp::Click { r#ref: "e1".into() }
    }

    #[test]
    fn typed_text_is_counted_never_shown() {
        let log = ActionLog::default();
        let typed = HostOp::Type {
            r#ref: "e1".into(),
            text: "hunter2".into(),
        };
        assert!(log.record("t1", &typed, None));
        let recent = log.recent("t1");
        assert_eq!(recent[0].action, "Type 7 characters");
        assert!(!format!("{recent:?}").contains("hunter2"));
    }

    #[test]
    fn an_upload_is_one_entry_also_when_a_chunk_is_refused() {
        let log = ActionLog::default();
        let chunk = HostOp::UploadChunk {
            r#ref: "e1".into(),
            upload: 1,
            count: 2,
            file: 0,
            data: "YQ==".into(),
        };
        assert!(!log.record("t1", &chunk, None));
        assert!(log.record("t1", &chunk, Some(ErrorCode::NotInteractable)));
        let recent = log.recent("t1");
        assert_eq!(recent.len(), 1);
        assert_eq!(recent[0].action, "Upload 2 files");
        assert_eq!(recent[0].failure.as_deref(), Some("not interactable"));
    }

    #[test]
    fn a_sent_and_a_refused_upload_are_each_listed_with_their_file_count() {
        let log = ActionLog::default();
        let chunk = |count| HostOp::UploadChunk {
            r#ref: "e1".into(),
            upload: 1,
            count,
            file: 0,
            data: "YQ==".into(),
        };
        let commit = HostOp::Upload {
            r#ref: "e1".into(),
            upload: 1,
            files: vec![HostFile {
                name: "limit.zip".into(),
                mime: "application/zip".into(),
                size: 1,
            }],
        };
        log.record("t1", &chunk(1), None);
        log.record("t1", &commit, None);
        log.record("t1", &chunk(2), Some(ErrorCode::NotInteractable));
        let recent = log.recent("t1");
        let rows: Vec<_> = recent
            .iter()
            .map(|action| (action.action.as_str(), action.failure.as_deref()))
            .collect();
        assert_eq!(
            rows,
            [
                ("Upload 2 files", Some("not interactable")),
                ("Upload 1 file", None),
            ]
        );
    }

    #[test]
    fn a_repeated_action_moves_the_tabs_last_use() {
        let log = ActionLog::default();
        assert_eq!(log.last("t1"), None);
        log.record("t1", &click(), None);
        let first = log.last("t1").unwrap();
        std::thread::sleep(std::time::Duration::from_millis(2));
        log.record("t1", &click(), None);
        assert!(log.last("t1").unwrap() > first);
        assert_eq!(log.last("t2"), None);
        log.forget("t1");
        assert_eq!(log.last("t1"), None);
    }

    #[test]
    fn work_the_log_does_not_show_still_uses_the_tab() {
        let chunk = HostOp::UploadChunk {
            r#ref: "e1".into(),
            upload: 1,
            count: 1,
            file: 0,
            data: "YQ==".into(),
        };
        let fill = HostOp::FillLogin {
            binding: "b1".into(),
            username: "ada".into(),
        };
        for op in [
            chunk,
            fill,
            HostOp::Snapshot {
                root: None,
                show_revealed_passwords: None,
            },
        ] {
            let log = ActionLog::default();
            assert!(!log.record("t1", &op, None));
            assert!(log.last("t1").is_some(), "{op:?}");
            assert!(log.recent("t1").is_empty());
        }
        let log = ActionLog::default();
        log.record("t1", &HostOp::Wake, None);
        assert_eq!(log.last("t1"), None, "the service's own call");
    }

    #[test]
    fn navigation_drops_query_and_fragment() {
        let log = ActionLog::default();
        let url = "https://example.com/login/?token=abc#top".into();
        log.record("t1", &HostOp::Navigate { url }, None);
        assert_eq!(log.recent("t1")[0].action, "Go to example.com/login");
        let url = "data:text/html,%3Ch1%3Esecret%3C/h1%3E".into();
        log.record("t1", &HostOp::Navigate { url }, None);
        assert_eq!(log.recent("t1")[0].action, "Go to data:text/html");
        let url = format!("https://example.com/{}", "a".repeat(200));
        log.record("t1", &HostOp::Navigate { url }, None);
        assert_eq!(
            log.recent("t1")[0].action.chars().count(),
            "Go to ".len() + 81
        );
    }

    #[test]
    fn newest_first_with_outcome() {
        let log = ActionLog::default();
        log.record("t1", &HostOp::Reload, None);
        log.record("t1", &click(), Some(ErrorCode::StaleRevision));
        let recent = log.recent("t1");
        assert_eq!(recent[0].action, "Click");
        assert_eq!(recent[0].failure.as_deref(), Some("stale revision"));
        assert_eq!(recent[1].action, "Reload");
        assert_eq!(recent[1].failure, None);
    }

    #[test]
    fn successful_ref_actions_are_listed_newest_first_without_input_text() {
        let log = ActionLog::default();
        let reference = "e1".to_owned();
        for action in [
            HostOp::Type {
                r#ref: reference.clone(),
                text: "hello".into(),
            },
            HostOp::Fill {
                r#ref: reference.clone(),
                text: "secret".into(),
            },
            HostOp::Press {
                r#ref: Some(reference.clone()),
                key: "a".into(),
            },
            HostOp::SelectOption {
                r#ref: reference,
                option: "Second".into(),
            },
            click(),
        ] {
            log.record("t1", &action, None);
        }
        let actions = log.recent("t1");
        let rows: Vec<_> = actions
            .iter()
            .map(|action| (action.action.as_str(), action.failure.as_deref()))
            .collect();
        assert_eq!(
            rows,
            [
                ("Click", None),
                ("Choose an option", None),
                ("Press a", None),
                ("Fill in 6 characters", None),
                ("Type 5 characters", None),
            ]
        );
    }

    #[test]
    fn repeats_collapse_into_a_count() {
        let log = ActionLog::default();
        for _ in 0..3 {
            log.record("t1", &click(), None);
        }
        log.record("t1", &click(), Some(ErrorCode::Covered));
        let recent = log.recent("t1");
        assert_eq!(recent.len(), 2);
        assert_eq!(recent[1].count, 3);
        assert_eq!(recent[0].count, 1);
        assert_eq!(log.recorded(), 4, "a repeat changes the log too");
    }

    #[test]
    fn drag_steps_and_service_reads_are_skipped() {
        let log = ActionLog::default();
        let step = HostOp::Mouse {
            event: MouseEvent::Move {
                x: 1.,
                y: 1.,
                held: true,
            },
        };
        assert!(!log.record("t1", &step, None));
        assert!(!log.record(
            "t1",
            &HostOp::Snapshot {
                root: None,
                show_revealed_passwords: None
            },
            None
        ));
        assert!(log.recent("t1").is_empty());
        assert_eq!(log.recorded(), 0, "nothing for the app to redraw");
    }

    #[test]
    fn keeps_the_newest_actions_per_tab() {
        let log = ActionLog::default();
        for i in 0..=ACTIONS_KEPT {
            let key = format!("F{i}");
            log.record("t1", &HostOp::Press { r#ref: None, key }, None);
        }
        log.record("t2", &click(), None);
        let recent = log.recent("t1");
        assert_eq!(recent.len(), ACTIONS_KEPT);
        assert_eq!(recent[0].action, format!("Press F{ACTIONS_KEPT}"));
        assert_eq!(log.recent("t2").len(), 1);
        log.forget("t1");
        assert!(log.recent("t1").is_empty());
    }
}
