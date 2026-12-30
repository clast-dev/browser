//! What a person composes, with an input method or a dead key, goes into the
//! text field that has the focus, and nowhere without one (#1089).

use std::time::Duration;

use clast_browser_engine::{Context, DriveInput, Driven, Engine, PageScriptValue, TabId};
use clast_browser_engine_chromium::{
    Chromium, ChromiumContext, LaunchOptions, default_cache_dir, ensure_chrome,
};
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

/// Every place text can go to, and some that take none. `ask` focuses one, in
/// the page or in one of its frames, or tells what each holds.
const PAGE: &str = r#"<!doctype html><meta charset=utf-8><style>iframe{height:60px}</style>
<input id=text><textarea id=area></textarea><div id=rich contenteditable></div>
<canvas id=context tabindex=0 width=9 height=9></canvas>
<input id=readonly readonly><input id=date type=date><input id=check type=checkbox>
<button id=button>Go</button><div id=open></div><div id=closed></div><script>
const at = id => document.getElementById(id);
const inside = {};
for (const mode of ['open', 'closed']) {
  const root = at(mode).attachShadow({ mode });
  root.innerHTML = '<input><button>Go</button>';
  inside[mode] = root.querySelector('input');
  inside[mode + '-button'] = root.querySelector('button');
}
const drawn = at('context').editContext = new EditContext();
let keys = '';
addEventListener('keydown', e => keys += e.key);
const here = what => {
  if (what === 'nothing') document.activeElement.blur();
  else if (what === 'design') {
    document.activeElement.blur();
    focus();
    document.designMode = 'on';
    getSelection().collapse(document.body, 0);
  }
  else if (what) (inside[what] ?? at(what)).focus();
  return {
    text: at('text').value, area: at('area').value, rich: at('rich').textContent,
    context: drawn.text, readonly: at('readonly').value, date: at('date').value,
    checked: at('check').checked, open: inside.open.value, closed: inside.closed.value, keys,
    design: document.designMode === 'on' ? document.body.innerHTML.slice(0, 300) : '',
  };
};
onmessage = ({ data, ports }) => ports[0].postMessage(here(data));
const ask = (where, what) => where === 'page' ? here(what) : new Promise(answer => {
  const { port1, port2 } = new MessageChannel();
  port1.onmessage = ({ data }) => answer(data);
  at(where).contentWindow.postMessage(what, '*', [port2]);
});
if (location.pathname === '/') for (const [id, host] of [['same', location.hostname], ['other', 'localhost']]) {
  const frame = document.createElement('iframe');
  frame.id = id;
  frame.src = `http://${host}:${location.port}/frame`;
  document.body.append(frame);
}
</script>"#;

async fn open(isolate_sites: bool) -> (Chromium, ChromiumContext, TabId) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            tokio::spawn(async move {
                let _ = stream.read(&mut [0; 4096]).await;
                let reply = format!(
                    "HTTP/1.1 200 OK\r\ncontent-type: text/html\r\n\
                     content-length: {}\r\nconnection: close\r\n\r\n{PAGE}",
                    PAGE.len()
                );
                let _ = stream.write_all(reply.as_bytes()).await;
            });
        }
    });
    let exe = tokio::task::spawn_blocking(|| ensure_chrome(&default_cache_dir()))
        .await
        .unwrap()
        .unwrap();
    let opts = LaunchOptions {
        no_sandbox: std::env::var_os("CLAST_BROWSER_NO_SANDBOX").is_some_and(|v| v == "1"),
        isolate_sites,
        ..LaunchOptions::default()
    };
    let chromium = Chromium::launch(&exe, &opts).await.unwrap();
    let context = chromium.create_context().await.unwrap();
    let url = format!("http://127.0.0.1:{port}/");
    let tab = context.open_tab(Some(&url)).await.unwrap();
    (chromium, context, tab)
}

/// Focuses `what` in the page or a frame of it, and tells what is where.
async fn ask(context: &ChromiumContext, tab: &TabId, place: &str, what: &str) -> Value {
    let source = format!("ask({}, {})", json!(place), json!(what));
    let within = Duration::from_secs(10);
    match context.run_page_script(tab, &source, within).await.unwrap() {
        (_, PageScriptValue::Returned(state)) => state,
        other => panic!("{place} {what}: {other:?}"),
    }
}

