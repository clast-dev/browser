//! `clast-browser-memory-bench` (#613): does one shared browser use less
//! memory than one browser per agent?
//!
//! ```text
//! cargo build --release --locked
//! target/release/clast-browser-memory-bench [--sizes 1,4,8] [--pages FILE]
//!     [--unload-after SECS] [--idle-wait SECS] [--out FILE]
//! ```
//!
//! Four setups at each N:
//!
//! - `shared`: one `clast-browserd`, N workspaces in its one Chromium.
//! - `separate`: N `clast-browserd` processes with one workspace each, so N
//!   Chromiums. Same binary, flags and driver as `shared`, so the only
//!   difference is sharing (see `bench/README.md` for why this stands in for
//!   N separate Playwright browsers).
//! - each with idle-tab unloading `on` (`--unload-idle-after`) and `off`.
//!
//! Every workspace runs the same task concurrently: open each page in the
//! pages file in its own tab, snapshot it, press `Add one` and type into
//! `Name` where the page has them. The bench samples the whole process tree
//! of the daemons three times: `started` (daemons and workspaces up, no
//! tabs), `active` (task done) and `idle` (after `--idle-wait` with no call).
//! The results go to `--out` as JSON and to stdout as a table.

mod measure;

use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::{Duration, Instant};

use clast_browser_sdk::{Client, WorkspaceEngine, WorkspaceOptions};
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::process::{Child, Command};

use measure::Sample;

const USAGE: &str = "usage: clast-browser-memory-bench [--sizes 1,4,8] [--pages FILE] [--unload-after SECS] [--idle-wait SECS] [--daemon PATH] [--out FILE]";

struct Args {
    sizes: Vec<usize>,
    pages: PathBuf,
    unload_after: u64,
    idle_wait: u64,
    daemon: PathBuf,
    out: Option<PathBuf>,
}

fn parse_args() -> Result<Args, String> {
    let bench_dir = Path::new(env!("CARGO_MANIFEST_DIR"));
    let exe = std::env::current_exe().map_err(|e| e.to_string())?;
    let mut args = Args {
        sizes: vec![1, 4, 8],
        pages: bench_dir.join("pages.txt"),
        unload_after: 30,
        idle_wait: 45,
        daemon: exe.with_file_name("clast-browser"),
        out: None,
    };
    let mut it = std::env::args().skip(1);
    while let Some(flag) = it.next() {
        let mut value = || it.next().ok_or_else(|| format!("{flag} wants a value"));
        let number = |v: String| v.parse::<u64>().map_err(|_| format!("bad number {v}"));
        match flag.as_str() {
            "--sizes" => {
                args.sizes = value()?
                    .split(',')
                    .map(|s| s.parse().map_err(|_| format!("bad size {s}")))
                    .collect::<Result<_, _>>()?
            }
            "--pages" => args.pages = value()?.into(),
            "--unload-after" => args.unload_after = number(value()?)?,
            "--idle-wait" => args.idle_wait = number(value()?)?,
            "--daemon" => args.daemon = value()?.into(),
            "--out" => args.out = Some(value()?.into()),
            _ => return Err(USAGE.into()),
        }
    }
    if args.sizes.contains(&0) {
        return Err("--sizes must all be at least 1".into());
    }
    // The service looks for idle tabs every quarter of the unload delay, so
    // the last unload can land up to that much after the delay itself.
    let sweep = args.unload_after.div_ceil(4);
    if args.idle_wait < args.unload_after + sweep + 2 {
        return Err(format!(
            "--idle-wait must be at least --unload-after + {} s (one unload sweep + 2 s)",
            sweep + 2
        ));
    }
    Ok(args)
}

#[tokio::main]
async fn main() -> std::process::ExitCode {
    match run().await {
        Ok(()) => std::process::ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("clast-browser-memory-bench: {e}");
            std::process::ExitCode::FAILURE
        }
    }
}

