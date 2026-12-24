//! #627: only what changed since an earlier snapshot, from real Chromium by
//! the public SDK.

use clast_browser_sdk::{
    Client, Compared, ErrorCode, SNAPSHOT_START, Snapshot, SnapshotScope, Tab, WholeReason,
};

use crate::scripts::Service;

fn page() -> String {
    crate::file_url::file_url(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/tests/chromium/snapshot-since.html"
    ))
}

/// `old` with the hunks of `changes` applied, each number and removed line
/// checked against it.
fn apply(old: &str, changes: &str) -> String {
    let old: Vec<&str> = old.lines().collect();
    let (mut out, mut at) = (Vec::new(), 0);
    let mut lines = changes.lines().peekable();
    while let Some(line) = lines.next() {
        let ranges = line.strip_prefix("@@ -").expect(line);
        let (ranges, _) = ranges.split_once(" @@").unwrap();
        let (was, is) = ranges.split_once(" +").unwrap();
        let [(from, gone), (to, come)] = [was, is].map(|range| {
            let (start, count) = range.split_once(',').unwrap();
            let count: usize = count.parse().unwrap();
            (start.parse::<usize>().unwrap() - count.min(1), count)
        });
        out.extend(&old[at..from]);
        assert_eq!(out.len(), to, "{line}");
        for removed in &old[from..from + gone] {
            assert_eq!(lines.next().unwrap().strip_prefix('-'), Some(*removed));
        }
        for _ in 0..come {
            out.push(lines.next().unwrap().strip_prefix('+').unwrap());
        }
        at = from + gone;
    }
    out.extend(&old[at..]);
    out.into_iter().map(|line| format!("{line}\n")).collect()
}

/// The ref of the line that contains `name`.
fn ref_of(text: &str, name: &str) -> String {
    let line = text.lines().find(|l| l.contains(name));
    let line = line.unwrap_or_else(|| panic!("no {name} in {text}"));
    let (_, tail) = line.split_once("[ref=").unwrap();
    tail.split_once(']').unwrap().0.to_owned()
}

async fn since(client: &mut Client, tab: &Tab, scope: &SnapshotScope, id: &str) -> Snapshot {
    let scope = SnapshotScope {
        since: Some(id.to_owned()),
        ..scope.clone()
    };
    client.snapshot_scoped(tab, scope).await.unwrap()
}

fn whole(snapshot: &Snapshot) -> Option<WholeReason> {
    match snapshot.compared {
        Some(Compared::Whole { reason }) => Some(reason),
        _ => None,
    }
}

#[tokio::test]
async fn the_changes_turn_the_baseline_into_the_page() {
    let mut service = Service::start().await;
    let client = &mut service.client;
    let tab = client.open_tab(Some(&page())).await.unwrap();
    let interactive = SnapshotScope {
        interactive: true,
        ..Default::default()
    };
    for scope in [SnapshotScope::default(), interactive] {
        client.reload(&tab).await.unwrap();
        let first = since(client, &tab, &scope, SNAPSHOT_START).await;
        assert_eq!(first.compared, None);
        let first_id = first.baseline.unwrap();
        let first = first.content.text;

        let same = since(client, &tab, &scope, &first_id).await;
        assert_eq!(
            (&*same.content.text, &same.baseline),
            ("", &Some(first_id.clone()))
        );

        let dropped = ref_of(&first, "Cancel 5\"");
        let swapped = ref_of(&first, "Cancel 150\"");
        for button in ["Add\"", "Drop\"", "Lock\"", "Swap\""] {
            client.click(&tab, &ref_of(&first, button)).await.unwrap();
        }
        let changes = since(client, &tab, &scope, &first_id).await;
        let text = &changes.content.text;
        // The disabled button, and the same text on another element.
        assert!(text.contains("\"Send\" [disabled]"), "{text}");
        let again = text.lines().filter(|l| l.contains("\"Cancel 150\""));
        assert_eq!(again.count(), 2, "{text}");
        for gone in [&dropped, &swapped] {
            assert!(text.contains(&format!("[ref={gone}]")), "{text}");
            let refused = client.click(&tab, gone).await.unwrap_err();
            // Detached, or gone already.
            let code = refused.code().unwrap();
            assert!(
                matches!(code, ErrorCode::NotInteractable | ErrorCode::StaleRef),
                "{refused}"
            );
        }
        let fresh = client.snapshot_scoped(&tab, scope.clone()).await.unwrap();
        let fresh = fresh.content.text;
        assert_eq!(apply(&first, text), fresh, "{text}");
        assert!(
            text.len() * 20 < fresh.len(),
            "{} of {} bytes: {text}",
            text.len(),
            fresh.len()
        );
        assert!(!fresh.contains(&format!("[ref={dropped}]")));
        assert!(!fresh.contains(&format!("[ref={swapped}]")));

        // The next changes start where these ended.
        let id = changes.baseline.unwrap();
        let after = client.snapshot(&tab).await.unwrap().content.text;
        assert!(!after.contains("Cancelled new"), "no refused click counts");
        client
            .click(&tab, &ref_of(text, "Cancel new\""))
            .await
            .unwrap();
        let after = client.snapshot(&tab).await.unwrap().content.text;
        assert!(after.contains("\"Cancelled new\""), "{after}");
        let next = since(client, &tab, &scope, &id).await;
        let now = client.snapshot_scoped(&tab, scope.clone()).await.unwrap();
        assert_eq!(apply(&fresh, &next.content.text), now.content.text);
        // The first baseline is still there for a client that lost a reply.
        let replay = since(client, &tab, &scope, &first_id).await;
        assert_eq!(apply(&first, &replay.content.text), now.content.text);
    }
}

