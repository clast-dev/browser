//! What a page copies of a password (#649): the app hides it, as the service
//! does on Chromium, and tells the service only that something changed.

use std::sync::Arc;
use std::time::{Duration, Instant};

use clast_browser_engine::{
    AnchorMatch, Context, Engine, InspectOptions, InspectTarget, ShownText, TabEventKind, TabId,
};
use clast_browser_engine_webkit::{Mouse, WebKitContext, WebKitEngine};

use super::{fixture_url, ref_of};

const PASSWORD: &str = "Hunter22";

pub(super) async fn a_page_that_copies_a_password_shows_it_nowhere(engine: &WebKitEngine) {
    let context = Arc::new(engine.create_context().await.unwrap());
    a_password_that_nobody_typed_is_known(&context).await;
    let url = fixture_url("passwords.html");
    let tab = context.open_tab(Some(&url)).await.unwrap();
    let before = context.snapshot(&tab).await.unwrap();
    assert!(before.text.contains("Old Hunter22-key"), "{}", before.text);
    let named = |name: &str| {
        let line = before.text.lines().find(|l| l.contains(name)).unwrap();
        ref_of(line).to_owned()
    };
    // Nobody has touched the field that came filled with this.
    let untouched = context.describe(&tab, &named("Untouched")).await.unwrap();
    assert_eq!(untouched.test_id.as_deref(), Some("[secret]"));

    // A script fills a field, and no snapshot has shown it since.
    let later = named("Later");
    context.click(&tab, &later).await.unwrap();
    let described = context.describe(&tab, &later).await.unwrap();
    assert_eq!(described.test_id.as_deref(), Some("[secret]"));

    let code = named("textbox \"Code\"");
    context.fill(&tab, &code, PASSWORD).await.unwrap();

    // With the field there, then without it.
    let mut held = vec![before.held.unwrap().token];
    for button in ["button \"Copy\"", "button \"Leave\""] {
        context.click(&tab, &named(button)).await.unwrap();
        let shown = context.snapshot(&tab).await.unwrap();
        for text in [
            "button \"Use [secret]\"",
            "\"Plain [secret]\"",
            "\"Old [secret]-key\"",
            // Cut off inside the password.
            "x[secret]\"",
        ] {
            assert!(shown.text.contains(text), "{text}: {}", shown.text);
        }
        assert!(!shown.text.contains("Hunt"), "{}", shown.text);
        assert_eq!(shown.url, format!("{url}#{PASSWORD}"));
        let told = shown.held.unwrap();
        assert_eq!(told.url, format!("{url}#[secret]"));
        held.push(told.token);
    }
    assert_ne!(held[0], held[1]);
    assert_eq!(held[1], held[2]);

    a_reply_about_the_tab_hides_it(&context, &tab, &url).await;

    let copied = named("button \"Copied\"");
    let part = context.snapshot_root(&tab, &copied).await.unwrap();
    let whole = format!("- button \"Use [secret]\" [ref={copied}]\n  - text \"Copied\"\n");
    assert_eq!(part.text, whole);
    let described = context.describe(&tab, &copied).await.unwrap();
    assert_eq!(described.label.as_deref(), Some("[secret]"));
    assert_eq!(described.test_id.as_deref(), Some("[secret]"));

    let spaced = context.describe(&tab, &named("button \"Spaced\"")).await;
    assert_eq!(spaced.unwrap().label.as_deref(), Some("[secret]"));

    let split = context.describe(&tab, &named("button \"Split\"")).await;
    assert_eq!(split.unwrap().text.as_deref(), Some("[secret]"));

    let revealed = context.snapshot_with_revealed_passwords(&tab, None).await;
    let revealed = revealed.unwrap();
    assert!(revealed.text.contains("Use Hunter22"), "{}", revealed.text);
    assert_eq!(revealed.shown_url(), format!("{url}#{PASSWORD}"));

    an_anchor_hides_it_and_still_finds_its_element(&context, &tab).await;

    // The tab's next page shows what the last one's field held.
    context
        .navigate(&tab, &format!("{url}?again"))
        .await
        .unwrap();
    let next = context.snapshot(&tab).await.unwrap().text;
    assert!(next.contains("\"Old [secret]-key\""), "{next}");
    // Another tab does not.
    let other = context.open_tab(Some(&url)).await.unwrap();
    let other = context.snapshot(&other).await.unwrap().text;
    assert!(other.contains("Old Hunter22-key"), "{other}");

    // One that came filled, in an open shadow root (#651).
    let line = next.lines().find(|l| l.contains("button \"Reveal\""));
    context.click(&tab, ref_of(line.unwrap())).await.unwrap();
    let shown = context.snapshot(&tab).await.unwrap().text;
    assert!(shown.contains("\"Typed [secret]\""), "{shown}");
    assert!(!shown.contains("Shadow33"), "{shown}");
    println!("a_page_that_copies_a_password_shows_it_nowhere passed");
}

