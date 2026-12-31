use std::collections::{BTreeMap, BTreeSet};
use std::net::{Ipv4Addr, Ipv6Addr, SocketAddr};
use std::ops::RangeInclusive;
use std::path::{Path, PathBuf};
use std::time::Duration;

use clast_browser_os::net::connect_loopback;
use clast_browser_protocol::settings::{Key, Parsed, Setting, parse_ports};
use clast_browser_protocol::{DevServer, DevServerProject};
use serde_json::Value;
use tokio::task::JoinSet;

const CONCURRENT_PORTS: usize = 128;
// Closed loopback ports refuse at once; the timeout only bounds a busy
// listener's backlog, so it can be generous without slowing the scan.
const CONNECT_TIMEOUT: Duration = Duration::from_millis(250);

pub(super) struct Discovery {
    routes: Option<PathBuf>,
    /// The ports to scan, each once; none when scanning is off.
    ports: Vec<RangeInclusive<u16>>,
    scan: tokio::sync::Mutex<()>,
}

impl Discovery {
    pub(super) fn new(settings: &[Setting]) -> Self {
        let text = |key: Key| {
            let setting = settings.iter().find(|s| s.key == key.name());
            setting.map_or(key.default_text(), |s| s.value.as_str())
        };
        let checked = "effective settings are validated";
        let scan = Key::ScanPorts.parse(text(Key::ScanPorts)).expect(checked);
        let ports = if scan == Parsed::Switch(true) {
            parse_ports(text(Key::PortRange)).expect(checked)
        } else {
            Vec::new()
        };
        let routes = std::env::var_os("PORTLESS_ROUTES")
            .map(PathBuf::from)
            .or_else(|| std::env::home_dir().map(|home| home.join(".portless/routes.json")));
        Self {
            routes,
            ports,
            scan: tokio::sync::Mutex::new(()),
        }
    }

    pub(super) async fn list(&self, excluded: &[u16]) -> Vec<DevServerProject> {
        // Several new tabs can request a scan at once. Bound the combined socket use.
        let _scan = self.scan.lock().await;
        let mut routes = Vec::new();
        let mut proxy = Proxy::default();
        if let Some(path) = &self.routes
            && let Ok(bytes) = tokio::fs::read(path).await
        {
            routes = parse_routes(&bytes);
            proxy = Proxy::read(path).await;
        }
        routes.retain(|route| !excluded.contains(&route.port) && pid_alive(route.pid));
        routes.sort_by(|a, b| a.hostname.cmp(&b.hostname));

        let known: BTreeSet<_> = routes.iter().map(|route| route.port).collect();
        let candidates = self.ports.iter().cloned().flatten().filter(|port| {
            !known.contains(port) && !excluded.contains(port) && Some(*port) != proxy.port
        });
        let mut listening = probe_ports(known.iter().copied().chain(candidates)).await;
        let mut projects: BTreeMap<_, Vec<_>> = BTreeMap::new();
        for route in routes {
            let project = route
                .hostname
                .strip_suffix(".localhost")
                .expect("checked by parse_routes")
                .rsplit('.')
                .next()
                .expect("hostname has a project");
            projects
                .entry(project.to_owned())
                .or_default()
                .push(DevServer {
                    url: proxy.url(&route.hostname),
                    label: route.hostname,
                    up: listening.contains_key(&route.port),
                    reported_worktree: process_cwd(route.pid),
                });
        }
        let mut projects: Vec<_> = projects
            .into_iter()
            .map(|(project, servers)| DevServerProject {
                project: Some(project),
                servers,
            })
            .collect();
        listening.retain(|port, _| !known.contains(port));
        if !listening.is_empty() {
            projects.push(DevServerProject {
                project: None,
                servers: listening
                    .into_values()
                    .map(|addr| DevServer {
                        label: addr.to_string(),
                        url: format!("http://{addr}"),
                        up: true,
                        reported_worktree: None,
                    })
                    .collect(),
            });
        }
        projects
    }
}

struct Route {
    hostname: String,
    port: u16,
    pid: u32,
}

fn parse_routes(bytes: &[u8]) -> Vec<Route> {
    let Ok(entries) = serde_json::from_slice::<Vec<Value>>(bytes) else {
        return Vec::new();
    };
    entries
        .into_iter()
        .filter_map(|entry| {
            let hostname = entry.get("hostname")?.as_str()?.to_ascii_lowercase();
            // Only DNS labels under localhost can become clickable URLs.
            let project = hostname.strip_suffix(".localhost")?;
            if !project.split('.').all(|label| {
                !label.is_empty()
                    && label
                        .bytes()
                        .all(|c| c.is_ascii_alphanumeric() || c == b'-')
            }) {
                return None;
            }
            let port = u16::try_from(entry.get("port")?.as_u64()?).ok()?;
            let pid = u32::try_from(entry.get("pid")?.as_u64()?).ok()?;
            (port != 0).then_some(Route {
                hostname,
                port,
                pid,
            })
        })
        .collect()
}

