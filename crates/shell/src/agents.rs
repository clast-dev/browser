//! Connecting coding agents to this browser's MCP server: which agents are
//! installed, whether each has the right `clast-browser` entry, and the
//! changes that put it right. Every change goes through the agent's own CLI
//! (`claude mcp`, `codex mcp`, `agy mcp`); their config files are never
//! written. Antigravity's CLI has no `mcp get`, so its entry is read from
//! the file `agy mcp` keeps.
//!
//! The right entry runs `<link> mcp`, where the link is
//! `~/.local/bin/clast-browser`, which `scripts/mac-app-install.sh` points at
//! the installed app's copy; Connect and Fix create it from the running app
//! when it is missing. Updating the app then updates what agents run.
//! An entry for any other program, or one pinning `CLAST_BROWSER_TOKEN` (a
//! token a reinstall invalidates; joining the window needs none), is wrong.
//!
//! Next to the entry, Connect and Fix write the `/clast-browser` skill
//! (`skills/clast-browser/SKILL.md`, built in) into the agent's own skills
//! directory, and Remove deletes it. A missing or older copy needs Fix.
//!
//! [`update`] does that at each start for what an older build left behind.
//!
//! The functions block on child processes; run them off the UI thread.

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

use crate::update::Build;

/// The name the entry is registered under.
pub const SERVER: &str = "clast-browser";
const TOKEN_ENV: &str = "CLAST_BROWSER_TOKEN";
/// What to do when neither the link nor a copy to link exists.
pub(crate) const INSTALL: &str = if cfg!(target_os = "macos") {
    "install the app with scripts/mac-app.sh --install"
} else {
    "install Clast Browser with scripts/install.sh"
};
/// The link's directory, when set; otherwise `~/.local/bin`.
pub const LINK_DIR_ENV: &str = "CLAST_BROWSER_LINK_DIR";
/// Where `agy mcp` keeps its servers, under the home directory.
const ANTIGRAVITY_CONFIG: &str = ".gemini/config/mcp_config.json";
/// The `/clast-browser` skill: open a page in a tab of its own and watch
/// it for notes.
pub const SKILL: &str = include_str!("../../../skills/clast-browser/SKILL.md");

/// A coding agent with an `mcp` subcommand. Add a variant here, then
/// teach `Agent::get_args`, `Agent::add_args` and `Agent::remove_args` its CLI.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Agent {
    Claude,
    Codex,
    Antigravity,
}

impl Agent {
    pub const ALL: [Agent; 3] = [Agent::Claude, Agent::Codex, Agent::Antigravity];

    pub fn label(self) -> &'static str {
        match self {
            Agent::Claude => "Claude Code",
            Agent::Codex => "Codex",
            Agent::Antigravity => "Antigravity",
        }
    }

    fn program(self) -> &'static str {
        match self {
            Agent::Claude => "claude",
            Agent::Codex => "codex",
            Agent::Antigravity => "agy",
        }
    }

    /// Where the agent reads the person's own skills, under the home
    /// directory. Codex reads `~/.agents/skills` whatever its `CODEX_HOME`
    /// is. Antigravity reads it too but prefers its own directory on a
    /// name clash, so each agent's Remove leaves the other's copy alone.
    fn skills_dir(self) -> &'static str {
        match self {
            Agent::Claude => ".claude/skills",
            Agent::Codex => ".agents/skills",
            Agent::Antigravity => ".gemini/config/skills",
        }
    }

    /// The `mcp get` call, or `None` for Antigravity, whose entry is read
    /// from `ANTIGRAVITY_CONFIG`.
    fn get_args(self) -> Option<&'static [&'static str]> {
        match self {
            Agent::Claude => Some(&["mcp", "get", SERVER]),
            Agent::Codex => Some(&["mcp", "get", SERVER, "--json"]),
            Agent::Antigravity => None,
        }
    }

    fn add_args(self, link: &Path) -> Vec<OsString> {
        let head: &[&str] = match self {
            Agent::Claude => &["mcp", "add", "-s", "user", SERVER, "--"],
            Agent::Codex | Agent::Antigravity => &["mcp", "add", SERVER, "--"],
        };
        let mut args: Vec<OsString> = head.iter().map(OsString::from).collect();
        args.push(link.into());
        args.push("mcp".into());
        args
    }

    fn remove_args(self) -> &'static [&'static str] {
        match self {
            // No scope: the CLI finds the one that has the entry (user,
            // local or project), and refuses while several have one.
            Agent::Claude | Agent::Codex | Agent::Antigravity => &["mcp", "remove", SERVER],
        }
    }

    fn parse(self, output: &str) -> Option<Entry> {
        match self {
            Agent::Claude => parse_claude(output),
            Agent::Codex => parse_codex(output),
            Agent::Antigravity => None,
        }
    }
}

/// Where to find agents and the link, and the home directory their CLIs
/// read. Passed in, so tests need not touch the process environment.
#[derive(Clone, Debug)]
pub struct Env {
    pub path: OsString,
    pub home: PathBuf,
    /// The stable path the entry must run.
    pub link: PathBuf,
    /// The running app's own `clast-browser`, which Connect and Fix link
    /// when the link is missing or dangling: a downloaded app never ran
    /// `scripts/mac-app-install.sh`.
    pub bundled: Option<PathBuf>,
}

impl Env {
    /// The process's environment. A window started from the Dock has only
    /// the system `PATH`, so the usual install directories are added.
    pub fn from_process() -> Option<Env> {
        let home = PathBuf::from(std::env::var_os("HOME")?);
        let link_dir = std::env::var_os(LINK_DIR_ENV)
            .map(PathBuf::from)
            .unwrap_or_else(|| home.join(".local/bin"));
        let mut dirs: Vec<PathBuf> =
            std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default()).collect();
        dirs.extend([
            home.join(".local/bin"),
            "/opt/homebrew/bin".into(),
            "/usr/local/bin".into(),
        ]);
        Some(Env {
            path: std::env::join_paths(dirs).ok()?,
            link: link_dir.join(SERVER),
            home,
            bundled: std::env::current_exe()
                .ok()
                .and_then(|exe| Some(exe.parent()?.join(SERVER)))
                .filter(|path| path.is_file()),
        })
    }

    /// What a window reads and changes.
    #[cfg(not(test))]
    pub(crate) fn of_the_person() -> Option<Env> {
        Env::from_process()
    }

    /// An environment with no agent CLI and no home to read, so a test
    /// that opens Settings never runs the person's CLIs against their
    /// configuration.
    #[cfg(test)]
    pub(crate) fn of_the_person() -> Option<Env> {
        let none = std::env::temp_dir().join("clast-browser-test-no-agents");
        Some(Env {
            path: none.join("bin").into_os_string(),
            home: none.join("home"),
            link: none.join("link").join(SERVER),
            bundled: None,
        })
    }

    fn find(&self, program: &str) -> Option<PathBuf> {
        std::env::split_paths(&self.path)
            .map(|dir| dir.join(program))
            .find(|path| path.metadata().is_ok_and(|m| m.is_file() && runs(&m)))
    }

    fn run(&self, program: &Path, args: &[impl AsRef<std::ffi::OsStr>]) -> Result<Output, String> {
        let mut tries = 0;
        loop {
            let output = Command::new(program)
                .args(args)
                .env("PATH", &self.path)
                .env("HOME", &self.home)
                .current_dir(&self.home)
                .stdin(Stdio::null())
                .output();
            match output {
                // A program just written (an update in progress, or a test's
                // stub) is busy while a process forked meanwhile still holds
                // its write handle; that handle closes at the child's exec.
                Err(e) if e.kind() == std::io::ErrorKind::ExecutableFileBusy && tries < 20 => {
                    tries += 1;
                    std::thread::sleep(std::time::Duration::from_millis(10));
                }
                output => {
                    return output.map_err(|e| format!("could not run {}: {e}", program.display()));
                }
            }
        }
    }

    /// Whether Connect and Fix have a target: the link, or a copy to link.
    fn link_ready(&self) -> bool {
        self.link.exists() || self.bundled.is_some()
    }

    /// Points a missing or dangling link at the bundled copy. An existing
    /// link (a development install, say) is the user's and stays.
    fn ensure_link(&self) -> Result<(), String> {
        if self.link.exists() {
            return Ok(());
        }
        self.point_link()
    }

    /// Points the link at the bundled copy, whatever link was there. A
    /// regular file is never replaced.
    fn point_link(&self) -> Result<(), String> {
        let Some(bundled) = &self.bundled else {
            return Err(format!("{} does not exist; {INSTALL}", self.link.display()));
        };
        // Gatekeeper runs a quarantined download from a random read-only
        // path that is gone after a restart.
        if bundled.to_string_lossy().contains("/AppTranslocation/") {
            return Err(
                "move Clast Browser to Applications, open it from there and try again".into(),
            );
        }
        let fail = |e: std::io::Error| format!("could not link {}: {e}", self.link.display());
        if let Some(dir) = self.link.parent() {
            std::fs::create_dir_all(dir).map_err(fail)?;
        }
        if let Ok(meta) = self.link.symlink_metadata() {
            if !meta.is_symlink() {
                return Err(format!(
                    "{} is not a link; move it away and try again",
                    self.link.display()
                ));
            }
            std::fs::remove_file(&self.link).map_err(fail)?;
        }
        symlink(bundled, &self.link).map_err(fail)
    }

    fn skill_file(&self, agent: Agent) -> PathBuf {
        self.home
            .join(agent.skills_dir())
            .join(SERVER)
            .join("SKILL.md")
    }

    fn skill_current(&self, agent: Agent) -> bool {
        std::fs::read_to_string(self.skill_file(agent)).is_ok_and(|text| text == SKILL)
    }

    fn write_skill(&self, agent: Agent) -> Result<(), String> {
        let file = self.skill_file(agent);
        let fail = |e: std::io::Error| format!("could not write {}: {e}", file.display());
        if let Some(dir) = file.parent() {
            std::fs::create_dir_all(dir).map_err(fail)?;
        }
        std::fs::write(&file, SKILL).map_err(fail)
    }

    /// Deletes the skill file, and its directory once empty; anything else
    /// the person put there stays.
    fn remove_skill(&self, agent: Agent) -> Result<(), String> {
        let file = self.skill_file(agent);
        match std::fs::remove_file(&file) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(e) => return Err(format!("could not delete {}: {e}", file.display())),
        }
        if let Some(dir) = file.parent() {
            let _ = std::fs::remove_dir(dir);
        }
        Ok(())
    }

    /// The build `program`, a `clast-browser`, reports for `--version`.
    fn build(&self, program: &Path) -> Option<String> {
        let out = self.run(program, &["--version"]).ok()?;
        let text = String::from_utf8_lossy(&out.stdout).trim().to_owned();
        (out.status.success() && !text.is_empty()).then_some(text)
    }

    /// Whether `program` is an older build of `build`'s channel.
    fn older(&self, program: &Path, build: &Build) -> bool {
        self.build(program)
            .and_then(|id| Build::installed(&id))
            .is_some_and(|other| build.newer_than(&other))
    }

    /// Whether `PATH` leads to the program the link runs.
    fn finds_link(&self) -> bool {
        let real = |path: PathBuf| path.canonicalize().ok();
        let found = self.find(SERVER).and_then(real);
        found.is_some() && found == real(self.link.clone())
    }

    /// Whether the link runs the bundled copy itself.
    fn links_bundled(&self) -> bool {
        let real = |path: &Path| path.canonicalize().ok();
        self.bundled
            .as_deref()
            .and_then(real)
            .is_some_and(|bundled| real(&self.link) == Some(bundled))
    }
}

