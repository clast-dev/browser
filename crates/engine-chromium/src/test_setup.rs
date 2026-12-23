//! A tab's setup (#618) in Chromium's terms: each item is a script the
//! browser runs in new documents before the page's own.

use std::collections::HashMap;

use clast_browser_engine::test_setup::{Setup, Waiting};
use clast_browser_engine::{SetupItem, SetupScript, SetupStorage};
use serde_json::{Value, json};

pub(crate) const ADD: &str = "Page.addScriptToEvaluateOnNewDocument";
pub(crate) const REMOVE: &str = "Page.removeScriptToEvaluateOnNewDocument";

/// Where storage is written and reported: page scripts cannot reach it.
const WORLD: &str = "clast-setup";
const BINDING: &str = "__clastSetup";
/// Names a script of the setup in the errors it throws; its id follows.
const SCRIPT_URL: &str = "clast-setup:";

/// The setup of a loaded tab, with what the browser calls each item.
#[derive(Default)]
pub(crate) struct Active {
    pub setup: Setup,
    scripts: HashMap<String, String>,
}

impl Active {
    pub fn new(setup: Setup) -> Self {
        let scripts = HashMap::new();
        Self { setup, scripts }
    }

    /// The items a new page still has to be given.
    pub fn unwritten(&self) -> Vec<Waiting> {
        let tried = |i: &Waiting| i.error.is_some() && !matches!(i.item, SetupItem::Script(_));
        let items = self.setup.items().iter();
        items.filter(|i| !tried(i)).cloned().collect()
    }

    /// Notes the browser's name for the item `id`. False when the item is
    /// not waiting any more, so that its script must go.
    pub fn registered(&mut self, id: &str, script: &str) -> bool {
        let waits = self.unwritten().iter().any(|i| i.id == id);
        if waits {
            self.scripts.insert(id.to_owned(), script.to_owned());
        }
        waits
    }

    pub fn script(&self, id: &str) -> Option<&str> {
        self.scripts.get(id).map(String::as_str)
    }

    pub fn remove(&mut self, id: &str) {
        self.setup.remove(id);
        self.scripts.remove(id);
    }

    /// Takes an event of the tab's page. A storage item that was written has
    /// had its one time: answers its script, which must go before the page's
    /// next document.
    pub fn hear(&mut self, method: &str, params: &Value) -> Option<String> {
        match method {
            "Runtime.bindingCalled" if params["name"] == BINDING => {
                let report: Value = serde_json::from_str(params["payload"].as_str()?).ok()?;
                let id = report["id"].as_str()?;
                match report["error"].as_str() {
                    None => self.setup.remove(id),
                    Some(name) => self.setup.failed(id, class(name)),
                }
                self.scripts.remove(id)
            }
            "Runtime.exceptionThrown" => {
                let details = &params["exceptionDetails"];
                let id = details["url"].as_str()?.strip_prefix(SCRIPT_URL)?;
                self.setup.failed(id, thrown(details));
                None
            }
            _ => None,
        }
    }
}

/// What makes the browser run `item` in every new document.
pub(crate) fn commands(id: &str, item: &SetupItem) -> Vec<(&'static str, Value)> {
    let storage = |area: &str, storage: &SetupStorage| {
        let binding = json!({ "name": BINDING, "executionContextName": WORLD });
        let script = json!({ "source": write(id, area, storage), "worldName": WORLD });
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
                "if (window === top{only}) {}.call(window);\n//# sourceURL={SCRIPT_URL}{id}",
                function(script)
            );
            vec![(ADD, json!({ "source": source }))]
        }
        SetupItem::Cookie(_) => Vec::new(),
    }
}

/// Asks the browser to compile a script without running it.
pub(crate) fn compile(script: &SetupScript) -> Value {
    json!({ "expression": function(script), "sourceURL": "", "persistScript": false })
}

/// Why [`compile`] failed, without words of the source: V8 quotes them.
pub(crate) fn syntax_error(compiled: &Value) -> Option<String> {
    let details = compiled.get("exceptionDetails")?;
    let said = details["exception"]["description"].as_str();
    let line = said.unwrap_or("SyntaxError").lines().next()?;
    let end = line.find(['\'', '"', '`']).unwrap_or(line.len());
    let at = details["lineNumber"].as_u64().unwrap_or(0);
    Some(format!("{} at line {at} of source", line[..end].trim_end()))
}

