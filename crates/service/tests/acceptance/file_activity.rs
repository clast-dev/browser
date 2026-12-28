use super::*;
use clast_browser_engine_chromium::{Chromium, LaunchOptions, default_cache_dir, hold_chrome};
use clast_browser_sdk::{
    AppAnswer, AppHost, AppRequestEnd, AppWant, DownloadState, DriveInput, FileActivity,
    FileOutcome, SecretValue,
};
use std::sync::Arc;
use tokio::sync::{Notify, oneshot};

const WAIT: Duration = Duration::from_secs(8);
const FILE_ACTIVITY_PAGE: &str = include_str!("file-activity.html");

async fn activity(events: &mut Subscription, activity: FileActivity, outcome: FileOutcome) {
    tokio::time::timeout(WAIT, async {
        while let Some(event) = events.next().await.unwrap() {
            if matches!(event, Event::FileActivity { activity: got, outcome: ended, .. }
                if got == activity && ended == outcome)
            {
                return;
            }
        }
        panic!("workspace event stream closed");
    })
    .await
    .unwrap_or_else(|_| panic!("no {activity:?} {outcome:?} event"));
}

async fn next(app: &mut AppHost) -> Event {
    tokio::time::timeout(WAIT, app.next())
        .await
        .expect("app event timed out")
        .unwrap()
        .unwrap()
}

async fn request(app: &mut AppHost) -> (u64, String, String, AppWant) {
    loop {
        match next(app).await {
            Event::AppRequested {
                request,
                tab,
                origin,
                want,
                ..
            } => return (request, tab, origin, want),
            Event::AppRequestEnded { .. } | Event::AppDownloadEnded { .. } => {}
            other => panic!("unexpected app event: {other:?}"),
        }
    }
}

struct Workspace {
    agent: Client,
    app: AppHost,
    events: Subscription,
}

async fn workspace(socket: &Path, owner: &str) -> Workspace {
    workspace_for(socket, Client::connect(socket, owner).await.unwrap()).await
}

/// A workspace whose app uses `owner`'s connection.
async fn workspace_for(socket: &Path, mut owner: Client) -> Workspace {
    let grant = owner
        .create_workspace_on(WorkspaceOptions::new(WorkspaceEngine::Chromium))
        .await
        .unwrap();
    let app = AppHost::attach(owner, Some(&grant.workspace))
        .await
        .unwrap();
    let agent = Client::connect(socket, &grant.token).await.unwrap();
    let events = Client::connect(socket, &grant.token)
        .await
        .unwrap()
        .subscribe()
        .await
        .unwrap();
    Workspace { agent, app, events }
}

async fn click(agent: &mut Client, tab: &Tab, name: &str) {
    // A page a link opened is listed before its content arrives.
    let text = snapshot_with(agent, tab, name).await;
    agent.click(tab, &ref_of(&text, name)).await.unwrap();
}

fn path(path: &Path) -> SecretValue {
    SecretValue(path.to_str().unwrap().to_owned())
}

fn staged_files(dir: &Path) -> Vec<PathBuf> {
    fn scan(dir: &Path, staged: bool, files: &mut Vec<PathBuf>) {
        for entry in std::fs::read_dir(dir).into_iter().flatten().flatten() {
            let Ok(kind) = entry.file_type() else {
                continue;
            };
            if kind.is_dir() {
                scan(
                    &entry.path(),
                    staged || entry.file_name() == "download-staging",
                    files,
                );
            } else if staged && kind.is_file() {
                files.push(entry.path());
            }
        }
    }
    let mut files = Vec::new();
    scan(dir, false, &mut files);
    files
}