#[cfg(unix)]
fn runs(file: &std::fs::Metadata) -> bool {
    use std::os::unix::fs::PermissionsExt as _;
    file.permissions().mode() & 0o111 != 0
}

#[cfg(not(unix))]
fn runs(_: &std::fs::Metadata) -> bool {
    true
}

#[cfg(unix)]
use std::os::unix::fs::symlink;
#[cfg(windows)]
use std::os::windows::fs::symlink_file as symlink;

/// One registered `clast-browser` entry, as the agent's CLI shows it.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Entry {
    pub command: String,
    pub args: Vec<String>,
    /// Names of the environment variables the entry sets or forwards.
    pub env: Vec<String>,
    /// Turned off in the agent's config (Codex's `enabled = false`).
    pub disabled: bool,
    /// Where Claude Code keeps it: `local`, `project` or `user`. Of several,
    /// `mcp get` shows only the one that counts.
    pub scope: Option<String>,
}

impl Entry {
    /// Whether it has options or variables Connect never wrote, which
    /// registering it again would drop.
    fn customized(&self) -> bool {
        !(self.args.is_empty() || self.args == ["mcp"]) || self.env.iter().any(|n| n != TOKEN_ENV)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Problem {
    /// Runs another program than the link (or none, for a remote server).
    Command(String),
    /// Runs the link without `mcp`.
    Args(Vec<String>),
    /// Pins `CLAST_BROWSER_TOKEN`.
    PinnedToken,
    /// Registered but turned off, so the agent never starts it.
    Disabled,
    /// Runs the link, which is missing or points at a deleted app.
    MissingLink,
    /// The `/clast-browser` skill is missing or from another build.
    Skill,
}

impl Problem {
    pub fn describe(&self) -> String {
        match self {
            Problem::Command(command) if command.is_empty() => {
                "It does not run a local command".into()
            }
            Problem::Command(command) => format!("It runs {command}, not the app's link"),
            Problem::Args(args) => format!("It runs the link with `{}`, not `mcp`", args.join(" ")),
            Problem::PinnedToken => {
                "It pins CLAST_BROWSER_TOKEN, which a reinstall invalidates".into()
            }
            Problem::Disabled => "It is turned off, so the agent never starts it".into(),
            Problem::MissingLink => "The link it runs is missing".into(),
            Problem::Skill => "The /clast-browser skill is missing or out of date".into(),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Status {
    /// The agent's program is not on `PATH`.
    NotDetected,
    NotRegistered,
    Current,
    NeedsFix(Vec<Problem>),
    /// The agent's CLI failed or printed what this does not parse.
    Unknown(String),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Action {
    Connect,
    Fix,
    Remove,
}

impl Action {
    pub fn label(self) -> &'static str {
        match self {
            Action::Connect => "Connect",
            Action::Fix => "Fix",
            Action::Remove => "Remove",
        }
    }
}

/// An agent's state, as the settings view shows it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Report {
    pub agent: Agent,
    pub status: Status,
    /// The path an entry must run.
    pub link: PathBuf,
    /// Whether the link exists or the running app can create it; without
    /// either, Connect and Fix have no target.
    pub link_ready: bool,
    /// The build the link runs (`clast-browser --version`).
    pub build: Option<String>,
}

impl Report {
    pub fn actions(&self) -> Vec<Action> {
        match (&self.status, self.link_ready) {
            (Status::NotRegistered, true) => vec![Action::Connect],
            (Status::NeedsFix(_), true) => vec![Action::Fix, Action::Remove],
            (Status::NeedsFix(_), false) | (Status::Current, _) => vec![Action::Remove],
            _ => Vec::new(),
        }
    }
}

/// Reads one agent's state through its CLI.
pub fn report(agent: Agent, env: &Env) -> Report {
    Report {
        agent,
        status: with_skill(status(agent, env), agent, env),
        link: env.link.clone(),
        link_ready: env.link_ready(),
        build: env.build(&env.link),
    }
}

/// Puts right what an older build left at each connected agent, as Connect
/// does, and returns the agents it changed: the build each now runs, or
/// why it could not. `retry` names an agent whose last update failed; it is
/// registered again even if that failure left it without an entry.
///
/// It does nothing for a local build, which has no order, nor while the
/// link runs another copy that is not an older build of this channel: that
/// copy's app keeps the agents. Entries the person turned off or gave
/// options of their own stay as they are, for Fix.
pub fn update(env: &Env, retry: Option<Agent>) -> Vec<(Agent, Result<String, String>)> {
    let Some(id) = env.bundled.as_deref().and_then(|path| env.build(path)) else {
        return Vec::new();
    };
    let Some(build) = Build::installed(&id) else {
        return Vec::new();
    };
    let old_link = env.link.exists() && !env.links_bundled();
    if old_link && !env.older(&env.link, &build) {
        return Vec::new();
    }
    let stale = Agent::ALL.into_iter().filter_map(|agent| {
        let (action, problems) = match entry(agent, env) {
            Ok(entry) => {
                let status = with_skill(with_link(judge(&entry, &env.link), env), agent, env);
                let problems = match status {
                    Status::NeedsFix(problems) => problems,
                    _ => Vec::new(),
                };
                let left_behind = problems.iter().all(|problem| match problem {
                    Problem::MissingLink | Problem::Skill => true,
                    Problem::Command(command) => {
                        let command = Path::new(command);
                        let ours = command
                            .file_name()
                            .is_some_and(|name| name.to_string_lossy().starts_with(SERVER));
                        ours && !entry.customized() && env.older(command, &build)
                    }
                    // An older build pinned it; alone, it says nothing
                    // about the build the entry runs.
                    Problem::PinnedToken => {
                        problems.iter().any(|p| matches!(p, Problem::Command(_)))
                    }
                    Problem::Args(_) | Problem::Disabled => false,
                });
                if !left_behind {
                    return None;
                }
                (Action::Fix, problems)
            }
            Err(Status::NotRegistered) if retry == Some(agent) => (Action::Connect, Vec::new()),
            Err(_) => return None,
        };
        (old_link || action == Action::Connect || !problems.is_empty()).then_some((agent, action))
    });
    // Decided for every agent before the first change moves the link.
    let stale: Vec<_> = stale.collect();
    stale
        .into_iter()
        .map(|(agent, action)| {
            // Only Retry replaces entries in several scopes: those behind
            // the first can be the person's own.
            let every_scope = retry == Some(agent);
            let updated = update_one(agent, action, env, every_scope);
            (agent, updated.map(|()| id.clone()))
        })
        .collect()
}

fn update_one(agent: Agent, action: Action, env: &Env, every_scope: bool) -> Result<(), String> {
    if !env.links_bundled() {
        env.point_link()?;
    }
    act_in(agent, action, env, every_scope)?;
    match report(agent, env).status {
        Status::Current => Ok(()),
        Status::NeedsFix(problems) => Err(describe(&problems)),
        _ => Err("its entry could not be read back".into()),
    }
}

/// What is wrong with an entry, as one line.
pub fn describe(problems: &[Problem]) -> String {
    let problems: Vec<_> = problems.iter().map(Problem::describe).collect();
    problems.join(". ")
}

fn status(agent: Agent, env: &Env) -> Status {
    match entry(agent, env) {
        Ok(entry) => entry_status(entry, env),
        Err(status) => status,
    }
}

fn entry_status(mut entry: Entry, env: &Env) -> Status {
    // `clast-browser` on `PATH`, as the README registers it.
    if entry.command == SERVER && env.finds_link() {
        entry.command = env.link.display().to_string();
    }
    with_link(judge(&entry, &env.link), env)
}

/// The agent's entry, or the status of an agent without a readable one.
fn entry(agent: Agent, env: &Env) -> Result<Entry, Status> {
    let Some(program) = env.find(agent.program()) else {
        return Err(Status::NotDetected);
    };
    let Some(get_args) = agent.get_args() else {
        return antigravity_entry(env);
    };
    let out = env.run(&program, get_args).map_err(Status::Unknown)?;
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    if !out.status.success() {
        // "No MCP server named …"; Claude Code 2.1.29: "No MCP server found
        // with name: …".
        let none = |line: &str| {
            let mut names = line.split(|c: char| !c.is_alphanumeric() && c != '-' && c != '_');
            line.contains("No MCP server") && names.any(|name| name == SERVER)
        };
        return Err(if stdout.lines().chain(stderr.lines()).any(none) {
            Status::NotRegistered
        } else {
            Status::Unknown(first_line(&stderr).unwrap_or("the CLI failed").to_owned())
        });
    }
    agent.parse(&stdout).ok_or_else(|| {
        Status::Unknown(format!(
            "could not read `{} mcp get` output",
            agent.program()
        ))
    })
}

/// Antigravity's entry, from the file `agy mcp` keeps. A missing or empty
/// file has no servers.
fn antigravity_entry(env: &Env) -> Result<Entry, Status> {
    let path = env.home.join(ANTIGRAVITY_CONFIG);
    let text = match std::fs::read_to_string(&path) {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Err(Status::NotRegistered),
        Err(e) => {
            return Err(Status::Unknown(format!(
                "could not read {}: {e}",
                path.display()
            )));
        }
    };
    match parse_antigravity(&text) {
        Ok(Some(entry)) => Ok(entry),
        Ok(None) => Err(Status::NotRegistered),
        Err(()) => Err(Status::Unknown(format!(
            "could not read {}",
            path.display()
        ))),
    }
}

/// An entry that runs the link is broken while the link is missing or
/// dangling (the app it pointed at was deleted, say).
fn with_link(status: Status, env: &Env) -> Status {
    if env.link.exists() {
        return status;
    }
    match status {
        Status::Current => Status::NeedsFix(vec![Problem::MissingLink]),
        Status::NeedsFix(mut problems)
            if !problems.iter().any(|p| matches!(p, Problem::Command(_))) =>
        {
            problems.push(Problem::MissingLink);
            Status::NeedsFix(problems)
        }
        other => other,
    }
}

/// A registered entry without this build's skill needs Fix.
fn with_skill(status: Status, agent: Agent, env: &Env) -> Status {
    if env.skill_current(agent) {
        return status;
    }
    match status {
        Status::Current => Status::NeedsFix(vec![Problem::Skill]),
        Status::NeedsFix(mut problems) => {
            problems.push(Problem::Skill);
            Status::NeedsFix(problems)
        }
        other => other,
    }
}

fn first_line(text: &str) -> Option<&str> {
    text.lines().map(str::trim).find(|line| !line.is_empty())
}

/// Why a CLI failed: its first line, with the list that line announces, such
/// as the scopes that have the name.
fn failure(text: &str) -> Option<String> {
    let first = first_line(text)?;
    let items: Vec<_> = text
        .lines()
        .filter_map(|line| line.trim().strip_prefix("- "))
        .collect();
    Some(if first.ends_with(':') && !items.is_empty() {
        format!("{first} {}", items.join(", "))
    } else {
        first.to_owned()
    })
}

/// Whether `entry` is the one `link` calls for.
pub fn judge(entry: &Entry, link: &Path) -> Status {
    let mut problems = Vec::new();
    if Some(entry.command.as_str()) != link.to_str() {
        problems.push(Problem::Command(entry.command.clone()));
    } else if entry.args.first().map(String::as_str) != Some("mcp") {
        // Options after `mcp`, such as `--engine firefox`, are the user's.
        problems.push(Problem::Args(entry.args.clone()));
    }
    if entry.env.iter().any(|name| name == TOKEN_ENV) {
        problems.push(Problem::PinnedToken);
    }
    if entry.disabled {
        problems.push(Problem::Disabled);
    }
    if problems.is_empty() {
        Status::Current
    } else {
        Status::NeedsFix(problems)
    }
}

/// Why an entry could not be read.
fn unread(status: Status) -> String {
    match status {
        Status::Unknown(why) => why,
        _ => "the CLI is gone".to_owned(),
    }
}

/// Runs `action` through the agent's CLI. Fix removes the entry, then adds
/// the right one. Connect and Fix also write the skill; Remove deletes it.
pub fn act(agent: Agent, action: Action, env: &Env) -> Result<(), String> {
    act_in(agent, action, env, true)
}

/// [`act`], which without `every_scope` fails and changes no entry when
/// several scopes have one.
fn act_in(agent: Agent, action: Action, env: &Env, every_scope: bool) -> Result<(), String> {
    let program = env
        .find(agent.program())
        .ok_or_else(|| format!("{} is not installed", agent.label()))?;
    let call = |args: &[OsString]| -> Result<(), String> {
        let out = env.run(&program, args)?;
        if out.status.success() {
            return Ok(());
        }
        let stderr = String::from_utf8_lossy(&out.stderr);
        let stdout = String::from_utf8_lossy(&out.stdout);
        Err(failure(&stderr)
            .or_else(|| failure(&stdout))
            .unwrap_or_else(|| "the command failed".to_owned()))
    };
    // Removes the entry; of several, the one that counts each time, until
    // `keep` takes the next. Returns whether one stayed.
    let remove = |keep: Option<&dyn Fn(&Entry) -> bool>| -> Result<bool, String> {
        let args: Vec<OsString> = agent.remove_args().iter().map(OsString::from).collect();
        // Once for each of Claude Code's scopes.
        for _ in 0..3 {
            let Err(refused) = call(&args) else {
                return Ok(false);
            };
            let scope = entry(agent, env).ok().and_then(|entry| entry.scope);
            let Some(scope) = scope.filter(|_| every_scope) else {
                return Err(refused);
            };
            call(&[&args[..], &["-s".into(), scope.clone().into()]].concat())?;
            let Some(keep) = keep else { continue };
            match entry(agent, env) {
                Ok(next) if keep(&next) => return Ok(true),
                Ok(_) => {}
                Err(Status::NotRegistered) => return Ok(false),
                // The next one can be right: it stays until it can be read.
                Err(status) => {
                    let why = unread(status);
                    return Err(format!(
                        "removed its {scope} entry, but could not read the next: {why}"
                    ));
                }
            }
        }
        Err("its entry is still there".to_owned())
    };
    let add = || call(&agent.add_args(&env.link));
    match action {
        Action::Connect => {
            env.ensure_link()?;
            add()?;
            env.write_skill(agent)
        }
        Action::Fix => {
            env.ensure_link()?;
            // A right entry stays, with the options the person added to it
            // (`--engine`, Codex's `env_vars`); only the skill is rewritten.
            // Without options, one by name gets the link's path: the agent
            // can run with another `PATH`.
            let right = |entry: &Entry| {
                let named = entry.command == SERVER && !entry.customized();
                !named && entry_status(entry.clone(), env) == Status::Current
            };
            let stays = match entry(agent, env) {
                Ok(entry) => right(&entry) || remove(Some(&right))?,
                Err(Status::NotRegistered) => false,
                Err(status) => return Err(format!("could not read its entry: {}", unread(status))),
            };
            if !stays {
                add()?;
            }
            env.write_skill(agent)
        }
        Action::Remove => {
            remove(None)?;
            env.remove_skill(agent)
        }
    }
}

/// `claude mcp get`: indented `Command:`, `Args:` (space-joined), an
/// `Environment:` block of `NAME=value` lines, and the command that removes
/// it, which ends with `-s` and its scope.
fn parse_claude(text: &str) -> Option<Entry> {
    let mut entry = Entry::default();
    let mut seen = false;
    let mut in_env = false;
    for line in text.lines() {
        let trimmed = line.trim();
        if in_env {
            if let (true, Some((name, _))) = (line.starts_with("    "), trimmed.split_once('=')) {
                entry.env.push(name.to_owned());
                continue;
            }
            in_env = false;
        }
        if let Some(rest) = trimmed.strip_prefix("Command:") {
            entry.command = rest.trim().to_owned();
            seen = true;
        } else if let Some(rest) = trimmed.strip_prefix("Args:") {
            entry.args = rest.split_whitespace().map(str::to_owned).collect();
        } else if trimmed == "Environment:" {
            in_env = true;
        } else if trimmed.starts_with("Type:") {
            seen = true;
        } else if trimmed.starts_with("To remove") {
            let scope = trimmed.rsplit_once(" -s ");
            entry.scope = scope.map(|(_, scope)| scope.to_owned());
        }
    }
    seen.then_some(entry)
}

/// `codex mcp get --json`; warnings may precede the object.
fn parse_codex(text: &str) -> Option<Entry> {
    let value: serde_json::Value = serde_json::from_str(&text[text.find('{')?..]).ok()?;
    let transport = value.get("transport")?;
    let strings = |value: Option<&serde_json::Value>| -> Vec<String> {
        value
            .and_then(|v| v.as_array())
            .into_iter()
            .flatten()
            .filter_map(|v| v.as_str().map(str::to_owned))
            .collect()
    };
    let mut env: Vec<String> = transport
        .get("env")
        .and_then(|v| v.as_object())
        .into_iter()
        .flat_map(|map| map.keys().cloned())
        .collect();
    env.extend(strings(transport.get("env_vars")));
    Some(Entry {
        command: transport
            .get("command")
            .and_then(|v| v.as_str())
            .unwrap_or_default()
            .to_owned(),
        args: strings(transport.get("args")),
        env,
        disabled: value.get("enabled").and_then(|v| v.as_bool()) == Some(false),
        scope: None,
    })
}

/// `~/.gemini/config/mcp_config.json`: `mcpServers` maps each name to its
/// `command`, `args`, `env` and `disabled`; an HTTP server has `serverUrl`
/// instead of a command. `Ok(None)` when the server is not there.
fn parse_antigravity(text: &str) -> Result<Option<Entry>, ()> {
    if text.trim().is_empty() {
        return Ok(None);
    }
    let value: serde_json::Value = serde_json::from_str(text).map_err(|_| ())?;
    let Some(server) = value.get("mcpServers").and_then(|s| s.get(SERVER)) else {
        return Ok(None);
    };
    Ok(Some(Entry {
        command: server
            .get("command")
            .and_then(|v| v.as_str())
            .unwrap_or_default()
            .to_owned(),
        args: server
            .get("args")
            .and_then(|v| v.as_array())
            .into_iter()
            .flatten()
            .filter_map(|v| v.as_str().map(str::to_owned))
            .collect(),
        env: server
            .get("env")
            .and_then(|v| v.as_object())
            .into_iter()
            .flat_map(|map| map.keys().cloned())
            .collect(),
        disabled: server.get("disabled").and_then(|v| v.as_bool()) == Some(true),
        scope: None,
    }))
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::fs;
    use std::os::unix::fs::PermissionsExt as _;
    use std::path::Path;

    const LINK: &str = "/home/u/.local/bin/clast-browser";

    fn entry(command: &str, args: &[&str], env: &[&str]) -> Entry {
        Entry {
            command: command.into(),
            args: args.iter().map(|s| s.to_string()).collect(),
            env: env.iter().map(|s| s.to_string()).collect(),
            disabled: false,
            scope: None,
        }
    }

    #[test]
    fn judges_entries() {
        let link = Path::new(LINK);
        assert_eq!(judge(&entry(LINK, &["mcp"], &[]), link), Status::Current);
        assert_eq!(
            judge(&entry(LINK, &["mcp", "--engine", "firefox"], &[]), link),
            Status::Current
        );
        assert_eq!(
            judge(&entry(LINK, &["mcp"], &["OTHER"]), link),
            Status::Current
        );
        assert_eq!(
            judge(&entry(LINK, &["mcp"], &[TOKEN_ENV]), link),
            Status::NeedsFix(vec![Problem::PinnedToken])
        );
        let cargo = "/home/u/.cargo/bin/clast-browser-mcp";
        assert_eq!(
            judge(&entry(cargo, &[], &[TOKEN_ENV]), link),
            Status::NeedsFix(vec![Problem::Command(cargo.into()), Problem::PinnedToken])
        );
        assert_eq!(
            judge(&entry(LINK, &[], &[]), link),
            Status::NeedsFix(vec![Problem::Args(vec![])])
        );
    }

    #[test]
    fn parses_claude_output() {
        let text = "clast-browser:\n  Scope: User config (available in all your projects)\n  Status: ✘ Failed to connect\n  Type: stdio\n  Command: /a b/clast-browser\n  Args: mcp\n  Environment:\n    CLAST_BROWSER_TOKEN=abc\n    X=1\n\nTo remove this server, run: claude mcp remove clast-browser -s user\n";
        let env = ["CLAST_BROWSER_TOKEN", "X"];
        assert_eq!(
            parse_claude(text),
            Some(Entry {
                scope: Some("user".into()),
                ..entry("/a b/clast-browser", &["mcp"], &env)
            })
        );
        let none = "  Type: stdio\n  Command: /x\n  Args:\n  Environment:\n\nTo remove";
        assert_eq!(parse_claude(none), Some(entry("/x", &[], &[])));
        assert_eq!(parse_claude("nonsense"), None);
    }

    #[test]
    fn parses_codex_output() {
        let text = "WARNING: x\n{\"name\":\"clast-browser\",\"transport\":{\"type\":\"stdio\",\"command\":\"/x\",\"args\":[\"mcp\"],\"env\":{\"CLAST_BROWSER_TOKEN\":\"t\"},\"env_vars\":[\"Y\"]}}";
        assert_eq!(
            parse_codex(text),
            Some(entry("/x", &["mcp"], &["CLAST_BROWSER_TOKEN", "Y"]))
        );
        let null_env = "{\"transport\":{\"command\":\"/x\",\"args\":[],\"env\":null}}";
        assert_eq!(parse_codex(null_env), Some(entry("/x", &[], &[])));
        assert_eq!(parse_codex("{}"), None);
        let off = "{\"enabled\":false,\"transport\":{\"command\":\"/x\",\"args\":[]}}";
        assert!(parse_codex(off).unwrap().disabled);
    }

    #[test]
    fn parses_antigravity_config() {
        // As `agy mcp add -e CLAST_BROWSER_TOKEN=abc clast-browser -- '/a b/clast-browser' mcp`
        // and `agy mcp disable clast-browser` leave it.
        let text = "{\n  \"mcpServers\": {\n    \"clast-browser\": {\n      \"args\": [\n        \"mcp\"\n      ],\n      \"command\": \"/a b/clast-browser\",\n      \"disabled\": true,\n      \"env\": {\n        \"CLAST_BROWSER_TOKEN\": \"abc\"\n      }\n    }\n  }\n}\n";
        let mut off = entry("/a b/clast-browser", &["mcp"], &["CLAST_BROWSER_TOKEN"]);
        off.disabled = true;
        assert_eq!(parse_antigravity(text), Ok(Some(off)));
        let http = "{\"mcpServers\":{\"clast-browser\":{\"serverUrl\":\"https://x/mcp\"}}}";
        assert_eq!(parse_antigravity(http), Ok(Some(entry("", &[], &[]))));
        // `agy` leaves an empty file before its first server, and this after
        // removing the last one.
        assert_eq!(parse_antigravity(""), Ok(None));
        assert_eq!(parse_antigravity("{\n  \"mcpServers\": {}\n}\n"), Ok(None));
        assert_eq!(parse_antigravity("{\"mcpServers\":"), Err(()));
    }

    #[test]
    fn actions_follow_status() {
        let report = |status, link_ready| Report {
            agent: Agent::Claude,
            status,
            link: LINK.into(),
            link_ready,
            build: None,
        };
        let wrong = Status::NeedsFix(vec![Problem::PinnedToken]);
        assert!(report(Status::NotDetected, true).actions().is_empty());
        assert!(
            report(Status::Unknown("x".into()), true)
                .actions()
                .is_empty()
        );
        assert_eq!(
            report(Status::NotRegistered, true).actions(),
            [Action::Connect]
        );
        assert!(report(Status::NotRegistered, false).actions().is_empty());
        assert_eq!(report(Status::Current, true).actions(), [Action::Remove]);
        assert_eq!(
            report(wrong.clone(), true).actions(),
            [Action::Fix, Action::Remove]
        );
        assert_eq!(report(wrong, false).actions(), [Action::Remove]);
    }

    /// A stand-in `claude` and `codex` that keep one entry in `$HOME` and
    /// print what the real CLIs print for it.
    const CLAUDE: &str = r#"#!/bin/sh
s="$HOME/claude.store"
[ "$1" = mcp ] || exit 2
case "$2" in
get) [ -f "$s" ] || { echo "No MCP server named \"$3\". Run claude mcp add"; exit 1; }
  echo "$3:"; echo "  Scope: User config (available in all your projects)"
  echo "  Status: x Failed to connect"; cat "$s"; echo; echo "To remove this server, run: claude mcp remove";;
remove) [ "$3" = clast-browser ] && [ $# = 3 ] || exit 2
  [ -f "$s" ] || { echo "No MCP server named x" >&2; exit 1; }; rm "$s";;
add) shift 2; env=""
  while [ $# -gt 0 ]; do case "$1" in
    -s) [ "$2" = user ] || exit 2; shift 2;;
    -e) env="$env    $2
"; shift 2;;
    --) shift; break;;
    *) name=$1; shift;; esac; done
  [ "$name" = clast-browser ] || exit 2
  cmd=$1; shift
  { echo "  Type: stdio"; echo "  Command: $cmd"; echo "  Args: $*"; echo "  Environment:"; printf %s "$env"; } > "$s";;
