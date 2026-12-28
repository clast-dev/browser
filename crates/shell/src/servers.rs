//! The servers whose agents the person helps from here (#893): which ones
//! they added, what each last answered, and the devices of their Tailscale
//! network to pick one from. The app connects to no other.

use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use clast_browser_sdk::{Client, Error, RemoteEndpoint, RemoteFailure, SessionInfo};
use tokio::process::Command;
use tokio::sync::{Notify, mpsc, oneshot, watch};

use crate::sessions::{Change, POLL_EVERY, SessionKey};

/// In the state directory. The service does not read it.
const FILE: &str = "shell-servers.json";

/// A server that did not answer is asked again after [`POLL_EVERY`], then
/// after ever longer, up to this.
const ASK_AGAIN_WITHIN: Duration = Duration::from_secs(60);

/// How long `tailscale status` may take.
const DEVICES_WITHIN: Duration = Duration::from_secs(5);

/// A server the person added.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Server {
    /// What `ssh` connects to. It names the server in the app too.
    pub name: String,
    /// Where `clast-browser` is there, when not on its `PATH`.
    pub browser: Option<String>,
    /// Whether its sessions show.
    pub open: bool,
}

impl Server {
    pub fn new(name: &str) -> Self {
        Self {
            name: name.to_owned(),
            browser: None,
            open: true,
        }
    }

    pub fn endpoint(&self) -> Result<RemoteEndpoint, String> {
        let endpoint = RemoteEndpoint::new(&self.name).map_err(|error| error.to_string())?;
        Ok(match &self.browser {
            Some(path) => endpoint.with_browser(path),
            None => endpoint,
        })
    }
}

/// The servers kept in `dir`; none when nothing was kept yet.
pub fn load(dir: &Path) -> Result<Vec<Server>, String> {
    let unread = |why: String| format!("Could not read your servers from {FILE}: {why}");
    let text = match std::fs::read_to_string(dir.join(FILE)) {
        Ok(text) => text,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(unread(error.to_string())),
    };
    let kept: serde_json::Value =
        serde_json::from_str(&text).map_err(|error| unread(error.to_string()))?;
    let servers = kept["servers"].as_array();
    let servers = servers.ok_or_else(|| unread("it has no list of servers".into()))?;
    servers
        .iter()
        .map(|server| {
            let name = server["name"].as_str();
            Ok(Server {
                name: name
                    .ok_or_else(|| unread("a server has no name".into()))?
                    .to_owned(),
                browser: server["browser"].as_str().map(str::to_owned),
                open: server["open"].as_bool().unwrap_or(true),
            })
        })
        .collect()
}

/// Makes `edit` to the kept list. Another app can keep its own changes there
/// too, so each is made to the list as it is now, one app at a time.
pub fn change(dir: &Path, edit: impl FnOnce(&mut Vec<Server>)) -> Result<(), String> {
    let failed = |error: std::io::Error| format!("Could not save your servers: {error}");
    let lock = std::fs::File::create(dir.join(format!("{FILE}.lock"))).map_err(failed)?;
    lock.lock().map_err(failed)?;
    let mut servers = load(dir)?;
    edit(&mut servers);
    save(dir, &servers).map_err(failed)
}

fn save(dir: &Path, servers: &[Server]) -> std::io::Result<()> {
    let servers: Vec<_> = servers
        .iter()
        .map(|server| {
            serde_json::json!({
                "name": server.name, "browser": server.browser, "open": server.open,
            })
        })
        .collect();
    let text = format!("{:#}\n", serde_json::json!({ "servers": servers }));
    // Whole or not at all: a half written list could not be read again.
    let new = dir.join(format!("{FILE}.new"));
    std::fs::write(&new, text)?;
    std::fs::rename(&new, dir.join(FILE))
}

/// What a server last answered.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Answer {
    Sessions {
        list: Vec<SessionInfo>,
        /// The login it looked in, asked for when there are none.
        login: Option<String>,
    },
    Failed(Failure),
}

/// Why a server gives no sessions.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Failure {
    /// In a few words, beside the server's name.
    pub short: &'static str,
    pub message: String,
    /// The server has no `clast-browser` where a command looks for one.
    pub needs_path: bool,
}