fn compose(text: &str) -> DriveInput {
    DriveInput::Compose {
        text: text.into(),
        selection: None,
    }
}

async fn drive(context: &ChromiumContext, tab: &TabId, input: DriveInput) {
    let driven = context.drive(tab, &input).await.unwrap();
    assert_eq!(driven, Driven::Done, "{input:?}");
}

/// Composes `text` from `began` on.
async fn write(context: &ChromiumContext, tab: &TabId, began: &str, text: &str) {
    drive(context, tab, compose(began)).await;
    drive(context, tab, DriveInput::Text(text.into())).await;
}

async fn text_lands_only_in_the_focus(isolate_sites: bool) {
    let (_chromium, context, tab) = open(isolate_sites).await;
    for place in ["page", "same", "other"] {
        for field in ["text", "area", "rich", "context", "open", "closed"] {
            ask(&context, &tab, place, field).await;
            write(&context, &tab, "´", "é").await;
            write(&context, &tab, "ni", "你好").await;
            drive(&context, &tab, DriveInput::Paste("!".into())).await;
            let state = ask(&context, &tab, place, "").await;
            assert_eq!(state[field], "é你好!", "{place} {field}: {state}");
        }
        for other in [
            "button",
            "check",
            "readonly",
            "date",
            "nothing",
            "open-button",
            "closed-button",
        ] {
            let before = ask(&context, &tab, place, "text").await;
            ask(&context, &tab, place, other).await;
            drive(&context, &tab, compose("ni")).await;
            drive(&context, &tab, compose("")).await;
            write(&context, &tab, "ni", "你好").await;
            drive(&context, &tab, DriveInput::Paste("pasted".into())).await;
            context.paste(&tab, None, "pasted").await.unwrap();
            // Would press a button and turn a checkbox. A date field takes it as
            // the key that opens its calendar.
            if other != "date" {
                drive(&context, &tab, DriveInput::Text(" ".into())).await;
            }
            let mut after = ask(&context, &tab, place, "").await;
            if other == "date" {
                // It takes text as keys, and no letters.
                after["keys"] = before["keys"].clone();
            }
            assert_eq!(after, before, "{place} {other}");
            // One character is a key press, which changes no field either.
            write(&context, &tab, "´", "é").await;
            let after = ask(&context, &tab, place, "").await;
            assert_eq!(after["text"], before["text"], "{place} {other}");
            let keys = after["keys"].as_str().unwrap();
            assert!(keys.ends_with('é'), "{place} {other}: {keys}");
        }
    }
    // Last, as the page itself is the text then.
    for place in ["other", "same", "page"] {
        ask(&context, &tab, place, "design").await;
        write(&context, &tab, "ni", "你好").await;
        let state = ask(&context, &tab, place, "").await;
        let shown = state["design"].as_str().unwrap();
        assert!(shown.starts_with("你好<input"), "{place}: {shown}");
    }
}

/// A composition ended when its field lost the focus: a hand back has none to
/// cancel, which would delete what is selected in the next field.
#[tokio::test]
async fn a_paste_on_a_button_leaves_no_composition_to_cancel() {
    let (_chromium, context, tab) = open(false).await;
    ask(&context, &tab, "page", "area").await;
    drive(&context, &tab, DriveInput::Text("kept".into())).await;
    ask(&context, &tab, "page", "text").await;
    drive(&context, &tab, compose("ni")).await;
    ask(&context, &tab, "page", "button").await;
    drive(&context, &tab, DriveInput::Paste("pasted".into())).await;
    ask(&context, &tab, "page", "area").await;
    let all = DriveInput::Key("Mod+A".parse().unwrap());
    drive(&context, &tab, all).await;
    drive(&context, &tab, compose("")).await;
    let state = ask(&context, &tab, "page", "").await;
    assert_eq!(state["area"], "kept", "{state}");
    assert_eq!(state["text"], "ni", "{state}");
}

#[tokio::test]
async fn composed_text_lands_only_in_the_focus() {
    text_lands_only_in_the_focus(false).await;
}

#[tokio::test]
async fn composed_text_lands_only_in_the_focus_of_an_isolated_frame() {
    text_lands_only_in_the_focus(true).await;
}
