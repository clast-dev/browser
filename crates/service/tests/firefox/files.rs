//! #533: the downloads and file pickers of a Firefox workspace ask its app.

use std::sync::atomic::{AtomicUsize, Ordering};

use clast_browser_sdk::{
    AppAnswer, AppHost, AppRequestEnd, AppWant, FileActivity, FileOutcome, SecretValue,
    Subscription, Tab,
};

use super::*;

const WAIT: Duration = Duration::from_secs(20);

const PAGE: &str = "<title>Files</title>
<input type=file id=attached aria-label='Attached input'>
<button onclick='pick()'>Pick without an input</button>
<a href='/slow/report.txt'>Slow report</a>
<a href='/late/report.txt' download>Late report</a>
<a href='/report.txt'>Report</a>
<a href='/shown.pdf'>Shown document</a>
<input type=password aria-label=Password>
<button onclick='prefill()'>Fill and download</button>
<button onclick='copy()'>Download with password</button>
<input type=file id=cleared aria-label='Cleared input'>
<output id=log></output>
<script>
  const note = async (event) => {
    const files = [...event.target.files].map((file) => file.text());
    log.textContent += `${event.type}(${await Promise.all(files)}) `;
    if (parent !== self) parent.postMessage(log.textContent, '*');
  };
  const listen = (input) => {
    for (const type of ['change', 'cancel']) input.addEventListener(type, note);
  };
  listen(attached);
  // Heard before the input's own listeners.
  document.addEventListener('cancel', () => log.textContent += 'document ', true);
  cleared.addEventListener('change', (event) => {
    note(event);
    cleared.value = '';
  });
  cleared.addEventListener('cancel', note);
  function pick() {
    const input = document.createElement('input');
    input.type = 'file';
    listen(input);
    input.click();
  }
  const field = document.querySelector('[type=password]');
  function prefill() {
    field.value = 'prefilled-secret';
    document.querySelector('[href=\"/report.txt\"]').click();
  }
  function copy() {
    const link = document.createElement('a');
    const secret = field.value;
    field.value = '';
    link.href = '/report.txt?p=' + secret;
    link.download = secret + '.txt';
    link.click();
  }
</script>";

struct Site {
    url: String,
    /// Lets the slow downloads go on to their end.
    finish: watch::Sender<bool>,
    /// The slow downloads Firefox still loads.
    loading: Arc<AtomicUsize>,
}

/// The page, with a frame of another site at `/framed`, and its downloads.
async fn site() -> Site {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let (finish, finished) = watch::channel(false);
    let loading = Arc::new(AtomicUsize::new(0));
    let active = loading.clone();
    tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            let (mut finished, active) = (finished.clone(), active.clone());
            tokio::spawn(async move {
                let mut request = [0; 4096];
                let read = stream.read(&mut request).await.unwrap_or(0);
                let request = String::from_utf8_lossy(&request[..read]).into_owned();
                let route = request.split_whitespace().nth(1).unwrap_or("/");
                let framed = format!(
                    "<iframe src='http://localhost:{port}/'></iframe><output id=log></output>
                     <script>onmessage = (event) => log.textContent = event.data</script>"
                );
                let (kind, body) = match route.split('?').next().unwrap() {
                    "/" => ("text/html", PAGE),
                    "/framed" => ("text/html", framed.as_str()),
                    "/shown.pdf" => ("application/pdf", "%PDF-1.4"),
                    _ => ("application/octet-stream", "all of the report"),
                };
                let attachment = match kind {
                    "text/html" => "",
                    _ => "content-disposition: attachment\r\n",
                };
                let head = format!(
                    "HTTP/1.1 200 OK\r\ncontent-type: {kind}\r\n{attachment}\
                     connection: close\r\n\r\n"
                );
                if route.starts_with("/late/") {
                    active.fetch_add(1, Ordering::SeqCst);
                    let hangs_up = tokio::select! {
                        _ = stream.read_u8() => true,
                        _ = finished.wait_for(|finished| *finished) => false,
                    };
                    // An answer that goes on until Firefox ends it.
                    let _ = stream.write_all(head.as_bytes()).await;
                    while !hangs_up && stream.write_all(b".").await.is_ok() {
                        tokio::time::sleep(Duration::from_millis(20)).await;
                    }
                    active.fetch_sub(1, Ordering::SeqCst);
                    return;
                }
                let _ = stream.write_all(head.as_bytes()).await;
                if route.starts_with("/slow/") {
                    active.fetch_add(1, Ordering::SeqCst);
                    // Firefox hangs up on a download that ended as more comes.
                    while !*finished.borrow_and_update() && stream.write_all(b".").await.is_ok() {
                        let pause = Duration::from_millis(20);
                        let _ = tokio::time::timeout(pause, finished.changed()).await;
                    }
                    active.fetch_sub(1, Ordering::SeqCst);
                }
                let _ = stream.write_all(body.as_bytes()).await;
            });
        }
    });
    Site {
        url: format!("http://127.0.0.1:{port}"),
        finish,
        loading,
    }
}

