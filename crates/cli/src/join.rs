//! The visible shell's workspace for a run without `CLAST_BROWSER_TOKEN`
//! (#952): the CLI asks to join the most recently focused Clast Browser
//! window, as the MCP server does, and the person clicks Allow there. The
//! grant is kept in `<state dir>/cli-grant` (mode 0600), so later runs act
//! in the same window without asking. A grant the person revoked in
//! Manage Approved Agents, or one of a window that is gone, is forgotten
//! and the next run asks again.

use std::io::Write as _;
use std::os::unix::fs::OpenOptionsExt as _;
use std::path::{Path, PathBuf};

use clast_browser_sdk::{Client, Endpoint, Error, ErrorBody, ErrorCode, Role};

const GRANT_FILE: &str = "cli-grant";

/// A token for the visible shell: the kept grant while it still works,
/// else a join the person allows, which is kept. `None` when no shell is
/// connected. A refusal is [`ErrorCode::JoinDenied`].
pub(crate) async fn shell_token(endpoint: &Endpoint, name: &str) -> Result<Option<String>, Error> {
    let file = endpoint
        .state_dir
        .as_deref()
        .map(|dir| dir.join(GRANT_FILE));
    let kept = match &file {
        Some(file) => match kept(file) {
            Some(token) => match Client::connect(&endpoint.socket, &token).await {
                Ok(client) => match client.role() {
                    Role::Workspace { workspace } => Some((workspace.clone(), token)),
                    _ => None,
                },
                Err(e) if e.code() == Some(ErrorCode::Unauthorized) => None,
                Err(e) => return Err(e),
            },
            None => None,
        },
        None => None,
    };
    let mut pairing = Client::pair(&endpoint.socket).await?;
    let discovery = pairing.list_joinable().await?;
    // A window's workspace stays joinable only while that window is
    // connected: a grant of a window that quit (or that stopped taking
    // agents) still authorizes, but no longer reaches the window.
    if let Some((workspace, token)) = kept
        && discovery
            .workspaces
            .iter()
            .any(|w| w.workspace == workspace)
    {
        return Ok(Some(token));
    }
    if let Some(file) = &file {
        let _ = std::fs::remove_file(file);
    }
    if !discovery.host_connected {
        return Ok(None);
    }
    let shell = discovery.workspaces.first().ok_or_else(|| {
        Error::Service(ErrorBody {
            code: ErrorCode::NotJoinable,
            message: "The Clast Browser window is open but not accepting agents".into(),
        })
    })?;
    eprintln!("clast-browser: joining the Clast Browser window; allow it there if it asks");
    let project = Client::working_project();
    let grant = pairing
        .request_join_from(&shell.workspace, name, project.as_deref())
        .await?;
    if let Some(file) = &file
        && let Err(e) = keep(file, &grant.token)
    {
        eprintln!(
            "clast-browser: could not keep the grant in {}: {e}",
            file.display()
        );
    }
    Ok(Some(grant.token))
}

fn kept(file: &Path) -> Option<String> {
    let token = std::fs::read_to_string(file).ok()?;
    let token = token.trim();
    (!token.is_empty()).then(|| token.to_owned())
}

/// Writes the token readable by this user only, in one rename.
fn keep(file: &Path, token: &str) -> std::io::Result<()> {
    let mut partial = PathBuf::from(file);
    partial.set_extension(format!("{}.tmp", std::process::id()));
    let mut out = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&partial)?;
    out.write_all(token.as_bytes())?;
    out.sync_all()?;
    std::fs::rename(&partial, file)
}
