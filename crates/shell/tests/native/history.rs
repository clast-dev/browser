//! The History view against a real service: search by title and address,
//! Delete, each Clear range, and the mark on an agent's visits.

use std::panic::{AssertUnwindSafe, catch_unwind};
use std::time::Duration;

use clast_browser_sdk::{Client, Endpoint, HistoryEntry, WorkspaceGrant};
use clast_browser_shell::history::{Range, Row};
use clast_browser_shell::{Shell, open_shell};
use gpui::{AppContext as _, AsyncApp, Entity, WindowHandle};
use gpui_component::Root;
use tokio::io::{AsyncBufReadExt as _, AsyncWriteExt as _, BufReader};
use tokio::net::TcpListener;

/// A call claims its tab's commits for a second after its reply, so the next
/// one waits it out and each visit is attributed to its own caller.
const SETTLE: Duration = Duration::from_millis(1500);

struct Env<'a> {
    window: WindowHandle<Root>,
    shell: Entity<Shell>,
    endpoint: Endpoint,
    runtime: &'a tokio::runtime::Runtime,
}

/// Three pages with titles, on `127.0.0.1`.
async fn serve() -> String {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move {
        while let Ok((mut client, _)) = listener.accept().await {
            tokio::spawn(async move {
                let mut request = BufReader::new(&mut client);
                let mut first = String::new();
                request.read_line(&mut first).await.unwrap();
                let mut header = String::new();
                while request
                    .read_line(&mut header)
                    .await
                    .is_ok_and(|size| size > 2)
                {
                    header.clear();
                }
                let path = first.split_whitespace().nth(1).unwrap_or("/");
                let name = path.trim_start_matches('/');
                let body = format!("<!doctype html><title>Page {name}</title><h1>{name}</h1>");
                let reply = format!(
                    "HTTP/1.1 200 OK\r\ncontent-type: text/html\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = client.write_all(reply.as_bytes()).await;
            });
        }
    });
    base
}

async fn wait_for<T>(
    cx: &mut AsyncApp,
    label: &str,
    mut check: impl FnMut(&mut AsyncApp) -> Option<T>,
) -> T {
    for _ in 0..800 {
        if let Some(result) = check(cx) {
            return result;
        }
        cx.background_executor()
            .timer(Duration::from_millis(25))
            .await;
    }
    panic!("timed out waiting for {label}");
}

impl Env<'_> {
    fn rows(&self, cx: &mut AsyncApp) -> Option<Vec<Row>> {
        cx.read_entity(&self.shell, |shell, _| shell.history_rows())
    }

    /// The view's rows once `check` accepts them.
    async fn rows_where(
        &self,
        cx: &mut AsyncApp,
        label: &str,
        check: impl Fn(&[Row]) -> bool,
    ) -> Vec<Row> {
        wait_for(cx, label, |cx| self.rows(cx).filter(|rows| check(rows))).await
    }

    async fn owner_history(&self) -> Vec<HistoryEntry> {
        let endpoint = self.endpoint.clone();
        self.runtime
            .spawn(async move {
                let mut owner = endpoint.journal().await.unwrap();
                owner.history(None, None).await.unwrap()
            })
            .await
            .unwrap()
    }

    /// The service's history once it holds a visit to each of `urls`.
    async fn owner_history_with(&self, cx: &mut AsyncApp, urls: &[String]) {
        for _ in 0..400 {
            let entries = self.owner_history().await;
            if urls.iter().all(|u| entries.iter().any(|e| &e.url == u)) {
                return;
            }
            cx.background_executor()
                .timer(Duration::from_millis(25))
                .await;
        }
        panic!(
            "the service never recorded {urls:?}: {:?}",
            self.owner_history().await
        );
    }

    async fn workspace(&self) -> WorkspaceGrant {
        let endpoint = self.endpoint.clone();
        self.runtime
            .spawn(async move {
                let mut owner = endpoint.journal().await.unwrap();
                owner.create_chromium_workspace().await.unwrap()
            })
            .await
            .unwrap()
    }

    /// An agent visits `urls` in a new tab of a new workspace, then the
    /// person's app visits `person`; the service has recorded all of them.
    async fn browse(&self, cx: &mut AsyncApp, agent: &[String], person: &str) {
        let grant = self.workspace().await;
        let socket = self.endpoint.socket.clone();
        let (agent_urls, person_url) = (agent.to_vec(), person.to_owned());
        self.runtime
            .spawn(async move {
                let mut agent = Client::connect(&socket, &grant.token).await.unwrap();
                let tab = agent.open_tab(Some(&agent_urls[0])).await.unwrap();
                for url in &agent_urls[1..] {
                    agent.navigate(&tab, url).await.unwrap();
                    tokio::time::sleep(SETTLE).await;
                }
                tokio::time::sleep(SETTLE).await;
                let mut app = Client::connect(&socket, &grant.host_token).await.unwrap();
                app.navigate(&tab, &person_url).await.unwrap();
            })
            .await
            .unwrap();
        let mut urls = agent.to_vec();
        urls.push(person.to_owned());
        self.owner_history_with(cx, &urls).await;
    }
}

