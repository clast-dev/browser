//! The shell's actions and events against a real clast-browserd and Chromium.
#![cfg(unix)]

use std::process::Command;
use std::sync::Arc;
use std::time::Duration;

use clast_browser_sdk::{
    Client, DriveInput, Endpoint, ErrorCode, Event, NoteImage, NoteStatus, Tab, Watch,
    WorkspaceEngine, WorkspaceOptions,
};
use clast_browser_shell::{
    Action, ActionError, DevServers, Frame, Load, NotesAction, PickerState, Repick, Session,
    SessionEvent, TabCommand,
    watched_notes::{self, Command as NotesCommand, Done},
};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpListener;
use tokio::sync::{Notify, mpsc};
use tokio::time::timeout;

#[path = "support/daemon.rs"]
mod daemon;
use daemon::Daemon;

#[derive(Default)]
struct SlowPage {
    requested: Notify,
    disconnected: Notify,
}

async fn fixtures(slow: Arc<SlowPage>) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            let slow = slow.clone();
            tokio::spawn(async move {
                let mut request = String::new();
                let mut reader = BufReader::new(&mut stream);
                reader.read_line(&mut request).await.unwrap();
                let title = if request.starts_with("GET /one ") {
                    "One"
                } else if request.starts_with("GET /%E6%97%A5%E6%9C%AC ") {
                    "日本"
                } else {
                    "Missing"
                };
                loop {
                    let mut line = String::new();
                    if reader.read_line(&mut line).await.unwrap() == 0 || line == "\r\n" {
                        break;
                    }
                }
                if request.starts_with("GET /slow ") {
                    slow.requested.notify_one();
                    if reader.fill_buf().await.is_ok_and(<[u8]>::is_empty) {
                        slow.disconnected.notify_one();
                    }
                    return;
                }
                let button = if request.starts_with("GET /notes ") {
                    "<button id='confirm' style='background:#d99a41'>Confirm purchase</button>
                     <button onclick='this.previousElementSibling.remove()'>Remove target</button>
                     <button onclick=\"document.querySelector('#confirm').style.background = '#207b7b'\">Change color</button>
                     <output>Clicks: 0</output>
                     <output id='picker-keys'>Picker keys: 0</output>
                     <script>
                       let clicks = 0;
                       let keys = 0;
                       addEventListener('keydown', () => {
                         document.querySelector('#picker-keys').textContent = `Picker keys: ${++keys}`;
                       });
                       for (const button of document.querySelectorAll('button'))
                         button.addEventListener('click', () => {
                           document.querySelector('output').textContent = `Clicks: ${++clicks}`;
                         });
                     </script>"
                } else if request.starts_with("GET /comes-late ") {
                    "<main></main>
                     <button onclick='main.textContent = ``; later(4000)'>Remove target</button>
                     <script>
                       const main = document.querySelector('main');
                       const later = (wait) => setTimeout(() => {
                         main.innerHTML = '<button>Confirm purchase</button>';
                       }, wait);
                       later(3000);
                     </script>"
                } else if request.starts_with("GET /disabled ") {
                    "<style>button { position: absolute; top: 0; width: 100px; height: 36px }</style>
                     <button>First</button><button disabled style='left: 100px'>Disabled</button>
                     <button style='left: 200px'>Last</button>"
                } else if request.starts_with("GET /late ") {
                    "<style>button { position: absolute; top: 0; left: 0; width: 100px; height: 36px }</style>
                     <button onclick='out.textContent = `Clicks: ${++clicks}`'>First</button><output id='out'></output>
                     <script>
                       let clicks = 0;
                       addEventListener('mousemove', (event) => {
                         if (event.clientY > 300) setTimeout(() => alert('late'), 50);
                       });
                     </script>"
                } else {
                    ""
                };
                let body = match request.starts_with("GET /states ") {
                    true => include_str!("../../../fixtures/note-states.html").to_owned(),
                    false => format!("<!doctype html><title>{title}</title>{button}"),
                };
                let response = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(response.as_bytes()).await;
            });
        }
    });
    base
}

async fn until(session: &mut Session, mut ready: impl FnMut(&Frame, &SessionEvent) -> bool) {
    timeout(Duration::from_secs(10), async {
        loop {
            let event = session.recv().await.unwrap();
            if let SessionEvent::Browser(event) = &event {
                session.apply_event(event).await.unwrap();
            }
            if ready(&session.frame(), &event) {
                break;
            }
        }
    })
    .await
    .unwrap_or_else(|_| panic!("timed out waiting for shell state: {:?}", session.frame()));
}

async fn start_daemon() -> (Daemon, Endpoint) {
    prepare_workspace(daemon::start().await).await
}

async fn prepare_workspace((daemon, mut endpoint): (Daemon, Endpoint)) -> (Daemon, Endpoint) {
    let state_dir = endpoint.state_dir.as_ref().unwrap();
    let owner = std::fs::read_to_string(state_dir.join("owner-token")).unwrap();
    let mut owner = Client::connect(&endpoint.socket, owner.trim())
        .await
        .unwrap();
    let grant = owner
        .create_workspace_on(WorkspaceOptions::new(WorkspaceEngine::Chromium))
        .await
        .unwrap();
    // The session acts for the person; peers use the agents' token.
    endpoint.token = Some(grant.token);
    endpoint.host_token = Some(grant.host_token);
    (daemon, endpoint)
}

#[tokio::test]
async fn clicking_a_dev_server_navigates_the_new_tab() {
    let url = fixtures(Arc::new(SlowPage::default())).await;
    let (_, port) = url.rsplit_once(':').unwrap();
    // Found through the list's second range.
    let settings = format!("[newtab]\nport_range = \"1-2, {port}-{port}\"\n");
    let (_daemon, endpoint) =
        prepare_workspace(daemon::start_with_settings(Some(&settings)).await).await;
    let mut session = Session::connect(&endpoint).await.unwrap();
    session
        .act(Action::Tab(TabCommand::Open(None)))
        .await
        .unwrap();
    assert!(session.frame().shows_new_tab());
    let blank = session.frame().active().unwrap().tab.clone();
    // The scan can finish while the tab still reports that it loads.
    let mut scanned = false;
    until(&mut session, |frame, event| {
        scanned |= matches!(event, SessionEvent::DevServersChanged);
        scanned && frame.shows_new_tab()
    })
    .await;
    assert!(matches!(
        session.frame().dev_servers(),
        DevServers::Available(_)
    ));
    let click = session
        .frame()
        .dev_server_action(&url)
        .expect("the listener is listed");
    session.act(click).await.unwrap();
    let expected = format!("{url}/");
    until(&mut session, |frame, _| {
        frame
            .active()
            .is_some_and(|tab| !tab.loading && tab.url == expected)
    })
    .await;
    assert_eq!(session.frame().active().unwrap().tab, blank);
    assert!(!session.frame().shows_new_tab());
}

#[tokio::test]
async fn an_agent_opened_first_tab_starts_dev_server_discovery() {
    let (_daemon, endpoint) = start_daemon().await;
    let mut session = Session::connect(&endpoint).await.unwrap();
    assert!(session.frame().active().is_none());
    let token = endpoint.token.as_deref().unwrap();
    let mut agent = Client::connect(&endpoint.socket, token).await.unwrap();
    agent.open_tab(None).await.unwrap();
    // The scan can finish while the tab still reports that it loads.
    let mut scanned = false;
    until(&mut session, |frame, event| {
        scanned |= matches!(event, SessionEvent::DevServersChanged);
        scanned && frame.shows_new_tab()
    })
    .await;
    assert!(matches!(
        session.frame().dev_servers(),
        DevServers::Available(_)
    ));
}

#[tokio::test]
async fn a_failed_send_keeps_a_text_only_draft_private() {
    let (daemon, endpoint) = start_daemon().await;
    let base = fixtures(Arc::new(SlowPage::default())).await;
    let mut session = Session::connect(&endpoint).await.unwrap();
    let (tab, mut driver, remove) = pick_confirmation(&mut session, &endpoint, &base).await;
    // The target disappears between picking and saving. The capture fails,
    // but the picked reference still belongs to the same document.
    driver.click(&tab, &remove).await.unwrap();
    session
        .act(Action::Notes(NotesAction::Queue {
            tab: tab.clone(),
            text: "Text only".into(),
        }))
        .await
        .unwrap();
    let draft = session.frame().notes().items()[0].clone();
    assert_eq!(draft.text, "Text only");
    assert!(!draft.screenshot);
    drop(daemon);
    assert!(
        session
            .act(Action::Notes(NotesAction::Send(tab)))
            .await
            .is_err()
    );
    assert_eq!(session.frame().notes().items(), &[draft]);
    assert_eq!(session.frame().notes().items()[0].status, NoteStatus::Draft);
}

async fn pick_confirmation(
    session: &mut Session,
    endpoint: &Endpoint,
    base: &str,
) -> (Tab, Client, String) {
    session
        .act(Action::Tab(TabCommand::Open(None)))
        .await
        .unwrap();
    let tab = session.frame().active().unwrap().tab.clone();
    let page = format!("{base}/notes");
    session
        .act(Action::Tab(TabCommand::Load(
            tab.clone(),
            Load::Address(page.clone()),
        )))
        .await
        .unwrap();
    until(session, |frame, _| {
        frame
            .active()
            .is_some_and(|tab| !tab.loading && tab.url == page)
    })
    .await;

    // The driver's connection only supplies the trusted click for the picker:
    // it takes the tab as the person's hand, since agent input never
    // completes a pick. Only the host token may take over.
    let host = endpoint.host_token.as_deref().unwrap();
    let mut driver = Client::connect(&endpoint.socket, host).await.unwrap();
    let snap = driver.snapshot(&tab).await.unwrap();
    let reference = |name: &str| {
        snap.content
            .text
            .lines()
            .find(|line| line.contains(name))
            .unwrap()
            .split_once("[ref=")
            .unwrap()
            .1
            .split(']')
            .next()
            .unwrap()
    };
    session
        .act(Action::Notes(NotesAction::StartPick(tab.clone())))
        .await
        .unwrap();
    driver.browser().take_over(&tab).await.unwrap();
    driver
        .click(&tab, reference("Confirm purchase"))
        .await
        .unwrap();
    until(session, |frame, _| {
        matches!(frame.notes().picker(&tab), Some(PickerState::Picked { .. }))
    })
    .await;
    (tab, driver, reference("Remove target").to_owned())
}

