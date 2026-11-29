//! Popups in a driven tab (#15): Chromium draws a `<select>`'s menu and a
//! color picker in no frame, so a press on one answers the popup for the
//! shell to show and the person's pick is set through the page; a date
//! picker stays closed and the field takes typed digits.

use clast_browser_engine::{
    Context, DriveInput, Driven, Engine, EngineError, Popup, PopupOption, TabId,
};
use clast_browser_engine_chromium::{
    Chromium, ChromiumContext, LaunchOptions, default_cache_dir, ensure_chrome,
};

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
    let url = format!(
        "file://{}",
        std::fs::canonicalize(fixture).unwrap().display()
    );
    let tab = context.open_tab(Some(&url)).await.unwrap();
    (chromium, context, tab)
}

/// The fixture's event log, without its `log:` prefix.
async fn log(context: &ChromiumContext, tab: &TabId) -> String {
    let text = context.snapshot(tab).await.unwrap().text;
    let line = text.lines().find(|l| l.contains("\"log:")).unwrap();
    line.split_once("log:")
        .unwrap()
        .1
        .trim_end_matches('"')
        .trim()
        .to_owned()
}

/// A press and a release at `at`: what each answered.
async fn click(context: &ChromiumContext, tab: &TabId, at: [f64; 2]) -> (Driven, Driven) {
    let (down, up) = (
        DriveInput::Down { at, count: 1 },
        DriveInput::Up { at, count: 1 },
    );
    let down = context.drive(tab, &down).await.unwrap();
    (down, context.drive(tab, &up).await.unwrap())
}

fn option(label: &str, value: &str, disabled: bool, group: Option<&str>) -> PopupOption {
    PopupOption {
        label: label.into(),
        value: value.into(),
        disabled,
        group: group.map(Into::into),
    }
}

#[tokio::test]
async fn a_press_on_a_select_answers_its_menu_and_a_choice_reaches_the_page() {
    let (_chromium, context, tab) = open().await;
    let (down, up) = click(&context, &tab, [100.0, 35.0]).await;
    let Driven::Popup(Popup::Select {
        bounds,
        options,
        selected,
    }) = down
    else {
        panic!("a press on the select answers its menu, not {down:?}");
    };
    assert_eq!(up, Driven::Done, "the release opens nothing more");
    assert_eq!(
        options,
        [
            option("Pick one", "", false, None),
            option("Apple", "apple", false, None),
            option("Lemon", "lemon", false, Some("Citrus")),
            option("Lime", "lime", true, Some("Citrus")),
            option("Quince", "quince", true, Some("Gone")),
        ]
    );
    assert_eq!(selected, Some(1));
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

    // A disabled option is refused; a press opens the menu again.
    for disabled in [3, 4] {
        let refused = context.drive(&tab, &DriveInput::Choose(disabled)).await;
        assert!(
            matches!(refused, Err(EngineError::NotInteractable(..))),
            "{refused:?}"
        );
        let (down, _) = click(&context, &tab, [100.0, 35.0]).await;
        assert!(matches!(down, Driven::Popup(_)), "{down:?}");
    }
    let chose = context.drive(&tab, &DriveInput::Choose(2)).await.unwrap();
    assert_eq!(chose, Driven::Done);
    let events = log(&context, &tab).await;
    assert!(
        events.ends_with("s:input=lemon s:change=lemon"),
        "a pick is a person's change: {events}"
    );
    // A menu chooses once.
    let again = context.drive(&tab, &DriveInput::Choose(1)).await;
    assert!(
        matches!(again, Err(EngineError::NotInteractable(..))),
        "{again:?}"
    );
}

#[tokio::test]
async fn choosing_the_shown_option_changes_nothing() {
    let (_chromium, context, tab) = open().await;
    click(&context, &tab, [100.0, 35.0]).await;
    context.drive(&tab, &DriveInput::Choose(1)).await.unwrap();
    let events = log(&context, &tab).await;
    assert!(
        !events.contains("input") && !events.contains("change"),
        "{events}"
    );
}

