//! A tab's setup (#618) in Chromium's terms: each item is a script the
//! browser runs in new documents before the page's own. A place (#624) is
//! what the browser itself says to the page instead.

use std::collections::HashMap;
use std::hash::{BuildHasher, Hasher, RandomState};
use std::sync::Arc;

use clast_browser_engine::test_setup::{Place, Setup, SetupChange, Waiting, in_place};
use clast_browser_engine::{
    CookieSameSite, PermissionState, Result as Answer, SetupCookie, SetupItem, SetupPermission,
    SetupScript, SetupStorage, TestSetup,
};
use serde_json::{Value, json};

use crate::cdp::Cdp;
use crate::engine;
use crate::scratch::Scratch;

pub(crate) const ADD: &str = "Page.addScriptToEvaluateOnNewDocument";
pub(crate) const REMOVE: &str = "Page.removeScriptToEvaluateOnNewDocument";

/// Where storage is written and reported: page scripts cannot reach it.
pub(crate) const WORLD: &str = "clast-setup";
pub(crate) const BINDING: &str = "__clastSetup";
pub(crate) const AGENT: &str = "Emulation.setUserAgentOverride";
/// Starts the URL of a script of the setup; its id and the nonce follow.
const SCRIPT_URL: &str = "clast-setup:";

/// Shown for a script that did not say how it ended.
const SILENT: &str = "unknown, an earlier script replaced window events";

/// The error names a list shows. A page's script can choose any other.
const ERRORS: &[&str] = &[
    "AggregateError",
    "DOMException",
    "EvalError",
    "QuotaExceededError",
    "RangeError",
    "ReferenceError",
    "SecurityError",
    "SyntaxError",
    "TypeError",
    "URIError",
];

/// A tab's setup, with what the browser calls each item in the loaded page.
/// An unloaded tab and the page it loads again share it: what that page took
/// is taken, also when the load is given up.
pub(crate) struct Active {
    pub setup: Setup,
    scripts: HashMap<String, Vec<String>>,
    /// While an unloaded tab loads again: the sessionStorage items its new
    /// page wrote. They are the tab's once that page is.
    restored: Option<Vec<String>>,
    /// Which of the tab's pages has the items, so that one given up says
    /// nothing about the next.
    page: u64,
    /// Part of the URL of a setup script, so that no page's own passes for one.
    nonce: u64,
    /// The parameters of the page's last [`AGENT`], once it had a language.
    pub agent: Option<Value>,
}

impl Default for Active {
    fn default() -> Self {
        Self::new(Setup::default())
    }
}

impl Active {
    pub fn new(setup: Setup) -> Self {
        Self {
            setup,
            scripts: HashMap::new(),
            restored: None,
            page: 0,
            nonce: RandomState::new().build_hasher().finish(),
            agent: None,
        }
    }

    /// A new page is about to be given the items this answers.
    pub fn restore(&mut self) -> Vec<Waiting> {
        self.scripts.clear();
        self.page += 1;
        self.restored = Some(Vec::new());
        self.waiting().cloned().collect()
    }

    /// The page is left for one that gets no item. Answers its scripts, which
    /// must go.
    pub fn leave(&mut self) -> Vec<String> {
        self.scripts
            .drain()
            .flat_map(|(_, scripts)| scripts)
            .collect()
    }

    /// That page is the tab's now.
    pub fn restored(&mut self) {
        for id in self.restored.take().unwrap_or_default() {
            self.setup.remove(&id);
        }
    }

    /// The items a next document gets: not storage that could not be written,
    /// nor the place, which the browser keeps.
    fn waiting(&self) -> impl Iterator<Item = &Waiting> {
        let tried = |i: &Waiting| i.error.is_some() && !matches!(i.item, SetupItem::Script(_));
        let wrote = |i: &Waiting| self.restored.iter().flatten().any(|id| *id == i.id);
        let items = self.setup.items().iter();
        items.filter(move |i| !in_place(&i.item) && !tried(i) && !wrote(i))
    }

    /// Whether a next document writes storage.
    pub fn writes_storage(&self) -> bool {
        self.waiting()
            .any(|i| !matches!(i.item, SetupItem::Script(_)))
    }

    /// Notes the browser's name for a script of the item `id`. False when the
    /// item is not waiting any more, so that its script must go.
    pub fn registered(&mut self, id: &str, script: &str) -> bool {
        let waits = self.waiting().any(|i| i.id == id);
        if waits {
            let scripts = self.scripts.entry(id.to_owned()).or_default();
            scripts.push(script.to_owned());
        }
        waits
    }