*) exit 2;;
esac
"#;

    const CODEX: &str = r#"#!/bin/sh
s="$HOME/codex.store"
[ "$1" = mcp ] || exit 2
case "$2" in
get) [ -f "$s" ] || { echo "Error: No MCP server named '$3' found." >&2; exit 1; }
  echo "WARNING: noise" >&2; cat "$s";;
remove) [ -f "$s" ] || { echo "Error: No MCP server named" >&2; exit 1; }; rm "$s";;
add) shift 2; name=$1; shift; envj=null
  while [ $# -gt 0 ]; do case "$1" in
    --env) envj="{\"${2%%=*}\":\"${2#*=}\"}"; shift 2;;
    --) shift; break;;
    *) shift;; esac; done
  [ "$name" = clast-browser ] || exit 2
  cmd=$1; shift; a=""; for x in "$@"; do a="$a${a:+,}\"$x\""; done
  printf '{"name":"clast-browser","enabled":true,"transport":{"type":"stdio","command":"%s","args":[%s],"env":%s,"env_vars":[]}}' "$cmd" "$a" "$envj" > "$s";;
*) exit 2;;
esac
"#;

    /// `agy` has no `mcp get`; it keeps its servers in `ANTIGRAVITY_CONFIG`
    /// and rejects flags after the server name.
    const AGY: &str = r#"#!/bin/sh