async fn until(mut condition: impl FnMut() -> bool) {
    tokio::time::timeout(WAIT, async {
        while !condition() {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("condition did not become true");
}

#[tokio::test]
async fn chromium_refuses_both_file_requests_without_an_app() {
    let (service, (base, _, _)) = (Service::start().await, fixture().await);
    let (mut ws, mut events) = service.subscribed().await;
    let tab = ws
        .open_tab(Some(&format!("{base}/file-activity.html")))
        .await
        .unwrap();
    let snapshot = ws.snapshot(&tab).await.unwrap().content.text;
    for (name, activity) in [
        ("Pick a file", FileActivity::FilePicker),
        ("Download a file", FileActivity::Download),
    ] {
        tokio::time::timeout(Duration::from_secs(1), async {
            ws.click(&tab, &ref_of(&snapshot, name)).await.unwrap();
            loop {
                if matches!(events.next().await.unwrap(), Some(Event::FileActivity {
                    tab: id, activity: got, outcome: FileOutcome::NoApp,
                }) if id == tab.0 && got == activity)
                {
                    break;
                }
            }
            let first = ws.take_notice();
            ws.snapshot(&tab).await.unwrap();
            assert!(
                matches!(first.or_else(|| ws.take_notice()), Some(Notice::FileActivity {
                activity: got, outcome: FileOutcome::NoApp, ..
            }) if got == activity)
            );
        })
        .await
        .unwrap_or_else(|_| panic!("{activity:?} was not refused within one second"));
    }
    let text = snapshot_with(&mut ws, &tab, "Picker cancelled").await;
    assert!(text.contains("Picker cancelled"), "{text}");
    assert!(staged_files(service.state.path()).is_empty());
}

#[tokio::test]
async fn chromium_saves_a_blob_and_cleans_refused_downloads() {
    let (service, (base, _, _)) = (Service::start().await, fixture().await);
    let Workspace {
        mut agent,
        mut app,
        mut events,
    } = workspace(&service.socket, &service.owner_token()).await;
    let tab = agent
        .open_tab(Some(&format!("{base}/file-activity.html")))
        .await
        .unwrap();
    let output = tempfile::tempdir().unwrap();
    let chosen = output.path().join("chosen.txt");
    let staged = || staged_files(service.state.path());
    for (before, answer, outcome, expected) in [
        (
            None,
            AppAnswer::Save {
                path: path(&chosen),
                replace: false,
            },
            FileOutcome::Finished,
            "download bytes",
        ),
        (
            Some("existing bytes"),
            AppAnswer::Save {
                path: path(&chosen),
                replace: false,
            },
            FileOutcome::Failed,
            "existing bytes",
        ),
        (
            None,
            AppAnswer::Save {
                path: path(&chosen),
                replace: true,
            },
            FileOutcome::Finished,
            "download bytes",
        ),
        (
            None,
            AppAnswer::Refuse,
            FileOutcome::Refused,
            "download bytes",
        ),
    ] {
        if let Some(before) = before {
            std::fs::write(&chosen, before).unwrap();
        }
        click(&mut agent, &tab, "Download a file").await;
        let (id, source, origin, want) = request(&mut app).await;
        assert_eq!((source, origin), (tab.0.clone(), base.clone()));
        assert!(
            matches!(want, AppWant::Download { url, filename }
            if url == "blob:" && filename == "fixture.txt"),
            "bad download metadata"
        );
        // A decision may come after Chromium has already downloaded the file.
        until(|| staged().iter().any(|file| file.extension().is_none())).await;
        app.answer(id, answer).await.unwrap();
        activity(&mut events, FileActivity::Download, outcome).await;
        assert_eq!(std::fs::read_to_string(&chosen).unwrap(), expected);
        until(|| staged().is_empty()).await;
        if outcome == FileOutcome::Finished
            && !matches!(agent.take_notice(), Some(Notice::FileActivity { .. }))
        {
            agent.snapshot(&tab).await.unwrap();
            assert!(matches!(
                agent.take_notice(),
                Some(Notice::FileActivity { .. })
            ));
        }
        assert!(
            matches!(next(&mut app).await, Event::AppRequestEnded { request, .. } if request == id)
        );
        // The app hears what became of a download it wanted.
        if outcome != FileOutcome::Refused {
            let saved = outcome == FileOutcome::Finished;
            let ended = Event::AppDownloadEnded { request: id, saved };
            assert_eq!(next(&mut app).await, ended);
        }
    }
    click(&mut agent, &tab, "Download a file").await;
    request(&mut app).await;
    until(|| !staged().is_empty()).await;
    app.close().await.unwrap();
    activity(&mut events, FileActivity::Download, FileOutcome::Refused).await;
    until(|| staged().is_empty()).await;
}

async fn fixture() -> (String, String, Arc<Notify>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let release = Arc::new(Notify::new());
    let grant = release.clone();
    tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            let grant = grant.clone();
            tokio::spawn(async move {
                let mut buf = [0; 4096];
                let n = stream.read(&mut buf).await.unwrap_or(0);
                let raw = String::from_utf8_lossy(&buf[..n]);
                let route = raw.split_whitespace().nth(1).unwrap_or("/");
                if route.ends_with("attachment") {
                    if stream.write_all(b"HTTP/1.1 200 OK\r\ncontent-type: application/octet-stream\r\ncontent-disposition: attachment; filename=fixture.bin\r\ncontent-length: 16\r\nconnection: close\r\n\r\nattachment").await.is_err() { return; }
                    if route != "/attachment" {
                        grant.notified().await;
                    }
                    if route == "/broken-attachment" {
                        // A reset: Chromium retries a download that only ends early.
                        stream.set_zero_linger().unwrap();
                        return;
                    }
                    let _ = stream.write_all(b" bytes").await;
                    return;
                }
                let body = match route.split('?').next().unwrap_or(route) {
                    "/frame" | "/file-activity.html" => FILE_ACTIVITY_PAGE.to_owned(),
                    "/opaque" => FILE_ACTIVITY_PAGE.replace("Pick a file", "Pick opaque file"),
                    _ => format!(
                        "<title>Files</title><a target=_blank href='/slow-attachment'>Open attachment</a>
                         <iframe title='Other site' src='http://localhost:{port}/frame'></iframe>
                         <iframe title='Opaque origin' sandbox='allow-scripts' src='/opaque'></iframe>"
                    ),
                };
                let response = format!(
                    "HTTP/1.1 200 OK\r\ncontent-type: text/html; charset=utf-8\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(response.as_bytes()).await;
            });
        }
    });
    (
        format!("http://127.0.0.1:{port}"),
        format!("http://localhost:{port}"),
        release,
    )
}

#[tokio::test]
async fn chromium_chooses_files_in_an_out_of_process_frame_and_expires_a_download() {
    let dir = tempfile::tempdir().unwrap();
    let profile = dir.path().join("profile");
    let exe = tokio::task::spawn_blocking(|| hold_chrome(&default_cache_dir()))
        .await
        .unwrap()
        .unwrap();
    let chromium = Chromium::launch(
        &exe.exe,
        &LaunchOptions {
            isolate_sites: true,
            profile: Some(profile.clone()),
            no_sandbox: std::env::var_os("CLAST_BROWSER_NO_SANDBOX").is_some_and(|v| v == "1"),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    let socket = dir.path().join("service.sock");
    let listener = clast_browser_os::local::Listener::bind(&socket).unwrap();
    let (service, owner) = clast_browser_service::Service::new(chromium, dir.path().join("files"));
    service.set_end_grace(Duration::ZERO);
    let serving = tokio::spawn(service.clone().serve(listener));
    let (base, frame, release) = fixture().await;
    let Workspace {
        mut agent,
        mut app,
        mut events,
    } = workspace(&socket, &owner).await;
    let tab = agent.open_tab(Some(&base)).await.unwrap();
    click(&mut agent, &tab, "Pick a file").await;
    let (id, source, origin, want) = request(&mut app).await;
    assert_eq!(
        (source, origin, want),
        (
            tab.0.clone(),
            frame.clone(),
            AppWant::Files { multiple: false }
        )
    );
    click(&mut agent, &tab, "Pick a file").await;
    assert!(
        tokio::time::timeout(Duration::from_millis(150), app.next())
            .await
            .is_err(),
        "duplicate chooser"
    );
    let selection = dir.path().join("chosen.txt");
    std::fs::write(&selection, "Text from the chosen file").unwrap();
    app.answer(
        id,
        AppAnswer::Files {
            paths: vec![path(&selection)],
        },
    )
    .await
    .unwrap();
    let text = snapshot_with(&mut agent, &tab, "Text from the chosen file").await;
    assert!(text.contains("Text from the chosen file"), "{text}");
    assert!(!text.contains(selection.to_str().unwrap()));
    assert_eq!(
        next(&mut app).await,
        Event::AppRequestEnded {
            request: id,
            reason: AppRequestEnd::Answered
        }
    );

    // The answer for a page that its frame has left must not reach the next.
    click(&mut agent, &tab, "Pick a file").await;
    let (id, source, _, _) = request(&mut app).await;
    assert_eq!(source, tab.0);
    click(&mut agent, &tab, "Load this page again").await;
    assert_eq!(
        next(&mut app).await,
        Event::AppRequestEnded {
            request: id,
            reason: AppRequestEnd::Cancelled
        }
    );
    let late = AppAnswer::Files {
        paths: vec![path(&selection)],
    };
    assert_eq!(
        app.answer(id, late).await.unwrap_err().code(),
        Some(ErrorCode::UnknownRequest)
    );

    click(&mut agent, &tab, "Pick opaque file").await;
    let (id, _, origin, want) = request(&mut app).await;
    assert_eq!(origin, "null");
    assert!(matches!(want, AppWant::Files { .. }));
    app.answer(id, AppAnswer::Refuse).await.unwrap();
    assert!(
        matches!(next(&mut app).await, Event::AppRequestEnded { request, .. } if request == id)
    );
    activity(&mut events, FileActivity::FilePicker, FileOutcome::Refused).await;

    click(&mut agent, &tab, "Pick a folder").await;
    activity(&mut events, FileActivity::FilePicker, FileOutcome::Refused).await;
    assert!(
        tokio::time::timeout(Duration::from_millis(150), app.next())
            .await
            .is_err(),
        "directory asked the app"
    );
    click(&mut agent, &tab, "Download a file").await;
    let (id, _, origin, want) = request(&mut app).await;
    assert_eq!(origin, frame);
    assert!(matches!(want, AppWant::Download { .. }));
    app.answer(id, AppAnswer::Refuse).await.unwrap();
    assert_eq!(
        next(&mut app).await,
        Event::AppRequestEnded {
            request: id,
            reason: AppRequestEnd::Refused
        }
    );
    agent
        .navigate(&tab, &format!("{frame}/frame"))
        .await
        .unwrap();
    click(&mut agent, &tab, "Open file API").await;
    activity(&mut events, FileActivity::FilePicker, FileOutcome::Refused).await;
    let text = snapshot_with(&mut agent, &tab, "AbortError").await;
    assert!(text.contains("AbortError"), "{text}");
    assert!(
        tokio::time::timeout(Duration::from_millis(150), app.next())
            .await
            .is_err(),
        "File System Access API asked the app"
    );

    click(&mut agent, &tab, "Download a file").await;
    let (id, _, _, _) = request(&mut app).await;
    until(|| !staged_files(&profile).is_empty()).await;
    tokio::time::pause();
    tokio::time::advance(Duration::from_secs(121)).await;
    tokio::time::resume();
    assert_eq!(
        next(&mut app).await,
        Event::AppRequestEnded {
            request: id,
            reason: AppRequestEnd::Timeout
        }
    );
    assert_eq!(
        app.answer(id, AppAnswer::Refuse).await.unwrap_err().code(),
        Some(ErrorCode::UnknownRequest)
    );
    activity(&mut events, FileActivity::Download, FileOutcome::Timeout).await;
    until(|| staged_files(&profile).is_empty()).await;

    let error = agent
        .navigate(&tab, &format!("{base}/slow-attachment"))
        .await
        .unwrap_err();
    assert_eq!(error.code(), Some(ErrorCode::NavigationFailed));
    let (id, _, _, _) = request(&mut app).await;
    let unfinished = dir.path().join("unfinished.bin");
    app.answer(
        id,
        AppAnswer::Save {
            path: path(&unfinished),
            replace: false,
        },
    )
    .await
    .unwrap();
    let Role::Workspace { workspace } = agent.role() else {
        panic!("expected an agent")
    };
    let mut owner = Client::connect(&socket, &owner).await.unwrap();
    owner.browser().end_session(workspace).await.unwrap();
    tokio::time::timeout(WAIT, async { while app.next().await.unwrap().is_some() {} })
        .await
        .unwrap();
    until(|| staged_files(&profile).is_empty()).await;
    release.notify_one();
    assert!(!unfinished.exists());
    service.close_browsers().await;
    serving.abort();
}

#[tokio::test]
async fn chromium_reports_a_direct_download_and_saves_an_approved_blank_target_after_tab_close() {
    let (service, (base, _, release)) = (Service::start().await, fixture().await);
    let Workspace {
        mut agent,
        mut app,
        mut events,
    } = workspace(&service.socket, &service.owner_token()).await;
    let tab = agent.open_tab(Some(&base)).await.unwrap();
    let error = agent
        .navigate(&tab, &format!("{base}/attachment"))
        .await
        .unwrap_err();
    assert_eq!(error.code(), Some(ErrorCode::NavigationFailed));
    assert!(error.to_string().contains("download"), "{error}");
    let (id, source, _, want) = request(&mut app).await;
    assert_eq!(source, tab.0);
    assert!(matches!(want, AppWant::Download { filename, .. } if filename == "fixture.bin"));
    app.answer(id, AppAnswer::Refuse).await.unwrap();

    click(&mut agent, &tab, "Open attachment").await;
    let (id, source, origin, want) = request(&mut app).await;
    assert_eq!((source, origin), (tab.0.clone(), base.clone()));
    assert!(matches!(want, AppWant::Download { filename, .. } if filename == "fixture.bin"));
    let output = tempfile::tempdir().unwrap();
    let target = output.path().join("approved.bin");
    app.answer(
        id,
        AppAnswer::Save {
            path: path(&target),
            replace: false,
        },
    )
    .await
    .unwrap();
    agent
        .navigate(&tab, &format!("{base}/frame"))
        .await
        .unwrap();
    agent.close_tab(&tab).await.unwrap();
    assert!(!target.exists(), "incomplete download published");
    release.notify_one();
    activity(&mut events, FileActivity::Download, FileOutcome::Finished).await;
    assert_eq!(std::fs::read_to_string(target).unwrap(), "attachment bytes");
}

#[tokio::test]
async fn chromium_saves_an_approved_download_and_refuses_new_ones_after_the_app_left() {
    let (service, (base, _, release)) = (Service::start().await, fixture().await);
    // Over v4, `close` returns once the service has let the app go. Over v3
    // the next download can come first, and is then `Refused` instead (#968).
    let owner = Client::connect_negotiated(&service.socket, &service.owner_token())
        .await
        .unwrap();
    assert!(owner.multiplex().is_some());
    let Workspace {
        mut agent,
        mut app,
        mut events,
    } = workspace_for(&service.socket, owner).await;
    let tab = agent.open_tab(Some(&base)).await.unwrap();
    let slow = format!("{base}/slow-attachment");
    agent.navigate(&tab, &slow).await.unwrap_err();
    let (id, _, _, _) = request(&mut app).await;
    let output = tempfile::tempdir().unwrap();
    let target = output.path().join("approved.bin");
    let save = AppAnswer::Save {
        path: path(&target),
        replace: false,
    };
    app.answer(id, save).await.unwrap();
    app.close().await.unwrap();

    let refused = format!("{base}/attachment");
    agent.navigate(&tab, &refused).await.unwrap_err();
    activity(&mut events, FileActivity::Download, FileOutcome::NoApp).await;
    // Only the approved one is left.
    until(|| staged_files(service.state.path()).len() == 1).await;
    release.notify_one();
    activity(&mut events, FileActivity::Download, FileOutcome::Finished).await;
    assert_eq!(std::fs::read_to_string(target).unwrap(), "attachment bytes");
    agent.navigate(&tab, &refused).await.unwrap_err();
    activity(&mut events, FileActivity::Download, FileOutcome::NoApp).await;
    until(|| staged_files(service.state.path()).is_empty()).await;
}

#[tokio::test]
async fn chromium_tells_agents_where_an_approved_download_is() {
    let (service, (base, _, _)) = (Service::start().await, fixture().await);
    let Workspace {
        mut agent,
        mut app,
        mut events,
    } = workspace(&service.socket, &service.owner_token()).await;
    let mut other = workspace(&service.socket, &service.owner_token()).await;
    let page = format!("{base}/file-activity.html");
    let tab = agent.open_tab(Some(&page)).await.unwrap();
    let output = tempfile::tempdir().unwrap();
    let [first, second] = ["fixture.txt", "fixture (1).txt"].map(|name| output.path().join(name));
    assert!(agent.list_downloads().await.unwrap().is_empty());

    // Two of one name: the second does not take the place of the first, and
    // its failure names no path.
    let shown = |path: &Path| Some(path.to_str().unwrap().to_owned());
    let mut expected = Vec::new();
    for (target, outcome, state, path_shown) in [
        (
            &first,
            FileOutcome::Finished,
            DownloadState::Finished,
            shown(&first),
        ),
        (&first, FileOutcome::Failed, DownloadState::Failed, None),
        (
            &second,
            FileOutcome::Finished,
            DownloadState::Finished,
            shown(&second),
        ),
    ] {
        click(&mut agent, &tab, "Download a file").await;
        let (id, ..) = request(&mut app).await;
        let last = agent.list_downloads().await.unwrap().pop().unwrap();
        assert_eq!((last.state, last.path), (DownloadState::Asked, None));
        app.save_for_agents(id, path(target), false).await.unwrap();
        activity(&mut events, FileActivity::Download, outcome).await;
        expected.push((tab.0.clone(), state, path_shown));
        assert_eq!(listed(&mut agent).await, expected);
        assert_eq!(std::fs::read(&first).unwrap(), b"download bytes");
    }
    assert_eq!(std::fs::read(&second).unwrap(), b"download bytes");

    // One that its app keeps to itself, and one that it refuses.
    let kept = output.path().join("kept.txt");
    let save = AppAnswer::Save {
        path: path(&kept),
        replace: false,
    };
    for (answer, outcome, state) in [
        (save, FileOutcome::Finished, DownloadState::Finished),
        (
            AppAnswer::Refuse,
            FileOutcome::Refused,
            DownloadState::Refused,
        ),
    ] {
        click(&mut agent, &tab, "Download a file").await;
        let (id, ..) = request(&mut app).await;
        app.answer(id, answer).await.unwrap();
        activity(&mut events, FileActivity::Download, outcome).await;
        expected.push((tab.0.clone(), state, None));
        assert_eq!(listed(&mut agent).await, expected);
    }

    // A name that climbs out of a folder is no path when the app sees it.
    let climbs = "data:text/html,<a download='../../climbs.txt' href='data:text/plain,x'>Climb</a>";
    agent.navigate(&tab, climbs).await.unwrap();
    click(&mut agent, &tab, "Climb").await;
    let (_, _, _, want) = request(&mut app).await;
    let AppWant::Download { filename, .. } = want else {
        panic!("{want:?}");
    };
    assert!(!filename.contains(['/', '\\']), "{filename}");
    // It ends with its page.
    agent.navigate(&tab, &page).await.unwrap();
    expected.push((tab.0.clone(), DownloadState::Cancelled, None));
    assert_eq!(listed(&mut agent).await, expected);

    app.close().await.unwrap();
    click(&mut agent, &tab, "Download a file").await;
    activity(&mut events, FileActivity::Download, FileOutcome::NoApp).await;
    expected.push((tab.0.clone(), DownloadState::NoApp, None));
    assert_eq!(listed(&mut agent).await, expected);
    until(|| staged_files(service.state.path()).is_empty()).await;

    // Of no other workspace, also with a tab of the same name.
    let theirs = other.agent.open_tab(Some(&page)).await.unwrap();
    assert_eq!(theirs, tab);
    assert!(other.agent.list_downloads().await.unwrap().is_empty());
}

/// The workspace's downloads, without their ids, which grow.
async fn listed(agent: &mut Client) -> Vec<(String, DownloadState, Option<String>)> {
    let downloads = agent.list_downloads().await.unwrap();
    assert!(downloads.is_sorted_by(|one, next| one.id < next.id));
    let listed = downloads.into_iter().map(|d| (d.tab, d.state, d.path));
    listed.collect()
}

#[tokio::test]
async fn chromium_tells_the_agent_about_a_download_that_fails_before_the_answer() {
    let (service, (base, _, release)) = (Service::start().await, fixture().await);
    let Workspace {
        mut agent,
        mut app,
        mut events,
    } = workspace(&service.socket, &service.owner_token()).await;
    let tab = agent.open_tab(Some(&base)).await.unwrap();
    let broken = format!("{base}/broken-attachment");
    agent.navigate(&tab, &broken).await.unwrap_err();
    let (id, _, _, _) = request(&mut app).await;
    release.notify_one();
    activity(&mut events, FileActivity::Download, FileOutcome::Failed).await;
    assert_eq!(
        next(&mut app).await,
        Event::AppRequestEnded {
            request: id,
            reason: AppRequestEnd::Cancelled,
        }
    );
    let failed = (tab.0.clone(), DownloadState::Failed, None);
    assert_eq!(listed(&mut agent).await, [failed]);
    until(|| staged_files(service.state.path()).is_empty()).await;
}

#[tokio::test]
async fn chromium_stops_asking_for_files_once_the_agent_uploads_them() {
    let (service, (base, _, _)) = (Service::start().await, fixture().await);
    let Workspace {
        mut agent, mut app, ..
    } = workspace(&service.socket, &service.owner_token()).await;
    let page = format!("{base}/file-activity.html");
    let tab = agent.open_tab(Some(&page)).await.unwrap();
    click(&mut agent, &tab, "Download a file").await;
    let (download, ..) = request(&mut app).await;
    click(&mut agent, &tab, "Pick a file").await;
    let (picker, ..) = request(&mut app).await;

    let file = UploadSource {
        name: "agent.txt".into(),
        mime: "text/plain".into(),
        bytes: b"Text from the agent".to_vec(),
    };
    let input = ref_of(
        &agent.snapshot(&tab).await.unwrap().content.text,
        "Pick a file",
    );
    agent.upload(&tab, &input, &[file]).await.unwrap();
    assert_eq!(
        next(&mut app).await,
        Event::AppRequestEnded {
            request: picker,
            reason: AppRequestEnd::Cancelled,
        }
    );
    // The page keeps the agent's file and hears of no cancel.
    let text = snapshot_with(&mut agent, &tab, "Text from the agent").await;
    assert!(!text.contains("Picker cancelled"), "{text}");
    app.answer(download, AppAnswer::Refuse).await.unwrap();
}

#[tokio::test]
async fn chromium_says_whether_a_person_had_the_tab_that_asks() {
    let (service, (base, _, _)) = (Service::start().await, fixture().await);
    let owner = service.owner_token();
    let Workspace {
        mut agent, mut app, ..
    } = workspace(&service.socket, &owner).await;
    let page = format!("{base}/file-activity.html");
    let tab = agent.open_tab(Some(&page)).await.unwrap();
    let Role::Workspace { workspace } = agent.role().clone() else {
        panic!("expected an agent")
    };
    let mut person = Client::connect(&service.socket, &owner).await.unwrap();
    // The first click takes the tab, and what it opens is the person's.
    let first_input = DriveInput::Click {
        x: 30.0,
        y: 18.0,
        count: 1,
        extend: false,
    };
    for by_person in [false, true] {
        match by_person {
            true => (person
                .browser()
                .drive(&workspace, &tab, first_input.clone()))
            .await
            .unwrap(),
            false => click(&mut agent, &tab, "Pick a file").await,
        }
        let Event::AppRequested {
            request,
            by_person: said,
            ..
        } = next(&mut app).await
        else {
            panic!("expected a request")
        };
        assert_eq!(said, Some(by_person));
        app.answer(request, AppAnswer::Refuse).await.unwrap();
        let ended = next(&mut app).await;
        assert!(matches!(ended, Event::AppRequestEnded { .. }), "{ended:?}");
    }
}

#[tokio::test]
async fn chromium_picker_requests_follow_their_own_popup_or_opener() {
    let (service, (base, _, _)) = (Service::start().await, fixture().await);
    let Workspace {
        mut agent, mut app, ..
    } = workspace(&service.socket, &service.owner_token()).await;
    let page = format!("{base}/file-activity.html");
    let opener = agent.open_tab(Some(&page)).await.unwrap();
    click(&mut agent, &opener, "Pick a file").await;
    let (opener_request, source, _, _) = request(&mut app).await;
    assert_eq!(source, opener.0);
    click(&mut agent, &opener, "Open picker tab").await;
    let popup = tokio::time::timeout(WAIT, async {
        loop {
            if let Some(tab) = agent
                .list_tabs()
                .await
                .unwrap()
                .into_iter()
                .find(|tab| tab.tab != opener && tab.url == page)
            {
                break tab.tab;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap();
    click(&mut agent, &popup, "Pick a file").await;
    let (popup_request, source, _, _) = request(&mut app).await;
    assert_eq!(source, popup.0);
    agent
        .navigate(&opener, &format!("{page}?next"))
        .await
        .unwrap();
    assert_eq!(
        next(&mut app).await,
        Event::AppRequestEnded {
            request: opener_request,
            reason: AppRequestEnd::Cancelled,
        }
    );
    click(&mut agent, &opener, "Pick a file").await;
    let (new_opener_request, source, _, _) = request(&mut app).await;
    assert_eq!(source, opener.0);
    agent
        .navigate(&popup, &format!("{page}?popup"))
        .await
        .unwrap();
    assert_eq!(
        next(&mut app).await,
        Event::AppRequestEnded {
            request: popup_request,
            reason: AppRequestEnd::Cancelled,
        }
    );
    click(&mut agent, &popup, "Pick a file").await;
    let (new_popup_request, source, _, _) = request(&mut app).await;
    assert_eq!(source, popup.0);
    agent.close_tab(&popup).await.unwrap();
    assert_eq!(
        next(&mut app).await,
        Event::AppRequestEnded {
            request: new_popup_request,
            reason: AppRequestEnd::Cancelled,
        }
    );
    agent.close_tab(&opener).await.unwrap();
    assert_eq!(
        next(&mut app).await,
        Event::AppRequestEnded {
            request: new_opener_request,
            reason: AppRequestEnd::Cancelled,
        }
    );
}

#[tokio::test]
async fn chromium_hides_copied_passwords_in_app_requests() {
    let (service, (base, _, _)) = (Service::start().await, fixture().await);
    let Workspace {
        mut agent, mut app, ..
    } = workspace(&service.socket, &service.owner_token()).await;
    let tab = agent
        .open_tab(Some(&format!("{base}/file-activity.html")))
        .await
        .unwrap();
    let snapshot = agent.snapshot(&tab).await.unwrap().content.text;
    let field = ref_of(&snapshot, "Fixture password");
    // The test server's host is also a password, so the frame's origin must be hidden.
    let host = base
        .split_once("://")
        .unwrap()
        .1
        .rsplit_once(':')
        .unwrap()
        .0;
    agent.fill(&tab, &field, host).await.unwrap();
    click(&mut agent, &tab, "Pick a file").await;
    let (id, _, origin, _) = request(&mut app).await;
    assert!(!origin.contains(host), "{origin}");
    app.answer(id, AppAnswer::Refuse).await.unwrap();
    // The browser replaces some characters of the second one in a file name.
    for secret in ["sample-fixture-phrase", "sample a/b:c phrase"] {
        agent.fill(&tab, &field, secret).await.unwrap();
        click(&mut agent, &tab, "Download with copied password").await;
        let (id, _, origin, want) = request(&mut app).await;
        let AppWant::Download { url, filename } = want else {
            panic!("{want:?}")
        };
        assert!(!origin.contains(host), "{origin}");
        assert!(!url.contains("phrase"), "{url}");
        assert!(!filename.contains("phrase"), "{filename}");
        assert!(url.contains("copied="), "{url}");
        assert!(filename.ends_with(".txt"), "{filename}");
        app.answer(id, AppAnswer::Refuse).await.unwrap();
    }
}

#[tokio::test]
async fn chromium_requests_of_a_script_written_tab_are_its_own() {
    let (service, (base, _, _)) = (Service::start().await, fixture().await);
    let Workspace {
        mut agent, mut app, ..
    } = workspace(&service.socket, &service.owner_token()).await;
    let page = format!("{base}/file-activity.html");
    let opener = agent.open_tab(Some(&page)).await.unwrap();
    click(&mut agent, &opener, "Open written tab").await;
    let written = tokio::time::timeout(WAIT, async {
        loop {
            let tabs = agent.list_tabs().await.unwrap();
            if let Some(tab) = tabs.into_iter().find(|tab| tab.tab != opener) {
                break tab.tab;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap();
    click(&mut agent, &written, "Pick a file").await;
    let (picker, source, origin, _) = request(&mut app).await;
    assert_eq!((source, origin), (written.0.clone(), base.clone()));
    click(&mut agent, &written, "Download here").await;
    let (download, source, origin, _) = request(&mut app).await;
    assert_eq!((source, origin), (written.0.clone(), base));
    agent.close_tab(&opener).await.unwrap();
    app.answer(picker, AppAnswer::Refuse).await.unwrap();
    assert!(
        matches!(next(&mut app).await, Event::AppRequestEnded { request, .. } if request == picker)
    );
    agent.close_tab(&written).await.unwrap();
    assert_eq!(
        next(&mut app).await,
        Event::AppRequestEnded {
            request: download,
            reason: AppRequestEnd::Cancelled,
        }
    );
}

#[tokio::test]
async fn chromium_open_tab_to_an_attachment_refuses_without_asking_an_app() {
    let (service, (base, _, _)) = (Service::start().await, fixture().await);
    let Workspace {
        mut agent,
        mut app,
        mut events,
    } = workspace(&service.socket, &service.owner_token()).await;
    let live = agent.open_tab(Some(&base)).await.unwrap();
    let error = agent
        .open_tab(Some(&format!("{base}/attachment")))
        .await
        .unwrap_err();
    assert_eq!(error.code(), Some(ErrorCode::NavigationFailed));
    assert!(error.to_string().contains("started a download"), "{error}");
    activity(&mut events, FileActivity::Download, FileOutcome::Refused).await;
    assert!(
        tokio::time::timeout(Duration::from_millis(150), app.next())
            .await
            .is_err()
    );
    assert_eq!(
        agent
            .list_tabs()
            .await
            .unwrap()
            .into_iter()
            .map(|tab| tab.tab)
            .collect::<Vec<_>>(),
        [live]
    );
    until(|| staged_files(service.state.path()).is_empty()).await;
}

/// Serves a page whose downloads wait for the server. Each request for one
/// sends how to let it begin, and how to see that the browser gave it up.
async fn late_downloads() -> (
    String,
    tokio::sync::mpsc::UnboundedReceiver<(oneshot::Sender<()>, oneshot::Receiver<()>)>,
) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let link = format!("<a download href={base}/late>");
    let page = format!(
        "<title>Late</title>{link}Download late</a>
         <a download=kept.txt href='data:text/plain,kept'>Download now</a>
         <button onclick=\"document.querySelector('iframe').remove()\">Remove the frame</button>
         <iframe srcdoc='{link}Download from a frame</a>'></iframe>"
    );
    let (requests, asked) = tokio::sync::mpsc::unbounded_channel();
    tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            let (requests, page) = (requests.clone(), page.clone());
            tokio::spawn(async move {
                let mut buf = [0; 4096];
                let n = stream.read(&mut buf).await.unwrap_or(0);
                if !buf[..n].starts_with(b"GET /late") {
                    let head = "HTTP/1.1 200 OK\r\ncontent-type: text/html\r\nconnection: close";
                    let response = format!("{head}\r\n\r\n{page}");
                    let _ = stream.write_all(response.as_bytes()).await;
                    return;
                }
                let (begin, begins) = oneshot::channel();
                let (_running, gave_up) = oneshot::channel();
                if requests.send((begin, gave_up)).is_err() || begins.await.is_err() {
                    return;
                }
                let head = "HTTP/1.1 200 OK\r\ncontent-type: application/octet-stream\r\ncontent-length: 1000000000\r\n\r\n";
                let mut sent = stream.write_all(head.as_bytes()).await;
                while sent.is_ok() {
                    tokio::time::sleep(Duration::from_millis(20)).await;
                    sent = stream.write_all(&buf).await;
                }
            });
        }
    });
    (base, asked)
}

/// #941: Chromium reports no download whose document is gone when the server
/// answers, but still writes its file.
#[tokio::test]
async fn chromium_stops_a_download_that_begins_after_its_page_went() {
    let (service, (base, mut asked)) = (Service::start().await, late_downloads().await);
    let Workspace {
        mut agent, mut app, ..
    } = workspace(&service.socket, &service.owner_token()).await;
    let staged = || staged_files(service.state.path());

    // One that waits for its answer all along keeps its file.
    let open = agent.open_tab(Some(&base)).await.unwrap();
    click(&mut agent, &open, "Download now").await;
    let (kept, ..) = request(&mut app).await;
    until(|| staged().iter().any(|file| file.extension().is_none())).await;
    let waiting = staged();

    for (link, leave) in [
        ("Download late", "close"),
        ("Download late", "navigate"),
        ("Download from a frame", "remove"),
    ] {
        let tab = agent.open_tab(Some(&base)).await.unwrap();
        click(&mut agent, &tab, link).await;
        let (begin, gave_up) = tokio::time::timeout(WAIT, asked.recv())
            .await
            .unwrap_or_else(|_| panic!("{link} was not asked for"))
            .unwrap();
        match leave {
            "close" => agent.close_tab(&tab).await.unwrap(),
            "navigate" => agent.navigate(&tab, &format!("{base}/next")).await.unwrap(),
            _ => click(&mut agent, &tab, "Remove the frame").await,
        }
        begin.send(()).unwrap();
        let ended = tokio::time::timeout(WAIT, gave_up).await;
        assert!(ended.is_ok(), "after {leave} the download still runs");
        until(|| staged() == waiting).await;
    }

    let output = tempfile::tempdir().unwrap();
    let chosen = output.path().join("kept.txt");
    let save = AppAnswer::Save {
        path: path(&chosen),
        replace: false,
    };
    app.answer(kept, save).await.unwrap();
    until(|| chosen.exists() && staged().is_empty()).await;
    assert_eq!(std::fs::read_to_string(&chosen).unwrap(), "kept");
}
