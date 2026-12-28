//! The SDK's endpoint for a service on another machine, with a script in
//! place of `ssh`: it runs the command it is given in a shell whose `PATH`
//! is the "server's", as `ssh` does, and with the real `bridge` at the end.

use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::Duration;

use clast_browser_kit::tab_control::sdk::{DialogDriver, Driver, Watched};
use clast_browser_kit::tab_control::{
    Command, CopyDone, Frame, Screen, Update, Window, drive, run,
};
use clast_browser_os::local;
use clast_browser_sdk::{Error, ErrorCode, RemoteEndpoint, RemoteFailure};
use tokio::io::{AsyncBufReadExt as _, AsyncWriteExt as _, BufReader};
use tokio::sync::mpsc;
use tokio::time::timeout;

use crate::bridge::{CLICK, SOON, Server, server};

/// An `ssh` that leaves a line in `ssh.log` for each start.
struct Ssh {
    dir: tempfile::TempDir,
}

impl Ssh {
    fn new() -> Self {
        Self {
            dir: tempfile::tempdir().unwrap(),
        }
    }

    /// Runs the command it is given on the machine with this state.
    fn to(&self, state: &Path) -> RemoteEndpoint {
        let bin = Path::new(env!("CARGO_BIN_EXE_clast-browser"));
        self.with_path(bin.parent().unwrap(), state, "")
    }

    fn with_path(&self, path: &Path, state: &Path, before: &str) -> RemoteEndpoint {
        let (path, state) = (path.display(), state.display());
        let script = if cfg!(windows) {
            format!(
                "{before}\r\nset \"PATH={path};%SystemRoot%\\System32\"\r\n\
                 set \"CLAST_BROWSER_STATE_DIR={state}\"\r\n\
                 set \"CLAST_BROWSER_SOCKET=\"\r\nset \"CLAST_BROWSER_AUTOSTART=off\"\r\n\
                 cmd /d /c \"clast-browser bridge --silence-limit 30 --newest-picture\"\r\n\
                 exit %ERRORLEVEL%\r\n"
            )
        } else {
            format!(
                "{before}\nfor command; do :; done\nunset CLAST_BROWSER_SOCKET\n\
                 export CLAST_BROWSER_STATE_DIR='{state}' CLAST_BROWSER_AUTOSTART=off\n\
                 PATH='{path}':/usr/bin:/bin exec /bin/sh -c \"exec $command\"\n"
            )
        };
        self.script(&script)
    }

    fn script(&self, body: &str) -> RemoteEndpoint {
        let remote = RemoteEndpoint::new("me@server").unwrap();
        let log = self.log();
        if cfg!(windows) {
            let script = self.dir.path().join("ssh.cmd");
            let log = log.display();
            let body = format!("@echo off\r\necho %* >> \"{log}\"\r\n{body}");
            std::fs::write(&script, body).unwrap();
            remote.with_ssh(script, [""; 0])
        } else {
            let script = self.dir.path().join("ssh");
            let body = format!("echo \"$$ $*\" >> '{}'\n{body}", log.display());
            std::fs::write(&script, body).unwrap();
            // Not run itself: a file just written can be busy.
            remote.with_ssh("/bin/sh", [script])
        }
    }

    fn log(&self) -> PathBuf {
        self.dir.path().join("ssh.log")
    }

    fn starts(&self) -> Vec<String> {
        let log = std::fs::read_to_string(self.log()).unwrap_or_default();
        log.lines().map(str::to_owned).collect()
    }
}

/// The window of someone who helps the agent.
#[derive(Default)]
struct Person {
    frames: Mutex<usize>,
    copied: Mutex<Vec<String>>,
    failed: Mutex<Vec<String>>,
    driving: Mutex<bool>,
    looked: Mutex<usize>,
}

impl Screen for Person {
    fn put_frame(&self, _: Frame) -> bool {
        *self.frames.lock().unwrap() += 1;
        true
    }
}

impl Window for Person {
    async fn update(&self, update: Update) -> bool {
        match update {
            Update::DriveFailed(why) | Update::Ended(why) => self.failed.lock().unwrap().push(why),
            Update::Driving => *self.driving.lock().unwrap() = true,
            Update::Watched(_) => *self.looked.lock().unwrap() += 1,
            _ => {}
        }
        true
    }

    fn copied(&self, text: &str, _: bool) {
        self.copied.lock().unwrap().push(text.to_owned());
    }