#[tokio::test]
async fn notes_wait_without_an_agent_and_show_answer_captures_and_other_pages() {
    let (_daemon, endpoint) = start_daemon().await;
    let base = fixtures(Arc::new(SlowPage::default())).await;
    let token = endpoint.token.as_deref().unwrap();
    let mut session = Session::connect(&endpoint).await.unwrap();
    let (tab, mut driver, _) = pick_confirmation(&mut session, &endpoint, &base).await;
    session
        .act(Action::Notes(NotesAction::Queue {
            tab: tab.clone(),
            text: "Check the confirmation".into(),
        }))
        .await
        .unwrap();
    // Handing the tab back makes earlier refs stale: only after the note
    // pinned the picked one.
    driver.browser().hand_back(&tab).await.unwrap();
    drop(driver);
    assert_eq!(session.frame().notes().items()[0].status, NoteStatus::Draft);
    let id = session.frame().notes().items()[0].note.clone();
    until(&mut session, |frame, _| {
        frame.notes().pinned_capture(&id).is_some()
    })
    .await;
    assert_eq!(session.frame().notes().opened(), None);
    let original = session.frame().notes().pinned_capture(&id).unwrap().clone();
    drop(session);

    let mut session = Session::connect(&endpoint).await.unwrap();
    assert_eq!(session.frame().notes().items()[0].note, id);
    let mut agent = Client::connect(&endpoint.socket, token).await.unwrap();
    assert!(agent.notes().list_notes(false).await.unwrap().is_empty());
    // A draft's picture is as private as its words.
    let private = agent.notes().note_image(&id, NoteImage::Pinned).await;
    assert_eq!(private.unwrap_err().code(), Some(ErrorCode::UnknownNote));
    session
        .act(Action::Notes(NotesAction::Send(tab.clone())))
        .await
        .unwrap();
    // #822: the shell pins every note with the element's screenshot.
    let pinned = agent
        .notes()
        .note_image(&id, NoteImage::Pinned)
        .await
        .unwrap();
    assert!(pinned.png.starts_with(b"\x89PNG\r\n\x1a\n"));
    assert_eq!(*original, pinned.png);
    assert_eq!(
        agent.notes().list_notes(false).await.unwrap()[0].status,
        NoteStatus::Open
    );
    let direct = agent
        .notes()
        .answer_note(&id, "Before pickup")
        .await
        .unwrap_err();
    assert_eq!(direct.code(), Some(ErrorCode::NoteState));
    let first = agent.notes().list_notes(false).await.unwrap()[0]
        .request_revision
        .unwrap();
    let mut person = Client::connect(&endpoint.socket, endpoint.host_token.as_deref().unwrap())
        .await
        .unwrap();
    let saved = person
        .notes()
        .edit_note(&id, first, "Check the revised confirmation")
        .await
        .unwrap();
    let current = saved.request_revision.unwrap();
    assert!(current > first);
    let stale = agent
        .notes()
        .acknowledge_note_at(&id, first)
        .await
        .unwrap_err();
    assert_eq!(stale.code(), Some(ErrorCode::NoteState));
    let stale = agent
        .notes()
        .answer_note_at(&id, first, "Old request")
        .await
        .unwrap_err();
    assert_eq!(stale.code(), Some(ErrorCode::NoteState));
    drop(agent);
    let mut agent = Client::connect(&endpoint.socket, token).await.unwrap();
    assert_eq!(agent.notes().list_notes(false).await.unwrap()[0], saved);
    let direct = agent
        .notes()
        .answer_note_at(&id, current, "Before pickup")
        .await
        .unwrap_err();
    assert_eq!(direct.code(), Some(ErrorCode::NoteState));
    agent
        .notes()
        .acknowledge_note_at(&id, current)
        .await
        .unwrap();
    let late = person
        .notes()
        .edit_note(&id, current, "Keep this private")
        .await
        .unwrap_err();
    assert_eq!(late.code(), Some(ErrorCode::NoteState));
    agent
        .notes()
        .answer_note_at(&id, current, "Confirmed")
        .await
        .unwrap();
    until(&mut session, |frame, _| {
        frame.notes().capture(&id).is_some()
    })
    .await;
    let frame = session.frame();
    let notes = frame.notes();
    assert_eq!(notes.items()[0].status, NoteStatus::Answered);
    assert_eq!(notes.pinned_capture(&id), Some(&original));
    assert!(
        notes
            .capture(&id)
            .unwrap()
            .starts_with(b"\x89PNG\r\n\x1a\n")
    );
    assert!(!notes.missing(&notes.items()[0]));
    let first_capture = notes.capture(&id).unwrap().clone();
    assert_eq!(notes.items()[0].round, Some(1));

    session
        .act(Action::Notes(NotesAction::Resolve(id.clone())))
        .await
        .unwrap();
    assert_eq!(
        session.frame().notes().items()[0].status,
        NoteStatus::Resolved
    );
    session
        .act(Action::Notes(NotesAction::Reopen(id.clone())))
        .await
        .unwrap();
    assert_eq!(session.frame().notes().items()[0].status, NoteStatus::Open);
    assert!(session.frame().notes().capture(&id).is_some());
    let page = format!("{base}/one");
    session
        .act(Action::Tab(TabCommand::Load(
            tab.clone(),
            Load::Address(page.clone()),
        )))
        .await
        .unwrap();
    until(&mut session, |frame, _| {
        frame
            .active()
            .is_some_and(|tab| !tab.loading && tab.url == page)
    })
    .await;
    // #950: on another page the note is elsewhere, not missing, and an
    // agent cannot answer it there.
    assert!(
        session
            .frame()
            .note_elsewhere(&session.frame().notes().items()[0])
    );
    let reopened = agent.notes().list_notes(false).await.unwrap()[0]
        .request_revision
        .unwrap();
    assert!(reopened > current);
    agent
        .notes()
        .acknowledge_note_at(&id, reopened)
        .await
        .unwrap();
    let err = agent
        .notes()
        .answer_note_at(&id, reopened, "Here?")
        .await
        .unwrap_err();
    assert_eq!(err.code(), Some(ErrorCode::WrongPage), "{err}");

    // Go to page brings the tab back to the note's page and opens it.
    session
        .act(Action::Notes(NotesAction::GoToPage(id.clone())))
        .await
        .unwrap();
    until(&mut session, |frame, _| {
        let note = &frame.notes().items()[0];
        frame
            .active()
            .is_some_and(|tab| !tab.loading && tab.url.ends_with("/notes"))
            && frame.notes().opened() == Some(id.as_str())
            && !frame.note_elsewhere(note)
    })
    .await;
    agent
        .notes()
        .answer_note_at(&id, reopened, "Confirmed again")
        .await
        .unwrap();
    // The new answer's image arrives after the list, off the request path.
    until(&mut session, |frame, _| {
        let note = &frame.notes().items()[0];
        note.answer
            .as_ref()
            .is_some_and(|a| a.text == "Confirmed again")
            && frame.notes().capture(&id).is_some()
    })
    .await;
    assert!(
        !session
            .frame()
            .notes()
            .missing(&session.frame().notes().items()[0])
    );
    assert!(session.frame().notes().unavailable().is_none());

    let answered = agent.notes().list_notes(false).await.unwrap().remove(0);
    assert_eq!(answered.round, Some(2));
    assert_eq!(answered.history.len(), 1);
    assert_eq!(answered.history[0].round, 1);
    assert_eq!(answered.history[0].text, "Check the revised confirmation");
    assert_eq!(
        answered.history[0].answer.as_ref().unwrap().text,
        "Confirmed"
    );
    assert_eq!(
        agent.notes().note_round_image(&id, 1).await.unwrap().png,
        *first_capture
    );
    let second_capture = agent
        .notes()
        .note_image(&id, NoteImage::Answer)
        .await
        .unwrap()
        .png;

    let text = String::from("Check the updated confirmation color");
    session
        .act(Action::Notes(NotesAction::Reply {
            note: id.clone(),
            request_revision: reopened,
            text: text.clone(),
            pick: None,
        }))
        .await
        .unwrap();

    let pending = agent.notes().list_notes(false).await.unwrap();
    assert_eq!(pending.len(), 1);
    let pending = &pending[0];
    assert_eq!(pending.note, id);
    assert_eq!(pending.round, Some(3));
    assert_eq!(pending.status, NoteStatus::Open);
    assert_eq!(pending.text, text);
    assert!(pending.answer.is_none());
    assert_eq!(pending.history.len(), 2);
    assert_eq!(pending.history[0], answered.history[0]);
    assert_eq!(pending.history[1].round, 2);
    assert_eq!(pending.history[1].request_revision, reopened);
    assert_eq!(pending.history[1].text, answered.text);
    assert_eq!(pending.history[1].answer, answered.answer);
    assert!(pending.history[1].screenshot);
    assert_eq!(
        agent.notes().note_round_image(&id, 2).await.unwrap().png,
        second_capture
    );

    let snapshot = agent.snapshot(&tab).await.unwrap();
    let change_color = snapshot
        .content
        .text
        .lines()
        .find(|line| line.contains("Change color"))
        .unwrap()
        .split_once("[ref=")
        .unwrap()
        .1
        .split(']')
        .next()
        .unwrap();
    agent.click(&tab, change_color).await.unwrap();
    let reply_revision = pending.request_revision.unwrap();
    assert!(reply_revision > reopened);
    agent
        .notes()
        .acknowledge_note_at(&id, reply_revision)
        .await
        .unwrap();
    agent
        .notes()
        .answer_note_at(&id, reply_revision, "Confirmed the new color")
        .await
        .unwrap();
    until(&mut session, |frame, _| {
        frame.notes().items()[0].status == NoteStatus::Answered
            && frame.notes().capture(&id).is_some()
    })
    .await;
    let third_capture = session.frame().notes().capture(&id).unwrap().clone();
    assert_ne!(third_capture.as_ref(), &second_capture);
    session
        .act(Action::Notes(NotesAction::Resolve(id.clone())))
        .await
        .unwrap();
    session
        .act(Action::Notes(NotesAction::Reopen(id.clone())))
        .await
        .unwrap();
    let continued = agent.notes().list_notes(false).await.unwrap().remove(0);
    assert_eq!(continued.note, id);
    assert_eq!(continued.status, NoteStatus::Open);
    assert_eq!(continued.round, Some(4));
    assert_eq!(continued.text, text);
    assert_eq!(continued.history.len(), 3);
    assert_eq!(continued.history[..2], pending.history[..]);
    assert_eq!(continued.history[2].round, 3);
    assert_eq!(continued.history[2].text, text);
    assert_eq!(
        continued.history[2].answer.as_ref().unwrap().text,
        "Confirmed the new color"
    );
    for (round, expected) in [(2, &second_capture), (3, third_capture.as_ref())] {
        assert_eq!(
            &agent
                .notes()
                .note_round_image(&id, round)
                .await
                .unwrap()
                .png,
            expected
        );
        assert!(
            session
                .frame()
                .notes()
                .archived_capture(&id, round)
                .is_none()
        );
        session
            .act(Action::Notes(NotesAction::LoadRoundCapture {
                note: id.clone(),
                round,
            }))
            .await
            .unwrap();
        until(&mut session, |frame, _| {
            frame.notes().archived_capture(&id, round).is_some()
        })
        .await;
        assert_eq!(
            session
                .frame()
                .notes()
                .archived_capture(&id, round)
                .unwrap()
                .as_ref(),
            expected
        );
    }

    let follow = person
        .notes()
        .follow_up_note(&id, "Keep this private")
        .await
        .unwrap();
    assert_eq!(follow.status, NoteStatus::Draft);
    assert_eq!(follow.linked_to.as_deref(), Some(id.as_str()));
    assert!(follow.answer.is_none());
    assert_eq!(
        agent.notes().list_notes(false).await.unwrap(),
        std::slice::from_ref(&continued)
    );
    assert_eq!(agent.notes().list_notes(true).await.unwrap(), [continued]);
    assert!(agent.notes().send_notes().await.unwrap().is_empty());
    assert!(
        agent
            .notes()
            .edit_note(&follow.note, 1, "overwrite")
            .await
            .is_err()
    );
    assert!(
        agent
            .notes()
            .follow_up_note(&follow.note, "copy")
            .await
            .is_err()
    );
    assert_eq!(
        person.notes().list_notes(true).await.unwrap().last(),
        Some(&follow)
    );
    let image = person
        .notes()
        .note_image(&follow.note, NoteImage::Pinned)
        .await
        .unwrap();
    assert_eq!(image.png, pinned.png);
    let sent = person.notes().send_notes().await.unwrap();
    assert_eq!(sent.len(), 1);
    assert_eq!(sent[0].note, follow.note);
    assert_eq!(
        agent.notes().list_notes(false).await.unwrap().last(),
        sent.first()
    );
}

