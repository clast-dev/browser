//! A test sign-in read from one context and written into another (#619): it
//! asks the site for nothing, and what the browser refuses leaves nothing.

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use clast_browser_engine::{Context, Cookie, Engine, SameSite, SignInState, StorageItems, TabId};
use clast_browser_engine_chromium::{Chromium, LaunchOptions, default_cache_dir, ensure_chrome};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

async fn launch() -> Chromium {
    let exe = tokio::task::spawn_blocking(|| ensure_chrome(&default_cache_dir()))
        .await
        .unwrap()
        .unwrap();
    let opts = LaunchOptions {
        no_sandbox: std::env::var_os("CLAST_BROWSER_NO_SANDBOX").is_some_and(|v| v == "1"),
        // As the service runs it: a new page then waits for the popup scan.
        adopt_popups: true,
        ..LaunchOptions::default()
    };
    Chromium::launch(&exe, &opts).await.unwrap()
}

/// Serves `page` everywhere; answers its origin and how often it was asked.
async fn serve(page: &'static str) -> (String, Arc<AtomicUsize>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let origin = format!("http://{}", listener.local_addr().unwrap());
    let asked = Arc::new(AtomicUsize::new(0));
    let count = asked.clone();
    tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            count.fetch_add(1, Ordering::Relaxed);
            let _ = stream.read(&mut [0; 4096]).await;
            let answer = format!(
                "HTTP/1.1 200 OK\r\ncontent-type: text/html\r\ncontent-length: {}\r\n\
                 connection: close\r\n\r\n{page}",
                page.len()
            );
            let _ = stream.write_all(answer.as_bytes()).await;
        }
    });
    (origin, asked)
}

fn cookie(name: &str, expires: Option<i64>) -> Cookie {
    Cookie {
        name: name.into(),
        value: format!("{name} value"),
        domain: "127.0.0.1".into(),
        path: "/app".into(),
        expires,
        secure: false,
        http_only: true,
        same_site: Some(SameSite::Strict),
    }
}

/// Keys that `Storage` itself has, an empty value and text JSON escapes.
fn items() -> StorageItems {
    [
        ("getItem", "a"),
        ("length", "b"),
        ("empty", ""),
        ("json", "{\"t\":\"\u{2028}</script>\u{1f511}\n\"}"),
    ]
    .map(|(k, v)| (k.to_owned(), v.to_owned()))
    .to_vec()
}

fn is_empty(state: &SignInState) -> bool {
    state.cookies.is_empty()
        && state
            .local_storage
            .iter()
            .all(|(_, items)| items.is_empty())
}

fn sorted(mut state: SignInState) -> SignInState {
    state.cookies.sort_by(|a, b| a.name.cmp(&b.name));
    for (_, items) in &mut state.local_storage {
        items.sort();
    }
    state
}

#[tokio::test]
async fn a_sign_in_moves_to_another_context_without_asking_the_site() {
    let chromium = launch().await;
    let (origin, asked) = serve("<title>x</title>").await;
    let state = SignInState {
        // A year away: Chromium caps an expiry at 400 days.
        cookies: vec![cookie("kept", Some(in_a_year())), cookie("session", None)],
        local_storage: vec![(origin.clone(), items())],
    };
    let first = chromium.create_context().await.unwrap();
    first.restore_sign_in(&state).await.unwrap().unwrap();

    let elsewhere = "http://localhost:1".to_owned();
    let origins = [origin.clone(), elsewhere.clone()];
    let saved = first.save_sign_in(&origins).await.unwrap();
    // Another site has none of it, and its page needs no server.
    let mut both = state.clone();
    both.local_storage.push((elsewhere.clone(), Vec::new()));
    assert!(sorted(saved.clone()) == sorted(both), "{saved:?}");
    let other = first.save_sign_in(&[elsewhere]).await.unwrap();
    assert!(is_empty(&other), "{other:?}");

    let second = chromium.create_context().await.unwrap();
    second.restore_sign_in(&saved).await.unwrap().unwrap();
    let again = second.save_sign_in(&[origin]).await.unwrap();
    assert!(sorted(again) == sorted(state));
    assert!(second.list_tabs().await.unwrap().is_empty());
    assert_eq!(asked.load(Ordering::Relaxed), 0);
}

