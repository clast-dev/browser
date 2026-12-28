//! The servers whose agents the person helps from here (#893): which ones
//! they added, what each last answered, and the devices of their Tailscale
//! network to pick one from. The app connects to no other.

use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use clast_browser_sdk::{Error, RemoteEndpoint, RemoteFailure, SessionInfo};
use tokio::process::Command;
use tokio::sync::{Notify, watch};

use crate::sessions::POLL_EVERY;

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

pub fn save(dir: &Path, servers: &[Server]) -> Result<(), String> {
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
    std::fs::write(&new, text)
        .and_then(|()| std::fs::rename(&new, dir.join(FILE)))
        .map_err(|error| format!("Could not save your servers: {error}"))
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
        let listed = tokio::select! {
            () = answers.closed() => return,
            listed = endpoint.list_sessions() => listed,
        };
        let answer = match listed {
            Ok(list) => {
                wait = POLL_EVERY;
                if list.is_empty() && login.is_none() {
                    login = endpoint.login().await;
                }
                let login = login.clone();
                Answer::Sessions { list, login }
            }
            Err(error) => Answer::Failed(Failure::new(endpoint.server(), &error)),
        };
        let failed = matches!(answer, Answer::Failed(_));
        answers.send_if_modified(|last| {
            let changed = last.as_ref() != Some(&answer);
            *last = Some(answer);
            changed
        });
        tokio::select! {
            () = answers.closed() => return,
            () = again.notified() => {
                wait = POLL_EVERY;
                // The same answer once more is an answer too.
                answers.send_if_modified(|last| {
                    *last = None;
                    false
                });
            }
            () = tokio::time::sleep(wait) => {
                if failed {
                    wait = (wait * 2).min(ASK_AGAIN_WITHIN);
                }
            }
        }
    }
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
    // SAFETY: each entry, its name and its address live until the list is
    // freed. An address of the family `AF_INET` is a `sockaddr_in`.
    unsafe {
        while let Some(entry) = next.as_ref() {
            let name = std::ffi::CStr::from_ptr(entry.ifa_name);
            if let Some(address) = entry.ifa_addr.as_ref()
                && i32::from(address.sa_family) == libc::AF_INET
            {
                let address = &*entry.ifa_addr.cast::<libc::sockaddr_in>();
                let bits = u32::from_be(address.sin_addr.s_addr);
                found |= is_tailnet(&name.to_string_lossy(), bits.into());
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

/// Tailscale gives out addresses of 100.64.0.0/10, on a tunnel. So can a
/// provider, but not on one.
#[cfg(target_os = "macos")]
fn is_tailnet(interface: &str, address: std::net::Ipv4Addr) -> bool {
    let [first, second, ..] = address.octets();
    interface.starts_with("utun") && first == 100 && second & 0xc0 == 64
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
    fn only_a_tunnel_with_a_tailscale_address_is_a_tailnet() {
        let on = |interface, address: [u8; 4]| is_tailnet(interface, address.into());
        assert!(on("utun4", [100, 64, 0, 1]) && on("utun4", [100, 127, 9, 9]));
        assert!(!on("utun4", [100, 128, 0, 1]) && !on("utun4", [10, 64, 0, 1]));
        assert!(!on("en0", [100, 64, 0, 1]));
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