#[tokio::test]
async fn a_select_the_page_handles_and_a_listbox_open_no_popup() {
    let (_chromium, context, tab) = open().await;
    let custom = click(&context, &tab, [100.0, 85.0]).await;
    assert_eq!(
        custom,
        (Driven::Done, Driven::Done),
        "the page's own dropdown"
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
}

#[tokio::test]
async fn digits_typed_into_a_date_field_set_its_value_with_its_picker_closed() {
    let (_chromium, context, tab) = open().await;
    // The picker button at the field's right end opens nothing.
    assert_eq!(
        click(&context, &tab, [205.0, 215.0]).await,
        (Driven::Done, Driven::Done)
    );
    // The first part of the date, then digits as a person types them. Day
    // and month first, in either order: 01 01 is the same date.
    click(&context, &tab, [30.0, 215.0]).await;
    for text in ["0", "1", "0", "1", "2", "0", "2", "6"] {
        let typed = DriveInput::Text(text.into());
        assert_eq!(context.drive(&tab, &typed).await.unwrap(), Driven::Done);
    }
    let events = log(&context, &tab).await;
    assert!(
        events.contains("d:input=2026-01-01") && events.ends_with("d:change=2026-01-01"),
        "{events}"
    );
}

#[tokio::test]
async fn text_still_goes_in_whole_outside_a_date_field() {
    let (_chromium, context, tab) = open().await;
    click(&context, &tab, [100.0, 35.0]).await;
    // A select is no date field: the text is inserted as before, and a
    // select takes no inserted text.
    let typed = DriveInput::Text("Lem".into());
    assert_eq!(context.drive(&tab, &typed).await.unwrap(), Driven::Done);
    assert!(!log(&context, &tab).await.contains("s:input"));
}

#[tokio::test]
async fn a_click_on_a_color_input_answers_its_picker_and_colors_set_it() {
    let (_chromium, context, tab) = open().await;
    let (down, up) = click(&context, &tab, [50.0, 265.0]).await;
    assert_eq!(down, Driven::Done, "the picker opens on the click");
    let Driven::Popup(Popup::Color { bounds, value }) = up else {
        panic!("the click answers the color picker, not {up:?}");
    };
    assert_eq!(value, "#000000");
    assert_eq!([bounds.x, bounds.y, bounds.width], [20.0, 250.0, 60.0]);
    for color in ["#00ff00", "#00ff00", "#336699"] {
        let set = DriveInput::Color(color.into());
        assert_eq!(context.drive(&tab, &set).await.unwrap(), Driven::Done);
    }
    let events = log(&context, &tab).await;
    assert!(
        events.ends_with("c:input=#00ff00 c:change=#00ff00 c:input=#336699 c:change=#336699"),
        "a repeated color changes nothing: {events}"
    );
    // The next press closes the picker.
    click(&context, &tab, [500.0, 500.0]).await;
    let late = context
        .drive(&tab, &DriveInput::Color("#ffffff".into()))
        .await;
    assert!(
        matches!(late, Err(EngineError::NotInteractable(..))),
        "{late:?}"
    );
}

/// On a Mac the arrows open a focused select's menu, out of sight like a
/// press's: they answer it too, and other keys open nothing.
#[tokio::test]
async fn an_arrow_on_a_focused_select_answers_its_menu() {
    let (_chromium, context, tab) = open().await;
    click(&context, &tab, [100.0, 35.0]).await;
    for key in ["ArrowDown", "ArrowUp", "Alt+ArrowDown"] {
        let pressed = DriveInput::Key(key.parse().unwrap());
        let driven = context.drive(&tab, &pressed).await.unwrap();
        assert!(
            matches!(
                driven,
                Driven::Popup(Popup::Select {
                    selected: Some(1),
                    ..
                })
            ),
            "{key}: {driven:?}"
        );
    }
    let enter = DriveInput::Key("Enter".parse().unwrap());
    assert_eq!(context.drive(&tab, &enter).await.unwrap(), Driven::Done);
    let snapshot = context.snapshot(&tab).await.unwrap().text;
    assert!(!snapshot.contains("[expanded=true]"), "{snapshot}");
}
