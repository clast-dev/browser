//! #616: a snapshot shows what a page's frames hold, and a ref in a frame
//! acts on that frame's document only. Each check runs with the pinned
//! build's own process model and with a renderer for every site.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use clast_browser_engine::{
    Context, DriveInput, Driven, Engine, EngineError, InspectOptions, InspectTarget,
    InspectedPlace, PointFrame, Pointer, TabId,
};
use clast_browser_engine_chromium::{
    Chromium, ChromiumContext, LaunchOptions, default_cache_dir, ensure_chrome,
};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

/// Requests the server got for `/sent`: which form, and its field.
type Sent = Arc<Mutex<Vec<String>>>;

/// The same form in every document, with the same labels. `name` tells whose
/// it is.
fn form(name: &str, more: &str) -> String {
    format!(
        "<!doctype html><title>{name}</title><body style='margin:0;height:1500px'>\
         <p style='margin:0;height:300px'>{name}</p>\
         <form><label>Name <input id=field></label> <button>Send</button></form>\
         <b role=none draggable=true>Drag {name}</b>\
         <output></output><script>\
         const say = (text) => document.querySelector('output').textContent += text + ' ';\
         document.forms[0].onsubmit = (e) => {{ e.preventDefault(); say('sent');\
             fetch('/sent?{name}=' + field.value) }};\
         for (const type of ['mousedown', 'keydown', 'input'])\
             addEventListener(type, (e) => e.isTrusted && say(type), true);\
         addEventListener('keyup', (e) => e.key === 'b' && say('keyup'), true);\
         </script>{more}"
    )
}

/// Puts a frame and a field in the document or in a shadow root, and moves
/// the focus from the page's own field to one of them.
const DIVE: &str = "<div id=host></div><script>
    const [tree, target, on] = location.search.slice(1).split('-');
    const root = tree === 'document' ? host : host.attachShadow({ mode: tree });
    root.innerHTML = '<iframe title=Below src=/below></iframe><input aria-label=Beside>';
    field.addEventListener(on, (event) => {
        if (event.key && event.key !== 'Control') return;
        const inner = root.firstChild.contentDocument;
        (target === 'below' ? inner.querySelector('input') : root.lastChild).focus();
    });
</script>";

