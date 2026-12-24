//! The scripts of a tab's page ([`Context::scripts`]), from V8's list of
//! compiled scripts. Only the Debugger domain has that list. It is on only
//! while a read runs, with every pause skipped from before it starts, so a
//! `debugger` statement never stops the page.
//!
//! V8 frees a script that ran once and left no function behind. Those still
//! in a `<script>` tag of the main document come from the tag, or from the
//! response body Chromium kept.
//!
//! [`Context::scripts`]: clast_browser_engine::Context::scripts

use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Instant;

use clast_browser_engine::{EngineError, PageScripts, Result, Script, ScriptQuery};
use serde::Deserialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use crate::cdp::Cdp;
use crate::evidence::bounded;
use crate::{Shared, Tab, engine, from_page_json, str_field};

/// Most characters of source one read takes from the browser.
const MAX_READ: u64 = 64 << 20;
/// Longest source map URL kept, in bytes. A longer one is not cut: that could
/// take off what shows that its start is a credential.
const MAX_MAP_URL: usize = 2 << 10;

/// Every JavaScript `<script>` of the main document, in an isolated world.
/// A form or image named like a property of `document` would hide it there.
const TAGS: &str = r"(() => {
    const script = /^$|^module$|^(text|application)\/(x-)?(java|ecma)script/i;
    const all = Document.prototype.querySelectorAll.call(document, 'script');
    let left = 8 << 20;
    const skipped = [];
    const tags = [];
    for (const s of all) {
        if (!script.test(s.type.trim()) || s.noModule) continue;
        const module = s.type.trim().toLowerCase() === 'module';
        if (s.src) tags.push({ module, src: s.src });
        else if (s.textContent.length > left) skipped.push(s.textContent.length);
        else if (s.textContent.trim()) {
            left -= s.textContent.length;
            tags.push({ module, text: s.textContent });
        }
    }
    return JSON.stringify({ url: location.href, tags, skipped });
})()";

#[derive(Deserialize)]
struct Tags {
    url: String,
    tags: Vec<Tag>,
    /// Characters of each inline script that was too large to send.
    skipped: Vec<u64>,
}

#[derive(Deserialize)]
struct Tag {
    module: bool,
    src: Option<String>,
    text: Option<String>,
}

/// The scripts reads found in the tab's current document, so that one V8
/// frees later keeps its id and its place.
#[derive(Default)]
pub(crate) struct Seen {
    revision: u64,
    scripts: Vec<Known>,
}

impl Seen {
    /// How many of them V8 no longer has.
    #[cfg(test)]
    pub(crate) fn freed(&self) -> usize {
        self.scripts.iter().filter(|k| k.live.is_none()).count()
    }
}

struct Known {
    script: Script,
    /// SHA-256 of the source, as V8 reports it.
    hash: String,
    /// In the main document, not a frame.
    main: bool,
    /// Its tag's `src`, where that is not the script's URL: a redirected
    /// module, or a `sourceURL` in the file.
    src: Option<String>,
    /// V8's id, while it has the script.
    live: Option<String>,
}

/// Ids are serial, never reused: one from an earlier page names nothing, and
/// none says anything about the source.
fn next_id() -> String {
    static NEXT: AtomicU64 = AtomicU64::new(1);
    format!("s{}", NEXT.fetch_add(1, Ordering::Relaxed))
}

fn hash_of(source: &str) -> String {
    let digest = Sha256::digest(source.as_bytes());
    digest.iter().map(|b| format!("{b:02x}")).collect()
}

/// Turns the Debugger domain off when the read ends or is dropped.
struct Debugging<'a> {
    cdp: &'a Arc<Cdp>,
    session: &'a str,
}

impl Drop for Debugging<'_> {
    fn drop(&mut self) {
        let session = Some(self.session);
        self.cdp
            .send_and_forget(session, "Debugger.disable", json!({}));
    }
}

