//! What a person composes, with an input method or a dead key, goes into the
//! text field that has the focus, and nowhere without one (#1089).

use std::time::Duration;

use clast_browser_engine::{
    Context, DriveInput, Driven, Engine, EngineError, PageScriptValue, TabId,
};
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
let at = id => document.getElementById(id);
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
  else if (what === 'selected') { at('area').value = 'kept'; at('area').focus(); at('area').select(); }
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
    open_with(LaunchOptions {
        isolate_sites,
        ..LaunchOptions::default()
    })
    .await
}

async fn open_with(opts: LaunchOptions) -> (Chromium, ChromiumContext, TabId) {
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
        ..opts
    };
    let chromium = Chromium::launch(&exe, &opts).await.unwrap();
    let context = chromium.create_context().await.unwrap();
    let url = format!("http://127.0.0.1:{port}/");
    let tab = context.open_tab(Some(&url)).await.unwrap();
    (chromium, context, tab)
}

/// Focuses `what` in the page or a frame of it, and tells what is where.
async fn ask(context: &ChromiumContext, tab: &TabId, place: &str, what: &str) -> Value {
    run(
        context,
        tab,
        &format!("ask({}, {})", json!(place), json!(what)),
    )
    .await
}

async fn run(context: &ChromiumContext, tab: &TabId, source: &str) -> Value {
    let within = Duration::from_secs(10);
    match context.run_page_script(tab, source, within).await {
        Ok((_, PageScriptValue::Returned(value))) => value,
        Ok((_, PageScriptValue::Undefined)) => Value::Null,
        other => panic!("{source}: {other:?}"),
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

/// #1180: the page moved the focus or was replaced, which ends a composition.
/// A hand back must not delete what is selected by then.
#[tokio::test]
async fn a_hand_back_keeps_text_selected_after_the_composition_ended() {
    let (_chromium, context, tab) = open(false).await;
    for place in ["page", "same", "other"] {
        ask(&context, &tab, place, "text").await;
        drive(&context, &tab, compose("ni")).await;
        ask(&context, &tab, place, "selected").await;
        drive(&context, &tab, compose("")).await;
        let state = ask(&context, &tab, place, "").await;
        assert_eq!(state["area"], "kept", "{place}: {state}");
        assert_eq!(state["text"], "ni", "{place}: {state}");
    }
    ask(&context, &tab, "page", "text").await;
    drive(&context, &tab, compose("ni")).await;
    let url = run(&context, &tab, "location.href").await;
    context
        .navigate(&tab, &format!("{}?next", url.as_str().unwrap()))
        .await
        .unwrap();
    ask(&context, &tab, "page", "selected").await;
    drive(&context, &tab, compose("")).await;
    let state = ask(&context, &tab, "page", "").await;
    assert_eq!(state["area"], "kept", "{state}");
}

/// #1180: an alert opens just before the composition or its cancel is sent,
/// while it is on its way or right after. Chromium applies what it got once the
/// alert closes.
#[tokio::test]
async fn an_alert_beside_a_composition_leaves_none_and_deletes_nothing() {
    let (_chromium, context, tab) = open(false).await;
    let field = "at('text').value = 'kept', at('text').focus(), at('text').setSelectionRange(4, 4)";
    for (opens_after, before) in (0..8).flat_map(|ms| [(ms, None), (ms, Some("ni"))]) {
        run(&context, &tab, field).await;
        if let Some(text) = before {
            drive(&context, &tab, compose(text)).await;
        }
        let alert = format!("setTimeout(() => alert('later'), {opens_after})");
        // At once, it can open before the script is done.
        let within = Duration::from_secs(10);
        match context.run_page_script(&tab, &alert, within).await {
            Ok(_) | Err(EngineError::DialogOpen(_) | EngineError::DialogOpened(_)) => {}
            Err(error) => panic!("{error:?}"),
        }
        // The second is the hand back.
        for text in [if before.is_some() { "nih" } else { "ni" }, ""] {
            match context.drive(&tab, &compose(text)).await {
                Ok(_) | Err(EngineError::DialogOpen(_) | EngineError::DialogOpened(_)) => {}
                Err(error) => panic!("{error:?}"),
            }
        }
        let answered = async {
            while let Err(error) = context.answer_dialog(&tab, true, None).await {
                assert!(matches!(error, EngineError::NoDialog(_)), "{error:?}");
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        };
        tokio::time::timeout(within, answered).await.unwrap();
        // What waited for the alert comes before the next input.
        let end = DriveInput::Key("End".parse().unwrap());
        drive(&context, &tab, end).await;
        let state = ask(&context, &tab, "page", "").await;
        assert_eq!(
            state["text"], "kept",
            "{opens_after} ms, {before:?}: {state}"
        );
        ask(&context, &tab, "page", "selected").await;
        drive(&context, &tab, compose("")).await;
        // None counts as open: a cancel would have moved the caret.
        let selected = "[at('area').value, at('area').selectionStart, at('area').selectionEnd]";
        let selected = run(&context, &tab, selected).await;
        assert_eq!(
            selected,
            json!(["kept", 0, 4]),
            "{opens_after} ms, {before:?}"
        );
    }
}

/// #1180: Chromium answers too late, but the composition is in the field.
#[tokio::test]
async fn a_hand_back_cancels_a_composition_that_was_answered_too_late() {
    let (_chromium, context, tab) = open_with(LaunchOptions {
        call_timeout: Duration::from_secs(3),
        ..LaunchOptions::default()
    })
    .await;
    ask(&context, &tab, "page", "text").await;
    let busy = "void addEventListener('compositionstart', () => { \
                for (const end = Date.now() + 4000; Date.now() < end;); }, { once: true })";
    run(&context, &tab, busy).await;
    let late = context.drive(&tab, &compose("ni")).await;
    assert!(matches!(late, Err(EngineError::Timeout(_))), "{late:?}");
    let state = ask(&context, &tab, "page", "").await;
    assert_eq!(state["text"], "ni", "{state}");
    drive(&context, &tab, compose("")).await;
    let state = ask(&context, &tab, "page", "").await;
    assert_eq!(state["text"], "", "{state}");
}

/// #1180: a paste handler puts another document in the place of its frame's,
/// with the focus in a field.
#[tokio::test]
async fn a_paste_does_not_reach_a_document_that_came_after_it() {
    let (_chromium, context, tab) = open(false).await;
    ask(&context, &tab, "same", "text").await;
    let swaps = "void at('same').contentWindow.addEventListener('paste', () => { \
                 at('same').remove(); \
                 const next = document.body.appendChild(document.createElement('iframe')); \
                 next.id = 'same'; next.contentDocument.body.innerHTML = '<input>'; \
                 next.contentDocument.querySelector('input').focus(); })";
    run(&context, &tab, swaps).await;
    let field = "at('same').contentDocument.querySelector('input').value";
    let paste = DriveInput::Paste("pasted".into());
    let pasted = context.drive(&tab, &paste).await;
    assert!(matches!(pasted, Err(EngineError::Engine(_))), "{pasted:?}");
    assert_eq!(run(&context, &tab, field).await, "");
    // The document that is there now takes the next one.
    drive(&context, &tab, paste).await;
    assert_eq!(run(&context, &tab, field).await, "pasted");
}

/// #1224: a page hears of no paste into a frame of another origin, also not
/// one in a closed shadow root, where its scripts find only the host.
async fn a_page_hears_of_its_own_pastes_only(isolate_sites: bool) {
    let (_chromium, context, tab) = open(isolate_sites).await;
    let built = run(
        &context,
        &tab,
        "globalThis.heard = [];
         globalThis.listen = of => of.addEventListener('paste',
             e => heard.push(e.clipboardData.getData('text/plain')), true);
         listen(window);
         const loads = [];
         const add = (id, frame, root) => {
             frame.id = frame.title = id;
             frame.draggable = true;
             loads.push(new Promise(done => frame.onload = done));
             frame[frame.tagName === 'IFRAME' ? 'src' : 'data'] = at('other').src;
             inside[id] = root.appendChild(frame);
         };
         for (const mode of ['open', 'closed']) for (const tag of ['iframe', 'object']) {
             const host = document.body.appendChild(document.createElement('div'));
             add(`${mode}-${tag}`, document.createElement(tag), host.attachShadow({ mode }));
         }
         // An editable element's children count as editable too.
         const rich = document.body.appendChild(document.createElement('div'));
         rich.contentEditable = true;
         add('rich-object', document.createElement('object'), rich);
         const editor = document.body.appendChild(document.createElement('div'));
         editor.contentEditable = true;
         add('editor-iframe', document.createElement('iframe'), editor.attachShadow({ mode: 'closed' }));
         // In a closed shadow root below frames of the page's own origin.
         for (const depth of [1, 9]) {
             let doc = document;
             for (let i = 0; i < depth; i++) {
                 doc = doc.body.appendChild(doc.createElement('iframe')).contentDocument;
                 listen(doc.defaultView);
             }
             const host = doc.body.appendChild(doc.createElement('div'));
             add(`below-${depth}`, doc.createElement('iframe'), host.attachShadow({ mode: 'closed' }));
         }
         at('other').title = 'other';
         at('other').draggable = true;
         at = id => inside[id] ?? document.getElementById(id);
         Promise.all(loads).then(() => loads.length)",
    )
    .await;
    assert_eq!(built, 8);
    let heard = "heard.splice(0).join()";
    let places = [
        "other",
        "open-iframe",
        "open-object",
        "closed-iframe",
        "closed-object",
        "rich-object",
        "editor-iframe",
        "below-1",
        "below-9",
    ];
    for place in places {
        ask(&context, &tab, place, "text").await;
        // The page hears of the focus of an isolated frame a moment later.
        let focused = format!(
            "new Promise(done => {{ const frame = at('{place}'); const look = () =>
                 frame.getRootNode().activeElement === frame ? done() : setTimeout(look, 5);
             look(); }})"
        );
        run(&context, &tab, &focused).await;
        drive(&context, &tab, DriveInput::Paste("a".into())).await;
        context.paste(&tab, None, "b").await.unwrap();
        let state = ask(&context, &tab, place, "").await;
        assert_eq!(state["text"], "ab", "{place}: {state}");
        assert_eq!(run(&context, &tab, heard).await, "", "{place}");
    }
    for field in ["text", "open", "closed"] {
        ask(&context, &tab, "page", field).await;
        context.paste(&tab, None, "own").await.unwrap();
        let state = ask(&context, &tab, "page", "").await;
        assert_eq!(state[field], "own", "{field}: {state}");
        assert_eq!(run(&context, &tab, heard).await, "own", "{field}");
    }
    // A busy page is slow to tell where the focus is.
    let busy = "new Promise(done => { globalThis.busy = setInterval(() => { done();
                    for (const end = Date.now() + 100; Date.now() < end;); }, 1) })";
    ask(&context, &tab, "below-1", "area").await;
    run(&context, &tab, busy).await;
    context.paste(&tab, None, "late").await.unwrap();
    run(&context, &tab, "clearInterval(busy)").await;
    let state = ask(&context, &tab, "below-1", "").await;
    assert_eq!(state["area"], "late", "{state}");
    assert_eq!(run(&context, &tab, heard).await, "", "busy");
    // A frame of the page's own origin hears of its paste all the same.
    let own = "void listen(at('same').contentWindow)";
    run(&context, &tab, own).await;
    ask(&context, &tab, "same", "area").await;
    run(&context, &tab, busy).await;
    context.paste(&tab, None, "late").await.unwrap();
    run(&context, &tab, "clearInterval(busy)").await;
    assert_eq!(run(&context, &tab, heard).await, "late", "busy");
    // A ref to the frame itself is for what the frame shows. One in a closed
    // shadow root has none.
    let text = context.snapshot(&tab).await.unwrap().text;
    for place in &places[..3] {
        let line = text.lines().find(|l| l.contains(&format!("\"{place}\"")));
        let frame = line.and_then(|l| l.split_once("[ref=")?.1.split_once(']'));
        let (frame, _) = frame.unwrap_or_else(|| panic!("{place}: {text}"));
        context.paste(&tab, Some(frame), "ref").await.unwrap();
        assert_eq!(run(&context, &tab, heard).await, "", "{place} by ref");
    }
}