/// `localhost` and `127.0.0.1` are different sites.
async fn serve() -> (u16, Sent) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let sent = Sent::default();
    let log = sent.clone();
    tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            let log = log.clone();
            tokio::spawn(async move {
                let mut request = [0; 4096];
                let read = stream.read(&mut request).await.unwrap_or(0);
                let request = String::from_utf8_lossy(&request[..read]).into_owned();
                let frame = |title: &str, src: &str| {
                    format!(
                        "<div style='height:900px'></div><iframe title='{title}' src='{src}' \
                         style='width:420px;height:260px;border:4px solid;padding:6px'></iframe>"
                    )
                };
                let (here, there) = (
                    format!("http://127.0.0.1:{port}"),
                    format!("http://localhost:{port}"),
                );
                let body = match request.split(' ').nth(1).unwrap_or_default() {
                    "/" => form(
                        "Top",
                        &("<script>onhashchange = () => \
                            (0, eval)(decodeURIComponent(location.hash.slice(1)))</script>"
                            .to_owned()
                            + &frame("Same", "/same")
                            + &frame("Cross", &format!("{there}/cross"))),
                    ),
                    "/same" => form("Same", ""),
                    "/cross" => form("Cross", &frame("Back", &format!("{here}/back"))),
                    "/back" => form("Back", ""),
                    "/next" => form("Next", ""),
                    "/covered" => {
                        "<body style='margin:0'><div style='position:fixed;inset:0;z-index:1' \
                         onmousedown='document.title = \"cover hit\"'></div>"
                            .to_owned()
                            + &frame("Cross", &format!("{there}/cross"))
                    }
                    "/scaled" => {
                        "<style>iframe {transform: scale(0.5); transform-origin: 0 0}</style>"
                            .to_owned()
                            + &frame("Cross", &format!("{there}/cross"))
                    }
                    "/login" => {
                        "<output>none</output><script>onmessage = (e) => \
                         document.querySelector('output').textContent = 'Typed ' + e.data</script>"
                            .to_owned()
                            + &frame("Cross", &format!("{there}/password"))
                    }
                    "/password" => "<body><label>Code <input id=code type=password></label>\
                         <button onclick=\"code.type = 'text'; echo.textContent = code.value;\
                         parent.postMessage(code.value, '*')\">Reveal</button><p id=echo></p>"
                        .to_owned(),
                    "/hung" => {
                        "<p>Around</p>".to_owned() + &frame("Hung", &format!("{there}/loop"))
                    }
                    "/loop" => "<button>Stuck</button><script>onload = () => \
                         setTimeout(() => { for (;;); }, 100)</script>"
                        .to_owned(),
                    // Busy for a while once its address gets a hash.
                    "/chooser" => format!(
                        "<body style='margin:0'><script>onhashchange = () => setTimeout(() => {{\
                         const end = Date.now() + 8000; while (Date.now() < end); }}, 300)</script>\
                         <iframe src='{there}/choice' style='border:0'></iframe>"
                    ),
                    "/choice" => "<body style='margin:0'><select style='width:200px;height:40px' \
                         onmousemove=\"ariaLabel = 'Reached'\"><option>Small<option>Large<option>Huge</select>"
                        .to_owned(),
                    "/asks" => frame("Cross", &format!("{there}/alert")),
                    "/alert" => {
                        "<button onclick=\"this.textContent = confirm('Sure?')\">Ask</button>"
                            .to_owned()
                    }
                    // Moves the focus to the page's field when told to.
                    path if path.starts_with("/thief") => {
                        let on = path.split_once('?').map_or("", |(_, on)| on);
                        format!(
                            "<body style='margin:0'><input aria-label=Name><script>\
                             const steal = () => {{\
                                 parent.document.querySelector('#field').focus();\
                                 if ('{on}' === 'gone') frameElement.remove();\
                             }};\
                             if ('{on}' === 'paste') addEventListener('paste', steal);\
                             if ('{on}' === 'focus') document.querySelector('input').onselect = steal;\
                             if (['key', 'gone'].includes('{on}'))\
                                 onkeydown = (e) => e.key === 'Control' && steal();\
                             if ('{on}' === 'cover') onmousemove = () =>\
                                 parent.document.querySelector('#cover').hidden = false;\
                             </script>"
                        )
                    }
                    path if path.starts_with("/steal") => {
                        let on = path.split_once('?').map_or("", |(_, on)| on);
                        let cover =
                            "<div id=cover hidden style='position:fixed;inset:0;z-index:1'></div>";
                        form(
                            "Top",
                            &(cover.to_owned() + &frame("Thief", &format!("/thief?{on}"))),
                        )
                    }
                    // `/dive?TREE-TARGET-EVENT` moves the focus on from its
                    // field; `/around?...` has that page in a frame.
                    path if path.starts_with("/around?") => {
                        frame("Dive", &path.replacen("around", "dive", 1))
                    }
                    path if path.starts_with("/dive?") => form("Dive", DIVE),
                    "/below" => form("Below", ""),
                    // The image names a property of the document, too.
                    "/clobbered" => "<img name=querySelectorAll src=data:,>\
                         <form draggable=true><b role=none draggable=true>Drag me</b>\
                         <input name=matches aria-label=matches>\
                         <input name=querySelectorAll aria-label=querySelectorAll>\
                         <input name=shadowRoot aria-label=shadowRoot>\
                         <input type=password aria-label=Code value=hunter2></form>"
                        .to_owned(),
                    "/inline" => "<iframe title=Inline srcdoc='<p>x</p>'></iframe>\
                         <iframe title=Sandboxed sandbox srcdoc='<p>x</p>'></iframe>"
                        .to_owned(),
                    "/many" => "<iframe srcdoc='<button>Tiny</button>'></iframe>".repeat(70),
                    path => {
                        if let Some(form) = path.strip_prefix("/sent?") {
                            log.lock().unwrap().push(form.to_owned());
                        }
                        String::new()
                    }
                };
                let response = format!(
                    "HTTP/1.1 200 OK\r\ncontent-type: text/html\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(response.as_bytes()).await;
            });
        }
    });
    (port, sent)
}

async fn launch(isolate_sites: bool) -> (Chromium, ChromiumContext) {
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
    (chromium, context)
}

/// A snapshot with what every frame holds. One leaves out a frame that does
/// not answer in time, as on a busy machine (#671).
async fn snapshot(context: &ChromiumContext, tab: &TabId) -> String {
    snapshot_when(context, tab, |text| !text.contains("[frame unread]")).await
}