s="$HOME/.gemini/config/mcp_config.json"
[ "$1" = mcp ] || exit 2
case "$2" in
remove) [ "$3" = clast-browser ] && [ $# = 3 ] || exit 2
  grep -q clast-browser "$s" 2>/dev/null || { echo "Error: MCP server \"$3\" not found" >&2; exit 1; }
  echo '{"mcpServers":{}}' > "$s";;
add) shift 2; envj="{}"
  while [ $# -gt 0 ]; do case "$1" in
    -e) envj="{\"${2%%=*}\":\"${2#*=}\"}"; shift 2;;
    -*) exit 2;;
    *) break;; esac; done
  [ "$1" = clast-browser ] || exit 2; shift
  [ "$1" = -- ] && shift
  case "$1" in -*) exit 2;; esac
  cmd=$1; shift; a=""; for x in "$@"; do a="$a${a:+,}\"$x\""; done
  mkdir -p "${s%/*}"
  printf '{"mcpServers":{"clast-browser":{"command":"%s","args":[%s],"env":%s,"disabled":false}}}' "$cmd" "$a" "$envj" > "$s";;
*) exit 2;;
esac
"#;

    /// Where the stand-in for `agent` keeps its entry.
    fn store(env: &Env, agent: Agent) -> PathBuf {
        match agent {
            Agent::Antigravity => env.home.join(ANTIGRAVITY_CONFIG),
            _ => env.home.join(format!("{}.store", agent.program())),
        }
    }

    struct Fixture {
        _dir: tempfile::TempDir,
        env: Env,
        bin: PathBuf,
    }

    fn script(path: &Path, body: &str) {
        fs::write(path, body).unwrap();
        fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
    }

    /// `agents` get a stub on `PATH`; the link exists when `link` is set.
    fn fixture(agents: &[Agent], link: bool) -> Fixture {
        let dir = tempfile::tempdir().unwrap();
        let bin = dir.path().join("bin");
        let home = dir.path().join("home");
        fs::create_dir_all(&bin).unwrap();
        fs::create_dir_all(home.join(".local/bin")).unwrap();
        for agent in agents {
            let body = match agent {
                Agent::Claude => CLAUDE,
                Agent::Codex => CODEX,
                Agent::Antigravity => AGY,
            };
            script(&bin.join(agent.program()), body);
        }
        let link_path = home.join(".local/bin/clast-browser");
        if link {
            script(
                &link_path,
                "#!/bin/sh\n[ \"$1\" = --version ] && echo build-42\n",
            );
        }
        let env = Env {
            path: format!("{}:/usr/bin:/bin", bin.display()).into(),
            home,
            link: link_path,
            bundled: None,
        };
        Fixture {
            _dir: dir,
            env,
            bin,
        }
    }

    /// Registers an entry through the stub's own `add`, as a user would.
    fn seed(fx: &Fixture, agent: Agent, command: &str, token: bool) {
        let pin = |flag: &'static str| -> Vec<&'static str> {
            if token {
                vec![flag, "CLAST_BROWSER_TOKEN=old"]
            } else {
                Vec::new()
            }
        };
        let mut args: Vec<OsString> = match agent {
            Agent::Claude => [vec!["mcp", "add", "-s", "user", SERVER], pin("-e")].concat(),
            Agent::Codex => [vec!["mcp", "add", SERVER], pin("--env")].concat(),
            // Antigravity takes flags only before the name.
            Agent::Antigravity => [vec!["mcp", "add"], pin("-e"), vec![SERVER]].concat(),
        }
        .into_iter()
        .map(Into::into)
        .collect();
        args.extend(["--".into(), command.into(), "mcp".into()]);
        let out = fx.env.run(&fx.bin.join(agent.program()), &args).unwrap();
        assert!(out.status.success());
    }

    fn state(fx: &Fixture, agent: Agent) -> Report {
        report(agent, &fx.env)
    }

    #[test]
    fn undetected_agent_has_no_actions() {
        let fx = fixture(&[Agent::Codex], true);
        let claude = state(&fx, Agent::Claude);
        assert_eq!(claude.status, Status::NotDetected);
        assert!(claude.actions().is_empty());
        assert!(act(Agent::Claude, Action::Connect, &fx.env).is_err());
        // The other agent is unaffected.
        assert_eq!(state(&fx, Agent::Codex).status, Status::NotRegistered);
    }

    #[test]
    fn connect_registers_the_link_without_a_token() {
        for agent in Agent::ALL {
            let fx = fixture(&[agent], true);
            let before = state(&fx, agent);
            assert_eq!(before.status, Status::NotRegistered, "{agent:?}");
            assert_eq!(before.actions(), [Action::Connect]);
            assert_eq!(before.build.as_deref(), Some("build-42"));

            act(agent, Action::Connect, &fx.env).unwrap();

            let stored = fs::read_to_string(store(&fx.env, agent)).unwrap();
            assert!(stored.contains(fx.env.link.to_str().unwrap()), "{stored}");
            assert!(!stored.contains(TOKEN_ENV), "{stored}");
            let after = state(&fx, agent);
            assert_eq!(after.status, Status::Current, "{agent:?}");
            assert_eq!(after.actions(), [Action::Remove]);
        }
    }

    #[test]
    fn fix_replaces_a_pinned_token() {
        for agent in Agent::ALL {
            let fx = fixture(&[agent], true);
            seed(&fx, agent, fx.env.link.to_str().unwrap(), true);
            let wrong = state(&fx, agent);
            // An entry added by hand comes without the skill.
            assert_eq!(
                wrong.status,
                Status::NeedsFix(vec![Problem::PinnedToken, Problem::Skill]),
                "{agent:?}"
            );
            assert_eq!(wrong.actions(), [Action::Fix, Action::Remove]);

            act(agent, Action::Fix, &fx.env).unwrap();
            assert_eq!(state(&fx, agent).status, Status::Current, "{agent:?}");
        }
    }

    #[test]
    fn fix_replaces_a_cargo_install() {
        for agent in Agent::ALL {
            let fx = fixture(&[agent], true);
            let cargo = "/home/u/.cargo/bin/clast-browser-mcp";
            seed(&fx, agent, cargo, true);
            assert_eq!(
                state(&fx, agent).status,
                Status::NeedsFix(vec![
                    Problem::Command(cargo.into()),
                    Problem::PinnedToken,
                    Problem::Skill
                ]),
                "{agent:?}"
            );
            act(agent, Action::Fix, &fx.env).unwrap();
            assert_eq!(state(&fx, agent).status, Status::Current, "{agent:?}");
        }
    }

    /// Claude Code 2.1.29 without an entry.
    #[test]
    fn an_old_claude_code_without_an_entry_can_be_connected() {
        let fx = fixture(&[], true);
        let old = CLAUDE.replace(
            r#"echo "No MCP server named \"$3\". Run claude mcp add"; exit 1"#,
            r#"echo "No MCP server found with name: $3" >&2; exit 1"#,
        );
        assert_ne!(old, CLAUDE);
        script(&fx.bin.join("claude"), &old);
        let before = state(&fx, Agent::Claude);
        assert_eq!(before.status, Status::NotRegistered);
        assert_eq!(before.actions(), [Action::Connect]);

        act(Agent::Claude, Action::Connect, &fx.env).unwrap();
        assert_eq!(state(&fx, Agent::Claude).status, Status::Current);
    }

    /// Claude Code with a file for each scope's entry, empty without one. As
    /// the real one, `get` shows the first of them and `remove` wants a
    /// scope when there are several.
    const CLAUDE_SCOPES: &str = r#"#!/bin/sh
