//! `clast-browser notes watch [--tab TAB] [--once] [--json]` (#951): waits
//! for the notes a person sends, in any harness. It prints one line per open
//! request revision (sent, edited or reopened), starting with the notes
//! already open, and keeps running. `--once` exits 0 after the first line, for
//! harnesses that wake only when a command exits.
//!
//! It finds the agent's workspace the way the MCP server does:
//! `CLAST_BROWSER_TOKEN`, else the harness session's workspace, else a join
//! of the visible shell, which the person allows there. It reads the
//! workspace's event stream and claims nothing, so the agent's MCP claims
//! stay as they are. When the stream ends (a daemon or shell restart) it
//! connects again and prints a `notes_missed` line: read `notes`.

use std::collections::{HashMap, hash_map::Entry};
use std::time::Duration;

use clast_browser_sdk::{
    Client, Endpoint, Error, ErrorCode, Event, NoteStatus, Subscription, session_key,
};
use serde_json::json;

/// The longest wait between two reconnect attempts.
const MAX_BACKOFF: Duration = Duration::from_secs(2);

pub(crate) struct Options {
    tab: Option<String>,
    once: bool,
    json: bool,
}

/// `watch`'s options, or `None` for a malformed command.
pub(crate) fn options(args: &[&str]) -> Option<Options> {
    let mut options = Options {
        tab: None,
        once: false,
        json: false,
    };
    let mut rest = args.iter();
    while let Some(arg) = rest.next() {
        match *arg {
            "--tab" if options.tab.is_none() => options.tab = Some((*rest.next()?).to_owned()),
            "--once" => options.once = true,
            "--json" => options.json = true,
            _ => return None,
        }
    }
    Some(options)
}

/// One line for the agent.
enum Line<'a> {
    Note(&'a str, &'a str, Option<u64>),
    GroupChanged(&'a str, &'a str),
    Missed(&'a str),
}

impl Options {
    /// True when it was the last: `--once` is done, or nobody reads on.
    fn print(&self, line: Line) -> bool {
        let text = match (line, self.json) {
            (Line::Note(note, tab, None), false) => format!("note\t{note}\t{tab}\topen"),
            (Line::Note(note, tab, Some(revision)), false) => {
                format!("note\t{note}\t{tab}\topen\t{revision}")
            }
            (Line::Note(note, tab, revision), true) => {
                let mut event =
                    json!({ "event": "note_changed", "note": note, "tab": tab, "status": "open" });
                if let Some(revision) = revision {
                    event["request_revision"] = json!(revision);
                }
                event.to_string()
            }
            (Line::Missed(reason), false) => {
                format!("notes_missed\t{reason}\tnotes may have changed unseen: read notes")
            }
            (Line::Missed(reason), true) => {
                json!({ "event": "notes_missed", "reason": reason }).to_string()
            }
            (Line::GroupChanged(note, tab), false) => {
                format!("note_group_changed\t{note}\t{tab}\tread notes")
            }
            (Line::GroupChanged(note, tab), true) => {
                json!({ "event": "note_group_changed", "note": note, "tab": tab }).to_string()
            }
        };
        if self.json {
            crate::terminal::write(&(text + "\n"));
        } else {
            println!("{text}");
        }
        self.once || crate::terminal::closed()
    }

    fn wants(&self, tab: &str) -> bool {
        self.tab.as_deref().is_none_or(|t| t == tab)
    }

    fn note(
        &self,
        seen: &mut Seen,
        note: &str,
        tab: &str,
        status: NoteStatus,
        revision: Option<u64>,
    ) -> bool {
        self.wants(tab)
            && seen.observe(note, status, revision)
            && status == NoteStatus::Open
            && self.print(Line::Note(note, tab, revision))
    }
}

#[derive(Default)]
struct Seen(HashMap<String, Option<u64>>);

impl Seen {
    /// Remembers the latest revision across lists and streams. With an old
    /// daemon, an open note can be recognised again only after it changes status.
    fn observe(&mut self, note: &str, status: NoteStatus, revision: Option<u64>) -> bool {
        match (self.0.entry(note.to_owned()), revision) {
            (Entry::Vacant(entry), _) if revision.is_some() || status == NoteStatus::Open => {
                entry.insert(revision);
                true
            }
            (Entry::Occupied(mut entry), Some(revision))
                if entry.get().is_none_or(|prior| prior < revision) =>
            {
                entry.insert(Some(revision));
                true
            }
            (Entry::Occupied(entry), None)
                if entry.get().is_none() && status != NoteStatus::Open =>
            {
                entry.remove();
                false
            }
            _ => false,
        }
    }
}