/// #1239: what has the focus hears of a paste, and nobody around it, wherever
/// a script of the page would have to look for it.
#[tokio::test]
async fn a_paste_is_heard_where_the_focus_is() {
    let (_chromium, context, tab) = open(false).await;
    let built = run(
        &context,
        &tab,
        "globalThis.heard = [];
         globalThis.fields = {};
         const listen = (name, of) => of.addEventListener('paste',
             e => heard.push(name + ':' + e.clipboardData.getData('text/plain')));
         const field = (name, root) => {
             fields[name] = root.appendChild(root.ownerDocument.createElement('input'));
             listen(name, fields[name]);
         };
         const host = doc => doc.body.appendChild(doc.createElement('div'));
         const closed = doc => host(doc).attachShadow({ mode: 'closed' });
         const frame = (tag, root) => {
             const frame = root.ownerDocument.createElement(tag);
             if (tag !== 'iframe') frame.data = 'about:blank';
             return root.appendChild(frame).contentDocument;
         };
         listen('page', window);
         field('closed', closed(document));
         field('closed twice', closed(document)
             .appendChild(document.createElement('div')).attachShadow({ mode: 'closed' }));
         for (const tag of ['iframe', 'object']) {
             const inner = frame(tag, closed(document));
             field(tag, inner.body);
             field(tag + ' closed', closed(inner));
         }
         let doc = document;
         for (let i = 0; i < 12; i++) doc = frame('iframe', doc.body);
         field('deep', doc.body);
         // Neither takes text: a host with the focus itself, and a button.
         fields.host = host(document);
         fields.host.tabIndex = 0;
         fields.host.attachShadow({ mode: 'closed' }).innerHTML = '<input>';
         listen('host', fields.host);
         fields.editor = closed(document).appendChild(document.createElement('div'));
         fields.editor.contentEditable = true;
         listen('editor', fields.editor);
         fields['editor host'] = host(document);
         fields['editor host'].contentEditable = true;
         fields['editor host'].attachShadow({ mode: 'closed' }).innerHTML = '<slot></slot>';
         listen('editor host', fields['editor host']);
         fields.button = closed(document).appendChild(document.createElement('button'));
         listen('button', fields.button);",
    )
    .await;
    assert_eq!(built, Value::Null);
    let cases = [
        ("closed", "closed:x,page:x", true),
        ("closed twice", "closed twice:x,page:x", true),
        ("iframe", "iframe:x", true),
        ("iframe closed", "iframe closed:x", true),
        ("object", "object:x", true),
        ("object closed", "object closed:x", true),
        ("deep", "deep:x", true),
        ("host", "host:x,page:x", false),
        ("button", "button:x,page:x", false),
        ("editor", "editor:x,page:x", true),
        ("editor host", "editor host:x,page:x", true),
    ];
    for (name, expected, takes) in cases {
        run(&context, &tab, &format!("fields['{name}'].focus()")).await;
        drive(&context, &tab, DriveInput::Paste("x".into())).await;
        let heard = run(&context, &tab, "heard.splice(0).join()").await;
        assert_eq!(heard, expected, "{name}");
        if takes {
            let text = run(
                &context,
                &tab,
                &format!("fields['{name}'].value ?? fields['{name}'].textContent"),
            )
            .await;
            assert_eq!(text, "x", "{name}");
        }
    }
}