[ "$1" = mcp ] || exit 2
has=""; for s in local project user; do [ -s "$HOME/$s.store" ] && has="$has $s"; done
none() { echo 'No MCP server named "clast-browser".' >&2; exit 1; }
case "$2" in
get) [ -n "$has" ] || none
  set -- $has; echo "clast-browser:"; cat "$HOME/$1.store"
  echo; echo "To remove this server, run: claude mcp remove \"clast-browser\" -s $1";;
remove) [ "$3" = clast-browser ] || exit 2
  case "$4 $5" in "-s local"|"-s project"|"-s user") : > "$HOME/$5.store"; exit;; esac
  [ -n "$has" ] || none
  set -- $has
  if [ $# -gt 1 ]; then
    { echo 'MCP server "clast-browser" exists in multiple scopes:'
      for s in $has; do echo "  - $s config ($HOME/.claude.json)"; done
      echo; echo "To remove from a specific scope, use:"
      for s in $has; do echo "  claude mcp remove \"clast-browser\" -s $s"; done; } >&2
    exit 1
  fi
  : > "$HOME/$1.store";;
add) [ "$3 $4 $5 $6" = "-s user clast-browser --" ] && [ ! -s "$HOME/user.store" ] || exit 2
  printf '  Type: stdio\n  Command: %s\n  Args: %s\n' "$7" "$8" > "$HOME/user.store";;