#[tokio::test]
async fn a_baseline_serves_one_page_scope_tab_and_client() {
    let mut service = Service::start().await;
    let (mut other, mut app) = (service.another_client().await, service.app().await);
    let client = &mut service.client;
    let all = SnapshotScope::default();
    let tab = client.open_tab(Some(&page())).await.unwrap();
    let id = since(client, &tab, &all, SNAPSHOT_START)
        .await
        .baseline
        .unwrap();

    let limited = SnapshotScope {
        max_items: Some(20),
        ..Default::default()
    };
    for start in [SNAPSHOT_START, &id] {
        let cut = since(client, &tab, &limited, start).await;
        assert_eq!(
            (whole(&cut), &cut.baseline),
            (Some(WholeReason::Truncated), &None)
        );
        assert_eq!(cut.content.text.lines().count(), 20);
    }
    let controls = SnapshotScope {
        interactive: true,
        ..Default::default()
    };
    let filtered = since(client, &tab, &controls, &id).await;
    assert_eq!(whole(&filtered), Some(WholeReason::OtherScope));

    let second = client.open_tab(Some(&page())).await.unwrap();
    let elsewhere = since(client, &second, &all, &id).await;
    assert_eq!(whole(&elsewhere), Some(WholeReason::UnknownBaseline));
    let theirs = other.open_tab(Some(&page())).await.unwrap();
    assert_eq!(theirs, tab, "each workspace counts its own tabs");
    let stranger = since(&mut other, &theirs, &all, &id).await;
    assert_eq!(whole(&stranger), Some(WholeReason::UnknownBaseline));
    let from_app = since(&mut app, &tab, &all, &id).await;
    assert_eq!(whole(&from_app), Some(WholeReason::UnknownBaseline));

    client.reload(&tab).await.unwrap();
    let after = since(client, &tab, &all, &id).await;
    assert_eq!(whole(&after), Some(WholeReason::Navigated));
    let same = since(client, &tab, &all, &after.baseline.unwrap()).await;
    assert_eq!(same.content.text, "");

    for _ in 0..32 {
        since(client, &tab, &all, SNAPSHOT_START).await;
    }
    let expired = since(client, &tab, &all, &same.baseline.unwrap()).await;
    assert_eq!(whole(&expired), Some(WholeReason::UnknownBaseline));
    assert!(expired.content.text.contains("\"Cancel 200\""));
}

#[tokio::test]
async fn a_password_learned_since_never_shows_in_the_changes() {
    let mut service = Service::start().await;
    let client = &mut service.client;
    // The first is too short to hide inside a longer text.
    for password in ["12", "Hunter22"] {
        let rows = "<p>row</p>".repeat(30);
        let page = format!(
            "data:text/html,<p id=copy>{password}</p>\
             <button onclick=\"copy.remove()\">Go</button>\
             <input type=password aria-label=Code>{rows}"
        );
        let tab = client.open_tab(Some(&page)).await.unwrap();
        let all = SnapshotScope::default();
        let first = since(client, &tab, &all, SNAPSHOT_START).await;
        let text = &first.content.text;
        assert!(text.contains(password), "{text}");
        let field = ref_of(text, "\"Code\"");
        client.fill(&tab, &field, password).await.unwrap();
        client.click(&tab, &ref_of(text, "\"Go\"")).await.unwrap();
        let after = since(client, &tab, &all, &first.baseline.unwrap()).await;
        assert_eq!(whole(&after), Some(WholeReason::Password));
        let text = after.content.text.to_lowercase();
        assert!(!text.contains(&password.to_lowercase()), "{text}");
        let same = since(client, &tab, &all, &after.baseline.unwrap()).await;
        assert_eq!(same.content.text, "");
    }
}