impl Failure {
    fn new(server: &str, error: &Error) -> Self {
        let reason = match error {
            Error::Remote { reason, .. } => Some(*reason),
            _ => None,
        };
        let short = match reason {
            Some(RemoteFailure::Ssh) => "can't connect",
            Some(RemoteFailure::NoBrowser) => "not installed",
            Some(RemoteFailure::NoBridge | RemoteFailure::Protocol) => "needs an update",
            _ => "no answer",
        };
        let mut message = format!("{}.", error.to_string().trim_end_matches('.'));
        if reason == Some(RemoteFailure::Ssh) {
            message.push_str(&format!(
                " Make sure that “ssh {server}” works in a terminal and asks nothing."
            ));
        }
        Self {
            short,
            message,
            needs_path: reason == Some(RemoteFailure::NoBrowser),
        }
    }
}

/// Asks the server for its sessions again and again until nobody listens,
/// and at once when told to.
pub async fn follow(
    endpoint: RemoteEndpoint,
    again: Arc<Notify>,
    answers: watch::Sender<Option<Answer>>,
) {
    let mut login = None;
    let mut wait = POLL_EVERY;
    loop {
        let asking = async {
            let answer = ask(&endpoint, &mut login).await;
            let failed = matches!(answer, Answer::Failed(_));
            if !failed {
                wait = POLL_EVERY;
            }
            answers.send_if_modified(|last| {
                let changed = last.as_ref() != Some(&answer);
                *last = Some(answer);
                changed
            });
            tokio::time::sleep(wait).await;
            if failed {
                wait = (wait * 2).min(ASK_AGAIN_WITHIN);
            }
        };
        tokio::select! {
            () = answers.closed() => return,
            // Also in the middle of an attempt that hangs.
            () = again.notified() => {
                wait = POLL_EVERY;
                // The same answer once more is an answer too.
                answers.send_if_modified(|last| {
                    *last = None;
                    false
                });
            }
            () = asking => {}
        }
    }
}

/// `login` is kept until the next failure: the person may set another one up
/// before the server is reached again.
async fn ask(endpoint: &RemoteEndpoint, login: &mut Option<String>) -> Answer {
    match endpoint.list_sessions().await {
        Ok(list) => {
            if list.is_empty() && login.is_none() {
                *login = endpoint.login().await;
            }
            let login = login.clone();
            Answer::Sessions { list, login }
        }
        Err(error) => {
            *login = None;
            Answer::Failed(Failure::new(endpoint.server(), &error))
        }
    }
}

/// A change to a session on a server, and who waits for what came of it.
pub struct Asked {
    pub session: SessionKey,
    pub change: Change,
    pub done: oneshot::Sender<Result<(), String>>,
}

/// Has the server do what the person asks for, one after the other: an Undo
/// that overtook its End would find nothing to take back.
pub async fn change_sessions(
    endpoint: RemoteEndpoint,
    again: Arc<Notify>,
    mut asked: mpsc::UnboundedReceiver<Asked>,
) {
    while let Some(Asked {
        session,
        change,
        done,
    }) = asked.recv().await
    {
        done.send(change_session(&endpoint, &session, &change).await)
            .ok();
        again.notify_one();
    }
}

async fn change_session(
    endpoint: &RemoteEndpoint,
    session: &SessionKey,
    change: &Change,
) -> Result<(), String> {
    let refused = |error: &Error| change.refused(error);
    let mut client = endpoint.for_person().await.map_err(|e| refused(&e))?;
    match (still_there(&mut client, session).await, change) {
        (Ok(true), _) => change.run(&mut client).await,
        (Ok(false), Change::End(_) | Change::DeleteSpace(_)) => Ok(()),
        (Ok(false), _) => Err("The session is gone.".into()),
        (Err(error), _) => Err(refused(&error)),
    }
}

/// Whether the service on `client` has this very session. One that restarted
/// since the person saw the list gives the id to another.
pub async fn still_there(client: &mut Client, session: &SessionKey) -> Result<bool, Error> {
    let list = client.browser().list_sessions().await?;
    let same = |s: &SessionInfo| s.id == session.id && s.created_ms == session.created_ms;
    Ok(list.iter().any(same))
}

/// A computer of the person's Tailscale network.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Device {
    /// What `ssh` reaches it by.
    pub name: String,
    pub system: String,
    pub online: bool,
}