pub(crate) async fn read(
    shared: &Shared,
    tab: &Tab,
    query: &ScriptQuery,
    until: Instant,
) -> Result<PageScripts> {
    let mut seen = in_time(until, async { Ok(tab.scripts.lock().await) }).await?;
    let revision = tab.revision.get();
    if seen.revision != revision {
        *seen = Seen {
            revision,
            scripts: Vec::new(),
        };
    }
    let seen = &mut seen.scripts;
    // Off the broadcast: a page can have thousands, which would push out the
    // events other tabs record.
    let mut parsed = shared.cdp.route(&tab.session, "Debugger.scriptParsed");
    let _failed = shared
        .cdp
        .route(&tab.session, "Debugger.scriptFailedToParse");
    let _debugging = Debugging {
        cdp: &shared.cdp,
        session: &tab.session,
    };
    let skip = json!({ "skip": true });
    call(shared, tab, "Debugger.setSkipAllPauses", skip, until).await?;
    // Every script there is comes as an event before the reply.
    call(shared, tab, "Debugger.enable", json!({}), until).await?;
    let tree = call(shared, tab, "Page.getFrameTree", json!({}), until).await?;
    let mut frames = HashMap::new();
    add_frames(&tree["frameTree"], &mut frames);
    let mut events = Vec::new();
    while let Ok(p) = parsed.rx.try_recv() {
        // Test setup is not the page's, and its source can hold credentials.
        let url = p["url"].as_str().unwrap_or_default();
        if !tab.revision.setup().owns(url) {
            events.push(p);
        }
    }
    let in_v8 = |p: &Value| Some(p.get("scriptId")?.as_str()?.to_owned());
    let now: HashSet<_> = events.iter().filter_map(in_v8).collect();
    for known in seen.iter_mut() {
        known.live.take_if(|id| !now.contains(id));
    }
    let had: HashSet<_> = seen.iter().filter_map(|k| k.live.clone()).collect();
    for p in events {
        if in_v8(&p).is_none_or(|id| had.contains(&id)) {
            continue;
        }
        if let Some(mut known) = live(&p, &tab.target, &frames) {
            known.script.inline |= is_document(tab, &known.script.url);
            seen.push(known);
        }
    }
    let tags = in_time(until, shared.in_world(tab, TAGS)).await;
    let tags: Option<Tags> = match tags {
        Ok(v) => v.as_str().and_then(|s| from_page_json(s).ok()),
        Err(EngineError::Timeout(_)) => None,
        Err(e) => return Err(e),
    };
    // V8 can have a script whose tag was too large to send.
    let in_v8 = |size: &u64| {
        let mut live = seen.iter().filter(|k| k.live.is_some() && k.main);
        live.any(|k| k.script.inline && k.script.size == Some(*size))
    };
    let mut unread = tags
        .as_ref()
        .map_or(1, |t| t.skipped.iter().filter(|size| !in_v8(size)).count());
    let url = tags.as_ref().map_or(String::new(), |t| t.url.clone());
    // Sources that did not come from V8, by script id.
    let mut sources = HashMap::new();
    if let Some(tags) = tags {
        // Also where the page changed its URL without loading one.
        let document = bounded(&tags.url);
        for known in seen.iter_mut() {
            known.script.inline |= known.script.url == document;
        }
        unread += add_tags(shared, tab, seen, tags, &mut sources, until).await?;
    }

    let mut scripts = Vec::new();
    let mut left = MAX_READ;
    for known in seen.iter() {
        let mut script = known.script.clone();
        if query.id.as_ref().is_some_and(|id| *id != script.id) {
            continue;
        }
        if query.id.is_none() && query.contains.is_none() {
            scripts.push(script);
            continue;
        }
        let size = script.size.unwrap_or(0);
        if size <= left && Instant::now() < until {
            left -= size;
            script.source = match (&known.live, sources.remove(&script.id)) {
                (Some(live), _) => source(shared, tab, live, until).await?,
                (None, Some(source)) => Some(source),
                (None, None) if script.inline => None,
                (None, None) => match loaded(shared, tab, known.tag_src(), until).await? {
                    // Not a later response of the same URL.
                    Loaded::Source(source) if hash_of(&source) == known.hash => Some(source),
                    _ => None,
                },
            };
        }
        match (&script.source, &query.contains) {
            (Some(source), Some(text)) if source.contains(text) => scripts.push(script),
            (Some(_), Some(_)) => {}
            (None, Some(_)) => unread += 1,
            (_, None) => scripts.push(script),
        }
    }
    if tab.revision.get() != revision {
        return Err(EngineError::Engine(
            "page navigated while its scripts were read; retry".into(),
        ));
    }
    Ok(PageScripts {
        url,
        scripts,
        unread,
    })
}