pub(crate) async fn run(endpoint: &Endpoint, options: &Options) -> Result<(), Error> {
    endpoint.ensure_service().await?;
    let key = session_key(|name| std::env::var(name).ok());
    // The first connection's failure is the command's; later ones retry.
    let mut token = workspace(endpoint, key.as_deref()).await?;
    let mut seen = Seen::default();
    let mut stream = watched(endpoint, &token, options, &mut seen).await?;
    if stream.is_none() {
        return Ok(());
    }
    let mut backoff = Duration::from_millis(100);
    loop {
        if let Some(events) = stream.take() {
            if follow(events, options, &mut seen).await {
                return Ok(());
            }
            backoff = Duration::from_millis(100);
        }
        tokio::time::sleep(backoff).await;
        backoff = (backoff * 2).min(MAX_BACKOFF);
        match watched(endpoint, &token, options, &mut seen).await {
            Ok(None) => return Ok(()),
            Ok(Some(events)) => {
                if options.print(Line::Missed("reconnected")) {
                    return Ok(());
                }
                stream = Some(events);
            }
            // The workspace went with its service: find the agent's again.
            Err(e) if e.code() == Some(ErrorCode::Unauthorized) => {
                if endpoint.token.is_some() {
                    return Err(e);
                }
                if let Ok(found) = workspace(endpoint, key.as_deref()).await
                    && found != token
                {
                    token = found;
                    seen = Seen::default();
                }
            }
            Err(_) => {}
        }
    }
}

/// Subscribes, then prints the notes already open. `None` when that was all
/// to print.
async fn watched(
    endpoint: &Endpoint,
    token: &str,
    options: &Options,
    seen: &mut Seen,
) -> Result<Option<Subscription>, Error> {
    // Subscribed before the list, so no note sent in between is lost.
    let events = Client::connect(&endpoint.socket, token)
        .await?
        .subscribe()
        .await?;
    let notes = Client::connect(&endpoint.socket, token)
        .await?
        .notes()
        .list_notes(false)
        .await?;
    for note in notes {
        if options.note(
            seen,
            &note.note,
            &note.tab,
            note.status,
            note.request_revision,
        ) {
            return Ok(None);
        }
    }
    Ok(Some(events))
}

/// Prints the stream's notes until it ends (false) or no more are wanted.
async fn follow(mut events: Subscription, options: &Options, seen: &mut Seen) -> bool {
    loop {
        match events.next().await {
            Ok(Some(Event::NoteChanged {
                note,
                status,
                tab: Some(tab),
                request_revision,
            })) => {
                if options.note(seen, &note, &tab, status, request_revision) {
                    return true;
                }
            }
            Ok(Some(Event::NoteGroupChanged { note, tab })) if options.wants(&tab) => {
                if options.print(Line::GroupChanged(&note, &tab)) {
                    return true;
                }
            }
            Ok(Some(Event::Lagged { .. })) => {
                if options.print(Line::Missed("lagged")) {
                    return true;
                }
            }
            Ok(Some(_)) => {}
            Ok(None) | Err(_) => return false,
        }
    }
}

/// The agent's workspace token, found as the MCP server finds it: the
/// configured token, the harness session's workspace, a join of the
/// visible shell, else a new workspace for the harness session.
async fn workspace(endpoint: &Endpoint, key: Option<&str>) -> Result<String, Error> {
    if let Some(token) = &endpoint.token {
        return Ok(token.clone());
    }
    if let Some(key) = key
        && let Ok(Some(token)) = endpoint.resume_session_token(key).await
    {
        return Ok(token);
    }
    match crate::join::shell_token(endpoint, "clast-browser notes watch").await {
        Ok(Some(token)) => return Ok(token),
        Ok(None) => {}
        Err(e) if e.code() == Some(ErrorCode::JoinDenied) => {}
        Err(e) => return Err(e),
    }
    match key {
        Some(key) => endpoint.auto_workspace_token(Some(key)).await,
        None => Err(Error::Protocol(
            if cfg!(target_os = "macos") {
                "no workspace to watch: set CLAST_BROWSER_TOKEN, run inside a harness session (T3 Code, Claude Code, Codex) or open the Clast Browser window"
            } else {
                "no workspace to watch: set CLAST_BROWSER_TOKEN or run inside a harness session (T3 Code, Claude Code, Codex)"
            }
            .into(),
        )),
    }
}