    /// Takes out the item `id` and answers its scripts, which must go.
    pub fn remove(&mut self, id: &str) -> Vec<String> {
        self.setup.remove(id);
        self.scripts.remove(id).unwrap_or_default()
    }

    /// Makes `change` and answers the setup after it, with the scripts that
    /// must go. A refused one changes nothing.
    pub fn change(&mut self, change: &SetupChange) -> Result<(TestSetup, Vec<String>), String> {
        let (mut added, mut gone) = (None, Vec::new());
        match change {
            SetupChange::Add(item) => added = Some(self.setup.add(item.clone())?),
            SetupChange::Remove(id) => {
                for id in self.setup.named(id.as_deref())? {
                    gone.extend(self.remove(&id));
                }
            }
            SetupChange::List => {}
        }
        let listed = self.setup.list();
        Ok((TestSetup { added, ..listed }, gone))
    }

    /// Whether `url` names a script of this setup, not one of the page.
    pub fn owns(&self, url: &str) -> bool {
        self.id_of(url).is_some()
    }

    fn url(&self, id: &str) -> String {
        format!("{SCRIPT_URL}{id}:{:016x}", self.nonce)
    }

    fn id_of<'a>(&self, url: &'a str) -> Option<&'a str> {
        let (id, _) = url.strip_prefix(SCRIPT_URL)?.split_once(':')?;
        (self.url(id) == url).then_some(id)
    }

    /// Takes a report through [`BINDING`], which a page cannot reach. A
    /// storage item that was written has had its one time: answers its
    /// scripts, which must go before the page's next document.
    pub fn hear(&mut self, report: &str) -> Vec<String> {
        let report: Value = serde_json::from_str(report).unwrap_or_default();
        let id = report["id"].as_str().unwrap_or_default();
        let error = match report["error"].as_str() {
            Some(SILENT) => Some(SILENT),
            error => error.map(class),
        };
        let mut items = self.setup.items().iter();
        let Some(item) = items.find(|i| i.id == id).map(|i| &i.item) else {
            return self.scripts.remove(id).unwrap_or_default();
        };
        match item {
            SetupItem::Script(script) => {
                let line = report["line"].as_u64().filter(|line| *line > 0);
                let error = error.map(|name| match line {
                    Some(line) => format!("{name} at line {}", line.min(lines(script))),
                    None => name.to_owned(),
                });
                self.setup.ended(id, error);
                return Vec::new();
            }
            SetupItem::SessionStorage(_) if error.is_none() => {
                // It goes with a page that is given up, before the next one.
                if report["page"] != self.page {
                    return Vec::new();
                }
                match &mut self.restored {
                    Some(wrote) => wrote.push(id.to_owned()),
                    None => self.setup.remove(id),
                }
            }
            _ if error.is_none() => self.setup.remove(id),
            _ => self.setup.ended(id, error.map(str::to_owned)),
        }
        self.scripts.remove(id).unwrap_or_default()
    }

    /// What makes the browser run `item` in every new document.
    pub fn commands(&self, id: &str, item: &SetupItem) -> Vec<(&'static str, Value)> {
        let binding = json!({ "name": BINDING, "executionContextName": WORLD });
        let mut commands = vec![("Runtime.addBinding", binding)];
        let isolated = |source| (ADD, json!({ "source": source, "worldName": WORLD }));
        match item {
            SetupItem::LocalStorage(items) => {
                commands.push(isolated(self.write(id, "localStorage", items)));
            }
            SetupItem::SessionStorage(items) => {
                commands.push(isolated(self.write(id, "sessionStorage", items)));
            }
            SetupItem::Script(script) => {
                commands.push(isolated(self.listen(id, script)));
                commands.push((ADD, json!({ "source": self.run(id, script) })));
                commands.push(isolated(self.ask(id, script)));
            }
            _ => {}
        }
        commands
    }

    /// Whether the page's workers, and its frames of other sites, must be told
    /// something before they run: they do not get it from the page.
    pub fn reaches_parts(&self) -> bool {
        let place = self.setup.place();
        place.timezone.is_some() || place.language.is_some()
    }

    /// What tells a frame with a renderer of its own where it is. `again` for
    /// one that may have been told otherwise.
    pub fn for_frame(&self, again: bool) -> Vec<(&'static str, Value)> {
        let place = self.setup.place();
        let zone = (again || place.timezone.is_some()).then(|| timezone(&place));
        let locale = (again || place.language.is_some()).then(|| locale(&place));
        let commands = zone.into_iter().chain(locale);
        commands.chain(self.for_worker(again)).collect()
    }

    /// As [`Self::for_frame`]. A worker has the rest from its frame's process.
    pub fn for_worker(&self, again: bool) -> Option<(&'static str, Value)> {
        let tells = again || self.setup.place().language.is_some();
        Some((AGENT, self.agent.clone().filter(|_| tells)?))
    }

    fn write(&self, id: &str, area: &str, storage: &SetupStorage) -> String {
        let (id, page) = (json!(id), self.page);
        let only = only(Some(&storage.origin));
        let items = json!(json!(storage.items).to_string());
        format!(
            "if ({only}) {{
                let error = null;
                try {{
                    const items = JSON.parse({items});
                    for (const key of Object.keys(items)) {area}.setItem(key, items[key]);
                }} catch (e) {{ error = e.name; }}
                {BINDING}(JSON.stringify({{ id: {id}, page: {page}, error }}));
            }}"
        )
    }

    /// Hears once how the script `id` ended, right before it runs: no page
    /// script can come between.
    fn listen(&self, id: &str, script: &SetupScript) -> String {
        let only = only(script.origin.as_deref());
        let (event, id) = (json!(self.url(id)), json!(id));
        format!(
            "if ({only}) addEventListener({event}, (e) => {{
                const {{ error, line }} = JSON.parse(e.detail);
                {BINDING}(JSON.stringify({{ id: {id}, error, line }}));
                globalThis[{event}] = true;
            }}, {{ once: true }});"
        )
    }

    /// Says so when the script `id` ran and was not heard: one before it can
    /// have replaced what reports.
    fn ask(&self, id: &str, script: &SetupScript) -> String {
        let only = only(script.origin.as_deref());
        let (event, id) = (json!(self.url(id)), json!(id));
        let silent = json!(SILENT);
        format!(
            "if ({only} && !globalThis[{event}])
                {BINDING}(JSON.stringify({{ id: {id}, error: {silent} }}));"
        )
    }

    /// Runs the script in the page's world. An error it throws still reaches
    /// the page's console.
    fn run(&self, id: &str, script: &SetupScript) -> String {
        let only = only(script.origin.as_deref());
        let url = self.url(id);
        let event = json!(url);
        let report = format!(
            "(run) => {{ let error = null, line = 0; \
             try {{ run.call(window); }} \
             catch (e) {{ error = String(e?.name); \
             line = parseInt(String(e?.stack).split({event} + ':')[1]) || 0; throw e; }} \
             finally {{ EventTarget.prototype.dispatchEvent.call(window, \
             new CustomEvent({event}, {{ detail: JSON.stringify({{ error, line }}) }})); }} }}"
        );
        format!(
            "if ({only}) ({report})({});\n//# sourceURL={url}",
            function(script)
        )
    }
}