impl Known {
    fn tag_src(&self) -> &str {
        self.src.as_ref().unwrap_or(&self.script.url)
    }
}

/// The URL of each frame, by its id.
fn add_frames(tree: &Value, frames: &mut HashMap<String, String>) {
    if let (Ok(id), Ok(url)) = (
        str_field(&tree["frame"], "id"),
        str_field(&tree["frame"], "url"),
    ) {
        frames.insert(id, bounded(&url));
    }
    for child in tree["childFrames"].as_array().into_iter().flatten() {
        add_frames(child, frames);
    }
}

/// Adds what the main document's tags have and V8 does not, and drops what
/// neither has any more. Returns how many there was no time for.
async fn add_tags(
    shared: &Shared,
    tab: &Tab,
    seen: &mut Vec<Known>,
    tags: Tags,
    sources: &mut HashMap<String, String>,
    until: Instant,
) -> Result<usize> {
    let mut srcs = HashSet::new();
    let mut external = Vec::new();
    // Two tags can have the same text: each stands for one script.
    let mut inline = Vec::new();
    for tag in tags.tags {
        match (tag.src, tag.text) {
            (Some(src), _) => {
                // Neither V8 nor the request has the fragment.
                let src = bounded(src.split('#').next().unwrap_or_default());
                if srcs.insert(src.clone()) {
                    external.push((src, tag.module));
                }
            }
            (None, Some(text)) => inline.push((hash_of(&text), text, tag.module)),
            (None, None) => {}
        }
    }
    seen.retain(|k| {
        if !k.script.inline {
            return k.live.is_some() || srcs.contains(k.tag_src());
        }
        let tag = inline
            .iter()
            .position(|(hash, ..)| k.main && *hash == k.hash);
        let text = tag.map(|at| inline.remove(at).1);
        let kept = k.live.is_some() || text.is_some();
        if let (None, Some(text)) = (&k.live, text) {
            sources.insert(k.script.id.clone(), text);
        }
        kept
    });
    let document = bounded(&tags.url);
    for (hash, text, module) in inline {
        let mut script = of_source(document.clone(), &document, Some(&text), module);
        script.inline = true;
        sources.insert(script.id.clone(), text);
        seen.push(Known {
            script,
            hash,
            main: true,
            src: None,
            live: None,
        });
    }
    let mut late = 0;
    for (src, module) in external {
        let mut external = seen.iter().filter(|k| !k.script.inline);
        if external.any(|k| k.script.url == src || k.tag_src() == src) {
            continue;
        }
        let source = match loaded(shared, tab, &src, until).await? {
            Loaded::Source(source) => Some(source),
            Loaded::Gone => None,
            // The next read tries again.
            Loaded::Late => {
                late += 1;
                continue;
            }
            Loaded::Failed => continue,
        };
        // V8 has it under another name, unless that is another tag's.
        let hash = source.as_deref().map(hash_of).unwrap_or_default();
        let same = seen.iter_mut().find(|k| {
            let named = !k.script.inline && k.live.is_some() && k.src.is_none();
            named && k.main && k.hash == hash && !srcs.contains(&k.script.url)
        });
        if let Some(known) = same {
            known.src = Some(src);
            continue;
        }
        let script = of_source(src, &document, source.as_deref(), module);
        if let Some(source) = source {
            sources.insert(script.id.clone(), source);
        }
        seen.push(Known {
            script,
            hash,
            main: true,
            src: None,
            live: None,
        });
    }
    Ok(late)
}