async fn check(cx: &mut AsyncApp, env: Env<'_>, base: String) {
    let (alpha, beta, gamma) = (
        format!("{base}/alpha"),
        format!("{base}/beta"),
        format!("{base}/gamma"),
    );
    // `run` opened History before the shell connected, so its first read
    // could not be sent; the view reads once the connection is ready.
    env.rows_where(cx, "the read after connecting", |rows| rows.is_empty())
        .await;

    env.browse(cx, &[alpha.clone(), beta.clone()], &gamma).await;

    let (window, shell) = (env.window, env.shell.clone());
    window
        .update(cx, |_, window, cx| {
            shell.update(cx, |shell, cx| shell.search_history("", window, cx));
        })
        .unwrap();
    let rows = env
        .rows_where(cx, "the three visits", |rows| {
            ["alpha", "beta", "gamma"]
                .iter()
                .all(|name| rows.iter().any(|row| row.url.ends_with(name)))
        })
        .await;

    // Agent-tagged entries are marked; the person's own is not.
    let find = |rows: &[Row], name: &str| {
        rows.iter()
            .find(|row| row.url.ends_with(name))
            .cloned()
            .unwrap()
    };
    assert_eq!(find(&rows, "alpha").title, "Page alpha");
    for name in ["alpha", "beta"] {
        let mark = find(&rows, name).agent.expect("an agent's visit is marked");
        assert!(mark.starts_with("Agent "), "{mark}");
    }
    assert_eq!(find(&rows, "gamma").agent, None);

    // Search matches title and address, ignoring case.
    let search = |cx: &mut AsyncApp, text: &'static str| {
        window
            .update(cx, |_, window, cx| {
                shell.update(cx, |shell, cx| shell.search_history(text, window, cx));
            })
            .unwrap();
    };
    search(cx, "BETA");
    let found = env
        .rows_where(cx, "the search for beta", |rows| {
            rows.iter().all(|row| row.url.ends_with("beta"))
        })
        .await;
    assert_eq!(found.len(), 1);
    search(cx, "127.0.0.1");
    env.rows_where(cx, "the search by address", |rows| rows.len() == 3)
        .await;
    search(cx, "no-such-page");
    env.rows_where(cx, "an empty search", |rows| rows.is_empty())
        .await;
    search(cx, "");
    env.rows_where(cx, "the full list", |rows| rows.len() == 3)
        .await;

    // Delete removes one entry.
    let beta_id = find(&rows, "beta").id;
    env.shell
        .update(cx, |shell, cx| shell.delete_history_entry(beta_id, cx));
    env.rows_where(cx, "beta deleted", |rows| {
        rows.len() == 2 && rows.iter().all(|row| !row.url.ends_with("beta"))
    })
    .await;
    let left = env.owner_history().await;
    assert!(left.iter().all(|e| e.url != beta) && left.len() == 2);

    // Each Clear range removes the visits just made.
    for range in Range::ALL {
        env.browse(
            cx,
            &[format!("{base}/{range:?}-1"), format!("{base}/{range:?}-2")],
            &format!("{base}/{range:?}-3"),
        )
        .await;
        search(cx, "");
        env.rows_where(cx, &format!("{range:?} visits listed"), |rows| {
            rows.len() >= 3
        })
        .await;
        env.shell
            .update(cx, |shell, cx| shell.clear_history(range, cx));
        env.rows_where(cx, &format!("{range:?} cleared"), |rows| rows.is_empty())
            .await;
        assert!(
            env.owner_history().await.is_empty(),
            "{range:?} left entries"
        );
    }
}

pub(crate) fn run() {
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let settings = "[history]\nrecord_agents = \"on\"\n";
    let (daemon, endpoint) = runtime.block_on(crate::daemon::start_with_settings(Some(settings)));
    let base = runtime.block_on(serve());
    gpui_platform::application()
        .with_assets(clast_browser_shell::ShellAssets)
        .run(move |cx| {
            let window = open_shell(cx, runtime.handle(), Ok(endpoint.clone()), false);
            let shell = window
                .update(cx, |root, _, _| {
                    root.view().clone().downcast().ok().unwrap()
                })
                .unwrap();
            // Before the connection is ready: Ready arrives on a later turn.
            window
                .update(cx, |_, window, cx| {
                    shell.update(cx, |shell: &mut Shell, cx| shell.toggle_history(window, cx));
                })
                .unwrap();
            cx.spawn(async move |cx| {
                let result = {
                    let mut test = std::pin::pin!(async {
                        let env = Env {
                            window,
                            shell,
                            endpoint,
                            runtime: &runtime,
                        };
                        check(cx, env, base).await;
                    });
                    std::future::poll_fn(|cx| {
                        catch_unwind(AssertUnwindSafe(|| test.as_mut().poll(cx))).map_or_else(
                            |panic| std::task::Poll::Ready(Err(panic)),
                            |poll| poll.map(Ok),
                        )
                    })
                    .await
                };
                drop(daemon);
                if result.is_err() {
                    std::process::exit(1);
                }
                cx.update(|cx| cx.quit());
            })
            .detach();
        });
}