/// Wherever the caller left it.
#[tokio::test]
async fn a_cancelled_save_does_not_ask_the_site() {
    let chromium = launch().await;
    let (origin, asked) = serve("<title>x</title>").await;
    let context = chromium.create_context().await.unwrap();
    for ms in 0..60 {
        let save = context.save_sign_in(std::slice::from_ref(&origin));
        let _ = tokio::time::timeout(Duration::from_millis(ms), save).await;
    }
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert_eq!(asked.load(Ordering::Relaxed), 0);
}

fn in_a_year() -> i64 {
    let now = std::time::UNIX_EPOCH.elapsed().unwrap().as_secs() as i64;
    now + 365 * 24 * 60 * 60
}

#[tokio::test]
async fn a_refused_part_leaves_nothing_of_the_sign_in() {
    let chromium = launch().await;
    let (origin, _) = serve("<title>x</title>").await;
    let (second_origin, _) = serve("<title>y</title>").await;
    let good = SignInState {
        cookies: vec![cookie("sid", None)],
        local_storage: vec![(origin.clone(), items())],
    };
    // The prefix asks for a secure cookie of the whole host.
    let mut bad_cookie = good.clone();
    bad_cookie.cookies.push(cookie("__Host-sid", None));
    // One origin gets about 5 MiB.
    let mut too_much = good.clone();
    let large = vec![("a".to_owned(), "x".repeat(6 << 20))];
    too_much.local_storage.push((second_origin.clone(), large));

    let context = chromium.create_context().await.unwrap();
    let origins = [origin.clone(), second_origin];
    for (state, part) in [(bad_cookie, "1 of its cookies"), (too_much, "localStorage")] {
        let why = context.restore_sign_in(&state).await.unwrap().unwrap_err();
        assert!(why.contains(part) && !why.contains("sid"), "{why}");
        let left = context.save_sign_in(&origins).await.unwrap();
        assert!(is_empty(&left), "{left:?}");
    }
    // It is as good as new.
    context.restore_sign_in(&good).await.unwrap().unwrap();
}

#[tokio::test]
async fn a_context_in_use_is_refused_and_stays_as_it_was() {
    let chromium = launch().await;
    let page = "<script>localStorage.setItem('mine', 'own value')</script>";
    let (origin, _) = serve(page).await;
    let state = SignInState {
        cookies: vec![cookie("sid", None)],
        local_storage: vec![(origin.clone(), items())],
    };
    let context = chromium.create_context().await.unwrap();
    let refused = |state: SignInState| {
        let context = &context;
        async move { context.restore_sign_in(&state).await.unwrap().unwrap_err() }
    };
    let tab: TabId = context.open_tab(Some(&origin)).await.unwrap();
    assert!(refused(state.clone()).await.contains("had a tab"));
    context.close_tab(&tab).await.unwrap();
    assert!(refused(state.clone()).await.contains("had a tab"));
    let own = context
        .save_sign_in(std::slice::from_ref(&origin))
        .await
        .unwrap();
    assert!(own.cookies.is_empty());
    let mine = vec![("mine".to_owned(), "own value".to_owned())];
    assert!(own.local_storage == [(origin.clone(), mine)]);

    let context = chromium.create_context().await.unwrap();
    context.copy_cookies(&[cookie("own", None)]).await.unwrap();
    let refused = context.restore_sign_in(&state).await.unwrap();
    assert!(refused.unwrap_err().contains("cookies"));
}

/// Else the page would show the account of one sign-in with the stored data
/// of another.
#[tokio::test]
async fn cookies_alone_are_refused_where_their_origin_has_storage() {
    let chromium = launch().await;
    let (origin, _) = serve("").await;
    let source = chromium.create_context().await.unwrap();
    source.copy_cookies(&[cookie("sid", None)]).await.unwrap();
    let saved = source.save_sign_in(std::slice::from_ref(&origin)).await;

    let context = chromium.create_context().await.unwrap();
    let stored = SignInState {
        cookies: vec![],
        local_storage: vec![(origin, items())],
    };
    context.restore_sign_in(&stored).await.unwrap().unwrap();
    let refused = context.restore_sign_in(&saved.unwrap()).await.unwrap();
    assert!(refused.unwrap_err().contains("localStorage"));
}

#[tokio::test]
async fn storage_that_cannot_be_copied_exactly_is_not_saved() {
    let chromium = launch().await;
    let page = "<script>localStorage.setItem('k', '\\ud83d')</script>";
    let (origin, _) = serve(page).await;
    let context = chromium.create_context().await.unwrap();
    context.open_tab(Some(&origin)).await.unwrap();
    let e = context.save_sign_in(&[origin]).await.unwrap_err();
    assert!(e.to_string().contains("not valid Unicode"), "{e}");
}