#[derive(Default)]
struct Proxy {
    port: Option<u16>,
    tls: bool,
}

impl Proxy {
    async fn read(routes: &Path) -> Self {
        let dir = routes.parent().expect("routes is a file path");
        let port = tokio::fs::read_to_string(dir.join("proxy.port"))
            .await
            .ok()
            .and_then(|text| text.trim().parse().ok());
        let tls = tokio::fs::try_exists(dir.join("proxy.tls"))
            .await
            .unwrap_or(false);
        Self { port, tls }
    }

    fn url(&self, hostname: &str) -> String {
        let (scheme, default) = if self.tls || self.port.is_none() {
            ("https", 443)
        } else {
            ("http", 80)
        };
        match self.port {
            Some(port) if port != default => format!("{scheme}://{hostname}:{port}"),
            _ => format!("{scheme}://{hostname}"),
        }
    }
}

fn pid_alive(pid: u32) -> bool {
    // Static routes have no process.
    pid == 0 || clast_browser_os::process::exists(pid)
}

fn process_cwd(pid: u32) -> Option<String> {
    #[cfg(target_os = "linux")]
    if pid > 0 {
        return std::fs::read_link(format!("/proc/{pid}/cwd"))
            .ok()
            .map(|path| path.to_string_lossy().into_owned());
    }
    let _ = pid;
    None
}

async fn probe_ports(mut ports: impl Iterator<Item = u16>) -> BTreeMap<u16, SocketAddr> {
    let mut pending = JoinSet::new();
    for port in ports.by_ref().take(CONCURRENT_PORTS) {
        pending.spawn(probe(port));
    }
    let mut listening = BTreeMap::new();
    while let Some(result) = pending.join_next().await {
        if let Ok(Some(addr)) = result {
            listening.insert(addr.port(), addr);
        }
        if let Some(port) = ports.next() {
            pending.spawn(probe(port));
        }
    }
    listening
}