async fn snapshot_when(
    context: &ChromiumContext,
    tab: &TabId,
    complete: impl Fn(&str) -> bool,
) -> String {
    let mut text = String::new();
    let read = async {
        loop {
            text = at_once(context, tab).await;
            if complete(&text) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    };
    let read = tokio::time::timeout(Duration::from_secs(20), read).await;
    assert!(read.is_ok(), "never complete:\n{text}");
    text
}

/// The snapshot as it is, also without some frames.
async fn at_once(context: &ChromiumContext, tab: &TabId) -> String {
    context.snapshot(tab).await.unwrap().text
}

/// The lines of the document titled `name`, without those of its frames.
fn document<'a>(text: &'a str, name: &str) -> Vec<&'a str> {
    let indent = |line: &str| line.len() - line.trim_start().len();
    let title = format!("- document \"{name}\"");
    let mut lines = text.lines().skip_while(|l| l.trim_start() != title);
    let top = indent(
        lines
            .next()
            .unwrap_or_else(|| panic!("no {name} in\n{text}")),
    );
    let mut frame = usize::MAX;
    lines
        .take_while(|l| indent(l) > top)
        .filter(|l| {
            if indent(l) <= frame {
                frame = usize::MAX;
            }
            let shown = frame == usize::MAX;
            if shown && l.trim_start().starts_with("- Iframe") {
                frame = indent(l);
            }
            shown
        })
        .collect()
}

/// The ref of the line in document `name` that starts with `what`.
fn reference(text: &str, name: &str, what: &str) -> String {
    document(text, name)
        .iter()
        .find(|l| l.trim_start()[2..].starts_with(what))
        .and_then(|l| l.split_once("[ref="))
        .and_then(|(_, rest)| rest.split_once(']'))
        .unwrap_or_else(|| panic!("no {what} in {name} of\n{text}"))
        .0
        .to_owned()
}

/// What the document's form page heard.
fn heard(text: &str, name: &str) -> String {
    let lines = document(text, name);
    let status = lines
        .iter()
        .position(|l| l.trim_start().starts_with("- status"))
        .unwrap_or_else(|| panic!("no status in {name} of\n{text}"));
    let next = lines.get(status + 1).map_or("", |l| l.trim());
    next.strip_prefix("- text ").unwrap_or_default().to_owned()
}

