//! #533: what the pages of a hosted workspace want to save and to read asks
//! the workspace's apps, as a browser of the service does.

use std::sync::Arc;
use std::time::Duration;

use clast_browser_engine_fake::FakeEngine;
use clast_browser_sdk::host::{Host, HostEvent, HostOp, HostResult, HostSender};
use clast_browser_sdk::{
    AppAnswer, AppHost, AppRequestEnd, AppWant, Client, Download, DownloadState, ErrorCode, Event,
    FileActivity, FileOutcome, JoinRole, Notice, SecretValue, Tab, WorkspaceEngine,
    WorkspaceOptions,
};
use clast_browser_service::Service;
use tokio::sync::mpsc;
use tokio::task::JoinHandle;

const WAIT: Duration = Duration::from_secs(10);

/// A hosted workspace, and a host that answers every call with `done`.
struct Env {
    socket: std::path::PathBuf,
    owner: String,
    host_token: String,
    session: String,
    agent: Client,
    dir: tempfile::TempDir,
    _service: Arc<Service>,
}

struct FileHost {
    sender: HostSender,
    /// What it was told of files.
    told: mpsc::UnboundedReceiver<HostOp>,
    serve: JoinHandle<()>,
}

async fn start() -> Env {
    let dir = tempfile::tempdir().unwrap();
    let socket = dir.path().join("browser.sock");
    let listener = clast_browser_os::local::Listener::bind(&socket).unwrap();
    let (service, owner) = Service::new(FakeEngine, dir.path().join("files"));
    tokio::spawn(service.clone().serve(listener));
    let mut creator = Client::connect(&socket, &owner).await.unwrap();
    let options = WorkspaceOptions::new(WorkspaceEngine::Hosted);
    let grant = creator.create_workspace_on(options).await.unwrap();
    Env {
        agent: Client::connect(&socket, &grant.token).await.unwrap(),
        host_token: grant.host_token,
        session: grant.workspace,
        socket,
        owner,
        dir,
        _service: service,
    }
}

impl Env {
    async fn host(&self, caps: &[&str]) -> FileHost {
        let (mut calls, sender) = Host::connect(&self.socket, &self.host_token, "webkit", caps)
            .await
            .unwrap();
        let (tell, told) = mpsc::unbounded_channel();
        let replies = sender.clone();
        let serve = tokio::spawn(async move {
            while let Ok(Some(call)) = calls.next_call().await {
                let files = matches!(
                    call.call,
                    HostOp::AppsAttached { .. } | HostOp::AnswerAppRequest { .. }
                );
                if files {
                    let _ = tell.send(call.call);
                }
                let _ = replies.reply(call.id, 1, Ok(HostResult::Done)).await;
            }
        });
        FileHost {
            sender,
            told,
            serve,
        }
    }

    async fn files_host(&self) -> FileHost {
        self.host(&["open", "navigate", "downloads", "file_picker"])
            .await
    }

    async fn attach(&self) -> clast_browser_sdk::Result<AppHost> {
        let owner = Client::connect(&self.socket, &self.owner).await.unwrap();
        AppHost::attach(owner, Some(&self.session)).await
    }

    fn save(&self) -> AppAnswer {
        let path = self.dir.path().join("report.csv");
        AppAnswer::Save {
            path: SecretValue(path.to_str().unwrap().into()),
            replace: false,
        }
    }

    /// The next word the agent gets of its files.
    async fn hears(&mut self) -> (FileActivity, FileOutcome) {
        tokio::time::timeout(WAIT, async {
            loop {
                if let Some(Notice::FileActivity {
                    activity, outcome, ..
                }) = self.agent.take_notice()
                {
                    return (activity, outcome);
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
                self.agent.list_tabs().await.unwrap();
                let tab = self.agent.list_tabs().await.unwrap()[0].tab.clone();
                self.agent.tab_info(&tab).await.unwrap();
            }
        })
        .await
        .expect("the agent hears nothing")
    }
}

impl FileHost {
    async fn told(&mut self) -> HostOp {
        let told = tokio::time::timeout(WAIT, self.told.recv()).await;
        told.expect("the host is told nothing").unwrap()
    }

    async fn asks(&self, tab: &Tab, request: u64, want: AppWant) {
        self.asks_for(tab, request, want, true).await;
    }

    async fn asks_for(&self, tab: &Tab, request: u64, want: AppWant, by_person: bool) {
        let origin = "http://fixture.test".into();
        let asks = HostEvent::AppRequested {
            request,
            origin,
            want,
            by_person,
        };
        self.sender.event(&tab.0, asks).await.unwrap();
    }