struct Workspace {
    session: String,
    agent: Client,
    app: AppHost,
    events: Subscription,
}

async fn workspace(service: &Service) -> Workspace {
    let owner = async || {
        Client::connect(&service.socket, &service.owner_token())
            .await
            .unwrap()
    };
    let options = WorkspaceOptions::new(WorkspaceEngine::Firefox);
    let grant = owner().await.create_workspace_on(options).await.unwrap();
    let app = AppHost::attach(owner().await, Some(&grant.workspace)).await;
    let agent = async || {
        Client::connect(&service.socket, &grant.token)
            .await
            .unwrap()
    };
    Workspace {
        app: app.unwrap(),
        events: agent().await.subscribe().await.unwrap(),
        agent: agent().await,
        session: grant.workspace.clone(),
    }
}

async fn next(app: &mut AppHost) -> Event {
    let event = tokio::time::timeout(WAIT, app.next()).await;
    event.expect("an event for the app").unwrap().unwrap()
}

struct Question {
    request: u64,
    tab: String,
    origin: String,
    want: AppWant,
    by_person: Option<bool>,
}

async fn question(app: &mut AppHost) -> Question {
    loop {
        if let Event::AppRequested {
            request,
            tab,
            origin,
            want,
            by_person,
            ..
        } = next(app).await
        {
            return Question {
                request,
                tab,
                origin,
                want,
                by_person,
            };
        }
    }
}

/// The next outcome the workspace hears of, and how long it took.
async fn outcome(events: &mut Subscription) -> (FileActivity, FileOutcome) {
    let read = async {
        loop {
            if let Event::FileActivity {
                activity, outcome, ..
            } = events.next().await.unwrap().unwrap()
            {
                return (activity, outcome);
            }
        }
    };
    tokio::time::timeout(WAIT, read).await.expect("an outcome")
}

async fn click(agent: &mut Client, tab: &Tab, name: &str) {
    let page = agent.snapshot(tab).await.unwrap().content.text;
    agent.click(tab, &ref_of(&page, name)).await.unwrap();
}