/// #1239: a page that moves the focus all the time hears of no paste while
/// the focus is in a frame of another origin.
#[tokio::test]
async fn a_moving_focus_shows_the_page_no_paste_into_a_foreign_frame() {
    let (_chromium, context, tab) = open(false).await;
    let moves = "new Promise(loaded => {
         const frame = document.createElement('iframe');
         frame.src = at('other').src;
         document.body.appendChild(document.createElement('div'))
             .attachShadow({ mode: 'closed' }).append(frame);
         const inner = document.body.appendChild(document.createElement('div'))
             .attachShadow({ mode: 'closed' }).appendChild(document.createElement('div'))
             .attachShadow({ mode: 'closed' }).appendChild(document.createElement('input'));
         globalThis.heard = { own: 0, foreign: 0 };
         let foreign = false;
         let turn = 0;
         addEventListener('paste', () => heard[foreign ? 'foreign' : 'own']++);
         const { port1, port2 } = new MessageChannel();
         port1.onmessage = () => {
             foreign = !foreign;
             (foreign ? frame : ++turn % 2 ? inner : at('button')).focus();
             port2.postMessage(0);
         };
         frame.onload = () => { port2.postMessage(0); loaded(true); };
     })";
    assert_eq!(run(&context, &tab, moves).await, true);
    for _ in 0..200 {
        // One that finds the focus gone fails.
        let _ = context.paste(&tab, None, "x").await;
    }
    let heard = run(&context, &tab, "heard").await;
    assert_eq!(heard["foreign"], 0, "{heard}");
    assert_ne!(heard["own"], 0, "no paste was sent: {heard}");
}

#[tokio::test]
async fn a_page_hears_of_no_paste_into_a_frame_of_another_origin() {
    a_page_hears_of_its_own_pastes_only(false).await;
}

#[tokio::test]
async fn a_page_hears_of_no_paste_into_an_isolated_frame() {
    a_page_hears_of_its_own_pastes_only(true).await;
}

#[tokio::test]
async fn composed_text_lands_only_in_the_focus() {
    text_lands_only_in_the_focus(false).await;
}

#[tokio::test]
async fn composed_text_lands_only_in_the_focus_of_an_isolated_frame() {
    text_lands_only_in_the_focus(true).await;
}