*) exit 2;;
esac
"#;

    /// Claude Code with `entries`: a scope, the program and its arguments.
    fn scoped(entries: &[(&str, &str, &str)]) -> Fixture {
        let fx = fixture(&[], true);
        script(&fx.bin.join("claude"), CLAUDE_SCOPES);
        for (scope, command, args) in entries {
            let entry = format!("  Type: stdio\n  Command: {command}\n  Args: {args}\n");
            fs::write(fx.env.home.join(format!("{scope}.store")), entry).unwrap();
        }
        fx
    }

    fn scopes(fx: &Fixture) -> Vec<&'static str> {
        let store = |scope: &str| fx.env.home.join(format!("{scope}.store"));
        let has = |scope: &&str| fs::metadata(store(scope)).is_ok_and(|m| m.len() > 0);
        ["local", "project", "user"]
            .into_iter()
            .filter(has)
            .collect()
    }

    #[test]
    fn fix_and_remove_reach_an_entry_in_every_scope() {
        let wrong = [
            ("local", "/some/other", "mcp"),
            ("project", "/some/project", "mcp"),
            ("user", "/some/program", "mcp"),
        ];
        for entries in [&wrong[..], &wrong[..2], &wrong[1..], &wrong[..1]] {
            let fx = scoped(entries);
            act(Agent::Claude, Action::Fix, &fx.env).unwrap();
            assert_eq!(state(&fx, Agent::Claude).status, Status::Current);
            assert_eq!(scopes(&fx), ["user"], "{entries:?}");

            let fx = scoped(entries);
            act(Agent::Claude, Action::Remove, &fx.env).unwrap();
            assert_eq!(state(&fx, Agent::Claude).status, Status::NotRegistered);
        }
    }

    #[test]
    fn fix_keeps_a_right_entry_behind_a_wrong_one() {
        let fx = scoped(&[("local", "/some/other", "mcp")]);
        let link = fx.env.link.display();
        let right = format!("  Type: stdio\n  Command: {link}\n  Args: mcp --engine firefox\n");
        let user = fx.env.home.join("user.store");
        fs::write(&user, &right).unwrap();

        act(Agent::Claude, Action::Fix, &fx.env).unwrap();

        assert_eq!(state(&fx, Agent::Claude).status, Status::Current);
        assert_eq!(scopes(&fx), ["user"]);
        assert_eq!(fs::read_to_string(&user).unwrap(), right);
    }

    /// What cannot be read can be right, with options of the person's.
    #[test]
    fn fix_keeps_an_entry_that_cannot_be_read_and_remove_does_not() {
        let fx = scoped(&[
            ("local", "/some/other", "mcp"),
            ("user", "/some/program", "mcp --engine firefox"),
        ]);
        let claude = fx.bin.join("claude");
        // `get` fails once the local entry is gone.
        let fails = r#"get) [ -s "$HOME/local.store" ] || { echo "broken config" >&2; exit 1; };"#;
        let broken = CLAUDE_SCOPES.replace("get)", fails);
        script(&claude, &broken);

        let why = act(Agent::Claude, Action::Fix, &fx.env).unwrap_err();

        assert_eq!(
            why,
            "removed its local entry, but could not read the next: broken config"
        );
        assert_eq!(scopes(&fx), ["user"]);

        let why = act(Agent::Claude, Action::Fix, &fx.env).unwrap_err();
        assert_eq!(why, "could not read its entry: broken config");
        assert_eq!(scopes(&fx), ["user"]);

        let user = fs::read(fx.env.home.join("user.store")).unwrap();
        fs::write(fx.env.home.join("local.store"), user).unwrap();
        act(Agent::Claude, Action::Remove, &fx.env).unwrap();
        assert!(scopes(&fx).is_empty());
    }

    #[test]
    fn only_an_answer_about_this_server_means_not_registered() {
        let fx = fixture(&[], true);
        for other in ["other", "clast-browser-backup"] {
            let answer =
                format!("#!/bin/sh\necho 'No MCP server named \"{other}\".' >&2; exit 1\n");
            script(&fx.bin.join("claude"), &answer);
            let status = state(&fx, Agent::Claude).status;
            assert!(matches!(status, Status::Unknown(_)), "{other}: {status:?}");
        }
    }

    /// The entry behind the older build's can be the person's own.
    #[test]
    fn a_start_leaves_entries_in_several_scopes_until_someone_asks() {
        let claude = Agent::Claude;
        let mut fx = fixture(&[], false);
        script(&fx.bin.join("claude"), CLAUDE_SCOPES);
        let app = |name: &str| fx._dir.path().join(name).join(SERVER);
        let (copy, now) = (app("copy"), app("now"));
        reports_build(&copy, OLD);
        reports_build(&now, NEW);
        fx.env.bundled = Some(now);
        for (scope, command) in [("local", copy.as_path()), ("user", Path::new("/some/own"))] {
            let entry = format!("  Command: {}\n  Args: mcp\n", command.display());
            fs::write(fx.env.home.join(format!("{scope}.store")), entry).unwrap();
        }

        let updated = update(&fx.env, None);
        let [(_, Err(why))] = &updated[..] else {
            panic!("{updated:?}");
        };
        let config = format!("config ({}/.claude.json)", fx.env.home.display());
        let named = format!("exists in multiple scopes: local {config}, user {config}");
        assert!(why.ends_with(&named), "{why}");
        assert_eq!(scopes(&fx), ["local", "user"]);

        assert_eq!(update(&fx.env, Some(claude)), done(claude));
        assert_eq!(scopes(&fx), ["user"]);
    }

    #[test]
    fn a_row_names_the_build_of_the_link_and_not_of_the_window() {
        let claude = Agent::Claude;
        let fx = updated(claude, OLD, NEW);
        let (text, _) = crate::ui::settings::agents::agent_text(&state(&fx, claude), None);
        assert_eq!(text, format!("Connected · the link runs build {OLD}"));
    }

    #[test]
    fn fix_turns_a_disabled_codex_entry_back_on() {
        let fx = fixture(&[Agent::Codex], true);
        act(Agent::Codex, Action::Connect, &fx.env).unwrap();
        let store = fx.env.home.join("codex.store");
        let on = fs::read_to_string(&store).unwrap();
        fs::write(&store, on.replace("\"enabled\":true", "\"enabled\":false")).unwrap();
        assert_eq!(
            state(&fx, Agent::Codex).status,
            Status::NeedsFix(vec![Problem::Disabled])
        );
        act(Agent::Codex, Action::Fix, &fx.env).unwrap();
        assert_eq!(state(&fx, Agent::Codex).status, Status::Current);
    }

    #[test]
    fn fix_turns_a_disabled_antigravity_entry_back_on() {
        let fx = fixture(&[Agent::Antigravity], true);
        act(Agent::Antigravity, Action::Connect, &fx.env).unwrap();
        let config = store(&fx.env, Agent::Antigravity);
        let on = fs::read_to_string(&config).unwrap();
        fs::write(
            &config,
            on.replace("\"disabled\":false", "\"disabled\":true"),
        )
        .unwrap();
        assert_eq!(
            state(&fx, Agent::Antigravity).status,
            Status::NeedsFix(vec![Problem::Disabled])
        );
        act(Agent::Antigravity, Action::Fix, &fx.env).unwrap();
        assert_eq!(state(&fx, Agent::Antigravity).status, Status::Current);
    }

    #[test]
    fn an_unreadable_antigravity_config_is_unknown() {
        let fx = fixture(&[Agent::Antigravity], true);
        let config = store(&fx.env, Agent::Antigravity);
        fs::create_dir_all(config.parent().unwrap()).unwrap();
        fs::write(&config, "{not json").unwrap();
        let report = state(&fx, Agent::Antigravity);
        assert!(
            matches!(report.status, Status::Unknown(ref e) if e.contains("mcp_config.json")),
            "{report:?}"
        );
        assert!(report.actions().is_empty());
    }

    #[test]
    fn remove_unregisters() {
        for agent in Agent::ALL {
            let fx = fixture(&[agent], true);
            act(agent, Action::Connect, &fx.env).unwrap();
            act(agent, Action::Remove, &fx.env).unwrap();
            assert_eq!(state(&fx, agent).status, Status::NotRegistered, "{agent:?}");
            assert!(!fx.env.skill_file(agent).parent().unwrap().exists());
        }
    }

    #[test]
    fn connect_installs_the_skill_where_each_agent_reads_it() {
        for (agent, dir) in [
            (Agent::Claude, ".claude/skills"),
            (Agent::Codex, ".agents/skills"),
            (Agent::Antigravity, ".gemini/config/skills"),
        ] {
            let fx = fixture(&[agent], true);
            act(agent, Action::Connect, &fx.env).unwrap();
            let file = fx.env.home.join(dir).join("clast-browser/SKILL.md");
            assert_eq!(fs::read_to_string(file).unwrap(), SKILL, "{agent:?}");
        }
        assert!(SKILL.starts_with("---\nname: clast-browser\n"));
    }

    #[test]
    fn fix_replaces_an_older_skill_and_keeps_the_entry() {
        let fx = fixture(&[Agent::Claude], true);
        act(Agent::Claude, Action::Connect, &fx.env).unwrap();
        // The person's own option, which a re-add would drop.
        let store = store(&fx.env, Agent::Claude);
        let entry = fs::read_to_string(&store).unwrap();
        fs::write(
            &store,
            entry.replace("Args: mcp", "Args: mcp --engine firefox"),
        )
        .unwrap();
        fs::write(fx.env.skill_file(Agent::Claude), "an older build's skill").unwrap();
        let stale = state(&fx, Agent::Claude);
        assert_eq!(stale.status, Status::NeedsFix(vec![Problem::Skill]));
        assert_eq!(stale.actions(), [Action::Fix, Action::Remove]);

        act(Agent::Claude, Action::Fix, &fx.env).unwrap();
        assert_eq!(state(&fx, Agent::Claude).status, Status::Current);
        assert!(
            fs::read_to_string(&store)
                .unwrap()
                .contains("--engine firefox")
        );
    }

    /// The README registers `clast-browser` by name, with an engine.
    #[test]
    fn an_entry_that_finds_the_link_on_path_is_right() {
        let fx = fixture(&[Agent::Claude], true);
        let args = ["mcp", "--engine", "chromium"];
        let store = store(&fx.env, Agent::Claude);
        let text = format!("  Command: {SERVER}\n  Args: {}\n", args.join(" "));
        fs::write(&store, &text).unwrap();
        fx.env.write_skill(Agent::Claude).unwrap();
        let elsewhere = state(&fx, Agent::Claude).status;
        let named = Status::NeedsFix(vec![Problem::Command(SERVER.into())]);
        assert_eq!(elsewhere, named, "PATH has no clast-browser");

        let bin = fx.env.link.parent().unwrap().display();
        let path = format!("{}:{bin}", fx.env.path.display());
        let env = Env {
            path: path.into(),
            ..fx.env.clone()
        };
        assert_eq!(report(Agent::Claude, &env).status, Status::Current);
        fs::remove_file(env.skill_file(Agent::Claude)).unwrap();
        act(Agent::Claude, Action::Fix, &env).unwrap();
        assert_eq!(report(Agent::Claude, &env).status, Status::Current);
        assert_eq!(fs::read_to_string(&store).unwrap(), text, "left as it was");
    }

    /// The agent can have another `PATH` than the app, with an old copy.
    #[test]
    fn a_start_gives_an_entry_by_name_the_path_of_the_link() {
        let mut fx = fixture(&[Agent::Claude], false);
        let nightly = |fx: &Fixture, build: &str| {
            let program = fx._dir.path().join(build).join(SERVER);
            fs::create_dir_all(program.parent().unwrap()).unwrap();
            script(
                &program,
                &format!("#!/bin/sh\necho 0.1.0-nightly.{build}\n"),
            );
            program
        };
        let old = nightly(&fx, "20261201.aaaaaaa");
        fx.env.bundled = Some(nightly(&fx, "20261202.bbbbbbb"));
        symlink(&old, &fx.env.link).unwrap();
        let bin = fx.env.link.parent().unwrap().display();
        fx.env.path = format!("{}:{bin}", fx.env.path.display()).into();
        let store = store(&fx.env, Agent::Claude);
        fs::write(&store, format!("  Command: {SERVER}\n  Args: mcp\n")).unwrap();

        let updated = update(&fx.env, None);
        assert_eq!(
            updated,
            [(
                Agent::Claude,
                Ok("0.1.0-nightly.20261202.bbbbbbb".to_owned())
            )]
        );
        assert!(fx.env.links_bundled());
        let entry = fs::read_to_string(&store).unwrap();
        let link = format!("Command: {}\n", fx.env.link.display());
        assert!(entry.contains(&link), "{entry}");
        assert_eq!(state(&fx, Agent::Claude).status, Status::Current);
    }

    #[test]
    fn remove_keeps_other_files_in_the_skill_directory() {
        let fx = fixture(&[Agent::Codex], true);
        act(Agent::Codex, Action::Connect, &fx.env).unwrap();
        let dir = fx.env.skill_file(Agent::Codex).parent().unwrap().to_owned();
        fs::write(dir.join("notes.md"), "mine").unwrap();
        act(Agent::Codex, Action::Remove, &fx.env).unwrap();
        assert!(!fx.env.skill_file(Agent::Codex).exists());
        assert_eq!(fs::read_to_string(dir.join("notes.md")).unwrap(), "mine");
    }

    #[test]
    fn without_a_link_nothing_points_at_it() {
        let fx = fixture(&[Agent::Claude], false);
        let before = state(&fx, Agent::Claude);
        assert_eq!(before.status, Status::NotRegistered);
        assert!(before.actions().is_empty());
        assert_eq!(before.build, None);
        let error = act(Agent::Claude, Action::Connect, &fx.env).unwrap_err();
        assert!(error.contains(INSTALL), "{error}");
    }

    /// A downloaded app has its `clast-browser` but no link yet.
    fn downloaded(fx: &mut Fixture, app: &str) -> PathBuf {
        let macos = fx._dir.path().join(app).join("Contents/MacOS");
        fs::create_dir_all(&macos).unwrap();
        let bundled = macos.join("clast-browser");
        script(
            &bundled,
            "#!/bin/sh\n[ \"$1\" = --version ] && echo build-7\n",
        );
        fx.env.bundled = Some(bundled.clone());
        bundled
    }

    #[test]
    fn connect_links_the_bundled_copy_when_the_link_is_missing() {
        for agent in Agent::ALL {
            let mut fx = fixture(&[agent], false);
            fs::remove_dir(fx.env.link.parent().unwrap()).unwrap();
            let bundled = downloaded(&mut fx, "Clast Browser.app");
            let before = state(&fx, agent);
            assert_eq!(before.actions(), [Action::Connect], "{agent:?}");

            act(agent, Action::Connect, &fx.env).unwrap();

            assert_eq!(fs::read_link(&fx.env.link).unwrap(), bundled);
            let after = state(&fx, agent);
            assert_eq!(after.status, Status::Current, "{agent:?}");
            assert_eq!(after.build.as_deref(), Some("build-7"));
        }
    }

    #[test]
    fn fix_replaces_a_link_to_a_deleted_app() {
        let mut fx = fixture(&[Agent::Claude], false);
        std::os::unix::fs::symlink("/gone/clast-browser", &fx.env.link).unwrap();
        seed(&fx, Agent::Claude, fx.env.link.to_str().unwrap(), true);
        let bundled = downloaded(&mut fx, "Clast Browser.app");
        assert_eq!(
            state(&fx, Agent::Claude).actions(),
            [Action::Fix, Action::Remove]
        );

        act(Agent::Claude, Action::Fix, &fx.env).unwrap();

        assert_eq!(fs::read_link(&fx.env.link).unwrap(), bundled);
        assert_eq!(state(&fx, Agent::Claude).status, Status::Current);
    }

    #[test]
    fn a_current_entry_with_a_dangling_link_needs_fixing() {
        let mut fx = fixture(&[Agent::Codex], false);
        std::os::unix::fs::symlink("/gone/clast-browser", &fx.env.link).unwrap();
        seed(&fx, Agent::Codex, fx.env.link.to_str().unwrap(), false);
        let broken = state(&fx, Agent::Codex);
        assert_eq!(
            broken.status,
            Status::NeedsFix(vec![Problem::MissingLink, Problem::Skill])
        );
        // Without a copy to link, only Remove; the view warns about the link.
        assert_eq!(broken.actions(), [Action::Remove]);
        assert!(!broken.link_ready);

        let bundled = downloaded(&mut fx, "Clast Browser.app");
        assert_eq!(
            state(&fx, Agent::Codex).actions(),
            [Action::Fix, Action::Remove]
        );
        act(Agent::Codex, Action::Fix, &fx.env).unwrap();
        assert_eq!(fs::read_link(&fx.env.link).unwrap(), bundled);
        assert_eq!(state(&fx, Agent::Codex).status, Status::Current);
    }

    #[test]
    fn an_existing_link_is_left_alone() {
        let mut fx = fixture(&[Agent::Claude], true);
        downloaded(&mut fx, "Clast Browser.app");
        act(Agent::Claude, Action::Connect, &fx.env).unwrap();
        assert!(
            fs::read_link(&fx.env.link).is_err(),
            "still the user's file"
        );
    }

    #[test]
    fn a_translocated_app_asks_to_be_moved_first() {
        let mut fx = fixture(&[Agent::Claude], false);
        downloaded(&mut fx, "AppTranslocation/X/d/Clast Browser.app");
        let error = act(Agent::Claude, Action::Connect, &fx.env).unwrap_err();
        assert!(error.contains("Applications"), "{error}");
        assert!(fs::symlink_metadata(&fx.env.link).is_err());
    }

    const OLD: &str = "0.1.0-nightly.20261201.aaaaaaa";
    const NEW: &str = "0.1.0-nightly.20261202.bbbbbbb";

    fn reports_build(path: &Path, build: &str) {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        script(path, &format!("#!/bin/sh\necho {build}\n"));
    }

    /// `agent` connected by an app of build `linked`, then started from
    /// another copy of build `bundled`.
    fn updated(agent: Agent, linked: &str, bundled: &str) -> Fixture {
        let mut fx = fixture(&[agent], false);
        let app = |name: &str| fx._dir.path().join(name).join(SERVER);
        let (before, now) = (app("before"), app("now"));
        reports_build(&before, linked);
        reports_build(&now, bundled);
        fx.env.bundled = Some(before);
        act(agent, Action::Connect, &fx.env).unwrap();
        fx.env.bundled = Some(now);
        fx
    }

    fn done(agent: Agent) -> Vec<(Agent, Result<String, String>)> {
        vec![(agent, Ok(NEW.to_owned()))]
    }

    #[test]
    fn update_moves_every_agent_to_the_new_build() {
        for agent in Agent::ALL {
            // The link still runs the older app.
            let fx = updated(agent, OLD, NEW);
            fs::write(fx.env.skill_file(agent), "an older build's skill").unwrap();
            assert_eq!(update(&fx.env, None), done(agent), "{agent:?}");
            let after = state(&fx, agent);
            assert_eq!(after.status, Status::Current, "{agent:?}");
            assert_eq!(after.build.as_deref(), Some(NEW));
            assert_eq!(update(&fx.env, None), [], "{agent:?}: nothing left");

            // Updated in place: only the skill is from the older build.
            fs::write(fx.env.skill_file(agent), "an older build's skill").unwrap();
            assert_eq!(update(&fx.env, None), done(agent), "{agent:?}");
            assert_eq!(state(&fx, agent).status, Status::Current, "{agent:?}");

            // Registered with an older copy of its own, as by hand.
            let copy = fx._dir.path().join("copy/clast-browser-mcp");
            reports_build(&copy, OLD);
            let cli = fx.bin.join(agent.program());
            fx.env.run(&cli, agent.remove_args()).unwrap();
            seed(&fx, agent, copy.to_str().unwrap(), true);
            assert_eq!(update(&fx.env, None), done(agent), "{agent:?}");
            assert_eq!(state(&fx, agent).status, Status::Current, "{agent:?}");
        }
    }

    #[test]
    fn update_leaves_what_no_older_build_left() {
        let claude = Agent::Claude;
        // A newer app, another channel's, a local build: each keeps its link.
        for linked in [
            "0.1.0-nightly.20261203.ccccccc",
            "0.1.0-alpha.1+aaaaaaa",
            "ccccccc",
        ] {
            let fx = updated(claude, linked, NEW);
            fs::write(fx.env.skill_file(claude), "that build's skill").unwrap();
            assert_eq!(update(&fx.env, None), [], "{linked}");
            assert_eq!(state(&fx, claude).build.as_deref(), Some(linked));
        }
        // A local build updates nothing.
        let fx = updated(claude, OLD, "ccccccc");
        assert_eq!(update(&fx.env, None), []);

        // An agent nobody connected, and entries the person changed.
        let fx = updated(claude, NEW, NEW);
        act(claude, Action::Remove, &fx.env).unwrap();
        assert_eq!(update(&fx.env, None), []);
        let copy = fx._dir.path().join("copy/clast-browser");
        reports_build(&copy, OLD);
        let entry = format!(
            "  Type: stdio\n  Command: {}\n  Args: mcp --engine firefox\n",
            copy.display()
        );
        fs::write(store(&fx.env, claude), &entry).unwrap();
        assert_eq!(update(&fx.env, None), []);
        assert_eq!(
            fs::read_to_string(store(&fx.env, claude)).unwrap(),
            entry,
            "its options would be lost"
        );

        let fx = updated(Agent::Codex, OLD, NEW);
        let store = store(&fx.env, Agent::Codex);
        let entry = fs::read_to_string(&store).unwrap();
        fs::write(
            &store,
            entry.replace("\"enabled\":true", "\"enabled\":false"),
        )
        .unwrap();
        assert_eq!(update(&fx.env, None), []);
    }

    #[test]
    fn a_failed_update_says_why_and_can_be_retried() {
        let claude = Agent::Claude;
        let mut fx = fixture(&[claude], false);
        let (now, copy) = (
            fx._dir.path().join("now/clast-browser"),
            fx._dir.path().join("copy/clast-browser"),
        );
        reports_build(&now, NEW);
        reports_build(&copy, OLD);
        fx.env.bundled = Some(now);
        seed(&fx, claude, copy.to_str().unwrap(), false);
        // `add` fails after `remove` took the old entry away.
        let cli = fx.bin.join(claude.program());
        script(
            &cli,
            &CLAUDE.replace("add) ", "add) echo 'disk full' >&2; exit 1;"),
        );
        assert_eq!(
            update(&fx.env, None),
            [(claude, Err("disk full".to_owned()))]
        );
        assert_eq!(state(&fx, claude).status, Status::NotRegistered);

        script(&cli, CLAUDE);
        assert_eq!(update(&fx.env, Some(claude)), done(claude));
        assert_eq!(state(&fx, claude).status, Status::Current);

        // The person's own file at the link's path is never replaced.
        fs::remove_file(&fx.env.link).unwrap();
        reports_build(&fx.env.link, OLD);
        let failed = update(&fx.env, None);
        assert!(
            matches!(&failed[..], [(_, Err(why))] if why.contains("is not a link")),
            "{failed:?}"
        );
        assert!(!fx.env.link.is_symlink());
    }
}