async fn probe(port: u16) -> Option<SocketAddr> {
    for addr in [
        SocketAddr::from((Ipv4Addr::LOCALHOST, port)),
        SocketAddr::from((Ipv6Addr::LOCALHOST, port)),
    ] {
        if tokio::time::timeout(CONNECT_TIMEOUT, connect_loopback(addr))
            .await
            .is_ok_and(|result| result.is_ok())
        {
            return Some(addr);
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use std::time::Instant;

    use clast_browser_engine::{Engine, Result};
    use clast_browser_engine_fake::{FakeContext, FakeEngine};
    use clast_browser_protocol::settings::Source;
    use clast_browser_sdk::{Client, ErrorCode, WorkspaceEngine, WorkspaceOptions};
    use tokio::net::{TcpListener, TcpSocket};

    use super::*;
    use crate::{Config, Service};

    #[tokio::test]
    async fn portless_fixture_groups_projects_and_drops_dead_pids() {
        let dir = tempfile::tempdir().unwrap();
        let routes = dir.path().join("routes.json");
        std::fs::write(
            &routes,
            include_bytes!("../../../fixtures/portless-routes.json"),
        )
        .unwrap();
        std::fs::write(dir.path().join("proxy.port"), "1355\n").unwrap();
        std::fs::write(dir.path().join("proxy.tls"), "1").unwrap();
        let discovery = Discovery {
            routes: Some(routes),
            ports: Vec::new(),
            scan: Default::default(),
        };
        let list = discovery.list(&[]).await;
        let groups: Vec<_> = list
            .iter()
            .map(|group| {
                (
                    group.project.as_deref(),
                    group
                        .servers
                        .iter()
                        .map(|entry| entry.label.as_str())
                        .collect::<Vec<_>>(),
                )
            })
            .collect();
        assert_eq!(
            groups,
            [
                (
                    Some("orchard"),
                    vec!["api.orchard.localhost", "web.orchard.localhost"]
                ),
                (Some("studio"), vec!["app.studio.localhost"]),
            ]
        );
        assert_eq!(list[0].servers[1].url, "https://web.orchard.localhost:1355");
        assert_eq!(list[0].servers[1].reported_worktree, None);
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn live_portless_route_reports_the_process_cwd() {
        let dir = tempfile::tempdir().unwrap();
        let routes = dir.path().join("routes.json");
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        std::fs::write(
            &routes,
            serde_json::json!([{
                "hostname": "api.orchard.localhost", "port": port, "pid": std::process::id(),
            }])
            .to_string(),
        )
        .unwrap();
        let discovery = Discovery {
            routes: Some(routes),
            ports: parse_ports(&port.to_string()).unwrap(),
            scan: Default::default(),
        };
        let list = discovery.list(&[]).await;
        assert_eq!(
            list.len(),
            1,
            "the known port is not also listed as a scan result"
        );
        let server = &list[0].servers[0];
        assert!(server.up);
        assert_eq!(
            server.reported_worktree.as_deref(),
            std::env::current_dir().unwrap().to_str()
        );
    }

    #[tokio::test]
    async fn a_scan_of_the_default_range_waits_for_no_closed_port_and_lists_both_families() {
        let discovery = Discovery {
            routes: None,
            ports: parse_ports(Key::PortRange.default_text()).unwrap(),
            scan: Default::default(),
        };
        let mut ports = discovery.ports.iter().cloned().flatten();
        let (v4, v6, _held) = loop {
            let port = ports.next().expect("the range has free ports");
            // A port's IPv4 server is listed before its IPv6 one, so nobody
            // else may get the second port there.
            let held = TcpSocket::new_v4().unwrap();
            if let Ok(v4) = TcpListener::bind((Ipv4Addr::LOCALHOST, port)).await
                && let Some(port) = ports.next()
                && held.bind((Ipv4Addr::LOCALHOST, port).into()).is_ok()
                && let Ok(v6) = TcpListener::bind((Ipv6Addr::LOCALHOST, port)).await
            {
                break (v4, v6, held);
            }
        };
        let list = discovery.list(&[]).await;
        for server in [v4, v6] {
            let url = format!("http://{}", server.local_addr().unwrap());
            let mut listed = list.iter().flat_map(|project| &project.servers);
            assert!(listed.any(|entry| entry.url == url), "{url}: {list:?}");
        }
        // As many at once as the scan. A port that uses up a timeout takes at
        // least that long on any machine. The time of the whole scan says less:
        // 0.9 to 18.5 s on hosted Windows without one timeout (#1251).
        let mut probes = JoinSet::new();
        let ports = discovery.ports.iter().cloned().flatten();
        for port in ports.take(CONCURRENT_PORTS) {
            probes.spawn(async move {
                let started = Instant::now();
                probe(port).await.is_none().then(|| started.elapsed())
            });
        }
        let quickest = probes.join_all().await.into_iter().flatten().min();
        assert!(
            quickest.is_some_and(|took| took < CONNECT_TIMEOUT),
            "{quickest:?}"
        );
    }

    struct PortEngine([u16; 1]);

    impl Engine for PortEngine {
        type Context = FakeContext;

        fn capabilities(&self) -> &'static [clast_browser_engine::Capability] {
            FakeEngine.capabilities()
        }

        fn listening_ports(&self) -> &[u16] {
            &self.0
        }

        async fn create_context(&self) -> Result<Self::Context> {
            FakeEngine.create_context().await
        }
    }

    #[tokio::test]
    async fn host_lists_live_loopback_ports_but_never_the_engines_port() {
        let dir = tempfile::tempdir().unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let browser = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let hidden = browser.local_addr().unwrap().port();
        let (start, end) = (addr.port().min(hidden), addr.port().max(hidden));
        let config = Config {
            files_dir: dir.path().into(),
            max_loaded_tabs: None,
            relaunch: None,
            settings: vec![Setting {
                key: Key::PortRange.name().into(),
                value: format!("{start}-{end}"),
                source: Source::Flag,
            }],
        };
        // A real portless routes file may also be read; the assertions only
        // concern this test's two ephemeral ports.
        let (service, token) = Service::with_config(PortEngine([hidden]), config);
        let socket = dir.path().join("browser.sock");
        let ours = clast_browser_os::local::Listener::bind(&socket).unwrap();
        tokio::spawn(service.serve(ours));
        let mut owner = Client::connect(&socket, &token).await.unwrap();
        let grant = owner
            .create_workspace_on(WorkspaceOptions::new(WorkspaceEngine::Hosted))
            .await
            .unwrap();
        let mut agent = Client::connect(&socket, &grant.token).await.unwrap();
        assert_eq!(
            agent.browser().list_dev_servers().await.unwrap_err().code(),
            Some(ErrorCode::Forbidden)
        );
        let mut host = Client::connect(&socket, &grant.host_token).await.unwrap();
        let list = |projects: Vec<DevServerProject>| {
            projects
                .into_iter()
                .flat_map(|project| project.servers)
                .collect::<Vec<_>>()
        };
        let url = format!("http://{addr}");
        let excluded = format!("http://127.0.0.1:{hidden}");
        let before = list(host.browser().list_dev_servers().await.unwrap());
        assert!(before.iter().any(|server| server.url == url && server.up));
        assert!(before.iter().all(|server| server.url != excluded));
        drop(listener);
        let after = list(host.browser().list_dev_servers().await.unwrap());
        assert!(
            after
                .iter()
                .all(|server| server.url != url && server.url != excluded)
        );
    }
}