/// Which documents an item is for: only the page itself, not a frame.
fn only(origin: Option<&str>) -> String {
    match origin {
        Some(origin) => format!("window === top && location.origin === {}", json!(origin)),
        None => "window === top".to_owned(),
    }
}

/// The computer's own without one. Chromium keeps it for a whole process.
pub(crate) fn timezone(place: &Place) -> (&'static str, Value) {
    let zone = place.timezone.as_deref().unwrap_or_default();
    (
        "Emulation.setTimezoneOverride",
        json!({ "timezoneId": zone }),
    )
}

/// The language of `Intl`; [`speak`] has that of `navigator` and requests.
pub(crate) fn locale(place: &Place) -> (&'static str, Value) {
    let tag = place.language.as_deref().unwrap_or_default();
    ("Emulation.setLocaleOverride", json!({ "locale": tag }))
}

/// Without a location the page is told that there is none: never where this
/// computer is, whatever it may ask for.
pub(crate) fn location(place: &Place) -> (&'static str, Value) {
    let at = place.location.map_or(json!({}), |at| {
        json!({ "latitude": at.latitude, "longitude": at.longitude, "accuracy": at.accuracy() })
    });
    ("Emulation.setGeolocationOverride", at)
}

/// Has the browser that `agent` describes prefer `language`, and any other
/// form of it after that, as one set to it does.
pub(crate) fn speak(agent: &mut Value, language: &str) {
    agent["acceptLanguage"] = json!(match language.split_once('-') {
        Some((any, _)) => format!("{language},{any}"),
        None => language.to_owned(),
    });
}

/// Whether a page may ask where it is, in the whole context.
pub(crate) async fn permit(cdp: &Cdp, context: &str, asked: &SetupPermission) -> Answer<()> {
    let params = json!({
        "permission": { "name": "geolocation" },
        "setting": match asked.state {
            PermissionState::Granted => "granted",
            PermissionState::Denied => "denied",
            PermissionState::Default => "prompt",
        },
        "origin": asked.origin,
        "browserContextId": context,
    });
    let set = cdp.call(None, "Browser.setPermission", params).await;
    set.map(drop).map_err(engine)
}

