//! Popups in a driven tab (#15): Chromium draws a `<select>`'s menu and a
//! color picker in no frame, so a person's press on one, from a client
//! that shows popups itself, answers the popup and the person's pick is
//! set through the page; a date picker stays closed and the field takes
//! typed digits. Other input, an agent's or a client's that did not opt
//! in, opens popups as before.

use crate::file_url::file_url;

use std::time::Duration;

use clast_browser_engine::{
    Area, Context, DriveInput, Driven, Engine, EngineError, Popup, PopupOption, Press, TabId,
};
use clast_browser_engine_chromium::{
    Chromium, ChromiumContext, LaunchOptions, default_cache_dir, ensure_chrome,
};

#[path = "../../../../tests/support/frame_popups.rs"]
mod frame_popups;

async fn open() -> (Chromium, ChromiumContext, TabId) {
    let exe = tokio::task::spawn_blocking(|| ensure_chrome(&default_cache_dir()))
        .await
        .unwrap()
        .unwrap();
    let opts = LaunchOptions {
        no_sandbox: std::env::var_os("CLAST_BROWSER_NO_SANDBOX").is_some_and(|v| v == "1"),
        ..LaunchOptions::default()
    };
    let chromium = Chromium::launch(&exe, &opts).await.unwrap();
    let context = chromium.create_context().await.unwrap();
    let fixture = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../fixtures/drive-popups.html"
    );
    let url = file_url(fixture);
    let tab = context.open_tab(Some(&url)).await.unwrap();
    (chromium, context, tab)
}

/// The fixture's line that starts with `name:`, without that prefix.
async fn line(context: &ChromiumContext, tab: &TabId, name: &str) -> String {
    let text = context.snapshot(tab).await.unwrap().text;
    let prefix = format!("{name}:");
    let line = text
        .lines()
        .find(|l| l.contains(&format!("\"{prefix}")))
        .unwrap();
    line.split_once(&prefix)
        .unwrap()
        .1
        .trim_end_matches('"')
        .trim()
        .to_owned()
}

/// The fixture's event log.
async fn log(context: &ChromiumContext, tab: &TabId) -> String {
    line(context, tab, "log").await
}

/// The events whose default something prevented, `id:type`, once their
/// dispatch is over.
async fn prevented(context: &ChromiumContext, tab: &TabId) -> String {
    tokio::time::sleep(Duration::from_millis(50)).await;
    line(context, tab, "prevented").await
}

/// A person's press and release at `at`, from a client that shows popups:
/// what each answered.
async fn click(context: &ChromiumContext, tab: &TabId, at: [f64; 2]) -> (Driven, Driven) {
    let (down, up) = (
        DriveInput::Down { at, count: 1 },
        DriveInput::Up { at, count: 1 },
    );
    let down = context.drive_popups(tab, &down).await.unwrap();
    (down, context.drive_popups(tab, &up).await.unwrap())
}

/// The id of the menu a press at `at` answers.
async fn menu(context: &ChromiumContext, tab: &TabId, at: [f64; 2]) -> u64 {
    match click(context, tab, at).await {
        (Driven::Popup(popup @ Popup::Select { .. }), Driven::Done) => popup.id(),
        other => panic!("a press on a select answers its menu, not {other:?}"),
    }
}

async fn choose(
    context: &ChromiumContext,
    tab: &TabId,
    popup: u64,
    index: u32,
) -> Result<Driven, EngineError> {
    context
        .drive_popups(tab, &DriveInput::Choose { popup, index })
        .await
}

fn not_interactable(result: Result<Driven, EngineError>) {
    assert!(
        matches!(result, Err(EngineError::NotInteractable(..))),
        "{result:?}"
    );
}

fn option(
    index: u32,
    label: &str,
    value: &str,
    disabled: bool,
    group: Option<&str>,
) -> PopupOption {
    PopupOption {
        index,
        label: label.into(),
        value: value.into(),
        disabled,
        group: group.map(Into::into),
    }
}