/// Waits until the page noted `expected`, and nothing else.
async fn noted(agent: &mut Client, tab: &Tab, expected: &str) {
    let deadline = Instant::now() + WAIT;
    loop {
        let page = agent.snapshot(tab).await.unwrap().content.text;
        if page.contains(&format!("\"{expected}\"")) {
            return;
        }
        assert!(Instant::now() < deadline, "no {expected:?} in\n{page}");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

async fn until(what: &str, mut condition: impl FnMut() -> bool) {
    let deadline = Instant::now() + WAIT;
    while !condition() {
        assert!(Instant::now() < deadline, "not in time: {what}");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

/// What Firefox holds of downloads for the service's workspaces.
fn staged(service: &Service) -> Vec<PathBuf> {
    let profiles = service.hosts().into_iter().map(profile_of);
    let mut files = Vec::new();
    for context in profiles.flat_map(|profile| children(&profile.join("download-staging"))) {
        files.extend(children(&context));
    }
    files
}

fn children(dir: &Path) -> Vec<PathBuf> {
    let entries = std::fs::read_dir(dir).into_iter().flatten().flatten();
    entries.map(|entry| entry.path()).collect()
}

fn save(path: &Path, replace: bool) -> AppAnswer {
    let path = SecretValue(path.to_str().unwrap().to_owned());
    AppAnswer::Save { path, replace }
}

fn choice(path: &Path) -> AppAnswer {
    let path = SecretValue(path.to_str().unwrap().to_owned());
    AppAnswer::Files { paths: vec![path] }
}

#[tokio::test]
async fn firefox_refuses_files_at_once_without_an_app() {
    let (service, site) = (Service::start().await, site().await);
    let Workspace {
        mut agent,
        app,
        mut events,
        ..
    } = workspace(&service).await;
    app.close().await.unwrap();
    let tab = agent.open_tab(Some(&site.url)).await.unwrap();

    for (name, activity) in [
        ("Attached input", FileActivity::FilePicker),
        ("Pick without an input", FileActivity::FilePicker),
        ("Slow report", FileActivity::Download),
    ] {
        click(&mut agent, &tab, name).await;
        let asked = Instant::now();
        let told = outcome(&mut events).await;
        assert_eq!(told, (activity, FileOutcome::NoApp), "{name}");
        assert!(asked.elapsed() < Duration::from_secs(1), "{name}");
    }
    noted(&mut agent, &tab, "document cancel() cancel()").await;
    until("the refused download to end", || {
        staged(&service).is_empty() && site.loading.load(Ordering::SeqCst) == 0
    })
    .await;
}

#[tokio::test]
async fn firefox_saves_a_download_after_a_yes_and_ends_it_after_a_no() {
    let (service, site) = (Service::start().await, site().await);
    let Workspace {
        mut agent,
        mut app,
        mut events,
        ..
    } = workspace(&service).await;
    let folder = tempfile::tempdir().unwrap();
    let target = folder.path().join("report.txt");
    let tab = agent.open_tab(Some(&site.url)).await.unwrap();
    let loading = || site.loading.load(Ordering::SeqCst);

    // Two of one name at once: Firefox numbers one, and each has its own end.
    let mut asked = Vec::new();
    for filename in ["report.txt", "report(1).txt"] {
        click(&mut agent, &tab, "Slow report").await;
        let question = question(&mut app).await;
        assert_eq!((&question.tab, &question.origin), (&tab.0, &site.url));
        assert_eq!(question.by_person, Some(false));
        let want = AppWant::Download {
            url: format!("{}/slow/report.txt", site.url),
            filename: filename.into(),
        };
        assert_eq!(question.want, want);
        asked.push(question.request);
    }
    until("both to load", || loading() == 2).await;
    app.answer(asked[0], AppAnswer::Refuse).await.unwrap();
    let refused = (FileActivity::Download, FileOutcome::Refused);
    assert_eq!(outcome(&mut events).await, refused);
    until("the refused one to end", || loading() == 1).await;
    app.answer(asked[1], save(&target, false)).await.unwrap();
    // It goes on without its tab.
    agent.close_tab(&tab).await.unwrap();
    assert!(!target.exists(), "a part of a file at its place");
    site.finish.send_replace(true);
    let saved = Event::AppDownloadEnded {
        request: asked[1],
        saved: true,
    };
    while next(&mut app).await != saved {}
    let content = std::fs::read_to_string(&target).unwrap();
    assert_eq!(content.trim_start_matches('.'), "all of the report");
    until("the staging to empty", || staged(&service).is_empty()).await;

    // One that is whole before its answer. A file is replaced only on request.
    let tab = agent.open_tab(Some(&site.url)).await.unwrap();
    std::fs::write(&target, "another file").unwrap();
    for (answer, ended, content) in [
        (AppAnswer::Refuse, FileOutcome::Refused, "another file"),
        (save(&target, false), FileOutcome::Failed, "another file"),
        (
            save(&target, true),
            FileOutcome::Finished,
            "all of the report",
        ),
    ] {
        click(&mut agent, &tab, "Report\"").await;
        let request = question(&mut app).await.request;
        until("the whole file", || {
            let file = staged(&service).pop();
            file.is_some_and(|file| std::fs::read(file).is_ok_and(|bytes| bytes.len() == 17))
        })
        .await;
        app.answer(request, answer).await.unwrap();
        while outcome(&mut events).await != (FileActivity::Download, ended) {}
        assert_eq!(std::fs::read_to_string(&target).unwrap(), content);
        until("the staging to empty", || staged(&service).is_empty()).await;
    }

    // Firefox would show it in a window of its own.
    click(&mut agent, &tab, "Shown document").await;
    let request = question(&mut app).await.request;
    let shown = folder.path().join("shown.pdf");
    app.answer(request, save(&shown, false)).await.unwrap();
    let finished = (FileActivity::Download, FileOutcome::Finished);
    while outcome(&mut events).await != finished {}
    assert_eq!(agent.list_tabs().await.unwrap().len(), 1);

    // One that begins after its page went is not the next page's, and asks nobody.
    for closes in [false, true] {
        site.finish.send_replace(false);
        click(&mut agent, &tab, "Late report").await;
        until("the request", || loading() == 1).await;
        if closes {
            agent.close_tab(&tab).await.unwrap();
        } else {
            agent.navigate(&tab, &site.url).await.unwrap();
        }
        site.finish.send_replace(true);
        until("the late one to end", || {
            loading() == 0 && staged(&service).is_empty()
        })
        .await;
        while let Ok(event) = tokio::time::timeout(Duration::ZERO, app.next()).await {
            let event = event.unwrap().unwrap();
            assert!(!matches!(event, Event::AppRequested { .. }), "{event:?}");
        }
    }

    // One whose tab closes as it begins, asked about or not, does not go on.
    site.finish.send_replace(false);
    for wait in [0, 5, 20, 60] {
        let tab = agent.open_tab(Some(&site.url)).await.unwrap();
        click(&mut agent, &tab, "Slow report").await;
        tokio::time::sleep(Duration::from_millis(wait)).await;
        agent.close_tab(&tab).await.unwrap();
    }
    // Asked about before the tab went, one waits for its answer.
    let answers = async {
        while let Event::AppRequested { request, .. } = next(&mut app).await {
            let _ = app.answer(request, AppAnswer::Refuse).await;
        }
    };
    let ended = until("the downloads of closed tabs to end", || {
        loading() == 0 && staged(&service).is_empty()
    });
    tokio::select! {
        () = ended => {}
        () = async { answers.await; std::future::pending().await } => {}
    }
}

#[tokio::test]
async fn firefox_saves_an_approved_download_after_its_app_left() {
    let (service, site) = (Service::start().await, site().await);
    let Workspace {
        mut agent,
        mut app,
        mut events,
        ..
    } = workspace(&service).await;
    let folder = tempfile::tempdir().unwrap();
    let target = folder.path().join("report.txt");
    let tab = agent.open_tab(Some(&site.url)).await.unwrap();
    let loading = || site.loading.load(Ordering::SeqCst);

    let mut asked = Vec::new();
    for _ in 0..2 {
        click(&mut agent, &tab, "Slow report").await;
        asked.push(question(&mut app).await.request);
    }
    until("both to load", || loading() == 2).await;
    app.answer(asked[0], save(&target, false)).await.unwrap();
    app.close().await.unwrap();
    // The one without an answer ends.
    let refused = (FileActivity::Download, FileOutcome::Refused);
    assert_eq!(outcome(&mut events).await, refused);
    until("the open one to end", || loading() == 1).await;
    // A new one is refused while the approved one goes on.
    click(&mut agent, &tab, "Slow report").await;
    let no_app = (FileActivity::Download, FileOutcome::NoApp);
    assert_eq!(outcome(&mut events).await, no_app);
    until("the new one to end", || loading() == 1).await;
    site.finish.send_replace(true);
    let finished = (FileActivity::Download, FileOutcome::Finished);
    assert_eq!(outcome(&mut events).await, finished);
    let content = std::fs::read_to_string(&target).unwrap();
    assert_eq!(content.trim_start_matches('.'), "all of the report");
    until("the staging to empty", || staged(&service).is_empty()).await;
}

#[tokio::test]
async fn firefox_puts_chosen_files_in_the_input_that_asked() {
    let (service, site) = (Service::start().await, site().await);
    let Workspace {
        session,
        mut agent,
        mut app,
        ..
    } = workspace(&service).await;
    let folder = tempfile::tempdir().unwrap();
    // Of one name and size, which Firefox takes for the same file.
    let [one, two] = ["one", "two"].map(|content| {
        let file = folder.path().join(content).join("file.txt");
        std::fs::create_dir(file.parent().unwrap()).unwrap();
        std::fs::write(&file, content).unwrap();
        file
    });
    let tab = agent.open_tab(Some(&site.url)).await.unwrap();
    let mut logged = Vec::new();
    for (name, answer, log) in [
        ("Attached input", AppAnswer::Refuse, "document cancel()"),
        ("Attached input", choice(&one), "change(one)"),
        ("Pick without an input", choice(&two), "change(two)"),
        // Its page takes the file and empties the input for the next one.
        ("Cleared input", choice(&two), "change(two)"),
        ("Attached input", choice(&two), "change(two)"),
    ] {
        click(&mut agent, &tab, name).await;
        let question = question(&mut app).await;
        assert_eq!(question.want, AppWant::Files { multiple: false });
        app.answer(question.request, answer).await.unwrap();
        logged.push(log);
        noted(&mut agent, &tab, &logged.join(" ")).await;
    }

    // In a frame of another site, whose question ends with its page.
    let framed = format!("{}/framed", site.url);
    agent.navigate(&tab, &framed).await.unwrap();
    let mut person = Client::connect(&service.socket, &service.owner_token())
        .await
        .unwrap();
    let mut asked = Vec::new();
    for _ in 0..2 {
        let click = DriveInput::Click {
            x: 60.0,
            y: 28.0,
            count: 1,
            extend: false,
        };
        let drive = person.browser().drive(&session, &tab, click);
        drive.await.unwrap();
        let question = question(&mut app).await;
        assert!(question.origin.starts_with("http://localhost:"));
        assert_eq!(question.by_person, Some(true));
        asked.push(question.request);
        if asked.len() == 1 {
            app.answer(asked[0], choice(&one)).await.unwrap();
            noted(&mut agent, &tab, "change(one)").await;
        }
    }
    person.browser().drive_end(&session, &tab).await.unwrap();
    agent.navigate(&tab, &site.url).await.unwrap();
    let ended = Event::AppRequestEnded {
        request: asked[1],
        reason: AppRequestEnd::Cancelled,
    };
    while next(&mut app).await != ended {}
    let late = app.answer(asked[1], choice(&two)).await.unwrap_err();
    assert_eq!(late.code(), Some(ErrorCode::UnknownRequest));
}

#[tokio::test]
async fn an_address_that_is_a_download_loads_no_page_in_firefox() {
    let (service, site) = (Service::start().await, site().await);
    let Workspace {
        mut agent,
        mut app,
        mut events,
        ..
    } = workspace(&service).await;
    let address = format!("{}/report.txt", site.url);

    let refused = agent.open_tab(Some(&address)).await.unwrap_err();
    assert_eq!(refused.code(), Some(ErrorCode::NavigationFailed));
    assert!(refused.to_string().contains("download"), "{refused}");
    assert!(agent.list_tabs().await.unwrap().is_empty());
    let told = (FileActivity::Download, FileOutcome::Refused);
    assert_eq!(outcome(&mut events).await, told);

    let tab = agent.open_tab(Some(&site.url)).await.unwrap();
    let refused = agent.navigate(&tab, &address).await.unwrap_err();
    assert_eq!(refused.code(), Some(ErrorCode::NavigationFailed));
    // Only this one asks.
    let asked = question(&mut app).await;
    assert_eq!(asked.tab, tab.0);
    app.answer(asked.request, AppAnswer::Refuse).await.unwrap();

    // What the page's password field holds stays out of the question.
    let page = agent.snapshot(&tab).await.unwrap().content.text;
    let field = ref_of(&page, "Password");
    agent.fill(&tab, &field, "hunter2-secret").await.unwrap();
    click(&mut agent, &tab, "Download with password").await;
    let want = format!("{:?}", question(&mut app).await.want);
    assert!(want.contains(".txt") && !want.contains("hunter2"), "{want}");
    // Nor what the page itself put there, seen with the question before.
    click(&mut agent, &tab, "Fill and download").await;
    question(&mut app).await;
    click(&mut agent, &tab, "Download with password").await;
    let want = format!("{:?}", question(&mut app).await.want);
    assert!(
        want.contains(".txt") && !want.contains("prefilled"),
        "{want}"
    );
}

#[tokio::test]
async fn firefox_keeps_an_input_that_its_page_dropped_until_the_answer() {
    let (service, site) = (Service::start().await, site().await);
    let Workspace {
        mut agent, mut app, ..
    } = workspace(&service).await;
    let folder = tempfile::tempdir().unwrap();
    let file = folder.path().join("file.txt");
    std::fs::write(&file, "kept").unwrap();
    let tab = agent.open_tab(Some(&site.url)).await.unwrap();
    click(&mut agent, &tab, "Pick without an input").await;
    let request = question(&mut app).await.request;
    // An idle Firefox collects its garbage in this time.
    tokio::time::sleep(Duration::from_secs(13)).await;
    app.answer(request, choice(&file)).await.unwrap();
    noted(&mut agent, &tab, "change(kept)").await;
}
