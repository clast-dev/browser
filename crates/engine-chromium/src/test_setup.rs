//! A tab's setup (#618) in Chromium's terms: each item is a script the
//! browser runs in new documents before the page's own.

use std::collections::HashMap;
use std::hash::{BuildHasher, Hasher, RandomState};

use clast_browser_engine::test_setup::{Setup, Waiting};
use clast_browser_engine::{
    CookieSameSite, SetupCookie, SetupItem, SetupScript, SetupStorage, TestSetup,
};
use serde_json::{Value, json};

pub(crate) const ADD: &str = "Page.addScriptToEvaluateOnNewDocument";
pub(crate) const REMOVE: &str = "Page.removeScriptToEvaluateOnNewDocument";

/// Where storage is written and reported: page scripts cannot reach it.
pub(crate) const WORLD: &str = "clast-setup";
const BINDING: &str = "__clastSetup";
/// Starts the URL of a script of the setup; its id and the nonce follow.
const SCRIPT_URL: &str = "clast-setup:";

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
    scripts: HashMap<String, String>,
    /// While an unloaded tab loads again: the sessionStorage items its new
    /// page wrote. They are the tab's once that page is.
    restored: Option<Vec<String>>,
    /// Which of the tab's pages has the items, so that one given up says
    /// nothing about the next.
    page: u64,
    /// No page can guess the URL of a setup script, to pass for one.
    nonce: u64,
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
        }
    }

    /// A new page is about to be given the items this answers.
    pub fn restore(&mut self) -> Vec<Waiting> {
        self.scripts.clear();
        self.page += 1;
        self.restored = Some(Vec::new());
        self.waiting().cloned().collect()
    }

    /// That page is the tab's now.
    pub fn restored(&mut self) {
        for id in self.restored.take().unwrap_or_default() {
            self.setup.remove(&id);
        }
    }

    /// The items a next document gets: not storage that could not be written.
    fn waiting(&self) -> impl Iterator<Item = &Waiting> {
        let tried = |i: &Waiting| i.error.is_some() && !matches!(i.item, SetupItem::Script(_));
        let wrote = |i: &Waiting| self.restored.iter().flatten().any(|id| *id == i.id);
        let items = self.setup.items().iter();
        items.filter(move |i| !tried(i) && !wrote(i))
    }

    /// Notes the browser's name for the item `id`. False when the item is
    /// not waiting any more, so that its script must go.
    pub fn registered(&mut self, id: &str, script: &str) -> bool {
        let waits = self.waiting().any(|i| i.id == id);
        if waits {
            self.scripts.insert(id.to_owned(), script.to_owned());
        }
        waits
    }

    /// Takes out the item `id` and answers its script, which must go.
    pub fn remove(&mut self, id: &str) -> Option<String> {
        self.setup.remove(id);
        self.scripts.remove(id)
    }

    /// [`SetupChange::Remove`] while no page has the items.
    ///
    /// [`SetupChange::Remove`]: clast_browser_engine::test_setup::SetupChange::Remove
    pub fn remove_named(&mut self, id: Option<&str>) -> Result<TestSetup, String> {
        for id in self.setup.named(id)? {
            self.remove(&id);
        }
        Ok(self.setup.list())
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

    /// Takes an event of the tab's page. A storage item that was written has
    /// had its one time: answers its script, which must go before the page's
    /// next document.
    pub fn hear(&mut self, method: &str, params: &Value) -> Option<String> {
        match method {
            "Runtime.bindingCalled" if params["name"] == BINDING => {
                let report: Value = serde_json::from_str(params["payload"].as_str()?).ok()?;
                let id = report["id"].as_str()?;
                let mut items = self.setup.items().iter();
                let item = items.find(|i| i.id == id).map(|i| &i.item);
                let session = matches!(item, Some(SetupItem::SessionStorage(_)));
                match (report["error"].as_str(), &mut self.restored) {
                    (Some(name), _) => self.setup.failed(id, class(name).to_owned()),
                    // It goes with the page if the load is given up.
                    (None, _) if session && report["page"] != self.page => return None,
                    (None, Some(wrote)) if session => {
                        wrote.push(id.to_owned());
                    }
                    (None, _) => self.setup.remove(id),
                }
                self.scripts.remove(id)
            }
            "Runtime.exceptionThrown" => {
                let details = &params["exceptionDetails"];
                let id = self.id_of(details["url"].as_str()?)?;
                let name = details["exception"]["className"].as_str();
                let mut items = self.setup.items().iter();
                if let SetupItem::Script(script) = &items.find(|i| i.id == id)?.item {
                    let line = line(script, details);
                    let name = class(name.unwrap_or_default());
                    self.setup.failed(id, format!("{name} at line {line}"));
                }
                None
            }
            _ => None,
        }
    }

    /// What makes the browser run `item` in every new document.
    pub fn commands(&self, id: &str, item: &SetupItem) -> Vec<(&'static str, Value)> {
        let storage = |area: &str, storage: &SetupStorage| {
            let binding = json!({ "name": BINDING, "executionContextName": WORLD });
            let script =
                json!({ "source": write(id, self.page, area, storage), "worldName": WORLD });
            vec![("Runtime.addBinding", binding), (ADD, script)]
        };
        match item {
            SetupItem::LocalStorage(items) => storage("localStorage", items),
            SetupItem::SessionStorage(items) => storage("sessionStorage", items),
            SetupItem::Script(script) => {
                let only = match &script.origin {
                    Some(origin) => format!(" && location.origin === {}", json!(origin)),
                    None => String::new(),
                };
                let source = format!(
                    "if (window === top{only}) {}.call(window);\n//# sourceURL={}",
                    function(script),
                    self.url(id)
                );
                vec![(ADD, json!({ "source": source }))]
            }
            SetupItem::Cookie(_) => Vec::new(),
        }
    }

    /// Asks the browser to compile a script without running it.
    pub fn compile(&self, script: &SetupScript) -> Value {
        let url = self.url("check");
        json!({ "expression": function(script), "sourceURL": url, "persistScript": false })
    }
}

