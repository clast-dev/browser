//! Annotate on a watched agent tab: the person's keys and clicks go through
//! the fixture window, the pick happens in the agent's Chromium.

use clast_browser_sdk::{Client, Endpoint, NoteStatus, Tab};
use clast_browser_shell::{PickerState, Shell};
use gpui::{AppContext as _, AsyncApp, Entity};
use objc2::{MainThreadOnly as _, rc::Retained};
use objc2_app_kit::{NSApplication, NSButton, NSEventModifierFlags, NSView, NSWindow};
use objc2_foundation::{NSPoint, NSRange, NSRect, NSSize, NSString};

use super::recording_clip::{button_frame, click_button, watched_view};
use super::{
    Clipboard, ShellWindow, capture, capture_note_state, click, field_editor, key, key_event,
    wait_for, wait_for_next_frame,
};

fn composer(view: &NSView) -> Option<Retained<NSView>> {
    view.subviews().to_vec().into_iter().find_map(|child| {
        let card = child.class().name().to_bytes() == b"ClastAnnotationCard";
        if card && !child.isHidden() {
            Some(child)
        } else {
            composer(&child)
        }
    })
}

/// Clicks the editor where nothing answers, its greyed-out Undo and its
/// heading: the text, the caret and the keys stay as they are.
pub(super) async fn click_beside_the_field(cx: &mut AsyncApp, window: ShellWindow, view: &NSView) {
    let native = view.window().unwrap();
    let card = composer(view).expect("the note editor");
    let undo = card.subviews().to_vec().into_iter().find_map(|child| {
        let button = child.downcast::<NSButton>().ok()?;
        (button.title().to_string() == "Undo").then_some(button)
    });
    let undo = undo.expect("Undo");
    assert!(!undo.isEnabled(), "the note has not moved");
    let writing = || {
        let field = field_editor(&native)?;
        Some((field.string().to_string(), field.selectedRange()))
    };
    let before = writing();
    assert!(before.is_some(), "the field has the keys");
    let size = undo.bounds().size;
    click(&undo, size.width / 2., size.height / 2.);
    wait_for_next_frame(cx, window).await;
    assert_eq!(writing(), before, "after a click on Undo");
    click(&card, card.bounds().size.width / 2., 16.);
    wait_for_next_frame(cx, window).await;
    assert_eq!(writing(), before, "after a click on the heading");
}

/// Adds the note and types on: until the answer the field takes nothing.
pub(super) fn add_and_type_on(native: &NSWindow) {
    let text = || field_editor(native).map(|field| field.string().to_string());
    let before = text();
    assert!(before.is_some(), "the field has the keys");
    key(native, "\r", 36, NSEventModifierFlags::Command);
    key(native, "q", 12, NSEventModifierFlags::empty());
    assert!(text() == before, "the field took a key after Add");
}

/// An Add the service refuses gives the field back, with its words.
pub(super) async fn refused_add_goes_on(cx: &mut AsyncApp, native: &NSWindow) {
    let before = field_editor(native).unwrap().string().to_string();
    // More than a note can hold.
    let long = "z".repeat(5000);
    let field = field_editor(native).unwrap();
    field.setString(&NSString::from_str(&long));
    field.scrollRangeToVisible(field.selectedRange());
    let seen = field.visibleRect();
    assert!(seen.origin.x > 0., "the end of the text is in view");
    add_and_type_on(native);
    wait_for(cx, "the field takes words again", |_| {
        field_editor(native)?.isEditable().then_some(())
    })
    .await;
    let field = field_editor(native).unwrap();
    assert_eq!(field.string().length(), long.len());
    assert_eq!(field.visibleRect(), seen, "the text scrolled away");
    field.setSelectedRange(NSRange::new(0, long.len()));
    key(native, "z", 6, NSEventModifierFlags::empty());
    assert_eq!(field.string().to_string(), "z", "typed after the refusal");
    field.setString(&NSString::from_str(&before));
}

/// The clicks the page itself got, as it counts them.
async fn page_clicks(agent: &mut Client, tab: &Tab) -> String {
    let snapshot = agent.snapshot(tab).await.unwrap().content.text;
    let line = snapshot.lines().find(|line| line.contains("Clicks: "));
    line.expect("the page's counter").to_owned()
}

/// Where the page's `#second` is drawn, as a part of the watched frame.
const SECOND: [f64; 2] = [0.2, 0.15];