async fn call(
    shared: &Shared,
    tab: &Tab,
    method: &str,
    params: Value,
    until: Instant,
) -> Result<Value> {
    let left = until.saturating_duration_since(Instant::now());
    let sent = shared
        .cdp
        .call_within(Some(&tab.session), method, params, left);
    shared
        .unless_dialog(tab, async { sent.await.map_err(engine) })
        .await
}

async fn in_time<T>(until: Instant, work: impl Future<Output = Result<T>>) -> Result<T> {
    tokio::time::timeout_at(until.into(), work)
        .await
        .unwrap_or_else(|_| Err(EngineError::Timeout("the page's scripts".into())))
}

/// A `Debugger.scriptParsed` event of one of the page's own scripts. Those
/// in isolated worlds are this engine's. One without a URL is a script the
/// page made, with an added tag or `eval`: it counts as its document's.
fn live(p: &Value, main_frame: &str, frames: &HashMap<String, String>) -> Option<Known> {
    let own = p.pointer("/executionContextAuxData/isDefault") == Some(&Value::Bool(true));
    let frame = p.pointer("/executionContextAuxData/frameId");
    let frame = frame.and_then(Value::as_str).unwrap_or_default();
    let document = frames.get(frame).map_or("", String::as_str);
    let url = match p.get("url")?.as_str()? {
        // A private test command can contain source supplied in confidence.
        crate::page_script::SOURCE_URL => return None,
        "" => document.to_owned(),
        url => bounded(url),
    };
    let wasm = p.get("scriptLanguage").and_then(Value::as_str) == Some("WebAssembly");
    if !own || wasm {
        return None;
    }
    let place = |key| p.get(key).and_then(Value::as_u64).unwrap_or(0) as u32 + 1;
    let (line, column) = (place("startLine"), place("startColumn"));
    let map = p.get("sourceMapURL").and_then(Value::as_str);
    Some(Known {
        script: Script {
            id: next_id(),
            inline: (line, column) != (1, 1) || url == document,
            url,
            document: document.to_owned(),
            module: p.get("isModule") == Some(&Value::Bool(true)),
            line,
            column,
            size: p.get("length").and_then(Value::as_u64),
            source_map: map.and_then(source_map),
            source: None,
        },
        hash: p.get("hash")?.as_str()?.to_owned(),
        main: frame == main_frame,
        src: None,
        live: Some(p.get("scriptId")?.as_str()?.to_owned()),
    })
}

/// A map inside the script is named by its type only: it can be larger than
/// the script.
fn source_map(url: &str) -> Option<String> {
    match url.split_once(',') {
        _ if url.is_empty() => None,
        Some((head, _)) if head.starts_with("data:") => Some(bounded(head)),
        _ if url.len() > MAX_MAP_URL => Some("(long URL)".into()),
        _ => Some(url.to_owned()),
    }
}

/// Whether `url` was loaded as a document, also if the page changed it since.
fn is_document(tab: &Tab, url: &str) -> bool {
    let log = tab.log.lock().unwrap_or_else(|e| e.into_inner());
    log.latest_to(url)
        .is_some_and(|r| r.resource_type == "Document")
}

/// A script of the main document, `document`, that V8 does not have.
fn of_source(url: String, document: &str, source: Option<&str>, module: bool) -> Script {
    let map = source.and_then(|s| s.rsplit_once("//# sourceMappingURL="));
    let map = map.and_then(|(_, rest)| rest.split_whitespace().next());
    Script {
        id: next_id(),
        url,
        document: document.to_owned(),
        inline: false,
        module,
        line: 1,
        column: 1,
        size: source.map(|s| s.encode_utf16().count() as u64),
        source_map: map.and_then(source_map),
        source: None,
    }
}

enum Loaded {
    Source(String),
    /// Chromium no longer keeps it.
    Gone,
    /// It did not come in time.
    Late,
    /// The script did not load, or not yet.
    Failed,
}