async fn run() -> Result<(), String> {
    let args = parse_args()?;
    let base = serve_fixtures().await?;
    let pages = read_pages(&args.pages, &base)?;
    let mut runs = Vec::new();
    for &n in &args.sizes {
        for shared in [true, false] {
            for unload in [false, true] {
                let setup = Setup { n, shared, unload };
                eprintln!("running {}", setup.name());
                let result = run_setup(&args, &setup, &pages, &base).await?;
                eprintln!("  {}", row(&result));
                runs.push(result);
            }
        }
    }
    let report = json!({
        "environment": environment(&args.daemon)?,
        "pages": args.pages.file_name().map(|f| f.to_string_lossy().into_owned()),
        "page_urls": pages,
        "unload_after_seconds": args.unload_after,
        "idle_wait_seconds": args.idle_wait,
        "runs": runs,
    });
    println!("{}", table(&runs));
    if let Some(out) = &args.out {
        let text = serde_json::to_string_pretty(&report).map_err(|e| e.to_string())?;
        std::fs::write(out, text + "\n").map_err(|e| format!("{}: {e}", out.display()))?;
    }
    Ok(())
}

struct Setup {
    n: usize,
    shared: bool,
    unload: bool,
}

impl Setup {
    fn name(&self) -> String {
        format!(
            "{} N={} unloading {}",
            if self.shared { "shared" } else { "separate" },
            self.n,
            if self.unload { "on" } else { "off" }
        )
    }
}

/// A daemon not stopped through [`Daemon::stop`] (a run that failed) still
/// gets SIGTERM, so its Chromium does not outlive the bench.
impl Drop for Daemon {
    fn drop(&mut self) {
        if let Some(pid) = self.child.id() {
            // SAFETY: kill has no memory preconditions; the pid is our
            // unreaped child.
            unsafe { libc::kill(pid as i32, libc::SIGTERM) };
        }
    }
}

/// Lines of URLs; `fixture:NAME` is a page in `browser/fixtures/`.
fn read_pages(file: &Path, base: &str) -> Result<Vec<String>, String> {
    let text = std::fs::read_to_string(file).map_err(|e| format!("{}: {e}", file.display()))?;
    Ok(text
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty() && !l.starts_with('#'))
        .map(|l| match l.strip_prefix("fixture:") {
            Some(name) => format!("{base}/{name}"),
            None => l.to_owned(),
        })
        .collect())
}

struct Daemon {
    child: Child,
    socket: PathBuf,
    owner_token: String,
    dir: tempfile::TempDir,
}