/// Replies sent with a pick of their own.
const REPLIES: u64 = 2;

/// The agent's tab under test.
pub(super) struct Watched<'a> {
    pub(super) session: &'a str,
    pub(super) tab: &'a Tab,
    pub(super) agent: Client,
    pub(super) endpoint: Endpoint,
}

pub(super) async fn check(
    cx: &mut AsyncApp,
    window: ShellWindow,
    shell: &Entity<Shell>,
    view: &NSView,
    watched: Watched<'_>,
    runtime: &tokio::runtime::Runtime,
) {
    let Watched {
        session,
        tab,
        mut agent,
        endpoint,
    } = watched;
    let native = view.window().unwrap();
    let editing = || field_editor(&native).map(|view| view.string().to_string());
    let picker = |cx: &mut AsyncApp| {
        cx.read_entity(shell, |shell, _| {
            shell.notes_frame().notes().picker(tab).cloned()
        })
    };
    // The frame fits its view, centred.
    let frame_rect = |watched: &objc2_app_kit::NSImageView| {
        let (image, size) = (watched.image().unwrap().size(), watched.bounds().size);
        let scale = (size.width / image.width).min(size.height / image.height);
        let (width, height) = (image.width * scale, image.height * scale);
        [
            (size.width - width) / 2.,
            (size.height - height) / 2.,
            width,
            height,
        ]
    };
    let click_at = |[x, y]: [f64; 2]| {
        let watched = watched_view(view).expect("the watched frame");
        let [left, top, width, height] = frame_rect(&watched);
        click(&watched, left + width * x, top + height * y);
    };

    let target = tab.clone();
    let (mut agent, clicks) = runtime
        .spawn(async move {
            let clicks = page_clicks(&mut agent, &target).await;
            (agent, clicks)
        })
        .await
        .unwrap();
    cx.update_entity(shell, |shell, cx| shell.hand_back_watched(cx));
    wait_for_next_frame(cx, window).await;
    click_button(cx, window, view, "Annotate").await;
    wait_for(cx, "the watched pick starts", |cx| {
        (picker(cx) == Some(PickerState::Picking)).then_some(())
    })
    .await;
    wait_for_next_frame(cx, window).await;
    // The frame's event monitor takes it, also in a background fixture.
    let escape = key_event(&native, "\u{1b}", 53, NSEventModifierFlags::empty());
    NSApplication::sharedApplication(native.mtm()).sendEvent(&escape);
    wait_for(cx, "Escape ends the watched pick", |cx| {
        picker(cx).is_none().then_some(())
    })
    .await;
    click_button(cx, window, view, "Annotate").await;
    wait_for(cx, "the watched pick starts again", |cx| {
        (picker(cx) == Some(PickerState::Picking)).then_some(())
    })
    .await;
    wait_for_next_frame(cx, window).await;
    click_at([0.5, 0.5]);
    let first = wait_for(cx, "the first watched target", |cx| {
        picker(cx).filter(|state| matches!(state, PickerState::Picked { .. }))
    })
    .await;
    wait_for(cx, "the editor beside the watched target", |_| editing()).await;
    wait_for_next_frame(cx, window).await;
    capture(&native, "watched-note-composing");
    click_beside_the_field(cx, window, view).await;
    key(&native, "x", 7, NSEventModifierFlags::empty());
    assert_eq!(editing().as_deref(), Some("x"));
    key(
        &native,
        "p",
        35,
        NSEventModifierFlags::Command | NSEventModifierFlags::Option,
    );
    wait_for(cx, "Pick Again gives watched Chromium the keys", |_| {
        editing().is_none().then_some(())
    })
    .await;
    wait_for_next_frame(cx, window).await;
    for (text, code, flags) in [
        ("\u{f703}", 124, NSEventModifierFlags::empty()),
        ("\r", 36, NSEventModifierFlags::Shift),
    ] {
        let event = key_event(&native, text, code, flags);
        NSApplication::sharedApplication(native.mtm()).sendEvent(&event);
    }
    wait_for(
        cx,
        "Shift+Enter picks and returns focus to the watched editor",
        |cx| {
            let next = picker(cx)?;
            (matches!(next, PickerState::Picked { .. })
                && next != first
                && editing().as_deref() == Some("x"))
            .then_some(())
        },
    )
    .await;
    wait_for_next_frame(cx, window).await;
    capture_note_state(cx, &native, "watched-note-group-composing").await;
    key(&native, "z", 6, NSEventModifierFlags::Command);
    wait_for(cx, "Undo restores the watched selection", |cx| {
        (picker(cx).as_ref() == Some(&first)).then_some(())
    })
    .await;
    wait_for_next_frame(cx, window).await;
    click_at(SECOND);
    wait_for(cx, "the second click moves the watched note", |cx| {
        let next = picker(cx)?;
        (matches!(next, PickerState::Picked { .. }) && next != first).then_some(())
    })
    .await;
    wait_for_next_frame(cx, window).await;
    wait_for(cx, "the moved note keeps the keyboard", |_| editing()).await;
    key(&native, "y", 16, NSEventModifierFlags::empty());
    assert_eq!(editing().as_deref(), Some("xy"));
    capture(&native, "watched-note-moved");
    // `#second` takes this part of the frame, from its top left corner.
    let card = composer(view).expect("the note editor over the frame");
    let watched = watched_view(view).unwrap();
    let [left, top, width, height] = frame_rect(&watched);
    let target = NSRect::new(
        NSPoint::new(left + width * 0.1, top + height * 0.1),
        NSSize::new(width * 0.2, height * 0.1),
    );
    let mut card = card.convertRect_toView(card.bounds(), Some(&watched));
    if !watched.isFlipped() {
        card.origin.y = watched.bounds().size.height - card.origin.y - card.size.height;
    }
    let overlap = |a: f64, a_size: f64, b: f64, b_size: f64| a < b + b_size && b < a + a_size;
    assert!(
        !(overlap(
            card.origin.x,
            card.size.width,
            target.origin.x,
            target.size.width
        ) && overlap(
            card.origin.y,
            card.size.height,
            target.origin.y,
            target.size.height
        )),
        "the editor {card:?} covers its target {target:?}"
    );
    key(&native, "z", 6, NSEventModifierFlags::Command);
    assert_eq!(editing().as_deref(), Some("x"), "the text is undone first");
    assert_ne!(picker(cx).as_ref(), Some(&first));
    key(&native, "z", 6, NSEventModifierFlags::Command);
    wait_for(cx, "then the move is undone", |cx| {
        (picker(cx).as_ref() == Some(&first)).then_some(())
    })
    .await;
    wait_for_next_frame(cx, window).await;
    add_and_type_on(&native);
    wait_for(cx, "the watched note is a private draft", |cx| {
        cx.read_entity(shell, |shell, _| {
            let notes = shell.notes_frame().notes();
            let note = notes.items().first()?;
            (note.status == NoteStatus::Draft && note.text == "x" && notes.picker(tab).is_none())
                .then_some(())
        })
    })
    .await;
    let mut agent = runtime
        .spawn(async move {
            assert_eq!(agent.notes().list_notes(true).await.unwrap(), []);
            agent
        })
        .await
        .unwrap();
    capture_note_state(cx, &native, "watched-note-private").await;
    click_button(cx, window, view, "Send 1 from this tab").await;
    wait_for(cx, "Send shares the watched note", |cx| {
        cx.read_entity(shell, |shell, _| {
            let note = shell.notes_frame().notes().items().first()?;
            (note.status == NoteStatus::Open).then_some(())
        })
    })
    .await;
    let (target, seen) = (tab.clone(), clicks.clone());
    agent = runtime
        .spawn(async move {
            let sent = agent.notes().list_notes(false).await.unwrap();
            assert_eq!(sent.len(), 1);
            assert!(sent[0].element.text.contains("Clip target"));
            assert_eq!(page_clicks(&mut agent, &target).await, seen);
            agent
        })
        .await
        .unwrap();

    // Each reply takes a pick of its own along. Its buttons are in view
    // without scrolling the panel.
    let size = view.bounds().size;
    native.setContentSize(NSSize::new(size.width, 900.));
    wait_for_next_frame(cx, window).await;
    for round in 1..=REPLIES {
        let (target, clicks) = (tab.clone(), clicks.clone());
        agent = runtime
            .spawn(async move {
                let notes = agent.notes().list_notes(false).await.unwrap();
                let (id, request) = (&notes[0].note, notes[0].request_revision.unwrap());
                let ack = agent.notes().acknowledge_note_at(id, request).await;
                ack.unwrap();
                let answer = agent.notes().answer_note_at(id, request, "Done").await;
                answer.unwrap();
                assert_eq!(page_clicks(&mut agent, &target).await, clicks);
                agent
            })
            .await
            .unwrap();
        wait_for(cx, "the answer in the panel", |cx| {
            cx.read_entity(shell, |shell, _| {
                let note = shell.notes_frame().notes().items().first()?;
                (note.status == NoteStatus::Answered).then_some(())
            })
        })
        .await;
        click_button(cx, window, view, "Reply").await;
        wait_for_next_frame(cx, window).await;
        {
            let mut clipboard = Clipboard::save();
            clipboard.write("This one");
            key(&native, "v", 9, NSEventModifierFlags::Command);
        }
        let shortcut = NSEventModifierFlags::Command | NSEventModifierFlags::Option;
        key(&native, "p", 35, shortcut);
        wait_for(cx, "the watched pick for the reply", |cx| {
            (picker(cx) == Some(PickerState::Picking)).then_some(())
        })
        .await;
        wait_for_next_frame(cx, window).await;
        click_at(SECOND);
        let picked = wait_for(cx, "the picture for the reply", |cx| {
            cx.read_entity(shell, |shell, _| {
                let notes = shell.notes_frame().notes();
                notes.repick(&notes.items().first()?.note)?.picked.clone()
            })
        })
        .await;
        if round == 1 {
            capture_note_state(cx, &native, "watched-note-picked-again").await;
        }
        click_button(cx, window, view, "Send").await;
        wait_for(cx, "the reply goes with its pick", |cx| {
            cx.read_entity(shell, |shell, _| {
                let note = shell.notes_frame().notes().items().first()?;
                (note.round == Some(round + 1) && note.pick.as_ref() == Some(&picked)).then_some(())
            })
        })
        .await;
    }
    native.setContentSize(size);
    wait_for_next_frame(cx, window).await;

    click_button(cx, window, view, "Annotate").await;
    wait_for(cx, "a new watched pick", |cx| {
        (picker(cx) == Some(PickerState::Picking)).then_some(())
    })
    .await;
    wait_for_next_frame(cx, window).await;
    click_at([0.5, 0.5]);
    wait_for(cx, "the editor of the second note", |_| editing()).await;
    key(&native, "z", 6, NSEventModifierFlags::empty());
    refused_add_goes_on(cx, &native).await;
    cx.update_entity(shell, |shell, cx| {
        shell.stop_watching(cx);
        assert!(composer(view).is_none(), "the editor goes with the watch");
    });
    let dismiss = NSString::from_str("Dismiss");
    let content = native.contentView().unwrap();
    let kept = |_: &mut AsyncApp| button_frame(&content, &dismiss).map(drop);
    wait_for(cx, "the window keeps the unfinished words", kept).await;
    cx.update_entity(shell, |shell, cx| {
        shell.watch_tab(session.into(), tab.clone(), "Watching again".into(), cx);
    });
    wait_for(cx, "only the added note is in the workspace", |cx| {
        cx.read_entity(shell, |shell, _| {
            (shell.notes_frame().notes().items().len() == 1).then_some(())
        })
    })
    .await;
    wait_for(cx, "another watch leaves them there", kept).await;
    click_button(cx, window, view, "Dismiss").await;
    let gone = |_: &mut AsyncApp| button_frame(&content, &dismiss).is_none().then_some(());
    wait_for(cx, "dismissing removes them", gone).await;
    click_button(cx, window, view, "Hide notes").await;

    // The session ends under an unfinished note: its words stay in the window.
    click_button(cx, window, view, "Annotate").await;
    wait_for(cx, "a last watched pick", |cx| {
        (picker(cx) == Some(PickerState::Picking)).then_some(())
    })
    .await;
    wait_for_next_frame(cx, window).await;
    click_at([0.5, 0.5]);
    wait_for(cx, "the editor of the last note", |_| editing()).await;
    key(&native, "w", 13, NSEventModifierFlags::empty());
    let ended = session.to_owned();
    runtime
        .spawn(async move { endpoint.end_session(&ended).await.unwrap() })
        .await
        .unwrap();
    wait_for(cx, "the window keeps the words of an ended session", kept).await;
    capture_note_state(cx, &native, "watched-note-not-added").await;
    click_button(cx, window, view, "Dismiss").await;
    wait_for(cx, "dismissing removes these too", gone).await;
    println!("ok native_watched_chromium_annotate_move_undo_send");
}