/// The source behind a tag's `src` that V8 does not have: freed, or not run.
async fn loaded(shared: &Shared, tab: &Tab, src: &str, until: Instant) -> Result<Loaded> {
    let (request, complete) = {
        let log = tab.log.lock().unwrap_or_else(|e| e.into_inner());
        (log.latest_to(src).cloned(), log.has_all_requests())
    };
    let Some(request) = request else {
        // Markup set as HTML has tags that never load.
        let never = if complete {
            Loaded::Failed
        } else {
            Loaded::Gone
        };
        return Ok(never);
    };
    if request.failure.is_some() || request.status.is_none_or(|s| s >= 400) {
        return Ok(Loaded::Failed);
    }
    let params = json!({ "requestId": request.id });
    let body = match kept(shared, tab, "Network.getResponseBody", params, until).await? {
        Kept::Value(body) => body,
        Kept::Gone => return Ok(Loaded::Gone),
        Kept::Late => return Ok(Loaded::Late),
    };
    if body.get("base64Encoded") == Some(&Value::Bool(true)) {
        return Ok(Loaded::Gone);
    }
    str_field(&body, "body").map(Loaded::Source)
}

async fn source(shared: &Shared, tab: &Tab, live: &str, until: Instant) -> Result<Option<String>> {
    let params = json!({ "scriptId": live });
    match kept(shared, tab, "Debugger.getScriptSource", params, until).await? {
        Kept::Value(reply) => str_field(&reply, "scriptSource").map(Some),
        Kept::Gone | Kept::Late => Ok(None),
    }
}

enum Kept {
    Value(Value),
    Gone,
    Late,
}

/// A read that goes on without what is gone or did not come in time. A
/// dialog, a closed or crashed tab or the browser's exit ends it.
async fn kept(
    shared: &Shared,
    tab: &Tab,
    method: &str,
    params: Value,
    until: Instant,
) -> Result<Kept> {
    let left = until.saturating_duration_since(Instant::now());
    let sent = shared
        .cdp
        .call_within(Some(&tab.session), method, params, left);
    let reply = async {
        match sent.await {
            Ok(v) => Ok(Kept::Value(v)),
            Err(e) if e.timed_out => Ok(Kept::Late),
            Err(e) if e.exited || e.detached || e.crashed || e.stuck => Err(engine(e)),
            Err(_) => Ok(Kept::Gone),
        }
    };
    shared.unless_dialog(tab, reply).await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_pages_own_scripts_are_listed() {
        let event = |change: Value| {
            let mut p = json!({
                "scriptId": "7", "url": "http://a/app.js", "startLine": 0, "startColumn": 0,
                "hash": hash_of("x"), "length": 1, "isModule": true,
                "sourceMapURL": "data:application/json;base64,AAAA",
                "executionContextAuxData": { "isDefault": true, "frameId": "F" },
            });
            for (key, value) in change.as_object().unwrap() {
                p[key] = value.clone();
            }
            let frames = [("F".to_owned(), "http://a/".to_owned())];
            live(&p, "F", &frames.into())
        };
        let known = event(json!({})).unwrap();
        assert!(known.main && known.script.module && !known.script.inline);
        assert_eq!((known.script.line, known.script.column), (1, 1));
        assert_eq!(
            known.script.source_map.as_deref(),
            Some("data:application/json;base64")
        );
        let inline = event(json!({ "startLine": 4, "startColumn": 8 })).unwrap();
        assert!(inline.script.inline);
        assert_eq!((inline.script.line, inline.script.column), (5, 9));

        let made = event(json!({ "url": "" })).unwrap().script;
        assert!(made.inline && made.url == "http://a/");

        for skipped in [
            json!({ "executionContextAuxData": { "isDefault": false } }),
            json!({ "scriptLanguage": "WebAssembly" }),
        ] {
            assert!(event(skipped.clone()).is_none(), "{skipped}");
        }
    }

    #[test]
    fn a_script_v8_does_not_have_still_names_its_source_map() {
        let map = |source| of_source(String::new(), "", Some(source), false).source_map;
        assert_eq!(
            map("a()\n//# sourceMappingURL=a.js.map\n").as_deref(),
            Some("a.js.map")
        );
        assert_eq!(map("a()"), None);
    }
}