/// Why [`Active::compile`] failed, without V8's own words: they quote the
/// source.
pub(crate) fn syntax_error(script: &SetupScript, compiled: &Value) -> Option<String> {
    let details = compiled.get("exceptionDetails")?;
    let line = line(script, details);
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
/// lines count the same in it, in the console and in V8, from 0 there.
fn function(script: &SetupScript) -> String {
    format!("(function () {{{}\n}})", script.source)
}

/// Where in the source an error is. The end of an unfinished one is after it.
fn line(script: &SetupScript, details: &Value) -> u64 {
    let last = script.source.lines().count() as u64;
    (details["lineNumber"].as_u64().unwrap_or(0) + 1).min(last)
}

fn write(id: &str, page: u64, area: &str, storage: &SetupStorage) -> String {
    let (id, origin) = (json!(id), json!(storage.origin));
    let items = json!(json!(storage.items).to_string());
    format!(
        "if (window === top && location.origin === {origin}) {{
            let error = null;
            try {{
                const items = JSON.parse({items});
                for (const key of Object.keys(items)) {area}.setItem(key, items[key]);
            }} catch (e) {{ error = e.name; }}
            {BINDING}(JSON.stringify({{ id: {id}, page: {page}, error }}));
        }}"
    )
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

    fn written(tab: &mut Active, id: &str, error: Option<&str>) -> Option<String> {
        let payload = json!({ "id": id, "page": tab.page, "error": error }).to_string();
        let report = json!({ "name": BINDING, "payload": payload });
        tab.hear("Runtime.bindingCalled", &report)
    }

    fn thrown(tab: &mut Active, url: &str, class: &str) {
        let details = json!({
            "url": url, "lineNumber": 1,
            "exception": { "className": class, "description": "Error: secret text" },
        });
        let thrown = json!({ "exceptionDetails": details });
        assert_eq!(tab.hear("Runtime.exceptionThrown", &thrown), None);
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
        assert_eq!(written(&mut tab, "s1", None).as_deref(), Some("7"));
        // The document can come before the reply that names the script.
        assert_eq!(written(&mut tab, "s2", None), None);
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
        let late = json!({ "id": "s2", "page": 1, "error": null }).to_string();
        let late = json!({ "name": BINDING, "payload": late });
        tab.hear("Runtime.bindingCalled", &late);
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
        assert_eq!(gone.as_deref(), Some("7"), "it is not tried again");
        let url = tab.url("s2");
        thrown(&mut tab, &url, "SAMPLESECRET");
        let quota = Some("QuotaExceededError".to_owned());
        assert_eq!(errors(&tab), [quota, Some("Error at line 2".into())]);
        let again: Vec<_> = tab.restore().into_iter().map(|i| i.id).collect();
        assert_eq!(again, ["s2"], "a new page gets only what still applies");
    }

    #[test]
    fn a_page_cannot_pass_for_a_setup_script() {
        let script = json!({ "script": { "source": "x" } });
        let mut tab = active(json!([script, storage("local_storage")]));
        let other = Active::default().url("s1");
        for url in [
            "clast-setup:s1",
            "clast-setup:s1:",
            "clast-setup:s1:0",
            &other,
        ] {
            assert!(!tab.owns(url), "{url}");
            thrown(&mut tab, url, "TypeError");
        }
        // Storage reports from its own world alone.
        let url = tab.url("s2");
        thrown(&mut tab, &url, "TypeError");
        assert_eq!(errors(&tab), [None, None]);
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