    fn paste_text(&self, held: Option<String>, _: bool) -> Option<String> {
        held
    }
}

async fn until(what: &str, done: impl AsyncFn() -> bool) {
    let waiting = async {
        while !done().await {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    };
    let waited = timeout(SOON, waiting).await;
    waited.unwrap_or_else(|_| panic!("{what} did not happen"));
}

async fn under_control(server: &mut Server) -> bool {
    match server.agent.reload(&server.tab).await {
        Ok(()) => false,
        Err(error) if error.code() == Some(ErrorCode::UnderHumanControl) => true,
        Err(error) => panic!("{error}"),
    }
}

#[tokio::test]
async fn the_kits_tab_control_helps_an_agent_on_a_server() {
    let mut server = server().await;
    let ssh = Ssh::new();
    let remote = ssh.to(&server.state);
    let sessions = remote.list_sessions().await.unwrap();
    assert_eq!(sessions[0].id, server.session);
    let tabs = remote.session_tabs(&server.session).await.unwrap();
    assert_eq!(tabs[0].tab, server.tab);

    let person = Person::default();
    let (session, tab) = (server.session.clone(), server.tab.clone());
    let mut watched = Watched::new(remote.clone(), session.clone(), tab.clone());
    let mut driver = Driver::new(remote, session, tab);
    let (commands, mut queued) = mpsc::unbounded_channel();
    let helping = run(&mut watched, &mut driver, &person, &mut queued);
    let server = tokio::sync::Mutex::new(&mut server);
    let controlled = async |wanted| under_control(*server.lock().await).await == wanted;
    let story = async {
        until("a picture", async || *person.frames.lock().unwrap() > 0).await;
        assert!(controlled(false).await, "watching takes nothing");

        commands.send(Command::Input(CLICK)).unwrap();
        until("taking the tab", async || controlled(true).await).await;
        let done = CopyDone::default();
        let copy = Command::Copy {
            cut: false,
            after_copy: false,
            done: done.clone(),
        };
        commands.send(copy).unwrap();
        until("the copy", async || done.get()).await;
        assert_eq!(*person.copied.lock().unwrap(), ["fake selection"]);

        commands.send(Command::HandBack).unwrap();
        until("the hand back", async || controlled(false).await).await;
        commands.send(Command::Input(CLICK)).unwrap();
        until("taking it again", async || controlled(true).await).await;
    };
    tokio::select! {
        ended = helping => panic!("{ended:?}"),
        () = story => {}
    }
    assert!(person.failed.lock().unwrap().is_empty());
    // The window closes without handing back.
    drop(driver);
    until("the tab going back", async || controlled(false).await).await;
}

#[tokio::test]
async fn calls_and_watches_share_one_connection_and_control_has_its_own() {
    let mut server = server().await;
    let ssh = Ssh::new();
    let remote = ssh.to(&server.state);
    let (session, tab) = (server.session.clone(), server.tab.clone());
    let clone = remote.clone();
    let (listed, watched) = tokio::join!(remote.list_sessions(), clone.watch(&session, &tab));
    listed.unwrap();
    let mut watch = watched.unwrap();
    timeout(SOON, watch.next()).await.unwrap().unwrap().unwrap();
    let starts = ssh.starts();
    assert_eq!(starts.len(), 1, "{starts:?}");
    // Windows quotes the last one.
    let start = starts[0].replace('"', "");
    let command = "-- me@server clast-browser bridge --silence-limit 30 --newest-picture";
    assert!(start.trim_end().ends_with(command), "{start}");

    let mut driver = remote.driver().await.unwrap();
    assert_eq!(ssh.starts().len(), 2);
    driver.browser().drive(&session, &tab, CLICK).await.unwrap();
    timeout(SOON, watch.close()).await.unwrap().unwrap();
    assert!(under_control(&mut server).await, "closing a watch keeps it");

    drop(driver);
    timeout(SOON, server.agent_has_its_tab()).await.unwrap();
    remote.list_sessions().await.unwrap();
    assert_eq!(ssh.starts().len(), 2);
}

#[cfg(unix)]
#[tokio::test]
async fn a_lost_connection_is_opened_again_by_the_next_call() {
    let server = server().await;
    let ssh = Ssh::new();
    let remote = ssh.to(&server.state);
    assert!(!remote.is_connected());
    let mut watch = remote.watch(&server.session, &server.tab).await.unwrap();
    assert!(remote.is_connected());
    let pid = ssh.starts()[0].split(' ').next().unwrap().to_owned();
    // SAFETY: only signals the process this test started.
    unsafe { libc::kill(pid.parse().unwrap(), libc::SIGKILL) };
    let lost = async { while let Ok(Some(_)) = watch.next().await {} };
    timeout(SOON, lost).await.unwrap();
    assert!(!remote.is_connected());
    remote.list_sessions().await.unwrap();
    assert_eq!(ssh.starts().len(), 2);
}

/// The person looks at a tab while the destination comes to lead elsewhere,
/// where a session and a tab have the same ids.
#[tokio::test]
async fn a_connection_for_a_session_never_reaches_another_with_its_id() {
    let mut one = server().await;
    let ssh = Ssh::new();
    let remote = ssh.to(&one.state);
    let made = remote.list_sessions().await.unwrap()[0].created_ms;
    let mut other = server().await;
    assert_eq!((&one.session, &one.tab), (&other.session, &other.tab));
    let (session, tab) = (one.session.clone(), one.tab.clone());
    let of_one = remote.clone().for_session(&session, made);
    let mut watch = of_one.watch(&session, &tab).await.unwrap();
    timeout(SOON, watch.next()).await.unwrap().unwrap().unwrap();
    let mut driver = of_one.driver().await.unwrap();
    driver.browser().drive(&session, &tab, CLICK).await.unwrap();
    assert!(under_control(&mut one).await);
    drop(driver);

    let elsewhere = ssh.to(&other.state).for_session(&session, made);
    let driver = of_one.driver().await.map(|_| ());
    let watch = elsewhere.watch(&session, &tab).await.map(|_| ());
    for refused in [driver, watch] {
        let code = refused.unwrap_err().code();
        assert_eq!(code, Some(ErrorCode::UnknownSession));
    }
    assert!(!under_control(&mut other).await, "nothing reached it");
    // The shared connection still is to the first.
    of_one.watch(&session, &tab).await.unwrap();
}

/// Nothing else would tell someone who only looks at the page they drive.
#[cfg(unix)]
#[tokio::test]
async fn the_person_hears_that_the_connection_they_drive_over_is_lost() {
    let server = server().await;
    let ssh = Ssh::new();
    let remote = ssh.to(&server.state);
    let person = Person::default();
    let (session, tab) = (server.session.clone(), server.tab.clone());
    let mut watched = Watched::new(remote.clone(), session.clone(), tab.clone());
    let mut driver = Driver::new(remote, session, tab);
    let (commands, mut queued) = mpsc::unbounded_channel();
    let helping = run(&mut watched, &mut driver, &person, &mut queued);
    let story = async {
        until("a picture", async || *person.frames.lock().unwrap() > 0).await;
        commands.send(Command::Input(CLICK)).unwrap();
        // Told once the click was answered: no call is on its way then.
        until("driving", async || *person.driving.lock().unwrap()).await;
        let starts = ssh.starts();
        assert_eq!(starts.len(), 2, "the watch has the first");
        let pid = starts[1].split(' ').next().unwrap();
        // SAFETY: only signals the process this test started.
        unsafe { libc::kill(pid.parse().unwrap(), libc::SIGKILL) };
        let told = async || !person.failed.lock().unwrap().is_empty();
        until("hearing of it", told).await;
    };
    tokio::select! {
        ended = helping => panic!("{ended:?}"),
        () = story => {}
    }
}

/// A window that shows the tab's dialogs reads them the whole time.
#[tokio::test]
async fn a_window_that_shows_dialogs_has_its_own_connection_only_to_drive() {
    let mut server = server().await;
    let ssh = Ssh::new();
    let remote = ssh.to(&server.state);
    remote.list_sessions().await.unwrap();
    let person = Person::default();
    let (session, tab) = (server.session.clone(), server.tab.clone());
    let mut driver = DialogDriver::new(remote, session, tab);
    let (commands, mut queued) = mpsc::unbounded_channel();
    let helping = drive(&mut driver, &person, &mut queued);
    let server = tokio::sync::Mutex::new(&mut server);
    let controlled = async |wanted| under_control(*server.lock().await).await == wanted;
    let story = async {
        until("a look at the tab", async || {
            *person.looked.lock().unwrap() > 1
        })
        .await;
        assert_eq!(ssh.starts().len(), 1, "it shares the one of the calls");
        for starts in [2, 3] {
            commands.send(Command::TakeControl).unwrap();
            until("taking the tab", async || controlled(true).await).await;
            assert_eq!(ssh.starts().len(), starts);
            commands.send(Command::HandBack).unwrap();
            until("the hand back", async || controlled(false).await).await;
        }
        let looked = *person.looked.lock().unwrap();
        until("another look", async || {
            *person.looked.lock().unwrap() > looked + 1
        })
        .await;
        assert_eq!(ssh.starts().len(), 3);
    };
    tokio::select! {
        _ = helping => panic!("the window stays"),
        () = story => {}
    }
    assert!(person.failed.lock().unwrap().is_empty());
}

/// The window asks several times a second, and each try starts an `ssh`.
#[tokio::test]
async fn a_server_that_cannot_be_reached_is_not_tried_with_every_look() {
    let ssh = Ssh::new();
    let person = Person::default();
    let tab = clast_browser_sdk::Tab("t1".into());
    let mut driver = DialogDriver::new(says(&ssh, "no route", 255), "w1".into(), tab);
    let (_commands, mut queued) = mpsc::unbounded_channel();
    let helping = drive(&mut driver, &person, &mut queued);
    let story = until("hearing of it again and again", async || {
        person.failed.lock().unwrap().len() > 3
    });
    tokio::select! {
        _ = helping => panic!("the window stays"),
        () = story => {}
    }
    let failed = person.failed.lock().unwrap();
    assert!(
        failed.iter().all(|why| why.contains("no route")),
        "{failed:?}"
    );
    assert_eq!(ssh.starts().len(), 1);
}

async fn refused(remote: &RemoteEndpoint) -> (RemoteFailure, String) {
    match timeout(SOON, remote.list_sessions()).await.unwrap() {
        Err(Error::Remote { reason, message }) => (reason, message),
        other => panic!("{other:?}"),
    }
}

/// A script that says `said` on standard error and ends with `code`.
fn says(ssh: &Ssh, said: &str, code: i32) -> RemoteEndpoint {
    if cfg!(windows) {
        ssh.script(&format!("echo {said} 1>&2\r\nexit {code}\r\n"))
    } else {
        ssh.script(&format!("echo '{said}' >&2\nexit {code}\n"))
    }
}

#[tokio::test]
async fn a_failed_ssh_is_told_with_what_it_said() {
    let ssh = Ssh::new();
    let said = "ssh: Could not resolve hostname server";
    let (reason, message) = refused(&says(&ssh, said, 255)).await;
    assert_eq!(reason, RemoteFailure::Ssh);
    assert_eq!(message, format!("ssh to me@server failed: {said}"));

    let reached = "debug1: SSH2_MSG_SERVICE_ACCEPT received";
    let denied = if cfg!(windows) {
        ssh.script(&format!(
            "echo {reached} 1>&2\r\necho denied 1>&2\r\nexit 255\r\n"
        ))
    } else {
        ssh.script(&format!("echo '{reached}\ndenied' >&2\nexit 255\n"))
    };
    let (reason, message) = refused(&denied).await;
    assert_eq!(reason, RemoteFailure::SignIn);
    assert_eq!(message, "ssh to me@server failed: denied");
    // Without it `ssh` says nothing of the kind.
    let started = ssh.starts().pop().unwrap();
    assert!(started.contains(" -v "), "{started}");

    let missing = RemoteEndpoint::new("server").unwrap();
    let missing = missing.with_ssh(ssh.dir.path().join("none"), [""; 0]);
    let (reason, message) = refused(&missing).await;
    assert_eq!(reason, RemoteFailure::Ssh);
    assert!(message.starts_with("could not start "), "{message}");
}

#[tokio::test]
async fn a_server_without_the_browser_is_told_from_one_that_is_too_old() {
    let ssh = Ssh::new();
    let nowhere = ssh.with_path(&ssh.dir.path().join("none"), ssh.dir.path(), "");
    let (reason, message) = refused(&nowhere).await;
    assert_eq!(reason, RemoteFailure::NoBrowser, "{message}");

    // What one from before `bridge` says to it.
    let browser = env!("CARGO_BIN_EXE_clast-browser");
    let old = if cfg!(windows) {
        ssh.script(&format!(
            "\"{browser}\" no-such-command\r\nexit %ERRORLEVEL%\r\n"
        ))
    } else {
        ssh.script(&format!("exec '{browser}' no-such-command\n"))
    };
    let (reason, message) = refused(&old).await;
    assert_eq!(reason, RemoteFailure::NoBridge, "{message}");
}

/// A service that refuses every hello the way `spoken` would.
async fn without_protocol_4(spoken: &'static str) -> (RemoteFailure, String) {
    let state = tempfile::tempdir().unwrap();
    std::fs::write(state.path().join("owner-token"), "owner").unwrap();
    let listener = local::Listener::bind(state.path().join("browser.sock")).unwrap();
    tokio::spawn(async move {
        loop {
            let (stream, _) = listener.accept().await.unwrap();
            let (read, mut write) = stream.into_split();
            let mut hello = String::new();
            let read = BufReader::new(read).read_line(&mut hello).await;
            // The bridge first looks whether a service answers.
            if read.is_err() || !hello.contains("\"protocol\":4") {
                continue;
            }
            let refusal = format!(
                "{{\"type\":\"rejected\",\"error\":{{\"code\":\"bad_request\",\"message\":\"{spoken}\"}}}}\n"
            );
            write.write_all(refusal.as_bytes()).await.unwrap();
        }
    });
    refused(&Ssh::new().to(state.path())).await
}

#[tokio::test]
async fn without_a_common_protocol_it_says_which_side_to_update() {
    let old = "protocol 4 unsupported, service speaks 1 to 3";
    for old in ["protocol 4 unsupported", old] {
        let (reason, message) = without_protocol_4(old).await;
        assert_eq!(reason, RemoteFailure::Protocol, "{message}");
        assert!(
            message.ends_with("too old for this; update it there"),
            "{message}"
        );
    }
    let (reason, message) =
        without_protocol_4("protocol 4 unsupported, service speaks 5 to 6").await;
    assert_eq!(reason, RemoteFailure::Protocol, "{message}");
    assert!(message.ends_with("update this computer's"), "{message}");
}

#[tokio::test]
async fn it_starts_no_service_and_says_why_the_server_has_none() {
    let state = tempfile::tempdir().unwrap();
    let (reason, message) = refused(&Ssh::new().to(state.path())).await;
    assert_eq!(reason, RemoteFailure::Service, "{message}");
    assert!(message.contains("clast-browser: "), "{message}");
    assert!(!local::answers(&state.path().join("browser.sock")));
}

#[tokio::test]
async fn a_shell_that_greets_every_login_is_named_as_the_reason() {
    let server = server().await;
    let bin = Path::new(env!("CARGO_BIN_EXE_clast-browser"));
    let ssh = Ssh::new();
    let remote = ssh.with_path(bin.parent().unwrap(), &server.state, "echo Welcome");
    let (reason, message) = refused(&remote).await;
    assert_eq!(reason, RemoteFailure::Service, "{message}");
    assert!(message.contains("must print nothing"), "{message}");
}

#[test]
fn an_endpoint_works_in_the_runtime_after_the_one_it_connected_in() {
    let runtime = || tokio::runtime::Runtime::new().unwrap();
    let serving = runtime();
    let server = serving.block_on(server());
    let ssh = Ssh::new();
    let remote = ssh.to(&server.state);
    let watching = remote.watch(&server.session, &server.tab);
    let mut watch = runtime().block_on(watching).unwrap();
    runtime().block_on(async {
        remote.list_sessions().await.unwrap();
        let rest = async { while let Ok(Some(_)) = watch.next().await {} };
        timeout(SOON, rest).await.expect("the old watch ends");
    });
}

/// `ssh` runs another one for a jump host, which does not always end with it.
#[cfg(unix)]
#[tokio::test]
async fn ssh_leaves_nothing_running_whether_it_fails_or_is_given_up() {
    for last in ["wait", "exit 255"] {
        let ssh = Ssh::new();
        let beats = ssh.dir.path().join("beats");
        let script = "while :; do echo >> \"$1\"; sleep 0.05; done > /dev/null &\n";
        let script = script.replace("$1", beats.to_str().unwrap());
        let remote = ssh.script(&format!("{script}sleep 0.5\n{last}\n"));
        let asked = timeout(Duration::from_secs(3), remote.list_sessions()).await;
        assert_eq!(asked.is_err(), last == "wait", "{asked:?}");
        // Not by its process id: a dead one can keep that for a while.
        let length = || std::fs::metadata(&beats).unwrap().len();
        until("the helper's end", async || {
            let before = length();
            tokio::time::sleep(Duration::from_secs(1)).await;
            length() == before
        })
        .await;
    }
}