/// What `tailscale status` lists here; none without Tailscale.
///
/// On a Mac the command is Tailscale's app itself. While it is off, asking it
/// can start it, with its network extension and its updater. So it is asked
/// only where the network is up; its devices cannot be reached otherwise.
pub async fn devices() -> Vec<Device> {
    // A test must not depend on this computer's network, or touch it.
    if cfg!(test) || !on_tailnet() {
        return Vec::new();
    }
    for program in [
        "tailscale",
        // An app that the Dock started has only the system's `PATH`.
        "/opt/homebrew/bin/tailscale",
        "/usr/local/bin/tailscale",
        "/Applications/Tailscale.app/Contents/MacOS/Tailscale",
    ] {
        let mut command = Command::new(program);
        command
            .args(["status", "--json"])
            // The Mac app's own program is its command line with this.
            .env("TAILSCALE_BE_CLI", "1")
            .stdin(std::process::Stdio::null())
            .kill_on_drop(true);
        #[cfg(windows)]
        command.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
        match tokio::time::timeout(DEVICES_WITHIN, command.output()).await {
            Ok(Ok(said)) => return listed_devices(&said.stdout),
            Ok(Err(_)) => {}
            Err(_) => return Vec::new(),
        }
    }
    Vec::new()
}

/// Whether this Mac has an address in a Tailscale network now.
#[cfg(target_os = "macos")]
fn on_tailnet() -> bool {
    let mut first = std::ptr::null_mut();
    // SAFETY: on success `first` is a list that `freeifaddrs` frees below.
    if unsafe { libc::getifaddrs(&mut first) } != 0 {
        return false;
    }
    let (mut next, mut found) = (first, false);
    // SAFETY: each entry and its address live until the list is freed. An
    // address of the family `AF_INET6` is a `sockaddr_in6`.
    unsafe {
        while let Some(entry) = next.as_ref() {
            if let Some(address) = entry.ifa_addr.as_ref()
                && i32::from(address.sa_family) == libc::AF_INET6
            {
                let address = &*entry.ifa_addr.cast::<libc::sockaddr_in6>();
                found |= is_tailnet(address.sin6_addr.s6_addr.into());
            }
            next = entry.ifa_next;
        }
        libc::freeifaddrs(first);
    }
    found
}

/// Elsewhere the command is a program of its own, which starts nothing.
#[cfg(not(target_os = "macos"))]
fn on_tailnet() -> bool {
    true
}

/// Whether `address` is of fd7a:115c:a1e0::/48, which is Tailscale's own. Its
/// IPv4 addresses are of a range that providers and other tunnels use too.
#[cfg(target_os = "macos")]
fn is_tailnet(address: std::net::Ipv6Addr) -> bool {
    address.segments().starts_with(&[0xfd7a, 0x115c, 0xa1e0])
}

/// The devices of `tailscale status --json` that can be a server, those
/// online first.
fn listed_devices(status: &[u8]) -> Vec<Device> {
    let Ok(status) = serde_json::from_slice::<serde_json::Value>(status) else {
        return Vec::new();
    };
    let tailnet = &status["CurrentTailnet"];
    let suffix = tailnet["MagicDNSSuffix"].as_str().unwrap_or_default();
    let named = tailnet["MagicDNSEnabled"].as_bool().unwrap_or_default();
    let peers = status["Peer"].as_object().into_iter().flatten();
    let mut devices: Vec<_> = peers
        .filter_map(|(_, peer)| {
            let system = peer["OS"].as_str().unwrap_or_default();
            if matches!(system, "iOS" | "android" | "tvOS") {
                return None;
            }
            let full = peer["DNSName"].as_str().unwrap_or_default();
            let full = full.trim_end_matches('.');
            // A device that another network shares has only its full name.
            let own = full
                .strip_suffix(suffix)
                .and_then(|name| name.strip_suffix('.'));
            let name = match named {
                true => own.unwrap_or(full),
                false => peer["TailscaleIPs"][0].as_str().unwrap_or_default(),
            };
            RemoteEndpoint::new(name).ok()?;
            Some(Device {
                name: name.to_owned(),
                system: system.to_owned(),
                online: peer["Online"].as_bool().unwrap_or_default(),
            })
        })
        .collect();
    devices.sort_by(|a, b| (!a.online, &a.name).cmp(&(!b.online, &b.name)));
    devices
}

#[cfg(test)]
mod tests {
    use super::*;