/// #357: the person picks again for a reply, while the page shows a menu or
/// what a hover brings up.
#[tokio::test]
async fn a_reply_is_sent_with_what_the_page_showed_at_its_pick() {
    let url = format!("{}/states", fixtures(Arc::new(SlowPage::default())).await);
    let (_daemon, endpoint) = daemon::start().await;
    let mut owner = endpoint.driver().await.unwrap();
    let grant = owner
        .create_workspace_on(WorkspaceOptions::new(WorkspaceEngine::Chromium))
        .await
        .unwrap();
    let mut agent = Client::connect(&endpoint.socket, &grant.token)
        .await
        .unwrap();
    let tab = agent.open_tab(Some(&url)).await.unwrap();
    let options = async |agent: &mut Client| {
        let page = agent.snapshot(&tab).await.unwrap();
        let line = page.content.text.lines().find(|l| l.contains("Options"));
        let (_, rest) = line.unwrap().split_once("[ref=").unwrap();
        let r#ref = rest.split(']').next().unwrap().to_owned();
        (r#ref, page.revision)
    };
    let (button, revision) = options(&mut agent).await;
    let note = agent
        .notes()
        .create_note(&tab, &button, revision, "Check the menu", true)
        .await
        .unwrap()
        .note;
    let sent = agent.notes().send_notes().await.unwrap().remove(0);
    let request = sent.request_revision.unwrap();
    let answer = async |agent: &mut Client, request, text| {
        let ack = agent.notes().acknowledge_note_at(&note, request).await;
        ack.unwrap();
        let answered = agent.notes().answer_note_at(&note, request, text).await;
        answered.unwrap()
    };
    let answered = answer(&mut agent, request, "Done").await;

    let (commands, received) = mpsc::unbounded_channel();
    let (updates, mut shown) = mpsc::channel(64);
    tokio::spawn(watched_notes::run(
        endpoint.clone(),
        grant.workspace.clone(),
        tab.clone(),
        received,
        updates,
        |update| update,
    ));
    let act = |action| commands.send(NotesCommand::Act(action)).ok().unwrap();
    let input = |input| commands.send(NotesCommand::Input(input)).ok().unwrap();
    let click = |x, y| {
        input(DriveInput::Click {
            x,
            y,
            count: 1,
            extend: false,
        })
    };
    let hover = |x, y| {
        input(DriveInput::Move {
            x,
            y,
            pressed: false,
        });
    };
    let see = async |shown: &mut mpsc::Receiver<watched_notes::Update>,
                     ready: &dyn Fn(&Repick) -> bool| {
        timeout(Duration::from_secs(10), async {
            loop {
                let update = shown.recv().await.expect("the notes still run");
                assert_eq!(update.error, None);
                let frame = update.frame;
                if frame.notes().repick(&note).is_some_and(ready) {
                    return frame;
                }
            }
        })
        .await
        .expect("the pick changed in time")
    };
    let again = || {
        act(NotesAction::PickAgain {
            note: note.clone(),
            tab: tab.clone(),
        });
    };
    let taken = |frame: &Frame| {
        let picked = frame.notes().repick(&note).unwrap().picked.clone().unwrap();
        let image = frame.notes().picked_capture(&note, picked.pick).unwrap();
        (picked, image.clone())
    };

    // Cancelled, there is nothing, and the tab is the agent's again.
    again();
    see(&mut shown, &|repick| repick.picking).await;
    let held = agent.click(&tab, &button).await.unwrap_err();
    assert_eq!(held.code(), Some(ErrorCode::UnderHumanControl));
    act(NotesAction::Discard(tab.clone()));
    let frame = see(&mut shown, &|repick| !repick.picking).await;
    assert!(frame.notes().repick(&note).unwrap().picked.is_none());
    assert_eq!(frame.notes().items(), std::slice::from_ref(&answered));

    // The menu that is open when the pick starts is what the reply shows.
    let (button, _) = options(&mut agent).await;
    agent.click(&tab, &button).await.unwrap();
    again();
    click(100.0, 110.0);
    let (menu, image) = taken(&see(&mut shown, &|repick| repick.picked.is_some()).await);
    assert_eq!(menu.element.text, r#"menu "Options""#, "{menu:?}");

    // Sent before its new pick is there, the reply would go without it.
    again();
    act(NotesAction::Reply {
        note: note.clone(),
        request_revision: request,
        text: "Too early".into(),
        pick: Some(menu.pick),
    });
    let refused = timeout(Duration::from_secs(10), async {
        loop {
            let update = shown.recv().await.expect("the notes still run");
            if update.done == Done::Edit {
                return update;
            }
        }
    });
    let refused = refused.await.unwrap();
    assert!(refused.error.is_some());
    assert_eq!(
        refused.frame.notes().items(),
        std::slice::from_ref(&answered)
    );

    // A control that shows only under the pointer takes the menu's place,
    // though the pointer leaves it right after the click.
    hover(150.0, 170.0);
    hover(240.0, 170.0);
    click(240.0, 170.0);
    hover(500.0, 500.0);
    let next = see(&mut shown, &|repick| {
        repick.picked.as_ref().is_some_and(|p| *p != menu)
    })
    .await;
    let (tool, over) = taken(&next);
    assert!(tool.element.text.contains("Download"), "{tool:?}");
    assert_ne!(image, over);

    // One that is gone before its picture is explained, and changes nothing.
    again();
    hover(60.0, 225.0);
    click(60.0, 225.0);
    let frame = see(&mut shown, &|repick| {
        repick.error.is_some() || repick.missed
    })
    .await;
    assert_eq!(taken(&frame), (tool.clone(), over.clone()));
    assert_eq!(frame.notes().items(), std::slice::from_ref(&answered));
    assert_eq!(
        agent.notes().list_notes(false).await.unwrap(),
        std::slice::from_ref(&answered)
    );
    let private = agent.notes().note_pick_image(&note, tool.pick).await;
    assert_eq!(private.unwrap_err().code(), Some(ErrorCode::NoteState));

    act(NotesAction::Reply {
        note: note.clone(),
        request_revision: request,
        text: "This one too".into(),
        pick: Some(tool.pick),
    });
    let reply = timeout(Duration::from_secs(10), async {
        loop {
            let notes = agent.notes().list_notes(false).await.unwrap();
            if notes[0].round == Some(2) {
                break notes[0].clone();
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    });
    let reply = reply.await.unwrap();
    assert_eq!(reply.pick.as_ref(), Some(&tool));
    assert_eq!(reply.r#ref, sent.r#ref);
    let seen = agent.notes().note_pick_image(&note, tool.pick).await;
    assert_eq!(seen.unwrap().png, *over);

    // The tab goes back while its markers are placed. That made the note's
    // own element look missing after about every second lost pick.
    for _ in 0..3 {
        agent.reload(&tab).await.unwrap();
        again();
        hover(60.0, 225.0);
        click(60.0, 225.0);
        let quiet = tokio::time::Instant::now() + Duration::from_secs(1);
        while let Ok(update) = tokio::time::timeout_at(quiet, shown.recv()).await {
            let frame = update.expect("the notes still run").frame;
            let notes = frame.notes();
            assert!(!notes.missing(&notes.items()[0]));
        }
    }
}

/// #352: the person annotates an agent's Chromium tab they watch.
#[tokio::test]
async fn watched_chromium_links_waiting_notes_and_unlinks_an_answered_member() {
    let url = format!("{}/notes", fixtures(Arc::new(SlowPage::default())).await);
    let (_daemon, endpoint) = daemon::start().await;
    let mut owner = endpoint.driver().await.unwrap();
    let grant = owner
        .create_workspace_on(WorkspaceOptions::new(WorkspaceEngine::Chromium))
        .await
        .unwrap();
    let mut agent = Client::connect(&endpoint.socket, &grant.token)
        .await
        .unwrap();
    let tab = agent.open_tab(Some(&url)).await.unwrap();
    let snap = agent.snapshot(&tab).await.unwrap();
    let target = snap
        .content
        .text
        .lines()
        .find(|line| line.contains("Remove target"))
        .unwrap()
        .split_once("[ref=")
        .unwrap()
        .1
        .split(']')
        .next()
        .unwrap();
    let (commands, received) = mpsc::unbounded_channel();
    let (updates, mut shown) = mpsc::channel(64);
    let worker = tokio::spawn(watched_notes::run(
        endpoint.clone(),
        grant.workspace,
        tab.clone(),
        received,
        updates,
        |update| update,
    ));
    let receive = async |shown: &mut mpsc::Receiver<watched_notes::Update>,
                         ready: &dyn Fn(&watched_notes::Update) -> bool| {
        timeout(Duration::from_secs(10), async {
            loop {
                let update = shown.recv().await.expect("the watch still runs");
                assert_ne!(update.done, Done::Ended, "{:?}", update.error);
                if ready(&update) {
                    break update;
                }
            }
        })
        .await
        .expect("the watched notes update")
    };
    receive(&mut shown, &|update| update.frame.active().is_some()).await;
    for words in ["Change the label", "Keep the width"] {
        agent
            .notes()
            .create_note(&tab, target, snap.revision, words, false)
            .await
            .unwrap();
    }
    let sent = agent.notes().send_tab_notes(&tab).await.unwrap();
    receive(&mut shown, &|update| {
        update.frame.notes().items().len() == 2
    })
    .await;
    let [first, second]: [_; 2] = sent.try_into().unwrap();
    let group_update = |action| commands.send(NotesCommand::Act(action)).unwrap();
    let link = || NotesAction::Link {
        notes: vec![first.note.clone(), second.note.clone()],
        open: second.note.clone(),
    };
    group_update(link());
    let linked = receive(&mut shown, &|update| update.done == Done::Group).await;
    assert_eq!(linked.error, None);
    assert_eq!(linked.frame.notes().opened(), Some(second.note.as_str()));
    assert!(
        linked
            .frame
            .notes()
            .items()
            .iter()
            .all(|note| note.group.as_ref() == Some(&first.note))
    );

    let revision = second.request_revision.unwrap();
    agent
        .notes()
        .acknowledge_note_at(&second.note, revision)
        .await
        .unwrap();
    agent
        .notes()
        .answer_note_at(&second.note, revision, "Done")
        .await
        .unwrap();
    group_update(link());
    let refused = receive(&mut shown, &|update| update.done == Done::Group).await;
    assert_eq!(
        refused.error.as_deref(),
        Some(
            format!(
                "note {} is answered; only notes awaiting an answer can be linked",
                second.note
            )
            .as_str()
        )
    );
    group_update(NotesAction::Unlink(second.note.clone()));
    let unlinked = receive(&mut shown, &|update| update.done == Done::Group).await;
    assert_eq!(unlinked.error, None);
    assert!(
        unlinked
            .frame
            .notes()
            .items()
            .iter()
            .all(|note| note.group.is_none())
    );
    assert!(unlinked.frame.notes().items().iter().any(|note| {
        note.note == second.note
            && note
                .answer
                .as_ref()
                .is_some_and(|answer| answer.text == "Done")
    }));
    drop(commands);
    worker.await.unwrap();
}

#[tokio::test]
async fn a_watched_tab_is_annotated_moved_and_undone_before_the_agent_hears_of_it() {
    let url = format!("{}/notes", fixtures(Arc::new(SlowPage::default())).await);
    let (_daemon, endpoint) = daemon::start().await;
    let mut owner = endpoint.driver().await.unwrap();
    let grant = owner
        .create_workspace_on(WorkspaceOptions::new(WorkspaceEngine::Chromium))
        .await
        .unwrap();
    let mut agent = Client::connect(&endpoint.socket, &grant.token)
        .await
        .unwrap();
    let tab = agent.open_tab(Some(&url)).await.unwrap();
    let ref_of = |snapshot: &str, name: &str| {
        let line = snapshot.lines().find(|line| line.contains(name)).unwrap();
        let (_, rest) = line.split_once("[ref=").unwrap();
        rest.split(']').next().unwrap().to_owned()
    };
    let before = agent.snapshot(&tab).await.unwrap().content.text;
    let remove = ref_of(&before, "Remove target");

    let (commands, received) = mpsc::unbounded_channel();
    let (updates, mut shown) = mpsc::channel(64);
    let worker = tokio::spawn(watched_notes::run(
        endpoint.clone(),
        grant.workspace.clone(),
        tab.clone(),
        received,
        updates,
        |update| update,
    ));
    let act = |action| commands.send(NotesCommand::Act(action)).ok().unwrap();
    let click = |x: f64| {
        let input = DriveInput::Click {
            x,
            y: 18.0,
            count: 1,
            extend: false,
        };
        commands.send(NotesCommand::Input(input)).ok().unwrap();
    };
    async fn see(
        shown: &mut mpsc::Receiver<watched_notes::Update>,
        ready: impl Fn(&Frame) -> bool,
    ) -> Frame {
        timeout(Duration::from_secs(10), async {
            loop {
                let update = shown.recv().await.expect("the notes still run");
                assert_eq!(update.error, None);
                if ready(&update.frame) {
                    return update.frame;
                }
            }
        })
        .await
        .expect("the notes changed in time")
    }
    let picked = |frame: &Frame| match frame.notes().picker(&tab) {
        Some(PickerState::Picked { reference, .. }) => Some(reference.clone()),
        _ => None,
    };

    act(NotesAction::Annotate(tab.clone()));
    see(&mut shown, |frame| {
        frame.notes().picker(&tab) == Some(&PickerState::Picking)
    })
    .await;
    // The agent waits while the person picks and writes.
    let held = agent.click(&tab, &remove).await.unwrap_err();
    assert_eq!(held.code(), Some(ErrorCode::UnderHumanControl));

    click(40.0);
    let frame = see(&mut shown, |frame| picked(frame).is_some()).await;
    let first = picked(&frame).unwrap();
    // The second click of a double click must not reach the page either: this
    // button would remove the first target.
    click(190.0);
    click(190.0);
    let moved = |frame: &Frame| picked(frame).is_some_and(|reference| reference != first);
    see(&mut shown, moved).await;
    act(NotesAction::UndoMove(tab.clone()));
    see(&mut shown, |frame| picked(frame).as_ref() == Some(&first)).await;
    act(NotesAction::Queue {
        tab: tab.clone(),
        text: "Make it green".into(),
    });
    let frame = see(&mut shown, |frame| !frame.notes().items().is_empty()).await;
    assert_eq!(frame.notes().picker(&tab), None);
    let draft = &frame.notes().items()[0];
    assert_eq!(draft.status, NoteStatus::Draft);
    assert!(draft.element.text.contains("Confirm purchase"), "{draft:?}");

    // The tab is the agent's again, the page as it was and the draft private.
    assert_eq!(agent.notes().list_notes(true).await.unwrap(), []);
    assert_eq!(agent.notes().send_notes().await.unwrap(), []);
    let after = agent.snapshot(&tab).await.unwrap().content.text;
    assert!(after.contains("Confirm purchase"), "{after}");
    act(NotesAction::Send(tab.clone()));
    see(&mut shown, |frame| {
        frame.notes().items()[0].status == NoteStatus::Open
    })
    .await;
    let sent = agent.notes().list_notes(false).await.unwrap();
    assert_eq!(sent.len(), 1);
    assert_eq!(sent[0].text, "Make it green");
    agent
        .click(&tab, &ref_of(&after, "Remove target"))
        .await
        .unwrap();

    // A cancelled annotation leaves nothing, and the grant ends with the watch.
    // The click below lands on the button that is first now.
    let clicks = |snapshot: String| {
        let line = snapshot.lines().find(|line| line.contains("Clicks: "));
        line.unwrap().to_owned()
    };
    let before = clicks(agent.snapshot(&tab).await.unwrap().content.text);
    act(NotesAction::Annotate(tab.clone()));
    see(&mut shown, |frame| {
        frame.notes().picker(&tab) == Some(&PickerState::Picking)
    })
    .await;
    act(NotesAction::CancelPick(tab.clone()));
    // Sent before the pick's end is heard: the page must not get it.
    click(40.0);
    see(&mut shown, |frame| frame.notes().picker(&tab).is_none()).await;
    assert_eq!(
        owner
            .browser()
            .grants(Some(&grant.workspace))
            .await
            .unwrap()
            .len(),
        1
    );
    let after = clicks(agent.snapshot(&tab).await.unwrap().content.text);
    assert_eq!(after, before);

    // Without a target there is nothing to pin a note on, and Add says so.
    act(NotesAction::Queue {
        tab: tab.clone(),
        text: "Too late".into(),
    });
    let refused = timeout(Duration::from_secs(10), async {
        loop {
            let update = shown.recv().await.expect("the notes still run");
            if update.done == Done::Add {
                return update;
            }
        }
    });
    let refused = refused.await.unwrap();
    assert!(refused.error.is_some());
    assert_eq!(refused.frame.notes().items().len(), 1);

    agent.navigate(&tab, &url).await.unwrap();
    act(NotesAction::Annotate(tab.clone()));
    see(&mut shown, |frame| {
        frame.notes().picker(&tab) == Some(&PickerState::Picking)
    })
    .await;
    click(40.0);
    let first = picked(&see(&mut shown, |frame| picked(frame).is_some()).await).unwrap();
    let key = |key: &str| {
        commands
            .send(NotesCommand::Input(DriveInput::Key { key: key.into() }))
            .unwrap();
    };
    key("ArrowRight");
    key("Shift+Enter");
    let second = picked(
        &see(&mut shown, |frame| {
            picked(frame).is_some_and(|r| r != first)
        })
        .await,
    )
    .unwrap();
    key("ArrowRight");
    key("ArrowRight");
    key("Shift+Enter");
    let third = picked(
        &see(&mut shown, |frame| {
            picked(frame).is_some_and(|r| r != second)
        })
        .await,
    )
    .unwrap();
    act(NotesAction::Queue {
        tab: tab.clone(),
        text: "Match heights".into(),
    });
    let frame = see(&mut shown, |frame| frame.notes().drafts_on(&tab) == 3).await;
    let drafts: Vec<_> = frame
        .notes()
        .items()
        .iter()
        .filter(|n| n.status == NoteStatus::Draft)
        .collect();
    let group = drafts[0].group.as_ref().unwrap();
    assert!(
        drafts
            .iter()
            .all(|note| note.group.as_ref() == Some(group) && note.text == "Match heights")
    );
    let refs: std::collections::HashSet<_> = drafts.iter().map(|n| n.r#ref.as_str()).collect();
    assert_eq!(
        refs,
        [first.as_str(), second.as_str(), third.as_str()]
            .into_iter()
            .collect()
    );
    assert_eq!(agent.notes().list_notes(false).await.unwrap().len(), 1);

    drop(commands);
    let last = timeout(Duration::from_secs(10), async {
        let mut last = None;
        while let Some(update) = shown.recv().await {
            last = Some(update.done);
        }
        last
    });
    assert_eq!(last.await.unwrap(), Some(Done::Ended));
    timeout(Duration::from_secs(10), worker)
        .await
        .unwrap()
        .unwrap();
    let grants = owner.browser().grants(Some(&grant.workspace)).await;
    assert_eq!(grants.unwrap(), []);
    agent.snapshot(&tab).await.unwrap();
}

/// #541: the person sends a note on a watched Chromium tab, reads the answer
/// with its capture and resolves it.
#[tokio::test]
async fn a_watched_tabs_note_is_sent_read_and_resolved() {
    let url = format!("{}/notes", fixtures(Arc::new(SlowPage::default())).await);
    let (_daemon, endpoint) = daemon::start().await;
    let mut owner = endpoint.driver().await.unwrap();
    let grant = owner
        .create_workspace_on(WorkspaceOptions::new(WorkspaceEngine::Chromium))
        .await
        .unwrap();
    let mut agent = Client::connect(&endpoint.socket, &grant.token)
        .await
        .unwrap();
    let tab = agent.open_tab(Some(&url)).await.unwrap();
    let (commands, received) = mpsc::unbounded_channel();
    let (updates, mut shown) = mpsc::channel(64);
    tokio::spawn(watched_notes::run(
        endpoint.clone(),
        grant.workspace.clone(),
        tab.clone(),
        received,
        updates,
        |update| update,
    ));
    let act = |action| commands.send(NotesCommand::Act(action)).ok().unwrap();
    let mut see = async |ready: &dyn Fn(&Frame) -> bool| {
        timeout(Duration::from_secs(10), async {
            loop {
                let update = shown.recv().await.expect("the notes still run");
                assert_eq!(update.error, None);
                if ready(&update.frame) {
                    return update.frame.notes().items().first().cloned();
                }
            }
        })
        .await
        .expect("the notes changed in time")
    };

    act(NotesAction::Annotate(tab.clone()));
    let click = DriveInput::Click {
        x: 40.0,
        y: 18.0,
        count: 1,
        extend: false,
    };
    commands.send(NotesCommand::Input(click)).ok().unwrap();
    see(&|frame| matches!(frame.notes().picker(&tab), Some(PickerState::Picked { .. }))).await;
    act(NotesAction::Queue {
        tab: tab.clone(),
        text: "Make it green".into(),
    });
    act(NotesAction::Send(tab.clone()));
    let status = |frame: &Frame, status| {
        let note = frame.notes().items().first();
        note.is_some_and(|note| note.status == status)
    };
    let sent = see(&|frame| status(frame, NoteStatus::Open)).await.unwrap();

    let request = sent.request_revision.unwrap();
    let id = &sent.note;
    let ack = agent.notes().acknowledge_note_at(id, request).await;
    ack.unwrap();
    let answer = "It is green now";
    let answered = agent.notes().answer_note_at(id, request, answer).await;
    answered.unwrap();
    let answered = see(&|frame| {
        status(frame, NoteStatus::Answered) && frame.notes().capture(&sent.note).is_some()
    })
    .await
    .unwrap();
    assert_eq!(answered.answer.unwrap().text, "It is green now");

    act(NotesAction::Resolve(sent.note.clone()));
    see(&|frame| status(frame, NoteStatus::Resolved)).await;
    let listed = agent.notes().list_notes(true).await.unwrap();
    assert_eq!(listed[0].status, NoteStatus::Resolved);
}

async fn page_text(agent: &mut Client, tab: &Tab) -> String {
    agent.snapshot(tab).await.unwrap().content.text
}

/// #1058: a note says that its element is missing as soon as the page removes
/// it, and stops once the page has it again. Nobody clicks for either.
#[tokio::test]
async fn a_watched_tabs_note_follows_its_element_out_of_the_page_and_back() {
    let base = fixtures(Arc::new(SlowPage::default())).await;
    let (_daemon, endpoint) = daemon::start().await;
    let mut owner = endpoint.driver().await.unwrap();
    let grant = owner
        .create_workspace_on(WorkspaceOptions::new(WorkspaceEngine::Chromium))
        .await
        .unwrap();
    let mut agent = Client::connect(&endpoint.socket, &grant.token)
        .await
        .unwrap();
    let url = format!("{base}/comes-late");
    let tab = agent.open_tab(Some(&url)).await.unwrap();
    let there = timeout(Duration::from_secs(10), async {
        while !page_text(&mut agent, &tab).await.contains("Confirm") {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    });
    there.await.unwrap();
    let (commands, received) = mpsc::unbounded_channel();
    let (updates, mut shown) = mpsc::channel(64);
    tokio::spawn(watched_notes::run(
        endpoint.clone(),
        grant.workspace.clone(),
        tab.clone(),
        received,
        updates,
        |update| update,
    ));
    let act = |action| commands.send(NotesCommand::Act(action)).ok().unwrap();
    let mut see = async |ready: &dyn Fn(&Frame) -> bool| {
        timeout(Duration::from_secs(10), async {
            loop {
                let update = shown.recv().await.expect("the notes still run");
                if ready(&update.frame) {
                    return;
                }
            }
        })
        .await
        .expect("the notes changed in time")
    };
    let missing = |frame: &Frame, is| {
        let note = frame.notes().items().first();
        note.is_some_and(|note| frame.notes().missing(note) == is)
    };

    act(NotesAction::Annotate(tab.clone()));
    let click = DriveInput::Click {
        x: 40.0,
        y: 18.0,
        count: 1,
        extend: false,
    };
    commands.send(NotesCommand::Input(click)).ok().unwrap();
    see(&|frame| matches!(frame.notes().picker(&tab), Some(PickerState::Picked { .. }))).await;
    act(NotesAction::Queue {
        tab: tab.clone(),
        text: "Make it green".into(),
    });
    act(NotesAction::Send(tab.clone()));
    let open = |frame: &Frame| {
        let note = frame.notes().items().first();
        note.is_some_and(|note| note.status == NoteStatus::Open)
    };
    see(&|frame| open(frame) && missing(frame, false)).await;
    // Its marker is set once nothing more comes: no later sync is on its way
    // that would find the element gone by chance.
    while timeout(Duration::from_secs(1), see(&|_| true))
        .await
        .is_ok()
    {}

    let page = page_text(&mut agent, &tab).await;
    let remove = page.split("\"Remove target\" [ref=").nth(1).unwrap();
    let remove = remove.split(']').next().unwrap();
    agent.click(&tab, remove).await.unwrap();
    see(&|frame| missing(frame, true)).await;
    see(&|frame| missing(frame, false)).await;
    // The page has loaded long before it has the element.
    agent.reload(&tab).await.unwrap();
    see(&|frame| missing(frame, true)).await;
    see(&|frame| missing(frame, false)).await;
}

/// #541: Add right after a click pins the note where the person clicked, and
/// notes that ended take no command they would not answer.
#[tokio::test]
async fn a_note_follows_the_last_click_and_ended_notes_take_no_more() {
    let url = format!("{}/notes", fixtures(Arc::new(SlowPage::default())).await);
    let (_daemon, endpoint) = daemon::start().await;
    let mut owner = endpoint.driver().await.unwrap();
    let grant = owner
        .create_workspace_on(WorkspaceOptions::new(WorkspaceEngine::Chromium))
        .await
        .unwrap();
    let mut agent = Client::connect(&endpoint.socket, &grant.token)
        .await
        .unwrap();
    let tab = agent.open_tab(Some(&url)).await.unwrap();
    let (commands, received) = mpsc::unbounded_channel();
    let (updates, mut shown) = mpsc::channel(64);
    tokio::spawn(watched_notes::run(
        endpoint.clone(),
        grant.workspace.clone(),
        tab.clone(),
        received,
        updates,
        |update| update,
    ));
    let act = |action| commands.send(NotesCommand::Act(action)).ok().unwrap();
    let click = |x: f64| {
        let input = DriveInput::Click {
            x,
            y: 18.0,
            count: 1,
            extend: false,
        };
        commands.send(NotesCommand::Input(input)).ok().unwrap();
    };
    let mut see = async |ready: &dyn Fn(&watched_notes::Update) -> bool| {
        timeout(Duration::from_secs(10), async {
            loop {
                let update = shown.recv().await.expect("the notes still run");
                if ready(&update) {
                    // Without a wait: what is asserted next held then.
                    return (update, commands.is_closed());
                }
            }
        })
        .await
        .expect("the notes changed in time")
    };

    act(NotesAction::Annotate(tab.clone()));
    for key in std::iter::once("Enter").chain(std::iter::repeat_n("ArrowRight", 8)) {
        commands
            .send(NotesCommand::Input(DriveInput::Key { key: key.into() }))
            .unwrap();
    }
    let picked = |update: &watched_notes::Update| {
        let picker = update.frame.notes().picker(&tab);
        matches!(picker, Some(PickerState::Picked { .. }))
    };
    see(&picked).await;
    click(190.0);
    act(NotesAction::Queue {
        tab: tab.clone(),
        text: "Not this one".into(),
    });
    let (added, _) = see(&|update| update.done == Done::Add).await;
    assert_eq!(added.error, None);
    let note = &added.frame.notes().items()[0];
    assert!(note.element.text.contains("Remove target"), "{note:?}");
    let page = agent.snapshot(&tab).await.unwrap().content.text;
    assert!(page.contains("Picker keys: 0"), "{page}");

    let grants = owner.browser().grants(Some(&grant.workspace)).await;
    let notes = grants.unwrap().remove(0);
    let revoked = owner
        .browser()
        .revoke_grant(Some(&grant.workspace), &notes.grant);
    revoked.await.unwrap();
    let (_, closed) = see(&|update| update.done == Done::Ended).await;
    assert!(closed, "a command sent now would go unanswered");
}

/// #981: a disabled button is picked like any other, and the click after it
/// counts. A click the service refuses, as behind a dialog, holds up none.
#[tokio::test]
async fn a_disabled_button_is_picked_and_the_next_click_counts() {
    let url = format!("{}/disabled", fixtures(Arc::new(SlowPage::default())).await);
    let (_daemon, endpoint) = daemon::start().await;
    let mut owner = endpoint.driver().await.unwrap();
    let grant = owner
        .create_workspace_on(WorkspaceOptions::new(WorkspaceEngine::Chromium))
        .await
        .unwrap();
    let mut agent = Client::connect(&endpoint.socket, &grant.token)
        .await
        .unwrap();
    let tab = agent.open_tab(Some(&url)).await.unwrap();
    let (commands, received) = mpsc::unbounded_channel();
    let (updates, mut shown) = mpsc::channel(64);
    tokio::spawn(watched_notes::run(
        endpoint.clone(),
        grant.workspace.clone(),
        tab.clone(),
        received,
        updates,
        |update| update,
    ));
    let act = |action| commands.send(NotesCommand::Act(action)).ok().unwrap();
    let click = |x: f64, count: u8| {
        let input = DriveInput::Click {
            x,
            y: 18.0,
            count,
            extend: false,
        };
        commands.send(NotesCommand::Input(input)).ok().unwrap();
    };
    let mut see = async |ready: &dyn Fn(&watched_notes::Update) -> bool| {
        timeout(Duration::from_secs(10), async {
            loop {
                let update = shown.recv().await.expect("the notes still run");
                if ready(&update) {
                    return update;
                }
            }
        })
        .await
        .expect("the notes changed in time")
    };
    for (x, name) in [(150.0, "Disabled"), (250.0, "Last")] {
        act(NotesAction::Annotate(tab.clone()));
        // The first element shows as picked before the click that counts.
        click(50.0, 1);
        see(&|update| {
            let picker = update.frame.notes().picker(&tab);
            matches!(picker, Some(PickerState::Picked { .. }))
        })
        .await;
        click(x, 3);
        click(x, 1);
        act(NotesAction::Queue {
            tab: tab.clone(),
            text: "Make it green".into(),
        });
        let added = see(&|update| update.done == Done::Add).await;
        assert_eq!(added.error, None);
        let notes = added.frame.notes().items();
        let named = |note: &&clast_browser_sdk::Note| note.element.text.contains(name);
        assert_eq!(notes.iter().filter(named).count(), 1, "{name}: {notes:?}");
    }
}

/// Whether a frame has the color of the picker and of its outline.
fn has_outline(png: &[u8]) -> bool {
    let decoder = png::Decoder::new(std::io::Cursor::new(png));
    let mut reader = decoder.read_info().unwrap();
    let mut pixels = vec![0; reader.output_buffer_size().unwrap()];
    let info = reader.next_frame(&mut pixels).unwrap();
    pixels[..info.buffer_size()]
        .chunks_exact(info.color_type.samples())
        .any(|pixel| pixel.starts_with(&[0x1a, 0x73, 0xe8]))
}

/// #904: a dialog that a timer opens during a pick keeps neither the person in
/// the pick nor the agent out of the tab.
#[tokio::test]
async fn a_dialog_during_a_pick_is_left_to_the_agent_once_the_pick_ends() {
    #[derive(Clone, Copy, Debug, PartialEq)]
    enum End {
        Cancel,
        Discard,
        Watch,
        Reply,
    }

    let url = format!("{}/late", fixtures(Arc::new(SlowPage::default())).await);
    let (_daemon, endpoint) = daemon::start().await;
    let mut owner = endpoint.driver().await.unwrap();
    for end in [End::Cancel, End::Discard, End::Watch, End::Reply] {
        let grant = owner
            .create_workspace_on(WorkspaceOptions::new(WorkspaceEngine::Chromium))
            .await
            .unwrap();
        let mut agent = Client::connect(&endpoint.socket, &grant.token)
            .await
            .unwrap();
        let tab = agent.open_tab(Some(&url)).await.unwrap();
        let button = async |agent: &mut Client| {
            let page = agent.snapshot(&tab).await.unwrap();
            let (_, rest) = page.content.text.split_once("[ref=").unwrap();
            let r#ref = rest.split(']').next().unwrap().to_owned();
            (r#ref, page.revision)
        };
        let mut note = String::new();
        if end == End::Reply {
            let (first, revision) = button(&mut agent).await;
            let created = agent
                .notes()
                .create_note(&tab, &first, revision, "Bigger", false);
            note = created.await.unwrap().note;
            let sent = agent.notes().send_notes().await.unwrap().remove(0);
            let request = sent.request_revision.unwrap();
            let ack = agent.notes().acknowledge_note_at(&note, request).await;
            ack.unwrap();
            let answer = agent.notes().answer_note_at(&note, request, "Done").await;
            answer.unwrap();
        }
        // The picker's outline as the person sees it.
        let outlined = async |wanted: bool| {
            let seen = timeout(Duration::from_secs(10), async {
                loop {
                    let watcher = endpoint.driver().await.unwrap();
                    let watch = Watch::open(watcher, &grant.workspace, &tab);
                    let frame = watch.await.unwrap().next().await.unwrap().unwrap();
                    if has_outline(&frame.image) == wanted {
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(100)).await;
                }
            });
            assert!(seen.await.is_ok(), "{end:?}: outlined is not {wanted}");
        };

        let (commands, received) = mpsc::unbounded_channel();
        let (updates, mut shown) = mpsc::channel(64);
        tokio::spawn(watched_notes::run(
            endpoint.clone(),
            grant.workspace.clone(),
            tab.clone(),
            received,
            updates,
            |update| update,
        ));
        let act = |action| commands.send(NotesCommand::Act(action)).ok().unwrap();
        let said = std::cell::RefCell::new(Vec::new());
        let mut see = async |ready: &dyn Fn(&Frame) -> bool| {
            timeout(Duration::from_secs(10), async {
                loop {
                    let update = shown.recv().await.expect("the notes still run");
                    said.borrow_mut().extend(update.error);
                    if ready(&update.frame) {
                        return update.frame;
                    }
                }
            })
            .await
            .unwrap_or_else(|_| panic!("{end:?}: the notes changed in time"))
        };
        let pick = || match end {
            End::Reply => act(NotesAction::PickAgain {
                note: note.clone(),
                tab: tab.clone(),
            }),
            _ => act(NotesAction::Annotate(tab.clone())),
        };
        let input = |input| commands.send(NotesCommand::Input(input)).ok().unwrap();
        see(&|frame| frame.notes().items().len() == usize::from(end == End::Reply)).await;
        outlined(false).await;

        pick();
        let picking = |frame: &Frame| frame.notes().picker(&tab) == Some(&PickerState::Picking);
        let picked = |frame: &Frame| match end {
            End::Reply => {
                let repick = frame.notes().repick(&note);
                repick.is_some_and(|repick| repick.picked.is_some() && !repick.picking)
            }
            _ => matches!(frame.notes().picker(&tab), Some(PickerState::Picked { .. })),
        };
        see(&picking).await;
        if end != End::Cancel {
            let [x, y] = [50.0, 18.0];
            input(DriveInput::Click {
                x,
                y,
                count: 1,
                extend: false,
            });
            see(&picked).await;
        }
        if end == End::Reply {
            pick();
            see(&picking).await;
        }
        if matches!(end, End::Cancel | End::Reply) {
            let (x, y, pressed) = (50.0, 18.0, false);
            input(DriveInput::Move { x, y, pressed });
        }
        outlined(true).await;
        let (x, y, pressed) = (50.0, 400.0, false);
        input(DriveInput::Move { x, y, pressed });
        timeout(Duration::from_secs(10), async {
            let mut driver = endpoint.driver().await.unwrap();
            loop {
                let state = driver.browser().watched_dialog(&grant.workspace, &tab);
                if state.await.unwrap().dialog.is_some() {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
        })
        .await
        .expect("the page opened its dialog");

        // The person's pointer goes on over the page, and only the click is
        // told of the dialog.
        input(DriveInput::Move { x, y, pressed });
        input(DriveInput::Click {
            x,
            y,
            count: 1,
            extend: false,
        });
        let (delta_x, delta_y) = (0.0, 10.0);
        input(DriveInput::Wheel {
            x,
            y,
            delta_x,
            delta_y,
        });
        match end {
            End::Cancel => act(NotesAction::CancelPick(tab.clone())),
            End::Discard | End::Reply => act(NotesAction::Discard(tab.clone())),
            End::Watch => {}
        }
        if end == End::Watch {
            drop(commands);
        } else {
            let frame = see(&|frame| frame.notes().picker(&tab).is_none()).await;
            assert!(
                end != End::Reply || picked(&frame),
                "the earlier pick stays"
            );
            let told =
                "The page opened a dialog. Cancel the pick, so that the agent can answer it.";
            assert_eq!(said.take(), [told], "{end:?}");
        }
        timeout(Duration::from_secs(5), async {
            while agent.answer_dialog(&tab, true, None).await.is_err() {
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        })
        .await
        .unwrap_or_else(|_| panic!("{end:?}: the agent answers the dialog"));

        // Neither a picker nor an outline is left.
        let (first, _) = button(&mut agent).await;
        agent.click(&tab, &first).await.unwrap();
        let page = agent.snapshot(&tab).await.unwrap().content.text;
        assert!(page.contains("Clicks: 1"), "{end:?}: {page}");
        outlined(false).await;
    }
}

#[tokio::test]
async fn shell_keeps_other_tabs_responsive_during_slow_navigation() {
    let (_daemon, endpoint) = start_daemon().await;
    let mut session = Session::connect(&endpoint).await.unwrap();
    session
        .act(Action::Tab(TabCommand::Open(None)))
        .await
        .unwrap();
    let first = session.frame().active().unwrap().tab.clone();
    let slow = Arc::new(SlowPage::default());
    let base = fixtures(slow.clone()).await;
    let one = format!("{base}/one");
    let slow_url = format!("{base}/slow");

    timeout(Duration::from_secs(10), async {
        session
            .act(Action::Tab(TabCommand::Load(
                first.clone(),
                Load::Address(slow_url.clone()),
            )))
            .await
            .unwrap();
        slow.requested.notified().await;
        assert!(session.frame().active().unwrap().loading);
        session
            .act(Action::Tab(TabCommand::Open(None)))
            .await
            .unwrap();
        let second = session.frame().active().unwrap().tab.clone();
        assert_ne!(first, second);
        session
            .act(Action::Tab(TabCommand::Load(
                second.clone(),
                Load::Address(one.clone()),
            )))
            .await
            .unwrap();
        page(&mut session, &second, &one, "One", true, false).await;
        session
            .act(Action::Tab(TabCommand::Select(first.clone())))
            .await
            .unwrap();
        assert_eq!(session.frame().active().unwrap().tab, first);
        assert!(session.frame().active().unwrap().loading);
        session
            .act(Action::Tab(TabCommand::Select(second.clone())))
            .await
            .unwrap();
        assert_eq!(session.frame().active().unwrap().tab, second);
        session
            .act(Action::Tab(TabCommand::Close(second)))
            .await
            .unwrap();
        until(&mut session, |frame, _| frame.tabs().len() == 1).await;
        assert_eq!(session.frame().active().unwrap().tab, first);
        assert!(session.frame().active().unwrap().loading);
    })
    .await
    .expect("the shell must handle tab actions and events before the slow response is released");

    session
        .act(Action::Tab(TabCommand::Load(
            first.clone(),
            Load::Address(one.clone()),
        )))
        .await
        .unwrap();
    page(&mut session, &first, &one, "One", true, false).await;

    session
        .act(Action::Tab(TabCommand::Open(None)))
        .await
        .unwrap();
    let closing = session.frame().active().unwrap().tab.clone();
    session
        .act(Action::Tab(TabCommand::Load(
            closing.clone(),
            Load::Address(slow_url),
        )))
        .await
        .unwrap();
    timeout(Duration::from_secs(10), slow.requested.notified())
        .await
        .unwrap();
    timeout(
        Duration::from_secs(10),
        session.act(Action::Tab(TabCommand::Close(closing))),
    )
    .await
    .expect("closing a loading tab must not wait for the response")
    .unwrap();
    let mut finished = false;
    until(&mut session, |frame, event| {
        finished |= matches!(event, SessionEvent::NavigationFinished);
        finished && frame.tabs().len() == 1
    })
    .await;
    assert_eq!(session.frame().tabs().len(), 1);
    let active = session.tabs().active().unwrap();
    assert_eq!(active.tab, first);
    assert!(active.navigation_error.is_none());
}

#[tokio::test]
async fn shell_stops_a_held_load_without_a_navigation_error() {
    let (_daemon, endpoint) = start_daemon().await;
    let mut session = Session::connect(&endpoint).await.unwrap();
    session
        .act(Action::Tab(TabCommand::Open(None)))
        .await
        .unwrap();
    let tab = session.frame().active().unwrap().tab.clone();
    let slow = Arc::new(SlowPage::default());
    let base = fixtures(slow.clone()).await;

    session
        .act(Action::Tab(TabCommand::Load(
            tab.clone(),
            Load::Address(format!("{base}/slow")),
        )))
        .await
        .unwrap();
    timeout(Duration::from_secs(10), slow.requested.notified())
        .await
        .unwrap();
    assert!(session.frame().active().unwrap().loading);

    timeout(
        Duration::from_secs(10),
        session.act(Action::Tab(TabCommand::Stop(tab.clone()))),
    )
    .await
    .expect("Stop must return before the held response")
    .unwrap();
    timeout(Duration::from_secs(10), slow.disconnected.notified())
        .await
        .expect("Chromium must abandon the held request");
    let active = session.tabs().active().unwrap();
    assert!(!active.loading);
    assert!(active.navigation_error.is_none());

    let one = format!("{base}/one");
    session
        .act(Action::Tab(TabCommand::Load(
            tab.clone(),
            Load::Address(one.clone()),
        )))
        .await
        .unwrap();
    page(&mut session, &tab, &one, "One", true, false).await;
}

#[tokio::test]
async fn shell_without_a_host_explains_why_it_cannot_navigate_a_controlled_tab() {
    let (_daemon, endpoint) = start_daemon().await;
    let mut session = Session::connect(&endpoint).await.unwrap();
    session
        .act(Action::Tab(TabCommand::Open(None)))
        .await
        .unwrap();
    let tab = session.frame().active().unwrap().tab.clone();
    session.act(Action::TakeControl(tab.clone())).await.unwrap();

    let base = fixtures(Arc::new(SlowPage::default())).await;
    let url = format!("{base}/one");
    session
        .act(Action::Tab(TabCommand::Load(
            tab.clone(),
            Load::Address(url.clone()),
        )))
        .await
        .unwrap();
    let active = session.tabs().active().unwrap();
    assert_eq!(
        active.navigation_error.as_deref(),
        Some("Hand back control to navigate this tab without a native view.")
    );
    assert!(!active.loading);
    assert!(active.held_by_you);

    let mut peer = Client::connect(&endpoint.socket, endpoint.token.as_ref().unwrap())
        .await
        .unwrap();
    assert_eq!(peer.tab_info(&tab).await.unwrap().url, "about:blank");
    assert_eq!(
        peer.navigate(&tab, &url).await.unwrap_err().code(),
        Some(ErrorCode::UnderHumanControl)
    );

    session.act(Action::HandBack(tab.clone())).await.unwrap();
    session
        .act(Action::Tab(TabCommand::Load(
            tab.clone(),
            Load::Address(url.clone()),
        )))
        .await
        .unwrap();
    page(&mut session, &tab, &url, "One", true, false).await;
    assert!(session.frame().active().unwrap().navigation_error.is_none());
}

#[tokio::test]
async fn shell_shows_and_stops_a_peers_held_navigation() {
    let (_daemon, endpoint) = start_daemon().await;
    let mut peer = Client::connect(&endpoint.socket, endpoint.token.as_ref().unwrap())
        .await
        .unwrap();
    let tab = peer.open_tab(None).await.unwrap();
    let mut session = Session::connect(&endpoint).await.unwrap();
    let slow = Arc::new(SlowPage::default());
    let base = fixtures(slow.clone()).await;
    let slow_url = format!("{base}/slow");
    let (peer_tab, peer_url) = (tab.clone(), slow_url.clone());
    let navigation = tokio::spawn(async move {
        let result = peer.navigate(&peer_tab, &peer_url).await;
        (peer, result)
    });

    timeout(Duration::from_secs(10), slow.requested.notified())
        .await
        .expect("the peer must reach the held response");
    until(&mut session, |_, event| {
        matches!(event, SessionEvent::Browser(Event::NavigationStarted { tab: started, url }) if started == &tab.0 && url == &slow_url)
    })
    .await;
    let active = session.tabs().active().unwrap();
    assert!(active.loading, "the peer's navigation must show Stop");
    timeout(
        Duration::from_secs(10),
        session.act(Action::Tab(TabCommand::Stop(tab.clone()))),
    )
    .await
    .expect("Stop must return before the held response")
    .unwrap();
    timeout(Duration::from_secs(10), slow.disconnected.notified())
        .await
        .expect("Chromium must abandon the peer's held request");
    let (mut peer, stopped) = timeout(Duration::from_secs(10), navigation)
        .await
        .expect("the peer's navigation must end promptly")
        .unwrap();
    assert_eq!(
        stopped.unwrap_err().code(),
        Some(ErrorCode::NavigationFailed)
    );
    let active = session.tabs().active().unwrap();
    assert!(!active.loading);
    assert!(active.navigation_error.is_none());

    let peer_tab = tab.clone();
    let navigation = tokio::spawn(async move { peer.navigate(&peer_tab, &slow_url).await });
    timeout(Duration::from_secs(10), slow.requested.notified())
        .await
        .expect("the peer must reach the second held response");

    // Submit while the peer's second start event is still queued.
    let one = format!("{base}/one");
    session
        .act(Action::Tab(TabCommand::Load(
            tab.clone(),
            Load::Address(one.clone()),
        )))
        .await
        .unwrap();
    let stopped = timeout(Duration::from_secs(10), navigation)
        .await
        .expect("Submit must stop the peer load before the held response")
        .unwrap()
        .unwrap_err();
    assert_eq!(stopped.code(), Some(ErrorCode::NavigationFailed));
    page(&mut session, &tab, &one, "One", true, false).await;
}

#[tokio::test]
async fn shell_connects_after_its_workspace_browser_crashed() {
    let (daemon, endpoint) = start_daemon().await;
    let mut peer = Client::connect(&endpoint.socket, endpoint.token.as_ref().unwrap())
        .await
        .unwrap();
    let old_tab = peer.open_tab(None).await.unwrap();
    let browsers = || {
        let processes = Command::new("ps")
            .args(["-A", "-o", "pid=,ppid=,comm="])
            .output()
            .unwrap();
        assert!(processes.status.success());
        String::from_utf8_lossy(&processes.stdout)
            .lines()
            .filter_map(|line| {
                let mut fields = line.split_whitespace();
                let pid = fields.next()?;
                let parent = fields.next()?.parse::<u32>().ok()?;
                (parent == daemon.0.id() && fields.any(|name| name.contains("chrome-headless")))
                    .then_some(pid.to_owned())
            })
            .collect::<Vec<_>>()
    };
    let shells = browsers();
    let [pid] = shells.as_slice() else {
        panic!("expected one Chromium child of the test daemon, found {shells:?}");
    };
    // Another session runs a Chromium of its own (#48), which the crash
    // leaves alone.
    let observer_token = Endpoint {
        token: None,
        ..endpoint.clone()
    }
    .workspace_token_on(Some(WorkspaceEngine::Chromium))
    .await
    .unwrap();
    let mut observer = Client::connect(&endpoint.socket, &observer_token)
        .await
        .unwrap();
    observer.open_tab(None).await.unwrap();
    assert_eq!(browsers().len(), 2);
    assert!(
        Command::new("kill")
            .args(["-9", pid])
            .status()
            .unwrap()
            .success()
    );

    // The shell is the first to find its workspace's browser crashed.
    assert_eq!(observer.list_tabs().await.unwrap().len(), 1);
    let mut session = Session::connect(&endpoint)
        .await
        .expect("the crash receipt must not disconnect the shell");
    assert!(session.frame().tabs().is_empty());
    assert_eq!(
        session.frame().browser_exit_message(),
        Some("The browser crashed. Open a new tab to continue.")
    );
    session
        .act(Action::Tab(TabCommand::Open(None)))
        .await
        .unwrap();
    assert_ne!(session.frame().active().unwrap().tab, old_tab);
    assert!(session.frame().browser_exit_message().is_none());
}

#[tokio::test]
async fn shell_browses_using_sdk_requests_and_events() {
    let (_daemon, endpoint) = start_daemon().await;
    let mut peer = Client::connect(&endpoint.socket, endpoint.token.as_ref().unwrap())
        .await
        .unwrap();
    let mut session = Session::connect(&endpoint).await.unwrap();

    session
        .act(Action::Tab(TabCommand::Open(None)))
        .await
        .unwrap();
    let first = session.frame().active().unwrap().tab.clone();
    let base = fixtures(Arc::new(SlowPage::default())).await;
    let (one, two) = (format!("{base}/one"), format!("{base}/%E6%97%A5%E6%9C%AC"));
    session
        .act(Action::Tab(TabCommand::Load(
            first.clone(),
            Load::Address(format!(" {one} ")),
        )))
        .await
        .unwrap();
    page(&mut session, &first, &one, "One", true, false).await;

    session
        .act(Action::Tab(TabCommand::Open(None)))
        .await
        .unwrap();
    let second = session.frame().active().unwrap().tab.clone();
    assert_ne!(first, second);
    assert_eq!(peer.list_tabs().await.unwrap().len(), 2);
    session
        .act(Action::Tab(TabCommand::Select(first.clone())))
        .await
        .unwrap();
    assert_eq!(session.frame().active().unwrap().tab, first);
    assert_eq!(session.frame().active().unwrap().url, one);

    session
        .act(Action::Tab(TabCommand::Load(
            first.clone(),
            Load::Address(format!("{base}/日本")),
        )))
        .await
        .unwrap();
    page(&mut session, &first, &two, "日本", true, false).await;
    session
        .act(Action::Tab(TabCommand::Load(first.clone(), Load::Back)))
        .await
        .unwrap();
    page(&mut session, &first, &one, "One", true, true).await;
    session
        .act(Action::Tab(TabCommand::Load(first.clone(), Load::Forward)))
        .await
        .unwrap();
    page(&mut session, &first, &two, "日本", true, false).await;

    let revision = peer.tab_info(&first).await.unwrap().revision;
    session
        .act(Action::Tab(TabCommand::Load(first.clone(), Load::Reload)))
        .await
        .unwrap();
    until(&mut session, |_, event| {
        matches!(event, SessionEvent::Browser(Event::NavigationCommitted { tab, url }) if *tab == first.0 && *url == two)
    })
    .await;
    assert!(peer.tab_info(&first).await.unwrap().revision > revision);

    // An independent SDK client changes a background tab. The shell sees
    // that title and URL without running any shell action.
    peer.navigate(&second, &one).await.unwrap();
    until(&mut session, |frame, _| {
        frame
            .tabs()
            .iter()
            .any(|tab| tab.tab == second && tab.title == "One" && tab.url == one)
    })
    .await;
    assert_eq!(session.frame().active().unwrap().tab, first);

    session
        .act(Action::Tab(TabCommand::Close(first.clone())))
        .await
        .unwrap();
    until(&mut session, |frame, _| frame.tabs().len() == 1).await;
    assert_eq!(session.frame().active().unwrap().tab, second);
    assert_eq!(peer.list_tabs().await.unwrap()[0].tab, second);

    let third = peer.open_tab(None).await.unwrap();
    until(&mut session, |frame, _| frame.tabs().len() == 2).await;
    peer.close_tab(&third).await.unwrap();
    assert!(matches!(
        session.act(Action::Tab(TabCommand::Select(third))).await,
        Err(ActionError::Sdk(error)) if error.code() == Some(ErrorCode::TabClosed)
    ));
    assert_eq!(session.frame().active().unwrap().tab, second);
    until(&mut session, |frame, _| frame.tabs().len() == 1).await;

    session
        .act(Action::Tab(TabCommand::Close(second)))
        .await
        .unwrap();
    until(&mut session, |frame, _| frame.tabs().is_empty()).await;
    assert!(session.frame().active().is_none());
    assert!(peer.list_tabs().await.unwrap().is_empty());
}

async fn page(session: &mut Session, tab: &Tab, url: &str, title: &str, back: bool, forward: bool) {
    until(session, |frame, _| {
        frame.active().is_some_and(|active| {
            active.tab == *tab
                && !active.loading
                && active.navigation_error.is_none()
                && active.url == url
                && active.title == title
                && active.can_go_back == back
                && active.can_go_forward == forward
        })
    })
    .await;
}