/// Why the browser refuses `item`, asked in a page of its own.
pub(crate) async fn refused(cdp: &Arc<Cdp>, item: &SetupItem) -> Answer<Option<String>> {
    let (method, params) = match item {
        SetupItem::Script(script) => return refused_script(cdp, script).await,
        SetupItem::Timezone(name) => timezone(&Place {
            timezone: Some(name.clone()),
            ..Place::default()
        }),
        // Chromium takes any tag, and then has `Intl` speak its own language.
        SetupItem::Language(tag) => {
            let known = format!(
                "Intl.DateTimeFormat.supportedLocalesOf({}).length > 0",
                json!(tag)
            );
            let params = json!({ "expression": known, "returnByValue": true });
            ("Runtime.evaluate", params)
        }
        _ => return Ok(None),
    };
    let scratch = Scratch::new(cdp).await?;
    let session = scratch.page().await?;
    let why = match cdp.call(Some(&session), method, params).await {
        Err(e) if e.message.contains("Invalid timezone") => {
            "timezone is not one the browser knows; write it as in Europe/Berlin"
        }
        Ok(known) if known["result"]["value"] == false => "language is not one the browser knows",
        answer => return answer.map(|_| None).map_err(engine),
    };
    Ok(Some(why.into()))
}

/// Why `script` cannot be a setup script.
///
/// It must parse between round and between square brackets. One that closes
/// the function to go on outside the condition around it has to close the
/// bracket too, which only one of the two lets it.
async fn refused_script(cdp: &Arc<Cdp>, script: &SetupScript) -> Answer<Option<String>> {
    let scratch = Scratch::new(cdp).await?;
    let session = scratch.page().await?;
    let enabled = cdp.call(Some(&session), "Runtime.enable", json!({}));
    enabled.await.map_err(engine)?;
    let body = function(script);
    for expression in [format!("({body})"), format!("[{body}]")] {
        let params = json!({ "expression": expression, "sourceURL": "", "persistScript": false });
        let compiled = cdp.call(Some(&session), "Runtime.compileScript", params);
        let compiled = compiled.await.map_err(engine)?;
        if let Some(why) = syntax_error(script, &compiled) {
            return Ok(Some(why));
        }
    }
    Ok(None)
}

/// Without V8's own words: they quote the source.
fn syntax_error(script: &SetupScript, compiled: &Value) -> Option<String> {
    let details = compiled.get("exceptionDetails")?;
    // The end of an unfinished source is after its last line.
    let line = (details["lineNumber"].as_u64().unwrap_or(0) + 1).min(lines(script));
    Some(format!("source does not parse: SyntaxError at line {line}"))
}

/// The `Network.CookieParam` that sets `cookie` as its origin's server would.
/// An `https` URL would make it `Secure`, so only a secure one gets one.
pub(crate) fn cookie_param(cookie: &SetupCookie) -> Value {
    let scheme = if cookie.secure { "https" } else { "http" };
    let path = cookie.path.as_deref().unwrap_or("/");
    let mut param = json!({
        "url": format!("{scheme}://{}/", cookie.host()),
        "name": cookie.name,
        "value": cookie.value,
        "path": path,
        "secure": cookie.secure,
        "httpOnly": cookie.http_only,
    });
    if let Some(domain) = &cookie.domain {
        // Without the dot it would be for that host alone.
        param["domain"] = json!(format!(".{domain}"));
    }
    if let Some(expires) = cookie.expires {
        // Below, it would say that the cookie has none.
        param["expires"] = json!(expires.max(1));
    }
    if let Some(same_site) = cookie.same_site {
        param["sameSite"] = json!(match same_site {
            CookieSameSite::Strict => "Strict",
            CookieSameSite::Lax => "Lax",
            CookieSameSite::None => "None",
        });
    }
    param
}

/// The script as a function. Its source starts on the first line, so that
/// lines count the same in it, in the console and here.
fn function(script: &SetupScript) -> String {
    format!("function () {{{}\n}}", script.source)
}

fn lines(script: &SetupScript) -> u64 {
    script.source.lines().count() as u64
}