#[tokio::test]
async fn a_press_on_a_select_answers_its_visible_options_and_a_choice_reaches_the_page() {
    let (_chromium, context, tab) = open().await;
    let (down, up) = click(&context, &tab, [100.0, 35.0]).await;
    let Driven::Popup(Popup::Select {
        id,
        bounds,
        options,
        selected,
    }) = down
    else {
        panic!("a press on the select answers its menu, not {down:?}");
    };
    assert_eq!(up, Driven::Done, "the release opens nothing more");
    // Hidden options are left out, by the attribute, by their style or by
    // their group's; the others keep the select's own indices.
    assert_eq!(
        options,
        [
            option(0, "Pick one", "", false, None),
            option(2, "Apple", "apple", false, None),
            option(3, "Lemon", "lemon", false, Some("Citrus")),
            option(4, "Lime", "lime", true, Some("Citrus")),
            option(6, "Quince", "quince", true, Some("Gone")),
        ]
    );
    assert_eq!(selected, Some(2));
    assert_eq!(
        [bounds.x, bounds.y, bounds.width, bounds.height],
        [20.0, 20.0, 200.0, 30.0]
    );
    // The page saw the press and the click, and the select took the focus;
    // Chromium's own menu, which no frame would show, stayed closed.
    assert_eq!(
        log(&context, &tab).await,
        "s:mousedown=apple s:focus=apple s:click=apple"
    );
    let snapshot = context.snapshot(&tab).await.unwrap().text;
    assert!(snapshot.contains("[expanded=false]"), "{snapshot}");
    assert!(!snapshot.contains("[expanded=true]"), "{snapshot}");

    // A hidden or disabled option is refused; a press opens the menu again.
    let mut id = id;
    for refused in [1, 5, 7, 4, 6] {
        not_interactable(choose(&context, &tab, id, refused).await);
        id = menu(&context, &tab, [100.0, 35.0]).await;
    }
    let chose = choose(&context, &tab, id, 3).await.unwrap();
    assert_eq!(chose, Driven::Done);
    let events = log(&context, &tab).await;
    assert!(
        events.ends_with("s:input=lemon s:change=lemon"),
        "a pick is a person's change: {events}"
    );
    // A menu chooses once.
    not_interactable(choose(&context, &tab, id, 2).await);
}

#[tokio::test]
async fn choosing_the_shown_option_changes_nothing() {
    let (_chromium, context, tab) = open().await;
    let id = menu(&context, &tab, [100.0, 35.0]).await;
    choose(&context, &tab, id, 2).await.unwrap();
    let events = log(&context, &tab).await;
    assert!(
        !events.contains("input") && !events.contains("change"),
        "{events}"
    );
}

/// A pick names its menu: one for a menu a later press replaced is
/// refused, even when that press opened the same select's.
#[tokio::test]
async fn a_pick_for_an_earlier_menu_is_refused() {
    let (_chromium, context, tab) = open().await;
    let earlier = menu(&context, &tab, [100.0, 35.0]).await;
    let later = menu(&context, &tab, [100.0, 35.0]).await;
    assert_ne!(earlier, later);
    not_interactable(choose(&context, &tab, earlier, 3).await);
    choose(&context, &tab, later, 3).await.unwrap();
    assert!(log(&context, &tab).await.ends_with("s:change=lemon"));
}

/// The page adds an option while the menu shows: the index the person
/// picked now names another option, so the pick is refused.
#[tokio::test]
async fn an_option_added_while_the_menu_shows_refuses_the_pick() {
    let (_chromium, context, tab) = open().await;
    let (down, up) = click(&context, &tab, [100.0, 265.0]).await;
    let Driven::Popup(Popup::Select { id, options, .. }) = down else {
        panic!("a menu, not {down:?}");
    };
    assert_eq!(up, Driven::Done);
    assert_eq!(options[1], option(1, "B", "b", false, None));
    not_interactable(choose(&context, &tab, id, 1).await);
    let events = log(&context, &tab).await;
    assert!(!events.contains("grow:change"), "{events}");
}

/// The page hides an option, then its group, while the menu shows: a pick
/// of either is refused, as one the menu never showed.
#[tokio::test]
async fn an_option_hidden_while_the_menu_shows_refuses_the_pick() {
    let (_chromium, context, tab) = open().await;
    for (hidden, shown) in [(1, 3), (2, 2)] {
        let (down, up) = click(&context, &tab, [640.0, 315.0]).await;
        let Driven::Popup(Popup::Select { id, options, .. }) = down else {
            panic!("a menu, not {down:?}");
        };
        assert_eq!(up, Driven::Done);
        assert_eq!(options.len(), shown, "{options:?}");
        not_interactable(choose(&context, &tab, id, hidden).await);
    }
    let events = log(&context, &tab).await;
    assert!(!events.contains("hide:change"), "{events}");
}

