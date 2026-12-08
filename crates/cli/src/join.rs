//! The visible shell's workspace for a run without `CLAST_BROWSER_TOKEN`
//! (#952): the CLI asks to join the most recently focused Clast Browser
//! window, as the MCP server does, and the person clicks Allow there. The
//! grant is kept in `<state dir>/cli-grant` (mode 0600), so later runs act
//! in the same window without asking. A grant the person revoked in
//! Manage Approved Agents, or one of a window that is gone, is forgotten
//! and the next run asks again.
//!
//! With `CLAST_BROWSER_MODE=own-space` it asks for its project's own space
//! instead (#21) and keeps that grant apart, in `cli-space-grant`. A grant
//! to a space names its project on a second line: a run from another
//! project does not use it. It needs no open window.

use std::io::Write as _;
use std::os::unix::fs::OpenOptionsExt as _;
use std::path::{Path, PathBuf};

use clast_browser_sdk::{Client, Endpoint, Error, ErrorBody, ErrorCode, Role};

const GRANT_FILE: &str = "cli-grant";
const SPACE_GRANT_FILE: &str = "cli-space-grant";

/// A token for the visible shell: the kept grant while it still works,
/// else a join the person allows, which is kept. `None` when no shell is
/// connected. A refusal is [`ErrorCode::JoinDenied`].
pub(crate) async fn shell_token(endpoint: &Endpoint, name: &str) -> Result<Option<String>, Error> {
    let own_space = std::env::var_os("CLAST_BROWSER_MODE").is_some_and(|mode| mode == "own-space");
    let project = Client::working_project();
    let file = endpoint.state_dir.as_deref().map(|dir| {
        dir.join(if own_space {
            SPACE_GRANT_FILE
        } else {
            GRANT_FILE
        })
    });
    let kept = match file.as_deref().and_then(kept) {
        Some((token, space)) => match Client::connect(&endpoint.socket, &token).await {
            Ok(client) => match client.role() {
                Role::Workspace { workspace } => Some((workspace.clone(), token, space)),
                _ => None,
            },
            Err(e) if e.code() == Some(ErrorCode::Unauthorized) => None,
            Err(e) => return Err(e),
        },
        None => None,
    };
    if let Some((_, token, Some(space))) = &kept
        && project.as_ref() == Some(space)
    {
        return Ok(Some(token.clone()));
    }
    let mut pairing = Client::pair(&endpoint.socket).await?;
    let discovery = pairing.list_joinable().await?;
    // A window's workspace stays joinable only while that window is
    // connected: a grant of a window that quit (or that stopped taking
    // agents) still authorizes, but no longer reaches the window.
    if let Some((workspace, token, None)) = kept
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
    let grant = if own_space {
        let project = project.as_deref().unwrap_or_default();
        pairing
            .request_own_space(&shell.workspace, name, project)
            .await?
    } else {
        pairing
            .request_join_from(&shell.workspace, name, project.as_deref())
            .await?
    };
    // The person may have chosen the other place than the one asked for.
    let space = project.filter(|_| grant.workspace != shell.workspace);
    if let Some(file) = &file
        && let Err(e) = keep(file, &grant.token, space.as_deref())
    {
        eprintln!(
            "clast-browser: could not keep the grant in {}: {e}",
            file.display()
        );
    }
    Ok(Some(grant.token))
}

/// The kept token and, for a grant to a project's own space, that project.
fn kept(file: &Path) -> Option<(String, Option<String>)> {
    let text = std::fs::read_to_string(file).ok()?;
    let mut lines = text.lines();
    let token = lines.next()?.trim();
    (!token.is_empty()).then(|| (token.to_owned(), lines.next().map(str::to_owned)))
}

/// Writes the grant readable by this user only, in one rename.
fn keep(file: &Path, token: &str, space: Option<&str>) -> std::io::Result<()> {
    let mut partial = PathBuf::from(file);
    partial.set_extension(format!("{}.tmp", std::process::id()));
    let mut out = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&partial)?;
    out.write_all(token.as_bytes())?;
    if let Some(project) = space {
        out.write_all(format!("\n{project}").as_bytes())?;
    }
    out.sync_all()?;
    std::fs::rename(&partial, file)
}