fn class(name: &str) -> &str {
    let known = ERRORS.contains(&name);
    if known { name } else { "Error" }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn active(items: Value) -> Active {
        let mut setup = Setup::default();
        for item in serde_json::from_value::<Vec<SetupItem>>(items).unwrap() {
            setup.add(item).unwrap();
        }
        Active::new(setup)
    }

    fn storage(kind: &str) -> Value {
        json!({ kind: { "origin": "http://a", "items": { "k": "v" } } })
    }

    fn written(tab: &mut Active, id: &str, error: Option<&str>) -> Vec<String> {
        tab.hear(&json!({ "id": id, "page": tab.page, "error": error }).to_string())
    }

    fn errors(tab: &Active) -> Vec<Option<String>> {
        let items = tab.setup.list().items.into_iter();
        items.map(|i| i.error).collect()
    }

    #[test]
    fn storage_is_written_once_whichever_comes_first() {
        let mut tab = active(json!([
            storage("local_storage"),
            storage("session_storage")
        ]));
        assert!(tab.registered("s1", "7"));
        assert_eq!(written(&mut tab, "s1", None), ["7"]);
        // The document can come before the reply that names the script.
        assert!(written(&mut tab, "s2", None).is_empty());
        assert!(!tab.registered("s2", "8"), "its script must go");
        assert!(tab.setup.items().is_empty());
    }

    #[test]
    fn a_load_given_up_takes_back_only_what_went_with_its_page() {
        let mut tab = active(json!([
            storage("local_storage"),
            storage("session_storage")
        ]));
        let ids = |items: Vec<Waiting>| items.into_iter().map(|i| i.id).collect::<Vec<_>>();
        assert_eq!(ids(tab.restore()), ["s1", "s2"]);
        written(&mut tab, "s1", None);
        written(&mut tab, "s2", None);
        assert!(!tab.registered("s2", "8"));
        // Given up: the site keeps its localStorage, the tab lost its own.
        assert_eq!(ids(tab.restore()), ["s2"]);
        assert!(tab.writes_storage());
        tab.hear(&json!({ "id": "s2", "page": 1, "error": null }).to_string());
        assert!(tab.registered("s2", "9"), "that was the page given up");
        written(&mut tab, "s2", None);
        tab.restored();
        assert!(tab.setup.items().is_empty());
    }

    #[test]
    fn a_failed_item_stays_listed_with_its_error() {
        let script = json!({ "script": { "source": "x\ny" } });
        let mut tab = active(json!([storage("local_storage"), script]));
        assert!(tab.registered("s1", "7"));
        let gone = written(&mut tab, "s1", Some("QuotaExceededError"));
        assert_eq!(gone, ["7"], "it is not tried again");
        let ran = |tab: &mut Active, error: Value, line: u64| {
            let report = json!({ "id": "s2", "error": error, "line": line }).to_string();
            assert!(tab.hear(&report).is_empty(), "a script stays");
            errors(tab).pop().unwrap()
        };
        let quota = Some("QuotaExceededError".to_owned());
        assert_eq!(
            ran(&mut tab, json!("SAMPLESECRET"), 0),
            Some("Error".into())
        );
        let at = Some("TypeError at line 2".to_owned());
        assert_eq!(ran(&mut tab, json!("TypeError"), 2), at);
        assert_eq!(errors(&tab), [quota.clone(), at]);
        assert_eq!(ran(&mut tab, Value::Null, 0), None, "it ran well since");
        assert_eq!(errors(&tab), [quota, None]);
        let again: Vec<_> = tab.restore().into_iter().map(|i| i.id).collect();
        assert_eq!(again, ["s2"], "a new page gets only what still applies");
        assert!(!tab.writes_storage());
    }

    #[test]
    fn a_page_cannot_name_its_script_as_one_of_the_setup() {
        let script = json!({ "script": { "source": "x" } });
        let tab = active(json!([script]));
        let other = Active::default().url("s1");
        for url in [
            "clast-setup:s1",
            "clast-setup:s1:",
            "clast-setup:s1:0",
            &other,
        ] {
            assert!(!tab.owns(url), "{url}");
        }
        assert!(tab.owns(&tab.url("s1")));
    }

    #[test]
    fn a_syntax_error_quotes_no_source() {
        let script = SetupScript {
            source: "1;\nx = /hunter2(/".into(),
            origin: None,
        };
        let at = |line: u64| {
            let said = "SyntaxError: Invalid regular expression: /hunter2(/";
            let details = json!({ "lineNumber": line, "exception": { "description": said } });
            syntax_error(&script, &json!({ "exceptionDetails": details })).unwrap()
        };
        assert_eq!(at(0), "source does not parse: SyntaxError at line 1");
        assert_eq!(at(1), "source does not parse: SyntaxError at line 2");
        assert_eq!(at(2), at(1), "the line after the source is ours");
        assert_eq!(syntax_error(&script, &json!({ "scriptId": "1" })), None);
    }
}