impl Daemon {
    async fn start(args: &Args, unload: bool) -> Result<Daemon, String> {
        let dir = tempfile::tempdir().map_err(|e| e.to_string())?;
        let socket = dir.path().join("browser.sock");
        let unload_after = if unload {
            format!("{}s", args.unload_after)
        } else {
            "off".into()
        };
        let child = Command::new(&args.daemon)
            .args(clast_browser_sdk::serve_args(&args.daemon))
            .arg("--socket")
            .arg(&socket)
            .arg("--state-dir")
            .arg(dir.path())
            .args(["--unload-idle-after", &unload_after])
            .args(["--engine-sleep-after", "off"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .spawn()
            .map_err(|e| format!("{}: {e}", args.daemon.display()))?;
        // From here on, dropping the guard on an error stops the daemon.
        let mut daemon = Daemon {
            child,
            socket,
            owner_token: String::new(),
            dir,
        };
        let token_path = daemon.dir.path().join("owner-token");
        let deadline = tokio::time::Instant::now() + Duration::from_secs(60);
        loop {
            if let Some(status) = daemon.child.try_wait().map_err(|e| e.to_string())? {
                return Err(format!("clast-browserd exited during startup: {status}"));
            }
            if let Ok(token) = std::fs::read_to_string(&token_path) {
                let connect = Client::connect(&daemon.socket, token.trim());
                if let Ok(Ok(_)) = tokio::time::timeout_at(deadline, connect).await {
                    daemon.owner_token = token.trim().to_owned();
                    return Ok(daemon);
                }
            }
            if tokio::time::Instant::now() > deadline {
                let stopped = daemon.stop().await.err();
                return Err(format!(
                    "clast-browserd did not start within 60 s{}",
                    stopped.map_or(String::new(), |e| format!(" ({e})"))
                ));
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }

    fn pid(&self) -> u32 {
        self.child.id().expect("running")
    }

    async fn workspace(&self) -> Result<Client, String> {
        let err = |e: clast_browser_sdk::Error| e.to_string();
        let mut owner = Client::connect(&self.socket, &self.owner_token)
            .await
            .map_err(err)?;
        let grant = owner
            .create_workspace_on(WorkspaceOptions::new(WorkspaceEngine::Chromium))
            .await
            .map_err(err)?;
        Client::connect(&self.socket, &grant.token)
            .await
            .map_err(err)
    }

    /// SIGTERM, so the daemon closes its Chromium, then wait for it to exit.
    /// A daemon that ignores it is SIGKILLed, and any process of its tree
    /// still alive afterwards (a Chromium it did not close) is killed too.
    async fn stop(mut self) -> Result<(), String> {
        let Some(pid) = self.child.id() else {
            return Ok(()); // already exited and reaped
        };
        let mut tree = measure::tree(&[pid])?;
        tree.remove(&pid);
        let started = measure::start_times(&tree);
        // SAFETY: kill has no memory preconditions; the pid is our child.
        unsafe { libc::kill(pid as i32, libc::SIGTERM) };
        let graceful = tokio::time::timeout(Duration::from_secs(20), self.child.wait())
            .await
            .is_ok();
        if !graceful {
            let _ = self.child.kill().await;
        }
        // Kill only descendants that still have the start time they had
        // when listed, so a reused pid is never signalled.
        let mut leftover = 0;
        for (p, start) in measure::start_times(&tree) {
            if started.get(&p) == Some(&start) {
                // SAFETY: kill has no memory preconditions; p is the same
                // descendant process listed before the SIGTERM.
                unsafe { libc::kill(p as i32, libc::SIGKILL) };
                leftover += 1;
            }
        }
        if !graceful {
            return Err(format!(
                "clast-browserd ignored SIGTERM; killed it and {leftover} leftover processes"
            ));
        }
        if leftover > 0 {
            eprintln!("clast-browserd left {leftover} processes running; killed them");
        }
        Ok(())
    }
}

#[derive(Default)]
struct TaskResult {
    calls: u64,
    failures: Vec<String>,
}

/// One agent's task in its workspace. Public pages are only opened and
/// snapshotted; a fixture page (under `fixtures`) must have a control to act
/// on, or the run counts a failure instead of silently doing less work.
async fn task(client: &mut Client, pages: &[String], fixtures: &str) -> TaskResult {
    let mut r = TaskResult::default();
    for url in pages {
        r.calls += 1;
        let tab = match client.open_tab(Some(url)).await {
            Ok(tab) => tab,
            Err(e) => {
                r.failures.push(format!("open {url}: {e}"));
                continue;
            }
        };
        r.calls += 1;
        let text = match client.snapshot(&tab).await {
            Ok(snap) => snap.content.text,
            Err(e) => {
                r.failures.push(format!("snapshot {url}: {e}"));
                continue;
            }
        };
        let mut acted = false;
        if let Some(button) = ref_of(&text, "button \"Add one\"") {
            r.calls += 1;
            acted = true;
            if let Err(e) = client.click(&tab, &button).await {
                r.failures.push(format!("click {url}: {e}"));
            }
        }
        if let Some(field) = ref_of(&text, "textbox \"Name\"") {
            r.calls += 1;
            acted = true;
            if let Err(e) = client.type_text(&tab, &field, "bench").await {
                r.failures.push(format!("type {url}: {e}"));
            }
        }
        if !acted && url.starts_with(fixtures) {
            r.failures
                .push(format!("{url}: no \"Add one\" button or \"Name\" field"));
        }
    }
    r
}

/// The ref on the first snapshot line containing `needle`.
fn ref_of(snapshot: &str, needle: &str) -> Option<String> {
    let line = snapshot.lines().find(|l| l.contains(needle))?;
    let start = line.find("[ref=")? + 5;
    Some(line[start..].split(']').next()?.to_owned())
}

/// Runs one setup and stops its daemons whether it succeeded or not.
async fn run_setup(
    args: &Args,
    setup: &Setup,
    pages: &[String],
    fixtures: &str,
) -> Result<Value, String> {
    // A daemon that stays alive but stops answering would otherwise hang the
    // bench: the SDK waits for replies without a deadline.
    let deadline = Duration::from_secs(args.idle_wait + 600);
    let mut started = Vec::new();
    let run = measure_setup(args, setup, pages, fixtures, &mut started);
    let result = match tokio::time::timeout(deadline, run).await {
        Ok(result) => result,
        Err(_) => Err(format!(
            "{} did not finish within {} s",
            setup.name(),
            deadline.as_secs()
        )),
    };
    let mut stopped = Ok(());
    for d in started {
        if let Err(e) = d.stop().await {
            stopped = stopped.and(Err(e));
        }
    }
    let value = result?;
    stopped?;
    Ok(value)
}

async fn measure_setup(
    args: &Args,
    setup: &Setup,
    pages: &[String],
    fixtures: &str,
    started: &mut Vec<Daemon>,
) -> Result<Value, String> {
    let daemons = if setup.shared { 1 } else { setup.n };
    for _ in 0..daemons {
        started.push(Daemon::start(args, setup.unload).await?);
    }
    let roots: Vec<u32> = started.iter().map(Daemon::pid).collect();
    let mut clients = Vec::new();
    for i in 0..setup.n {
        clients.push(started[i % daemons].workspace().await?);
    }
    let at_start = measure::sample(&roots)?;

    let clock = Instant::now();
    let handles: Vec<_> = clients
        .into_iter()
        .map(|mut c| {
            let (pages, fixtures) = (pages.to_vec(), format!("{fixtures}/"));
            tokio::spawn(async move {
                let r = task(&mut c, &pages, &fixtures).await;
                (c, r)
            })
        })
        .collect();
    let mut clients = Vec::new();
    let (mut calls, mut failures) = (0, Vec::new());
    for h in handles {
        let (c, r) = h.await.map_err(|e| e.to_string())?;
        calls += r.calls;
        failures.extend(r.failures);
        clients.push(c);
    }
    let task_seconds = clock.elapsed().as_secs_f64();
    tokio::time::sleep(Duration::from_secs(2)).await;
    let active = measure::sample(&roots)?;
    // With unloading on, the first tabs may already be unloaded at the active
    // sample when the task took longer than the unload delay.
    let active_before_unload = !setup.unload || clock.elapsed().as_secs() < args.unload_after;
    tokio::time::sleep(Duration::from_secs(args.idle_wait)).await;

    // Tab state right before the idle sample. A usage call touches no tab, so
    // it neither delays an unload nor reloads a tab.
    let (mut loaded, mut unloaded) = (0, 0);
    for c in &mut clients {
        let u = c.usage().await.map_err(|e| e.to_string())?;
        loaded += u.loaded_tabs;
        unloaded += u.unloaded_tabs;
    }
    let idle = measure::sample(&roots)?;
    let idle_after_unload = !setup.unload || loaded == 0;
    drop(clients);
    Ok(json!({
        "setup": if setup.shared { "shared" } else { "separate" },
        "n": setup.n,
        "unloading": setup.unload,
        "browsers": daemons,
        "task_seconds": task_seconds,
        "active_before_unload": active_before_unload,
        "idle_after_unload": idle_after_unload,
        "calls": calls,
        "failures": failures,
        "tabs_after_idle": { "loaded": loaded, "unloaded": unloaded },
        "started": sample_json(&at_start),
        "active": sample_json(&active),
        "idle": sample_json(&idle),
    }))
}

fn sample_json(s: &Sample) -> Value {
    json!({
        "processes": s.processes,
        "memory_bytes": s.memory_bytes,
        "cpu_seconds": (s.cpu_seconds * 100.0).round() / 100.0,
    })
}

fn mib(v: &Value) -> f64 {
    v["memory_bytes"].as_u64().unwrap_or(0) as f64 / 1_048_576.0
}

fn row(r: &Value) -> String {
    format!(
        "| {} | {} | {} | {} | {:.0} | {:.0}{} | {:.0}{} | {} | {:.1} | {} |",
        r["n"],
        r["setup"].as_str().unwrap_or(""),
        if r["unloading"] == true { "on" } else { "off" },
        r["browsers"],
        mib(&r["started"]),
        mib(&r["active"]),
        mark(r["active_before_unload"] == false),
        mib(&r["idle"]),
        mark(r["idle_after_unload"] == false),
        r["idle"]["processes"],
        // Task CPU: started to active, so N browser startups are not charged.
        r["active"]["cpu_seconds"].as_f64().unwrap_or(0.0)
            - r["started"]["cpu_seconds"].as_f64().unwrap_or(0.0),
        r["failures"].as_array().map_or(0, Vec::len),
    )
}

/// Flags a sample that does not measure what its column says: an `active`
/// taken after tabs began to unload, or an `idle` taken before all had.
fn mark(invalid: bool) -> &'static str {
    if invalid { " (invalid)" } else { "" }
}

fn table(runs: &[Value]) -> String {
    let mut out = String::from(
        "| N | setup | unloading | browsers | started MiB | active MiB | idle MiB | idle processes | CPU s (task) | failures |\n|---|---|---|---|---|---|---|---|---|---|\n",
    );
    for r in runs {
        out += &row(r);
        out.push('\n');
    }
    out
}

fn environment(daemon: &Path) -> Result<Value, String> {
    let chrome = std::process::Command::new(daemon)
        .args(clast_browser_sdk::serve_args(daemon))
        .arg("--install")
        .output()
        .map_err(|e| e.to_string())?;
    let chrome = String::from_utf8_lossy(&chrome.stdout).trim().to_owned();
    let version = std::process::Command::new(&chrome)
        .arg("--version")
        .output()
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_owned())
        .unwrap_or_default();
    Ok(json!({
        "date": shell("date -u +%Y-%m-%dT%H:%M:%SZ"),
        "os": shell(if cfg!(target_os = "macos") {
            "echo \"macOS $(sw_vers -productVersion) ($(sw_vers -buildVersion))\""
        } else {
            ". /etc/os-release; echo \"$PRETTY_NAME, kernel $(uname -r)\""
        }),
        "machine": shell(if cfg!(target_os = "macos") {
            "echo \"$(sysctl -n hw.model), $(sysctl -n machdep.cpu.brand_string), $(sysctl -n hw.ncpu) threads, $(($(sysctl -n hw.memsize) / 1073741824)) GiB\""
        } else {
            "echo \"$(uname -m), $(grep -m1 'model name' /proc/cpuinfo | cut -d: -f2 | xargs), $(nproc) threads, $(($(grep MemTotal /proc/meminfo | awk '{print $2}') / 1048576)) GiB\""
        }),
        "chromium": version,
        "memory_metric": if cfg!(target_os = "macos") {
            "physical footprint (footprint, total over the process tree)"
        } else {
            "PSS (smaps_rollup, summed over the process tree)"
        },
    }))
}

fn shell(script: &str) -> String {
    std::process::Command::new("sh")
        .args(["-c", script])
        .output()
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_owned())
        .unwrap_or_default()
}

/// Serves `browser/fixtures/` on 127.0.0.1; returns the base URL.
async fn serve_fixtures() -> Result<String, String> {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("../fixtures");
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .map_err(|e| e.to_string())?;
    let base = format!(
        "http://{}",
        listener.local_addr().map_err(|e| e.to_string())?
    );
    tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            let dir = dir.clone();
            tokio::spawn(async move {
                let mut buf = vec![0u8; 4096];
                let n = stream.read(&mut buf).await.unwrap_or(0);
                let request = String::from_utf8_lossy(&buf[..n]);
                let target = request.split_whitespace().nth(1).unwrap_or("/");
                let name = target
                    .split('?')
                    .next()
                    .unwrap_or("")
                    .trim_start_matches('/');
                let page = (!name.is_empty() && !name.contains(['/', '\\']))
                    .then(|| std::fs::read_to_string(dir.join(name)).ok())
                    .flatten();
                let (status, body) = match page {
                    Some(body) => ("200 OK", body),
                    None => ("404 Not Found", String::new()),
                };
                let response = format!(
                    "HTTP/1.1 {status}\r\ncontent-type: text/html; charset=utf-8\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(response.as_bytes()).await;
            });
        }
    });
    Ok(base)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_refs() {
        let snap = "- document \"Counter\"\n  - button \"Add one\" [ref=e7]\n";
        assert_eq!(ref_of(snap, "button \"Add one\""), Some("e7".into()));
        assert_eq!(ref_of(snap, "textbox \"Name\""), None);
    }

    #[test]
    fn expands_fixture_pages() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("pages.txt");
        std::fs::write(&file, "# c\nfixture:counter.html\n\nhttps://example.com\n").unwrap();
        assert_eq!(
            read_pages(&file, "http://h").unwrap(),
            ["http://h/counter.html", "https://example.com"]
        );
    }
}