async fn until(what: &str, mut done: impl AsyncFnMut() -> bool) {
    for _ in 0..200 {
        if done().await {
            return;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    panic!("never: {what}");
}

#[tokio::test]
async fn a_ref_in_a_frame_acts_on_that_frame_alone() {
    tokio::join!(acts_alone(false), acts_alone(true));
}

async fn acts_alone(isolated: bool) {
    let (port, sent) = serve().await;
    let (_chromium, context) = launch(isolated).await;
    let page = format!("http://127.0.0.1:{port}/");
    let tab = context.open_tab(Some(&page)).await.unwrap();
    let text = snapshot(&context, &tab).await;
    for (frame, origin) in [
        ("Same", "127.0.0.1"),
        ("Cross", "localhost"),
        ("Back", "127.0.0.1"),
    ] {
        let line = format!("- Iframe \"{frame}\" [frame=http://{origin}:{port}]\n");
        assert!(text.contains(&line), "{isolated}: no {line} in\n{text}");
    }
    for (n, name) in ["Back", "Cross", "Same", "Top"].into_iter().enumerate() {
        let text = snapshot(&context, &tab).await;
        let field = reference(&text, name, "textbox \"Name\"");
        let value = format!("for {name}");
        assert_eq!(context.fill(&tab, &field, &value).await.unwrap(), value);
        let found = context
            .inspect(
                &tab,
                &InspectTarget::Ref(field.clone()),
                &InspectOptions::default(),
            )
            .await
            .unwrap()
            .unwrap();
        assert_eq!(found.tree.tag, "input");
        let own = |path| format!("http://localhost:{port}/{path}");
        let url = match name {
            "Top" => page.clone(),
            "Cross" => own("cross"),
            _ => format!("{page}{}", name.to_lowercase()),
        };
        assert_eq!(found.url, url);
        let frame = context.frame_of(&tab, &field).await.unwrap();
        assert_eq!(frame.is_some(), name != "Top", "{frame:?}");
        assert_eq!(found.place == InspectedPlace::Frame, name != "Top");
        // A selector run on the page finds the page's own field.
        assert_eq!(found.candidates.iter().any(|c| c.unique), name == "Top");
        let send = reference(&text, name, "button \"Send\"");
        context.click(&tab, &send).await.unwrap();
        let wanted = format!("{name}=for%20{name}");
        until(&wanted, async || sent.lock().unwrap().len() > n).await;
        assert_eq!(*sent.lock().unwrap().last().unwrap(), wanted);
        assert_eq!(sent.lock().unwrap().len(), n + 1);
    }
    let text = snapshot(&context, &tab).await;
    for name in ["Back", "Cross", "Same", "Top"] {
        let drag = format!("- group \"Drag {name}\" [draggable] [ref=");
        assert!(text.contains(&drag), "{isolated}: no {drag} in\n{text}");
        // Its own input, once.
        assert_eq!(
            heard(&text, name),
            "\"input mousedown sent\"",
            "{isolated}: {name}\n{text}"
        );
        assert!(
            document(&text, name)
                .iter()
                .any(|l| l.ends_with(&format!(": \"for {name}\"")))
        );
    }

    // Keys follow the ref into its frame.
    let field = reference(&text, "Cross", "textbox \"Name\"");
    context.type_text(&tab, &field, "!").await.unwrap();
    let enter = "Enter".parse().unwrap();
    context.press(&tab, Some(&field), &enter).await.unwrap();
    until("Enter sends", async || sent.lock().unwrap().len() > 4).await;
    assert_eq!(*sent.lock().unwrap().last().unwrap(), "Cross=for%20Cross!");

    // A part of the snapshot, and what frames do not take yet.
    let part = context.snapshot_root(&tab, &field).await.unwrap().text;
    let top = format!("- textbox \"Name\" [in frame=http://localhost:{port}] [ref={field}]");
    assert!(part.starts_with(&top), "{part}");
    let hover = context
        .pointer(
            &tab,
            &field,
            &Pointer::Hover([1.0, 1.0]),
            PointFrame::default(),
        )
        .await;
    assert!(
        matches!(hover, Err(EngineError::NotInteractable(..))),
        "{hover:?}"
    );
}

#[tokio::test]
async fn a_click_reaches_the_visible_target_or_nothing() {
    tokio::join!(clicks(false), clicks(true));
}

async fn clicks(isolated: bool) {
    let (port, sent) = serve().await;
    let (_chromium, context) = launch(isolated).await;
    let open = async |path: &str| {
        let url = format!("http://127.0.0.1:{port}{path}");
        context.open_tab(Some(&url)).await.unwrap()
    };
    // Both start scrolled away from the target, each on its own.
    let tab = open("/").await;
    for (n, name) in ["Cross", "Top", "Back", "Same", "Cross"]
        .into_iter()
        .enumerate()
    {
        let text = snapshot(&context, &tab).await;
        let send = reference(&text, name, "button \"Send\"");
        context.click(&tab, &send).await.unwrap();
        until("the form is sent", async || sent.lock().unwrap().len() > n).await;
        assert_eq!(*sent.lock().unwrap().last().unwrap(), format!("{name}="));
    }

    let tab = open("/scaled").await;
    let text = snapshot(&context, &tab).await;
    let send = reference(&text, "Back", "button \"Send\"");
    context.click(&tab, &send).await.unwrap();
    until("the scaled form is sent", async || {
        sent.lock().unwrap().len() > 5
    })
    .await;
    assert_eq!(*sent.lock().unwrap().last().unwrap(), "Back=");

    let tab = open("/covered").await;
    let text = snapshot(&context, &tab).await;
    for name in ["Cross", "Back"] {
        let send = reference(&text, name, "button \"Send\"");
        let clicked = context.click(&tab, &send).await;
        assert!(
            matches!(clicked, Err(EngineError::NotInteractable(..))),
            "{clicked:?}"
        );
    }
    assert_ne!(context.tab_info(&tab).await.unwrap().title, "cover hit");
    assert_eq!(heard(&snapshot(&context, &tab).await, "Cross"), "");
    assert_eq!(sent.lock().unwrap().len(), 6);
}

#[tokio::test]
async fn refs_of_a_replaced_or_removed_frame_are_stale() {
    tokio::join!(goes_stale(false), goes_stale(true));
}

async fn goes_stale(isolated: bool) {
    let (port, sent) = serve().await;
    let (_chromium, context) = launch(isolated).await;
    let (here, there) = (
        format!("http://127.0.0.1:{port}"),
        format!("http://localhost:{port}"),
    );
    // The next document has the same elements in the same order, on the
    // frame's site or on another one.
    for (name, change) in [
        ("Cross", format!("src = '{there}/next'")),
        ("Cross", format!("src = '{here}/next'")),
        ("Same", format!("src = '{here}/next'")),
        ("Same", format!("src = '{there}/next'")),
        ("Cross", "remove()".to_owned()),
        ("Same", "remove()".to_owned()),
    ] {
        let tab = context.open_tab(Some(&format!("{here}/"))).await.unwrap();
        let text = snapshot(&context, &tab).await;
        let old = |what: &str| reference(&text, name, what);
        let (field, send) = (old("textbox \"Name\""), old("button \"Send\""));
        let top = reference(&text, "Top", "textbox \"Name\"");
        let script = format!("document.querySelector('iframe[title={name}]').{change}");
        let run = format!("{here}/#{}", script.replace(' ', "%20"));
        context.navigate(&tab, &run).await.unwrap();
        let gone = format!("- document \"{name}\"");
        let replaced = change.starts_with("src");
        until(&format!("{isolated} {name} {change}"), async || {
            let text = snapshot(&context, &tab).await;
            !text.contains(&gone) && text.contains("\"Next\"") == replaced
        })
        .await;

        let enter = "Enter".parse().unwrap();
        for (call, refused) in [
            ("click", context.click(&tab, &send).await),
            ("fill", context.fill(&tab, &field, "x").await.map(drop)),
            ("type", context.type_text(&tab, &field, "x").await),
            ("press", context.press(&tab, Some(&field), &enter).await),
            ("paste", context.paste(&tab, Some(&field), "x").await),
        ] {
            assert!(
                matches!(refused, Err(EngineError::StaleBeforeInput(_))),
                "{isolated} {name} {change} {call}: {refused:?}"
            );
        }
        for read in [
            context.is_visible(&tab, &field).await.map(drop),
            context.snapshot_root(&tab, &field).await.map(drop),
        ] {
            assert!(matches!(read, Err(EngineError::StaleRef(_))), "{read:?}");
        }
        let text = snapshot(&context, &tab).await;
        assert_eq!(
            heard(&text, "Top"),
            "",
            "{isolated} {name} {change}\n{text}"
        );
        if replaced {
            assert_eq!(
                heard(&text, "Next"),
                "",
                "{isolated} {name} {change}\n{text}"
            );
        }
        // The page's own refs outlive its frame's.
        assert_eq!(context.fill(&tab, &top, "still").await.unwrap(), "still");
        context.close_tab(&tab).await.unwrap();
    }
    assert!(sent.lock().unwrap().is_empty());
}

#[tokio::test]
async fn an_element_shows_only_while_the_frames_around_it_do() {
    tokio::join!(hides_with_its_frame(false), hides_with_its_frame(true));
}

async fn hides_with_its_frame(isolated: bool) {
    let (port, _sent) = serve().await;
    let (_chromium, context) = launch(isolated).await;
    let page = format!("http://127.0.0.1:{port}/");
    let tab = context.open_tab(Some(&page)).await.unwrap();
    let text = snapshot(&context, &tab).await;
    let field = |name| reference(&text, name, "textbox \"Name\"");
    // `Back` is in `Cross`; `Same` is beside it.
    let fields = [field("Cross"), field("Back"), field("Same")];
    let style = async |css: &str| {
        let frame = "document.querySelector('iframe[title=Cross]')";
        let run = format!("{page}#{frame}.style.cssText='{css}'").replace(' ', "%20");
        context.navigate(&tab, &run).await.unwrap();
    };
    for (css, shown) in [
        ("", true),
        ("opacity:0", false),
        ("visibility:hidden", false),
        ("height:0", false),
        ("height:0;border:0;padding:0", false),
        ("display:none", false),
        ("", true),
    ] {
        style(css).await;
        for (field, wanted) in fields.iter().zip([shown, shown, true]) {
            until(
                &format!("{isolated} {css:?} {field} {wanted}"),
                async || context.is_visible(&tab, field).await.unwrap() == wanted,
            )
            .await;
        }
        if css == "display:none" {
            // As for a hidden element of the page.
            for field in &fields[..2] {
                let part = context.snapshot_root(&tab, field).await.unwrap();
                assert_eq!(part.text, "", "{isolated} {field}");
            }
        }
    }
}

#[tokio::test]
async fn a_password_typed_in_a_frame_never_shows() {
    tokio::join!(hides_passwords(false), hides_passwords(true));
}

async fn hides_passwords(isolated: bool) {
    let secret = "frame-test-password";
    for fill in [false, true] {
        let (port, _) = serve().await;
        let (_chromium, context) = launch(isolated).await;
        let url = format!("http://127.0.0.1:{port}/login");
        let tab = context.open_tab(Some(&url)).await.unwrap();
        let text = snapshot(&context, &tab).await;
        let of = |what: &str| {
            let line = text.lines().find(|l| l.contains(what));
            let (_, rest) = line.and_then(|l| l.split_once("[ref=")).unwrap();
            rest.split_once(']').unwrap().0.to_owned()
        };
        if fill {
            assert_eq!(
                context.fill(&tab, &of("\"Code\""), secret).await.unwrap(),
                ""
            );
        } else {
            context
                .type_text(&tab, &of("\"Code\""), secret)
                .await
                .unwrap();
        }
        context.click(&tab, &of("\"Reveal\"")).await.unwrap();
        until("the page shows it", async || {
            snapshot(&context, &tab).await.contains("Typed ")
        })
        .await;
        // Revealed in the field, copied beside it and sent to the page.
        let text = snapshot(&context, &tab).await;
        assert!(!text.contains(secret), "{isolated}: {text}");
        assert_eq!(text.matches("[secret]").count(), 3, "{isolated}: {text}");
        let known = context.typed_passwords(&tab).await.unwrap();
        assert!(known.contains(&secret.to_owned()), "{isolated}: {known:?}");
    }
}

#[tokio::test]
async fn a_frame_cannot_send_its_input_to_the_page() {
    tokio::join!(keeps_input(false), keeps_input(true));
}

async fn keeps_input(isolated: bool) {
    let (port, _) = serve().await;
    let (_chromium, context) = launch(isolated).await;
    for on in ["paste", "focus", "key", "gone", "cover"] {
        let url = format!("http://127.0.0.1:{port}/steal?{on}");
        let tab = context.open_tab(Some(&url)).await.unwrap();
        let text = snapshot(&context, &tab).await;
        let framed = text.split_once("- Iframe \"Thief\"").unwrap().1;
        let field = framed.split_once("[ref=").unwrap().1;
        let field = field.split_once(']').unwrap().0;
        let chord = "Control+b".parse().unwrap();
        let refused = match on {
            "paste" => context.paste(&tab, Some(field), "secret").await,
            "focus" => context.fill(&tab, field, "secret").await.map(drop),
            "cover" => context.click(&tab, field).await,
            _ => context.press(&tab, Some(field), &chord).await,
        };
        let expected = match on {
            // The focus is back before the text goes in.
            "focus" => matches!(refused, Ok(()) | Err(EngineError::NotInteractable(..))),
            "gone" => matches!(refused, Err(EngineError::StaleRef(_))),
            _ => matches!(refused, Err(EngineError::NotInteractable(..))),
        };
        assert!(expected, "{isolated} {on}: {refused:?}");
        let text = snapshot(&context, &tab).await;
        assert_eq!(heard(&text, "Top"), "", "{isolated} {on}\n{text}");
        assert!(!text.contains("secret") || on == "focus", "{on}\n{text}");
        // No key stays down.
        let field = reference(&text, "Top", "textbox \"Name\"");
        context.type_text(&tab, &field, "a").await.unwrap();
        context.close_tab(&tab).await.unwrap();
    }
}

#[tokio::test]
async fn a_dialog_a_frame_opens_blocks_and_is_answered() {
    tokio::join!(answers_a_dialog(false), answers_a_dialog(true));
}

async fn answers_a_dialog(isolated: bool) {
    let (port, _) = serve().await;
    let (_chromium, context) = launch(isolated).await;
    let url = format!("http://127.0.0.1:{port}/asks");
    let tab = context.open_tab(Some(&url)).await.unwrap();
    let text = snapshot(&context, &tab).await;
    let ask = text
        .split_once("[ref=")
        .unwrap()
        .1
        .split_once(']')
        .unwrap()
        .0;
    let clicked = context.click(&tab, ask).await;
    assert!(
        matches!(clicked, Err(EngineError::DialogOpened(_))),
        "{clicked:?}"
    );
    let read = context.snapshot(&tab).await;
    assert!(matches!(read, Err(EngineError::DialogOpen(_))), "{read:?}");
    context.answer_dialog(&tab, true, None).await.unwrap();
    until("the frame gets the answer", async || {
        snapshot(&context, &tab).await.contains("button \"true\"")
    })
    .await;
    context.click(&tab, ask).await.unwrap_err();
    context.answer_dialog(&tab, false, None).await.unwrap();
    until("the frame gets the next answer", async || {
        snapshot(&context, &tab).await.contains("button \"false\"")
    })
    .await;
}

/// #647: input waits until its page has heard of a stop, but a frame with a
/// renderer of its own does not wait for the page around it.
#[tokio::test]
async fn a_frame_takes_input_after_a_stop_while_its_page_is_busy() {
    let (port, _) = serve().await;
    let (_chromium, context) = launch(true).await;
    let url = format!("http://127.0.0.1:{port}/chooser");
    let tab = context.open_tab(Some(&url)).await.unwrap();
    let text = snapshot(&context, &tab).await;
    let (_, choice) = text.split_once("[ref=").expect(&text);
    let choice = choice.split_once(']').unwrap().0;
    let at = [50.0, 20.0];
    // Chromium picks the renderer that gets a press by the last frame it drew,
    // so a snapshot can show a frame before a press reaches it (#727).
    let over = DriveInput::Move { at, pressed: false };
    until("the pointer reaches the frame", async || {
        context.drive_popups(&tab, &over).await.unwrap();
        snapshot(&context, &tab).await.contains("\"Reached\"")
    })
    .await;
    let press = DriveInput::Down { at, count: 1 };
    let menu = context.drive_popups(&tab, &press).await.unwrap();
    let Driven::Popup(menu) = menu else {
        panic!("no menu but {menu:?}");
    };
    let busy = format!("{url}#busy");
    context.navigate(&tab, &busy).await.unwrap();
    until("the page is busy", async || {
        // Asks the page around the frame as well.
        let seen = context.is_visible(&tab, choice);
        let seen = tokio::time::timeout(Duration::from_millis(500), seen).await;
        seen.is_err()
    })
    .await;
    context.stop(&tab).await.unwrap();
    // Both within the time the page is busy.
    let both = async {
        let (popup, index) = (menu.id(), 2);
        let input = DriveInput::Choose { popup, index };
        context.drive_popups(&tab, &input).await.unwrap();
        context.select_option(&tab, choice, "Large").await.unwrap()
    };
    let chosen = tokio::time::timeout(Duration::from_secs(4), both).await;
    assert_eq!(chosen.expect("held by the page").value, "Large");
}

#[tokio::test]
async fn frames_never_hold_up_or_flood_a_snapshot() {
    let (port, _) = serve().await;
    let (_chromium, context) = launch(true).await;
    let url = format!("http://127.0.0.1:{port}/hung");
    let tab = context.open_tab(Some(&url)).await.unwrap();
    // Chromium slows the timers of a frame outside the viewport.
    until("the frame hangs", async || {
        at_once(&context, &tab).await.contains("[frame unread]")
    })
    .await;
    let started = std::time::Instant::now();
    let text = at_once(&context, &tab).await;
    assert!(
        started.elapsed() < Duration::from_secs(8),
        "{:?}",
        started.elapsed()
    );
    assert!(text.contains("\"Around\""), "{text}");
    assert!(text.contains("- Iframe \"Hung\" [frame unread]"), "{text}");

    // A frame without a URL of its own has the page's origin.
    let url = format!("http://127.0.0.1:{port}/inline");
    let tab = context.open_tab(Some(&url)).await.unwrap();
    let text = snapshot(&context, &tab).await;
    let inline = format!("- Iframe \"Inline\" [frame=http://127.0.0.1:{port}]");
    assert!(text.contains(&inline), "{text}");
    assert!(
        text.contains("- Iframe \"Sandboxed\" [frame=null]"),
        "{text}"
    );

    let url = format!("http://127.0.0.1:{port}/many");
    let tab = context.open_tab(Some(&url)).await.unwrap();
    // A busy machine can leave out more frames than the limit does.
    let tiny = |text: &str| text.matches("\"Tiny\"").count();
    let text = snapshot_when(&context, &tab, |text| tiny(text) >= 64).await;
    assert_eq!(tiny(&text), 64, "{text}");
    assert_eq!(text.matches("[frame unread]").count(), 6, "{text}");
}

/// #655: what a call types is for its element's document, also when the page
/// moves the focus on.
#[tokio::test]
async fn text_never_goes_into_a_frame_below_the_control() {
    tokio::join!(stays_above(false), stays_above(true));
}

async fn stays_above(isolated: bool) {
    let (port, _) = serve().await;
    let (_chromium, context) = launch(isolated).await;
    let context = &context;
    let case = async |place: &str, tree: &str, target: &str, act: &str| {
        let on = if act == "press" { "keydown" } else { "focus" };
        let case = format!("{isolated} {place} {tree} {target} {act}");
        let url = format!("http://127.0.0.1:{port}/{place}?{tree}-{target}-{on}");
        let tab = context.open_tab(Some(&url)).await.unwrap();
        let mut text = String::new();
        until("the frame shows", async || {
            text = snapshot(context, &tab).await;
            text.contains("- document \"Below\"")
        })
        .await;
        let field = reference(&text, "Dive", "textbox \"Name\"");
        let done = match act {
            "type" => context.type_text(&tab, &field, "secret").await,
            "paste" => context.paste(&tab, Some(&field), "secret").await,
            _ => {
                let chord = "Control+b".parse().unwrap();
                context.press(&tab, Some(&field), &chord).await
            }
        };
        let text = snapshot(context, &tab).await;
        if target == "below" {
            let refused = matches!(done, Err(EngineError::NotInteractable(..)));
            assert!(refused, "{case}: {done:?}");
            assert_eq!(heard(&text, "Below"), "", "{case}\n{text}");
            assert!(!text.contains("secret"), "{case}\n{text}");
        } else {
            done.unwrap();
            let beside = document(&text, "Dive")
                .into_iter()
                .find(|l| l.contains("\"Beside\""));
            let filled = beside.is_some_and(|l| l.contains("secret"));
            assert_eq!(filled, act != "press", "{case}\n{text}");
        }
        context.close_tab(&tab).await.unwrap();
    };
    let cases = ["dive", "around"].into_iter().flat_map(|place| {
        ["document", "open", "closed"].map(|tree| {
            let case = &case;
            async move {
                for act in ["type", "paste", "press"] {
                    case(place, tree, "below", act).await;
                }
                case(place, tree, "beside", "type").await;
                case(place, tree, "beside", "press").await;
            }
        })
    });
    futures_util::future::join_all(cases).await;

    // A ref to the frame itself is for what the frame shows.
    let url = format!("http://127.0.0.1:{port}/dive?document-none-none");
    let tab = context.open_tab(Some(&url)).await.unwrap();
    until("the frame shows", async || {
        snapshot(context, &tab)
            .await
            .contains("- document \"Below\"")
    })
    .await;
    let text = snapshot(context, &tab).await;
    let inner = reference(&text, "Below", "textbox \"Name\"");
    context.type_text(&tab, &inner, "a").await.unwrap();
    let frame = context.locate(&tab, "iframe").await.unwrap().unwrap().r#ref;
    context.type_text(&tab, &frame, "b").await.unwrap();
    let text = snapshot(context, &tab).await;
    assert!(text.contains(": \"ab\""), "{isolated}\n{text}");
}

/// #684: a form control hides its form's property of the same name.
#[tokio::test]
async fn controls_named_like_dom_methods_do_not_break_a_snapshot() {
    let (port, _) = serve().await;
    let (_chromium, context) = launch(false).await;
    let url = format!("http://127.0.0.1:{port}/clobbered");
    let tab = context.open_tab(Some(&url)).await.unwrap();
    let text = snapshot(&context, &tab).await;
    for name in ["matches", "querySelectorAll", "shadowRoot"] {
        let line = text.lines().find(|l| l.contains(&format!("\"{name}\"")));
        assert!(line.is_some_and(|l| l.contains("[ref=")), "{name}\n{text}");
    }
    let drag = text.lines().find(|l| l.contains("Drag me")).unwrap();
    assert!(drag.contains("[draggable]"), "{text}");
    assert!(!text.contains("hunter2"), "{text}");
    assert_eq!(text.matches("[secret]").count(), 1, "{text}");
}