#[tokio::test]
async fn a_select_the_page_handles_itself_or_by_delegation_and_a_listbox_open_no_popup() {
    let (_chromium, context, tab) = open().await;
    let custom = click(&context, &tab, [100.0, 85.0]).await;
    assert_eq!(
        custom,
        (Driven::Done, Driven::Done),
        "the page's own dropdown"
    );
    let delegated = click(&context, &tab, [100.0, 215.0]).await;
    assert_eq!(
        delegated,
        (Driven::Done, Driven::Done),
        "a dropdown whose handler is on the document"
    );
    let listbox = click(&context, &tab, [100.0, 150.0]).await;
    assert_eq!(
        listbox,
        (Driven::Done, Driven::Done),
        "a listbox draws in the page"
    );
    let events = log(&context, &tab).await;
    assert!(
        events.contains("multi:change=B"),
        "the listbox took the click: {events}"
    );
    // Only the pages' own handlers prevented anything.
    assert_eq!(
        prevented(&context, &tab).await,
        "custom:mousedown delegated:mousedown"
    );
}

/// Only the person's input while it is sent keeps popups closed: an
/// agent's click afterwards opens them as before, and so does input from
/// a client that shows no popups.
#[tokio::test]
async fn other_input_opens_popups_as_before() {
    let (_chromium, context, tab) = open().await;
    menu(&context, &tab, [100.0, 35.0]).await;
    assert_eq!(prevented(&context, &tab).await, "s:mousedown");
    for selector in ["#c", "#s"] {
        let found = context.locate(&tab, selector).await.unwrap().unwrap();
        context.click(&tab, &found.r#ref).await.unwrap();
    }
    assert_eq!(
        prevented(&context, &tab).await,
        "s:mousedown",
        "the agent's clicks kept their default"
    );
    let (down, up) = (
        DriveInput::Down {
            at: [100.0, 265.0],
            count: 1,
        },
        DriveInput::Up {
            at: [100.0, 265.0],
            count: 1,
        },
    );
    for input in [down, up] {
        assert_eq!(context.drive(&tab, &input).await.unwrap(), Driven::Done);
    }
    assert_eq!(prevented(&context, &tab).await, "s:mousedown");
}

/// The viewport's pixels in `[x, y, width, height]` CSS pixels, at one
/// device pixel each.
async fn pixels(context: &ChromiumContext, tab: &TabId, [x, y, w, h]: [usize; 4]) -> Vec<u8> {
    let shot = context.screenshot(tab, &Area::Viewport).await.unwrap();
    let mut reader = png::Decoder::new(std::io::Cursor::new(&shot.png))
        .read_info()
        .unwrap();
    let mut buf = vec![0; reader.output_buffer_size().unwrap()];
    let info = reader.next_frame(&mut buf).unwrap();
    let (channels, stride) = (info.color_type.samples(), info.line_size);
    (y..y + h)
        .flat_map(|row| {
            buf[row * stride + x * channels..row * stride + (x + w) * channels].to_vec()
        })
        .collect()
}

#[tokio::test]
async fn digits_typed_into_a_date_field_set_its_value_with_its_picker_closed() {
    let (_chromium, context, tab) = open().await;
    // Below the field, where its picker opens: empty page.
    let below = [540, 60, 200, 200];
    let empty = pixels(&context, &tab, below).await;
    // The picker button at the field's right end opens nothing.
    assert_eq!(
        click(&context, &tab, [725.0, 35.0]).await,
        (Driven::Done, Driven::Done)
    );
    // The first part of the date, then digits as a person types them. Day
    // and month first, in either order: 01 01 is the same date.
    click(&context, &tab, [550.0, 35.0]).await;
    for text in ["0", "1", "0", "1", "2", "0", "2", "6"] {
        let typed = DriveInput::Text(text.into());
        let driven = context.drive_popups(&tab, &typed).await.unwrap();
        assert_eq!(driven, Driven::Done);
    }
    let events = log(&context, &tab).await;
    assert!(
        events.contains("d:input=2026-01-01") && events.ends_with("d:change=2026-01-01"),
        "{events}"
    );
    assert!(
        pixels(&context, &tab, below).await == empty,
        "no picker under the field"
    );
    // Alt+ArrowDown, which opens the picker from the keyboard, opens
    // nothing either.
    for key in ["Alt+ArrowDown", "Alt+ArrowUp"] {
        let pressed = DriveInput::Key(key.parse().unwrap());
        let driven = context.drive_popups(&tab, &pressed).await.unwrap();
        assert_eq!(driven, Driven::Done, "{key}");
    }
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(
        pixels(&context, &tab, below).await == empty,
        "no picker after Alt+ArrowDown"
    );
    // Without the opt-in the button opens Chromium's picker there.
    for input in [
        DriveInput::Down {
            at: [725.0, 35.0],
            count: 1,
        },
        DriveInput::Up {
            at: [725.0, 35.0],
            count: 1,
        },
    ] {
        context.drive(&tab, &input).await.unwrap();
    }
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(
        pixels(&context, &tab, below).await != empty,
        "the picker shows in a screenshot"
    );
}

/// A digit typed into a date field opens an alert: the key is still
/// released, once the alert is answered, so the page holds no key down.
#[tokio::test]
async fn a_digit_that_opens_an_alert_is_released_once_it_closes() {
    let (_chromium, context, tab) = open().await;
    click(&context, &tab, [550.0, 415.0]).await;
    let typed = context
        .drive_popups(&tab, &DriveInput::Text("1".into()))
        .await;
    assert!(
        matches!(typed, Err(EngineError::DialogOpened(_))),
        "{typed:?}"
    );
    context.answer_dialog(&tab, true, None).await.unwrap();
    let mut events = String::new();
    for _ in 0..40 {
        events = log(&context, &tab).await;
        if events.contains("alarm:keyup") {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(events.ends_with("alarm:keyup=1"), "{events}");
}

/// Text outside a date field is inserted whole: one `input`, no keys.
#[tokio::test]
async fn text_goes_in_whole_into_a_text_field() {
    let (_chromium, context, tab) = open().await;
    click(&context, &tab, [100.0, 365.0]).await;
    let typed = DriveInput::Text("Lem".into());
    let driven = context.drive_popups(&tab, &typed).await.unwrap();
    assert_eq!(driven, Driven::Done);
    let events = log(&context, &tab).await;
    assert_eq!(events.matches("t:input").count(), 1, "{events}");
    assert!(events.ends_with("t:input=Lem"), "{events}");
    assert!(!events.contains("t:keydown"), "{events}");
}

/// #1073: a character that one key typed is that key's press in the page,
/// which acts where the focus is and which the page can handle.
#[tokio::test]
async fn a_typed_character_is_a_key_press_that_the_page_can_take() {
    let (_chromium, context, tab) = open().await;
    let page = "data:text/html,<meta charset=utf-8><input id='text' aria-label='Text'>\
        <button id='button'>Go</button><input id='date' type='date'>\
        <p id='log'>log:</p><script>\
        const log = text => document.getElementById('log').textContent %2B= ' ' %2B text;\
        for (const type of ['keydown', 'input', 'keyup'])\
        document.addEventListener(type, e => {\
        if (e.key === 'Tab') return;\
        log([e.target.id, type, e.key, e.keyCode, e.shiftKey].filter(\
        part => part !== undefined).join('/'));\
        if (type === 'keydown' %26%26 e.key === '/') e.preventDefault();\
        });\
        document.getElementById('text').focus();\
        </script>";
    context.navigate(&tab, page).await.unwrap();
    let write = async |text: &str, shift: bool, key: bool| {
        let press = Press {
            shift,
            key,
            ..Press::default()
        };
        let text = DriveInput::Text(text.into());
        let driven = context.drive_press(&tab, &text, press, true).await.unwrap();
        assert_eq!(driven, Driven::Done, "{text:?}");
    };
    let mut before = String::new();
    let mut new = async || {
        let all = log(&context, &tab).await;
        let new = all.strip_prefix(&before).unwrap().trim().to_owned();
        before = all;
        new
    };
    for (text, shift, events) in [
        (
            "a",
            false,
            "text/keydown/a/65/false text/input text/keyup/a/65/false",
        ),
        (
            "B",
            true,
            "text/keydown/B/66/true text/input text/keyup/B/66/true",
        ),
        (
            "?",
            true,
            "text/keydown/?/191/true text/input text/keyup/?/191/true",
        ),
        (
            ".",
            false,
            "text/keydown/./190/false text/input text/keyup/./190/false",
        ),
        (
            "ä",
            false,
            "text/keydown/ä/0/false text/input text/keyup/ä/0/false",
        ),
        // The page keeps it for its search.
        (
            "/",
            false,
            "text/keydown///191/false text/keyup///191/false",
        ),
    ] {
        write(text, shift, true).await;
        assert_eq!(new().await, events, "{text}");
    }
    let field = async || {
        let snapshot = context.snapshot(&tab).await.unwrap().text;
        let line = snapshot.lines().find(|line| line.contains("\"Text\""));
        line.unwrap().to_owned()
    };
    let typed = field().await;
    assert!(typed.contains("aB?.ä") && !typed.contains('/'), "{typed}");

    // Text that a key commits after an accent has none.
    let accent = DriveInput::Compose {
        text: "´".into(),
        selection: None,
    };
    context.drive(&tab, &accent).await.unwrap();
    new().await;
    write("é", false, true).await;
    assert_eq!(new().await, "text/input");
    assert!(field().await.contains("aB?.äé"), "{}", field().await);

    // No field gets a letter that the button has.
    let tabbed = DriveInput::Key("Tab".parse().unwrap());
    context.drive(&tab, &tabbed).await.unwrap();
    write("x", false, true).await;
    assert_eq!(
        new().await,
        "button/keydown/x/88/false button/keyup/x/88/false"
    );
    assert!(field().await.ends_with("\"aB?.äé\""), "{}", field().await);

    context.drive(&tab, &tabbed).await.unwrap();
    for digit in ["0", "1", "0", "1", "2", "0", "2", "6"] {
        write(digit, false, true).await;
    }
    let dated = new().await;
    assert!(dated.contains("date/input"), "{dated}");
}

/// #1064: a person's Space acts on what has the focus, as in any browser.
#[tokio::test]
async fn space_presses_what_has_the_focus_and_types_in_a_text_field() {
    let (_chromium, context, tab) = open().await;
    let page = "data:text/html,<body style='margin:0;height:9000px'>\
        <input id='text' value='a' aria-label='Text'><button id='button'>Go</button>\
        <input id='check' type='checkbox'><input id='file' type='file'>\
        <p id='log' style='position:fixed;top:60px'>log:</p>\
        <p id='scroll' style='position:fixed;top:200px'>scroll:0</p><script>\
        addEventListener('scroll', () => document.getElementById('scroll').textContent =\
        'scroll:' %2B Math.round(scrollY));\
        for (const type of ['click', 'keydown', 'keyup', 'input'])\
        document.addEventListener(type, e => document.getElementById('log').textContent %2B=\
        ' ' %2B (e.target.id || 'page') %2B ':' %2B type);\
        document.getElementById('text').focus();\
        </script>";
    context.navigate(&tab, page).await.unwrap();
    let press = async |key: &str| {
        let pressed = DriveInput::Key(key.parse().unwrap());
        let driven = context.drive_popups(&tab, &pressed).await.unwrap();
        assert_eq!(driven, Driven::Done, "{key}");
    };
    // Behind the "a". End does not move there on a Mac.
    press("ArrowRight").await;
    press("Space").await;
    let events = log(&context, &tab).await;
    assert!(
        events.ends_with("text:keydown text:input text:keyup"),
        "{events}"
    );
    let snapshot = context.snapshot(&tab).await.unwrap().text;
    assert!(snapshot.contains("\"a \""), "{snapshot}");
    for control in ["button", "check", "file"] {
        press("Tab").await;
        press("Space").await;
        let events = log(&context, &tab).await;
        let clicks = events.matches(&format!("{control}:click")).count();
        assert_eq!(clicks, 1, "{control}: {events}");
    }
    let events = log(&context, &tab).await;
    assert_eq!(events.matches("text:input").count(), 1, "{events}");

    let scrolled = async || line(&context, &tab, "scroll").await.parse::<i64>().unwrap();
    // Nothing there takes the focus.
    click(&context, &tab, [600.0, 500.0]).await;
    press("Space").await;
    let mut down = 0;
    for _ in 0..40 {
        tokio::time::sleep(Duration::from_millis(50)).await;
        let now = scrolled().await;
        if now > 0 && now == down {
            break;
        }
        down = now;
    }
    assert!(down > 100, "Space scrolls down: {down}");
    press("Shift+Space").await;
    let mut up = down;
    for _ in 0..40 {
        tokio::time::sleep(Duration::from_millis(50)).await;
        up = scrolled().await;
        if up == 0 {
            break;
        }
    }
    assert_eq!(up, 0, "Shift+Space scrolls back");
}

#[tokio::test]
async fn a_click_on_a_color_input_answers_its_picker_and_colors_set_it() {
    let (_chromium, context, tab) = open().await;
    let (down, up) = click(&context, &tab, [50.0, 315.0]).await;
    assert_eq!(down, Driven::Done, "the picker opens on the click");
    let Driven::Popup(Popup::Color { id, bounds, value }) = up else {
        panic!("the click answers the color picker, not {up:?}");
    };
    assert_eq!(value, "#000000");
    assert_eq!([bounds.x, bounds.y, bounds.width], [20.0, 300.0, 60.0]);
    for color in ["#00ff00", "#00ff00", "#336699"] {
        let set = DriveInput::Color {
            popup: id,
            value: color.into(),
        };
        assert_eq!(
            context.drive_popups(&tab, &set).await.unwrap(),
            Driven::Done
        );
    }
    let events = log(&context, &tab).await;
    assert!(
        events.ends_with("c:input=#00ff00 c:change=#00ff00 c:input=#336699 c:change=#336699"),
        "a repeated color changes nothing: {events}"
    );
    // A select's menu id is no color picker's.
    let other = DriveInput::Color {
        popup: id + 1,
        value: "#ffffff".into(),
    };
    not_interactable(context.drive_popups(&tab, &other).await);
    // The next press closes the picker.
    click(&context, &tab, [500.0, 500.0]).await;
    let late = DriveInput::Color {
        popup: id,
        value: "#ffffff".into(),
    };
    not_interactable(context.drive_popups(&tab, &late).await);
}

/// Return and Space on a focused color input open its picker through the
/// click they activate, on every platform, a Mac's included, where Return
/// opens no select's menu: they answer the picker, which stays closed. On
/// a select, Return still reaches the page on a Mac.
#[tokio::test]
async fn return_or_space_on_a_focused_color_input_answers_its_picker() {
    let (_chromium, context, tab) = open().await;
    click(&context, &tab, [50.0, 315.0]).await;
    for key in ["Enter", "Space"] {
        let pressed = DriveInput::Key(key.parse().unwrap());
        let driven = context.drive_popups(&tab, &pressed).await.unwrap();
        assert!(
            matches!(driven, Driven::Popup(Popup::Color { .. })),
            "{key}: {driven:?}"
        );
    }
    assert_eq!(
        prevented(&context, &tab).await,
        "c:click c:click c:click",
        "the press and both keys kept the picker closed"
    );
    if cfg!(target_os = "macos") {
        click(&context, &tab, [100.0, 35.0]).await;
        let enter = DriveInput::Key("Enter".parse().unwrap());
        let driven = context.drive_popups(&tab, &enter).await.unwrap();
        assert_eq!(driven, Driven::Done);
        let events = log(&context, &tab).await;
        assert!(events.contains("s:keydown"), "{events}");
        assert!(!prevented(&context, &tab).await.contains("s:keydown"));
    }
}

/// The keys that open a focused select's menu, out of sight like a press's
/// (Space, and the arrows on a Mac, Return elsewhere), answer it too; on
/// every platform the arrows do, and other keys open nothing.
#[tokio::test]
async fn an_arrow_on_a_focused_select_answers_its_menu() {
    let (_chromium, context, tab) = open().await;
    click(&context, &tab, [100.0, 35.0]).await;
    let (opening, other): (&[&str], &str) = if cfg!(target_os = "macos") {
        (&["ArrowDown", "ArrowUp", "Alt+ArrowDown", "Space"], "Enter")
    } else {
        (
            &["ArrowDown", "ArrowUp", "Alt+ArrowDown", "Enter", "Space"],
            "Tab",
        )
    };
    for &key in opening {
        let pressed = DriveInput::Key(key.parse().unwrap());
        let driven = context.drive_popups(&tab, &pressed).await.unwrap();
        assert!(
            matches!(
                driven,
                Driven::Popup(Popup::Select {
                    selected: Some(2),
                    ..
                })
            ),
            "{key}: {driven:?}"
        );
    }
    let other = DriveInput::Key(other.parse().unwrap());
    let driven = context.drive_popups(&tab, &other).await.unwrap();
    assert_eq!(driven, Driven::Done);
    let snapshot = context.snapshot(&tab).await.unwrap().text;
    assert!(!snapshot.contains("[expanded=true]"), "{snapshot}");
}

#[tokio::test]
async fn popups_in_frames_are_the_windows_to_show() {
    let (_chromium, context, _) = open().await;
    frame_popups::popups_in_frames_are_the_windows_to_show(&context).await;
}

#[tokio::test]
async fn a_busy_frame_is_not_left_armed() {
    let (_chromium, context, _) = open().await;
    frame_popups::a_busy_frame_is_not_left_armed(&context).await;
}

#[tokio::test]
async fn a_menu_pressed_in_a_busy_frame_opens_later() {
    let (_chromium, context, _) = open().await;
    frame_popups::a_menu_pressed_in_a_busy_frame_opens_later(&context).await;
}
