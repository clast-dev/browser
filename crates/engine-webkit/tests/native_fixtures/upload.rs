//! File uploads: the Chromium engine's semantics (service acceptance test
//! `upload_sends_file_contents_in_chunks_to_a_file_input`).

use std::time::{Duration, Instant};

use clast_browser_engine::{Context, Engine, EngineError, TabId, UploadFile};
use clast_browser_engine_webkit::{UploadMeta, WebKitContext, WebKitEngine};

use super::{fixture_url, ref_of};

/// A file input that opens an alert from a timer, and lists what it got.
const ALERTING: &str = "data:text/html,%3Cinput%20type=file%20aria-label=Doc%20\
    onchange=%22o.textContent='got%20'+this.files.length%22%3E\
    %3Cbutton%20onclick=%22alert('mid')%22%3EWarn%3C/button%3E%3Cp%20id=o%3E%3C/p%3E";

/// A `change` handler that leaves the page.
const LEAVING: &str = "data:text/html,%3Cinput%20type=file%20aria-label=Doc%20\
    onchange=%22location.reload()%22%3E";

fn file(name: &str, mime: &str, bytes: Vec<u8>) -> UploadFile {
    UploadFile {
        name: name.into(),
        mime: mime.into(),
        bytes: bytes.into(),
    }
}

fn named(snapshot: &str, needle: &str) -> String {
    let line = snapshot.lines().find(|line| line.contains(needle));
    ref_of(line.unwrap_or_else(|| panic!("no {needle}: {snapshot}"))).to_owned()
}

/// The page reads its files back asynchronously.
async fn wait_for(context: &WebKitContext, tab: &TabId, want: &str) {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let page = context.snapshot(tab).await.unwrap().text;
        if page.contains(want) {
            return;
        }
        assert!(Instant::now() < deadline, "no {want}: {page}");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

pub(super) async fn exercise_upload(engine: &WebKitEngine) {
    let context = engine.create_context().await.unwrap();
    sets_files_with_their_names_and_types(&context).await;
    an_interrupted_upload_sets_nothing(&context).await;
    a_commit_that_navigates_is_done(&context).await;
}

async fn sets_files_with_their_names_and_types(context: &WebKitContext) {
    let url = fixture_url("controls.html");
    let tab = context.open_tab(Some(&url)).await.unwrap();
    let snap = context.snapshot(&tab).await.unwrap().text;
    let (doc, docs) = (named(&snap, "\"Doc\""), named(&snap, "\"Docs\""));

    let bytes: Vec<u8> = (0..5_000_000u32).map(|i| (i % 251) as u8).collect();
    let sum = bytes
        .iter()
        .fold(0u64, |s, &b| (s + u64::from(b)) % 1_000_000_007);
    let big = file("big \"1\".bin", "application/octet-stream", bytes);
    context.upload(&tab, &doc, &[big]).await.unwrap();
    // As the snapshot quotes it.
    let want = format!("5000000:application/octet-stream:{sum}");
    wait_for(context, &tab, &want).await;

    let two = [
        file("a.txt", "text/plain", b"a".to_vec()),
        file("empty", "", Vec::new()),
    ];
    context.upload(&tab, &docs, &two).await.unwrap();
    wait_for(context, &tab, "docs a.txt:1:text/plain:97,empty:0::0").await;

    // A snapshot gives a disabled input no ref; a selector finds it.
    let off = context.locate(&tab, "input[type=file][disabled]").await;
    let off = off.unwrap().unwrap().r#ref;
    for (r, files) in [
        (&doc, &two[..]),
        (&off, &two[..1]),
        (&off, &two[1..]),
        (&named(&snap, "textbox \"Note\""), &two[..1]),
    ] {
        let refused = context.upload(&tab, r, files).await;
        assert!(
            matches!(refused, Err(EngineError::NotInteractable(..))),
            "{r}: {refused:?}"
        );
    }
    assert!(matches!(
        context.upload(&tab, "e999999", &two[..1]).await,
        Err(EngineError::UnknownRef(_))
    ));
    let unchanged = context.snapshot(&tab).await.unwrap().text;
    assert_eq!(unchanged.matches("a.txt").count(), 1, "{unchanged}");
    context
        .navigate(&tab, &fixture_url("other.html"))
        .await
        .unwrap();
    let stale = context.upload(&tab, &doc, &two[..1]).await;
    assert!(matches!(stale, Err(EngineError::StaleRef(_))), "{stale:?}");
    context.close_tab(&tab).await.unwrap();
    println!("upload sets_files_with_their_names_and_types passed");
}

/// Missing chunks, ones of a document the tab left, or ones freed behind a dialog, never become a file.
async fn an_interrupted_upload_sets_nothing(context: &WebKitContext) {
    let tab = context.open_tab(Some(ALERTING)).await.unwrap();
    let snap = context.snapshot(&tab).await.unwrap().text;
    let (doc, warn) = (named(&snap, "\"Doc\""), named(&snap, "\"Warn\""));
    let meta = |size| {
        vec![UploadMeta {
            name: "a".into(),
            mime: String::new(),
            size,
        }]
    };
    let chunk = |upload| context.upload_chunk(&tab, &doc, upload, (1, 0), "YWJj".into());

    chunk(1).await.unwrap();
    let partial = context.upload_commit(&tab, &doc, 1, meta(6)).await;
    assert!(
        matches!(partial, Err(EngineError::Engine(_))),
        "{partial:?}"
    );

    chunk(2).await.unwrap();
    let opened = context.click(&tab, &warn).await;
    assert!(
        matches!(opened, Err(EngineError::DialogOpened(_))),
        "{opened:?}"
    );
    let blocked = chunk(2).await;
    assert!(
        matches!(blocked, Err(EngineError::DialogOpen(_))),
        "{blocked:?}"
    );
    context.upload_discard(&tab, 2);
    context.answer_dialog(&tab, true, None).await.unwrap();
    let freed = context.upload_commit(&tab, &doc, 2, meta(3)).await;
    assert!(matches!(freed, Err(EngineError::Engine(_))), "{freed:?}");
    let page = context.snapshot(&tab).await.unwrap().text;
    assert!(!page.contains("got"), "{page}");

    // Back in the document, which WebKit may have kept with its globals.
    chunk(4).await.unwrap();
    context
        .navigate(&tab, &fixture_url("other.html"))
        .await
        .unwrap();
    context.back(&tab).await.unwrap();
    let snap = context.snapshot(&tab).await.unwrap().text;
    let doc = named(&snap, "\"Doc\"");
    let left = context.upload_commit(&tab, &doc, 4, meta(3)).await;
    assert!(matches!(left, Err(EngineError::Engine(_))), "{left:?}");

    // The same chunk, left alone, is the whole file.
    let chunk = |upload| context.upload_chunk(&tab, &doc, upload, (1, 0), "YWJj".into());
    chunk(3).await.unwrap();
    context.upload_commit(&tab, &doc, 3, meta(3)).await.unwrap();
    wait_for(context, &tab, "got 1").await;
    context.close_tab(&tab).await.unwrap();
    println!("upload an_interrupted_upload_sets_nothing passed");
}

async fn a_commit_that_navigates_is_done(context: &WebKitContext) {
    let tab = context.open_tab(Some(LEAVING)).await.unwrap();
    let snap = context.snapshot(&tab).await.unwrap().text;
    let doc = named(&snap, "\"Doc\"");
    let one = [file("a", "", b"a".to_vec())];
    context.upload(&tab, &doc, &one).await.unwrap();
    context.close_tab(&tab).await.unwrap();
    println!("upload a_commit_that_navigates_is_done passed");
}