    async fn refused(&mut self, request: u64) {
        let refuse = AppAnswer::Refuse;
        let answer = HostOp::AnswerAppRequest {
            request,
            answer: refuse,
        };
        assert_eq!(self.told().await, answer);
    }

    /// The app goes, and its connection with it.
    async fn quit(self) {
        self.serve.abort();
        let _ = self.serve.await;
    }
}

async fn next(app: &mut AppHost) -> Event {
    let event = tokio::time::timeout(WAIT, app.next()).await;
    event.expect("the app hears nothing").unwrap().unwrap()
}

async fn asked(app: &mut AppHost) -> (u64, bool, AppWant) {
    match next(app).await {
        Event::AppRequested {
            request,
            origin,
            want,
            by_person,
            ..
        } => {
            assert_eq!(origin, "http://fixture.test");
            (request, by_person.unwrap(), want)
        }
        other => panic!("expected a request, got {other:?}"),
    }
}

async fn ended(app: &mut AppHost, request: u64, reason: AppRequestEnd) {
    assert_eq!(next(app).await, Event::AppRequestEnded { request, reason });
}

fn download() -> AppWant {
    AppWant::Download {
        url: "http://fixture.test/report".into(),
        filename: "report.csv".into(),
    }
}

const PICKER: AppWant = AppWant::Files { multiple: false };

#[tokio::test]
async fn the_apps_of_a_workspace_answer_for_the_pages_of_its_host() {
    let mut env = start().await;
    let mut host = env.files_host().await;
    let attached = |attached| HostOp::AppsAttached { attached };
    assert_eq!(host.told().await, attached(false));
    let tab = env.agent.open_tab(None).await.unwrap();

    host.asks(&tab, 1, PICKER).await;
    host.refused(1).await;
    let nobody = (FileActivity::FilePicker, FileOutcome::NoApp);
    assert_eq!(env.hears().await, nobody);

    let mut app = env.attach().await.unwrap();
    assert_eq!(host.told().await, attached(true));
    host.asks(&tab, 2, download()).await;
    let (request, by_person, want) = asked(&mut app).await;
    assert_eq!((by_person, want), (false, download()));
    let answer = env.save();
    let AppAnswer::Save { path, replace } = answer.clone() else {
        unreachable!()
    };
    app.save_for_agents(request, path.clone(), replace)
        .await
        .unwrap();
    let saves = HostOp::AnswerAppRequest { request: 2, answer };
    assert_eq!(host.told().await, saves);
    ended(&mut app, request, AppRequestEnd::Answered).await;
    let finished = HostEvent::FileActivity {
        activity: FileActivity::Download,
        outcome: FileOutcome::Finished,
        request: Some(2),
    };
    // Its tab can go before it.
    let other = env.agent.open_tab(None).await.unwrap();
    env.agent.close_tab(&tab).await.unwrap();
    host.sender.event(&tab.0, finished).await.unwrap();
    let saved = Event::AppDownloadEnded {
        request,
        saved: true,
    };
    assert_eq!(next(&mut app).await, saved);

    // Its place is for the workspace's agents, and not for a feature or app
    // that the person let in.
    let shown = env.agent.list_downloads().await.unwrap();
    assert_eq!(shown[0].path.as_ref(), Some(&path.0));
    let mut owner = Client::connect(&env.socket, &env.owner).await.unwrap();
    for role in [JoinRole::Feature, JoinRole::App] {
        let grant = owner.browser().issue_grant(&env.session, "Reporter", role);
        let token = grant.await.unwrap().token;
        let mut reporter = Client::connect(&env.socket, &token).await.unwrap();
        let shown = reporter.list_downloads().await.unwrap();
        assert_eq!(
            (shown[0].state, &shown[0].path),
            (DownloadState::Finished, &None)
        );
    }

    // The person's own click, which the app may open a panel for. An agent's
    // stays one when the person takes the tab before it arrives.
    let mut person = Client::connect(&env.socket, &env.host_token).await.unwrap();
    person.browser().take_over(&other).await.unwrap();
    host.asks_for(&other, 9, PICKER, false).await;
    let (request, by_person, _) = asked(&mut app).await;
    assert!(!by_person);
    let withdrawn = HostEvent::AppRequestWithdrawn { request: 9 };
    host.sender.event(&other.0, withdrawn).await.unwrap();
    ended(&mut app, request, AppRequestEnd::Cancelled).await;
    host.refused(9).await;
    host.asks(&other, 3, PICKER).await;
    let (request, by_person, _) = asked(&mut app).await;
    assert!(by_person);
    app.answer(request, AppAnswer::Refuse).await.unwrap();
    host.refused(3).await;
    ended(&mut app, request, AppRequestEnd::Refused).await;
    let refused = (FileActivity::FilePicker, FileOutcome::Refused);
    assert_eq!(env.hears().await, refused);

    drop(app);
    assert_eq!(host.told().await, attached(false));
}

#[tokio::test]
async fn a_hosts_request_ends_with_its_page_and_with_the_host() {
    let mut env = start().await;
    let mut host = env.files_host().await;
    let tab = env.agent.open_tab(None).await.unwrap();
    let mut app = env.attach().await.unwrap();
    while host.told().await != (HostOp::AppsAttached { attached: true }) {}

    host.asks(&tab, 1, PICKER).await;
    let (first, ..) = asked(&mut app).await;
    let withdrawn = HostEvent::AppRequestWithdrawn { request: 1 };
    host.sender.event(&tab.0, withdrawn).await.unwrap();
    ended(&mut app, first, AppRequestEnd::Cancelled).await;
    host.refused(1).await;

    host.asks(&tab, 5, download()).await;
    let (left, ..) = asked(&mut app).await;
    let withdrawn = HostEvent::AppRequestWithdrawn { request: 5 };
    host.sender.event(&tab.0, withdrawn).await.unwrap();
    ended(&mut app, left, AppRequestEnd::Cancelled).await;
    host.refused(5).await;
    let listed = env.agent.list_downloads().await.unwrap();
    assert_eq!(listed[0].state, DownloadState::Cancelled);

    host.asks(&tab, 2, download()).await;
    let (second, ..) = asked(&mut app).await;
    let committed = HostEvent::Committed {
        url: "http://fixture.test/next".into(),
        revision_hint: 2,
        can_go_back: false,
        can_go_forward: false,
        initiator: None,
    };
    host.sender.event(&tab.0, committed).await.unwrap();
    ended(&mut app, second, AppRequestEnd::Cancelled).await;
    host.refused(2).await;
    let late = app.answer(second, AppAnswer::Refuse).await.unwrap_err();
    assert_eq!(late.code(), Some(ErrorCode::UnknownRequest));

    // A host that goes takes its open question and its download along.
    host.asks(&tab, 3, download()).await;
    let (saving, ..) = asked(&mut app).await;
    app.answer(saving, env.save()).await.unwrap();
    ended(&mut app, saving, AppRequestEnd::Answered).await;
    host.told().await;
    host.asks(&tab, 4, PICKER).await;
    let (open, ..) = asked(&mut app).await;
    host.quit().await;
    let (reason, saved) = (AppRequestEnd::Cancelled, false);
    let mut ends = [next(&mut app).await, next(&mut app).await];
    ends.sort_by_key(|end| matches!(end, Event::AppRequestEnded { .. }));
    let request = open;
    let both = [
        Event::AppDownloadEnded {
            request: saving,
            saved,
        },
        Event::AppRequestEnded { request, reason },
    ];
    assert_eq!(ends, both);

    // The next host hears that the app is still there.
    let mut host = env.files_host().await;
    let attached = HostOp::AppsAttached { attached: true };
    assert_eq!(host.told().await, attached);
    host.asks(&tab, 1, PICKER).await;
    asked(&mut app).await;
}

/// Whether it breaks off before the yes, with it or after it, the agent hears
/// so once, and an app that said yes hears the end.
#[tokio::test]
async fn a_download_that_breaks_off_is_told_once() {
    let mut env = start().await;
    let host = env.files_host().await;
    let tab = env.agent.open_tab(None).await.unwrap();
    let mut app = env.attach().await.unwrap();
    let failed = |request| HostEvent::FileActivity {
        activity: FileActivity::Download,
        outcome: FileOutcome::Failed,
        request: Some(request),
    };
    let mut events = Client::connect(&env.socket, &env.host_token)
        .await
        .unwrap()
        .subscribe()
        .await
        .unwrap();
    for round in 0..40 {
        host.asks(&tab, round, download()).await;
        let (request, ..) = asked(&mut app).await;
        let approved = if round == 0 {
            host.sender.event(&tab.0, failed(round)).await.unwrap();
            false
        } else {
            let (yes, _) = tokio::join!(
                app.answer(request, env.save()),
                host.sender.event(&tab.0, failed(round))
            );
            yes.is_ok()
        };
        let mut reasons = Vec::new();
        while reasons.len() < 1 + usize::from(approved) {
            match next(&mut app).await {
                Event::AppRequestEnded { reason, .. } => reasons.push(Some(reason)),
                Event::AppDownloadEnded { saved, .. } => {
                    assert!(!saved);
                    reasons.push(None);
                }
                other => panic!("unexpected {other:?}"),
            }
        }
        let told = match approved {
            true => vec![Some(AppRequestEnd::Answered), None],
            false => vec![Some(AppRequestEnd::Cancelled)],
        };
        assert_eq!(reasons, told, "round {round}");
    }
    // Another document right behind the failure does not hide it.
    host.asks(&tab, 40, download()).await;
    let (request, ..) = asked(&mut app).await;
    let committed = HostEvent::Committed {
        url: "http://fixture.test/next".into(),
        revision_hint: 2,
        can_go_back: false,
        can_go_forward: false,
        initiator: None,
    };
    host.sender.event(&tab.0, failed(40)).await.unwrap();
    host.sender.event(&tab.0, committed).await.unwrap();
    ended(&mut app, request, AppRequestEnd::Cancelled).await;
    env.agent.close_tab(&tab).await.unwrap();
    let mut words = 0;
    loop {
        let event = tokio::time::timeout(WAIT, events.next()).await;
        match event.unwrap().unwrap().unwrap() {
            Event::FileActivity { outcome, .. } => {
                assert_eq!(outcome, FileOutcome::Failed);
                words += 1;
            }
            Event::TabClosed { .. } => break,
            _ => {}
        }
    }
    assert_eq!(words, 41);
    let downloads = env.agent.list_downloads().await.unwrap();
    assert_eq!(downloads.len(), 41);
    let failed = |d: &Download| d.state == DownloadState::Failed && d.path.is_none();
    assert!(downloads.iter().all(failed), "{downloads:?}");
}

/// Whichever comes first: a yes always reaches the host, and its end the app.
#[tokio::test]
async fn a_yes_that_crosses_the_end_of_the_page_still_counts() {
    let mut env = start().await;
    let mut host = env.files_host().await;
    let tab = env.agent.open_tab(None).await.unwrap();
    let mut app = env.attach().await.unwrap();
    while host.told().await != (HostOp::AppsAttached { attached: true }) {}
    for number in 0..40 {
        host.asks(&tab, number, download()).await;
        let (request, ..) = asked(&mut app).await;
        let withdrawn = HostEvent::AppRequestWithdrawn { request: number };
        let (yes, _) = tokio::join!(
            app.answer(request, env.save()),
            host.sender.event(&tab.0, withdrawn)
        );
        if yes.is_err() {
            ended(&mut app, request, AppRequestEnd::Cancelled).await;
            host.refused(number).await;
            continue;
        }
        ended(&mut app, request, AppRequestEnd::Answered).await;
        let saves = HostOp::AnswerAppRequest {
            request: number,
            answer: env.save(),
        };
        assert_eq!(host.told().await, saves);
        let finished = HostEvent::FileActivity {
            activity: FileActivity::Download,
            outcome: FileOutcome::Finished,
            request: Some(number),
        };
        host.sender.event(&tab.0, finished).await.unwrap();
        let saved = true;
        assert_eq!(
            next(&mut app).await,
            Event::AppDownloadEnded { request, saved }
        );
    }
    // A failure that crosses a no is no second word.
    host.asks(&tab, 50, download()).await;
    let (request, ..) = asked(&mut app).await;
    app.answer(request, AppAnswer::Refuse).await.unwrap();
    host.refused(50).await;
    let failed = HostEvent::FileActivity {
        activity: FileActivity::Download,
        outcome: FileOutcome::Failed,
        request: Some(50),
    };
    host.sender.event(&tab.0, failed).await.unwrap();
    let mut words = Vec::new();
    while words.last() != Some(&FileOutcome::Refused) {
        words.push(env.hears().await.1);
    }
    for _ in 0..5 {
        tokio::time::sleep(Duration::from_millis(10)).await;
        env.agent.tab_info(&tab).await.unwrap();
        assert!(env.agent.take_notice().is_none());
    }
}

#[tokio::test]
async fn a_host_without_files_is_told_nothing_of_them() {
    let mut env = start().await;
    let mut host = env.host(&["open"]).await;
    let refused = env.attach().await.err().unwrap();
    assert_eq!(refused.code(), Some(ErrorCode::Unsupported));
    env.agent.open_tab(None).await.unwrap();
    assert!(host.told.try_recv().is_err());
}