    /// An attempt can hang for a minute.
    #[cfg(unix)]
    #[tokio::test]
    async fn asking_again_does_not_wait_for_an_attempt_that_hangs() {
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("log");
        let hangs = format!("echo start >> '{}'; exec sleep 60", log.display());
        let endpoint = Server::new("devbox").endpoint().unwrap();
        let endpoint = endpoint.with_ssh("/bin/sh", ["-c", &hangs]);
        let (again, (answers, answered)) = (Arc::new(Notify::new()), watch::channel(None));
        let following = tokio::spawn(follow(endpoint, again.clone(), answers));
        let started = async |times: usize| {
            let count = || std::fs::read_to_string(&log).map_or(0, |log| log.lines().count());
            let waiting = async {
                while count() < times {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            };
            tokio::time::timeout(Duration::from_secs(10), waiting)
                .await
                .expect("another attempt starts");
        };
        started(1).await;
        again.notify_one();
        started(2).await;
        // Nor does the end of the list.
        drop(answered);
        let ended = tokio::time::timeout(Duration::from_secs(10), following).await;
        ended.expect("it ends with the server").unwrap();
    }

    #[test]
    fn servers_are_kept_and_a_broken_list_is_not_taken_for_none() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(load(dir.path()), Ok(Vec::new()));
        let mut servers = vec![Server::new("devbox"), Server::new("me@100.64.0.1")];
        servers[1].browser = Some("~/bin/clast-browser".into());
        servers[1].open = false;
        save(dir.path(), &servers).unwrap();
        assert_eq!(load(dir.path()), Ok(servers));
        for broken in ["{", "[]", r#"{"servers": [{}]}"#] {
            std::fs::write(dir.path().join(FILE), broken).unwrap();
            assert!(load(dir.path()).is_err(), "{broken}");
        }
    }

    #[test]
    fn a_failure_says_which_fix_it_needs() {
        let failure = |reason| {
            let message = "ssh to devbox failed: no route".to_owned();
            Failure::new("devbox", &Error::Remote { reason, message })
        };
        let ssh = failure(RemoteFailure::Ssh);
        assert_eq!(ssh.short, "can't connect");
        assert_eq!(
            ssh.message,
            "ssh to devbox failed: no route. Make sure that “ssh devbox” works in a terminal and asks nothing."
        );
        assert!(failure(RemoteFailure::NoBrowser).needs_path);
        for old in [RemoteFailure::NoBridge, RemoteFailure::Protocol] {
            assert_eq!(failure(old).short, "needs an update");
        }
        assert_eq!(failure(RemoteFailure::Service).short, "no answer");
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn only_an_address_of_tailscales_own_is_a_tailnet() {
        assert!(is_tailnet("fd7a:115c:a1e0::1".parse().unwrap()));
        for other in ["fd7a:115c:a1e1::1", "fe80::1", "::ffff:100.64.0.1"] {
            assert!(!is_tailnet(other.parse().unwrap()), "{other}");
        }
    }

    /// Two apps have the same list. Neither writes what it read at its start.
    #[test]
    fn a_change_keeps_what_another_app_added() {
        let dir = tempfile::tempdir().unwrap();
        change(dir.path(), |servers| servers.push(Server::new("one"))).unwrap();
        change(dir.path(), |servers| servers.push(Server::new("two"))).unwrap();
        change(dir.path(), |servers| servers[0].open = false).unwrap();
        let kept = load(dir.path()).unwrap();
        assert_eq!((kept[0].open, kept[1].name.as_str()), (false, "two"));
        std::fs::write(dir.path().join(FILE), "{").unwrap();
        assert!(change(dir.path(), Vec::clear).is_err());
        assert_eq!(std::fs::read_to_string(dir.path().join(FILE)).unwrap(), "{");
    }

    #[test]
    fn a_device_goes_by_the_name_ssh_reaches_it_by() {
        let status = |named: bool| {
            let peer = |dns: &str, os: &str, online: bool, ip: &str| serde_json::json!({"DNSName": dns, "OS": os, "Online": online, "TailscaleIPs": [ip]});
            let status = serde_json::json!({
                "CurrentTailnet": {"MagicDNSSuffix": "net.ts.example", "MagicDNSEnabled": named},
                "Peer": {
                    "a": peer("asleep.net.ts.example.", "linux", false, "100.64.0.1"),
                    "b": peer("devbox.net.ts.example.", "linux", true, "100.64.0.2"),
                    "c": peer("shared.other.ts.example.", "macOS", true, "100.64.0.3"),
                    "d": peer("phone.net.ts.example.", "iOS", true, "100.64.0.4"),
                    "e": peer("", "linux", true, ""),
                },
            });
            let devices = listed_devices(status.to_string().as_bytes()).into_iter();
            devices.map(|d| (d.name, d.online)).collect::<Vec<_>>()
        };
        let names = |names: [(&str, bool); 3]| names.map(|(name, on)| (name.to_owned(), on));
        assert_eq!(
            status(true),
            names([
                ("devbox", true),
                ("shared.other.ts.example", true),
                ("asleep", false)
            ])
        );
        assert_eq!(
            status(false),
            names([
                ("100.64.0.2", true),
                ("100.64.0.3", true),
                ("100.64.0.1", false)
            ])
        );
        assert_eq!(listed_devices(b"Tailscale is stopped."), []);
    }
}