/// #673, #810: no call reads the page or acts on it.
async fn a_password_that_nobody_typed_is_known(context: &WebKitContext) {
    let url = fixture_url("passwords-untouched.html");
    let tab = context.open_tab(Some(&url)).await.unwrap();
    let texts = ["Parsed55", "Added555", "Shown666", "Focus777"]
        .map(|p| ShownText::Title(format!("Hello {p}")));
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let shown = context.hidden_by_app(&tab, &texts).await.unwrap().unwrap();
        if shown.iter().all(|text| text == "Hello [secret]") {
            break;
        }
        assert!(Instant::now() < deadline, "{shown:?}");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    context.close_tab(&tab).await.unwrap();
}

/// #919: what the service asks the app before it shows it, and an element that
/// is read once no field holds the password any more.
async fn a_reply_about_the_tab_hides_it(context: &WebKitContext, tab: &TabId, url: &str) {
    let texts = [
        ShownText::Address(format!("{url}#{PASSWORD}")),
        ShownText::Title(format!("Hello {PASSWORD}")),
        ShownText::Error(format!("cannot open {url}#{PASSWORD}")),
    ];
    let shown = context.hidden_by_app(tab, &texts).await.unwrap().unwrap();
    let hidden = [
        format!("{url}#[secret]"),
        "Hello [secret]".into(),
        format!("cannot open {url}#[secret]"),
    ];
    assert_eq!(shown, hidden);

    let copied = InspectTarget::Selector("#copied".into());
    let options = InspectOptions::default();
    let found = context.inspect(tab, &copied, &options).await.unwrap();
    let found = found.unwrap();
    assert!(!found.candidates.is_empty());
    let found = found.to_json();
    assert!(found.contains("Use [secret]"), "{found}");
    assert!(!found.contains("Hunt"), "{found}");
}

async fn an_anchor_hides_it_and_still_finds_its_element(context: &WebKitContext, tab: &TabId) {
    let copied = context.snapshot(tab).await.unwrap().text;
    let line = copied.lines().find(|l| l.contains("Use [secret]")).unwrap();
    let target = ref_of(line).to_owned();
    context.pick_start(tab).await.unwrap();
    let anchor = click_picked(context, tab, &target).await;
    assert!(!anchor.contains("Hunt"), "{anchor}");
    assert!(anchor.contains("[secret]"), "{anchor}");
    let found = context.lookup_anchor(tab, &anchor).await.unwrap();
    assert!(
        matches!(&found, AnchorMatch::Found { r#ref } if *r#ref == target),
        "{found:?}"
    );
    let found = context.find_anchor(tab, &anchor).await.unwrap();
    assert_eq!(found.as_ref(), Some(&target));
    let started = context.pick_start_with_revealed_passwords(tab);
    started.await.unwrap();
    let anchor = click_picked(context, tab, &target).await;
    assert!(anchor.contains("Use Hunter22"), "{anchor}");
}

/// Clicks `target` under the picker. Answers the anchor of the pick.
async fn click_picked(context: &WebKitContext, tab: &TabId, target: &str) -> String {
    let mut events = context.events().unwrap();
    let placed = context.place(tab, target, vec![[0.5, 0.5]], false, true, true);
    let at = placed.await.unwrap().points[0];
    context.mouse(tab, Mouse::Down(at)).await.unwrap();
    context.mouse(tab, Mouse::Up(at)).await.unwrap();
    loop {
        if let TabEventKind::Picked { anchor, .. } = events.recv().await.unwrap().kind {
            break anchor.unwrap();
        }
    }
}