/// The script as a function. Its source starts on the second line, so that
/// V8's lines, which count from 0, are those of the source from 1.
fn function(script: &SetupScript) -> String {
    format!("(function () {{\n{}\n}})", script.source)
}

fn write(id: &str, area: &str, storage: &SetupStorage) -> String {
    let (origin, items) = (json!(storage.origin), json!(storage.items));
    let id = json!(id);
    format!(
        "if (window === top && location.origin === {origin}) {{
            let error = null;
            try {{
                const items = JSON.parse({items});
                for (const key of Object.keys(items)) {area}.setItem(key, items[key]);
            }} catch (e) {{ error = e.name; }}
            {BINDING}(JSON.stringify({{ id: {id}, error }}));
        }}",
        items = json!(items.to_string()),
    )
}

/// The kind and place of an uncaught error. Its message stays in the tab's
/// console: it can quote what the script holds.
fn thrown(details: &Value) -> String {
    let name = details["exception"]["className"].as_str();
    let line = details["lineNumber"].as_u64().unwrap_or(0);
    format!("{} at line {line}", class(name.unwrap_or_default()))
}

/// `name` if it reads like an error class: a page's script chooses it.
fn class(name: &str) -> String {
    let reads = (1..=64).contains(&name.len()) && name.bytes().all(|b| b.is_ascii_alphanumeric());
    if reads { name } else { "Error" }.to_owned()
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

    fn storage() -> Value {
        json!({ "local_storage": { "origin": "http://a", "items": { "k": "v" } } })
    }

    fn report(id: &str, error: Option<&str>) -> Value {
        let payload = json!({ "id": id, "error": error }).to_string();
        json!({ "name": BINDING, "payload": payload })
    }

    #[test]
    fn storage_is_written_once_whichever_comes_first() {
        let mut tab = active(json!([storage(), storage()]));
        assert!(tab.registered("s1", "7"));
        let written = tab.hear("Runtime.bindingCalled", &report("s1", None));
        assert_eq!(written.as_deref(), Some("7"));
        // The document can come before the reply that names the script.
        let written = tab.hear("Runtime.bindingCalled", &report("s2", None));
        assert_eq!(written, None);
        assert!(!tab.registered("s2", "8"), "its script must go");
        assert!(tab.setup.items().is_empty());
    }

    #[test]
    fn a_failed_item_stays_listed_with_its_error() {
        let script = json!({ "script": { "source": "x" } });
        let mut tab = active(json!([storage(), script]));
        assert!(tab.registered("s1", "7"));
        let report = report("s1", Some("QuotaExceededError"));
        let gone = tab.hear("Runtime.bindingCalled", &report);
        assert_eq!(gone.as_deref(), Some("7"), "it is not tried again");
        let thrown = json!({ "exceptionDetails": {
            "url": "clast-setup:s2", "lineNumber": 3,
            "exception": { "className": "secret text", "description": "Error: secret text" },
        } });
        assert_eq!(tab.hear("Runtime.exceptionThrown", &thrown), None);
        let errors = tab.setup.list().items.into_iter().map(|i| i.error.unwrap());
        assert_eq!(
            errors.collect::<Vec<_>>(),
            ["QuotaExceededError", "Error at line 3"]
        );
        let again: Vec<_> = tab.unwritten().into_iter().map(|i| i.id).collect();
        assert_eq!(again, ["s2"], "a new page gets only what still applies");
    }

    #[test]
    fn a_syntax_error_quotes_no_source() {
        let compiled = json!({ "exceptionDetails": {
            "lineNumber": 2,
            "exception": { "description": "SyntaxError: Unexpected identifier 'hunter2'\n  at x" },
        } });
        assert_eq!(
            syntax_error(&compiled).unwrap(),
            "SyntaxError: Unexpected identifier at line 2 of source"
        );
        assert_eq!(syntax_error(&json!({ "scriptId": "1" })), None);
    }
}
