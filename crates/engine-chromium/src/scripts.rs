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

use std::collections::HashSet;
use std::future::Future;
use std::sync::Arc;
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

/// Every JavaScript `<script>` of the main document, in an isolated world.
/// A form or image named like a property of `document` would hide it there.
const TAGS: &str = r"(() => {
    const script = /^$|^module$|^(text|application)\/(x-)?(java|ecma)script/i;
    const all = Document.prototype.querySelectorAll.call(document, 'script');
    let left = 8 << 20;
    const tags = [];
    for (const s of all) {
        if (!script.test(s.type.trim()) || s.noModule) continue;
        const module = s.type.trim().toLowerCase() === 'module';
        if (s.src) tags.push({ module, src: s.src });
        else if ((left -= s.textContent.length) >= 0) tags.push({ module, text: s.textContent });
        else break;
    }
    return JSON.stringify({ url: location.href, tags, all: left >= 0 });
})()";

#[derive(Deserialize)]
struct Tags {
    url: String,
    tags: Vec<Tag>,
    /// Every tag is in `tags`.
    all: bool,
}

#[derive(Deserialize)]
struct Tag {
    module: bool,
    src: Option<String>,
    text: Option<String>,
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

/// A script and where its source is.
struct Found {
    script: Script,
    /// V8's id, while it has the script.
    live: Option<String>,
}

/// A name for `source` that stays the same when V8 frees the script.
fn id_of(source: &str) -> String {
    let digest = Sha256::digest(source.as_bytes());
    digest[..6].iter().map(|b| format!("{b:02x}")).collect()
}

pub(crate) async fn read(
    shared: &Shared,
    tab: &Tab,
    query: &ScriptQuery,
    until: Instant,
) -> Result<PageScripts> {
    let _reading = tab.scripts.lock().await;
    let revision = tab.revision.get();
    // Off the broadcast: a page can have thousands, which would push out the
    // events other tabs record.
    let mut parsed = shared.cdp.route(&tab.session, "Debugger.scriptParsed");
    let _debugging = Debugging {
        cdp: &shared.cdp,
        session: &tab.session,
    };
    let skip = json!({ "skip": true });
    call(shared, tab, "Debugger.setSkipAllPauses", skip, until).await?;
    // Every script there is comes as an event before the reply.
    call(shared, tab, "Debugger.enable", json!({}), until).await?;
    let mut found = Vec::new();
    let mut ids = HashSet::new();
    while let Ok(p) = parsed.rx.try_recv() {
        if let Some(f) = live(&p)
            && ids.insert(f.script.id.clone())
        {
            found.push(f);
        }
    }

    let tags = in_time(until, shared.in_world(tab, TAGS)).await;
    let tags: Option<Tags> = match tags {
        Ok(v) => v.as_str().and_then(|s| from_page_json(s).ok()),
        Err(EngineError::Timeout(_)) => None,
        Err(e) => return Err(e),
    };
    let mut unread = usize::from(tags.as_ref().is_none_or(|t| !t.all));
    let tags = tags.unwrap_or(Tags {
        url: String::new(),
        tags: Vec::new(),
        all: false,
    });
    for f in &mut found {
        f.script.inline |= f.script.url == tags.url || is_document(tab, &f.script.url);
    }
    let urls: HashSet<_> = found.iter().map(|f| f.script.url.clone()).collect();
    for tag in tags.tags {
        let script = match (tag.src, tag.text) {
            (Some(src), _) if urls.contains(&src) => continue,
            (Some(src), _) => match freed(shared, tab, src, until).await? {
                Some(script) => script,
                None => continue,
            },
            (None, Some(text)) if !text.trim().is_empty() => Script {
                inline: true,
                ..of_source(tags.url.clone(), text)
            },
            _ => continue,
        };
        if ids.insert(script.id.clone()) {
            let module = tag.module;
            let script = Script { module, ..script };
            found.push(Found { script, live: None });
        }
    }

    if let Some(id) = &query.id {
        found.retain(|f| f.script.id == *id);
    }
    let mut scripts = Vec::new();
    let mut left = MAX_READ;
    for Found { mut script, live } in found {
        if query.id.is_none() && query.contains.is_none() {
            script.source = None;
            scripts.push(script);
            continue;
        }
        if let Some(live) = live {
            let size = script.size.unwrap_or(0);
            if size <= left && Instant::now() < until {
                left -= size;
                script.source = source(shared, tab, &live, until).await?;
            }
        }
        match (&script.source, &query.contains) {
            (None, _) => unread += 1,
            (Some(source), Some(text)) if !source.contains(text) => continue,
            _ => {}
        }
        if script.source.is_some() || query.contains.is_none() {
            scripts.push(script);
        }
    }
    if tab.revision.get() != revision {
        return Err(EngineError::Engine(
            "page navigated while its scripts were read; retry".into(),
        ));
    }
    Ok(PageScripts {
        url: tags.url,
        scripts,
        unread,
    })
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
        .unwrap_or_else(|_| Err(EngineError::Timeout("the page's script tags".into())))
}

/// A `Debugger.scriptParsed` event of one of the page's own scripts. Those
/// in isolated worlds are this engine's, and one without a name is code the
/// page or this engine evaluated.
fn live(p: &Value) -> Option<Found> {
    let own = p.pointer("/executionContextAuxData/isDefault") == Some(&Value::Bool(true));
    let url = p.get("url")?.as_str().filter(|u| !u.is_empty())?;
    let wasm = p.get("scriptLanguage").and_then(Value::as_str) == Some("WebAssembly");
    if !own || wasm {
        return None;
    }
    let place = |key| p.get(key).and_then(Value::as_u64).unwrap_or(0) as u32 + 1;
    let (line, column) = (place("startLine"), place("startColumn"));
    let map = p.get("sourceMapURL").and_then(Value::as_str);
    Some(Found {
        script: Script {
            // The SHA-256 of its source, as in `id_of`.
            id: p.get("hash")?.as_str()?.get(..12)?.to_owned(),
            url: bounded(url),
            inline: (line, column) != (1, 1),
            module: p.get("isModule") == Some(&Value::Bool(true)),
            line,
            column,
            size: p.get("length").and_then(Value::as_u64),
            source_map: map.filter(|m| !m.is_empty()).map(source_map),
            source: None,
        },
        live: Some(p.get("scriptId")?.as_str()?.to_owned()),
    })
}

/// A map inside the script is named by its type only: it can be larger than
/// the script.
fn source_map(url: &str) -> String {
    match url.split_once(',') {
        Some((head, _)) if head.starts_with("data:") => bounded(head),
        _ => bounded(url),
    }
}

/// An inline script a page adds has the document's URL and no position.
fn is_document(tab: &Tab, url: &str) -> bool {
    let log = tab.log.lock().unwrap_or_else(|e| e.into_inner());
    log.latest_to(url)
        .is_some_and(|r| r.resource_type == "Document")
}

fn of_source(url: String, source: String) -> Script {
    Script {
        id: id_of(&source),
        url: bounded(&url),
        inline: false,
        module: false,
        line: 1,
        column: 1,
        size: Some(source.encode_utf16().count() as u64),
        source_map: None,
        source: Some(source),
    }
}

/// The script behind a tag's `src` that V8 does not have: freed, or not run.
/// `None` when it did not load.
async fn freed(shared: &Shared, tab: &Tab, src: String, until: Instant) -> Result<Option<Script>> {
    let request = {
        let log = tab.log.lock().unwrap_or_else(|e| e.into_inner());
        log.latest_to(&src).cloned()
    };
    let kept = match request {
        Some(r) if r.failure.is_some() || r.status.is_none_or(|s| s >= 400) => return Ok(None),
        Some(r) => {
            let params = json!({ "requestId": r.id });
            optional(call(shared, tab, "Network.getResponseBody", params, until).await)?
        }
        // The request list no longer has it.
        None => None,
    };
    let text = kept
        .filter(|b| b.get("base64Encoded") != Some(&Value::Bool(true)))
        .and_then(|b| str_field(&b, "body").ok());
    Ok(Some(match text {
        Some(text) => of_source(src, text),
        None => Script {
            id: id_of(&src),
            size: None,
            source: None,
            ..of_source(src, String::new())
        },
    }))
}

async fn source(shared: &Shared, tab: &Tab, live: &str, until: Instant) -> Result<Option<String>> {
    let params = json!({ "scriptId": live });
    let reply = call(shared, tab, "Debugger.getScriptSource", params, until).await;
    optional(reply)?
        .map(|r| str_field(&r, "scriptSource"))
        .transpose()
}

/// What is gone or did not come in time is left out of the read; a dialog
/// or the browser's exit ends it.
fn optional(reply: Result<Value>) -> Result<Option<Value>> {
    match reply {
        Ok(v) => Ok(Some(v)),
        Err(EngineError::Engine(_) | EngineError::Timeout(_)) => Ok(None),
        Err(e) => Err(e),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_pages_named_scripts_are_listed() {
        let event = |change: Value| {
            let mut p = json!({
                "scriptId": "7", "url": "http://a/app.js", "startLine": 0, "startColumn": 0,
                "hash": id_of("x").repeat(5), "length": 1, "isModule": true,
                "sourceMapURL": "data:application/json;base64,AAAA",
                "executionContextAuxData": { "isDefault": true },
            });
            for (key, value) in change.as_object().unwrap() {
                p[key] = value.clone();
            }
            live(&p)
        };
        let script = event(json!({})).unwrap().script;
        assert_eq!(script.id, id_of("x"));
        assert!(script.module && !script.inline);
        assert_eq!((script.line, script.column), (1, 1));
        assert_eq!(
            script.source_map.as_deref(),
            Some("data:application/json;base64")
        );
        let inline = event(json!({ "startLine": 4, "startColumn": 8 })).unwrap();
        assert!(inline.script.inline);
        assert_eq!((inline.script.line, inline.script.column), (5, 9));

        for skipped in [
            json!({ "url": "" }),
            json!({ "executionContextAuxData": { "isDefault": false } }),
            json!({ "scriptLanguage": "WebAssembly" }),
        ] {
            assert!(event(skipped.clone()).is_none(), "{skipped}");
        }
    }
}
