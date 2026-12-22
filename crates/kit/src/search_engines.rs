//! The search engines a person added and the ones found on sites (#415).
//!
//! They live in `search-engines.json` beside `settings.toml`, whose
//! `search.engine` still names the default: a preset, or a URL template,
//! which may be one of these engines'. A section in `settings.toml` would
//! keep an older service from starting.
//!
//! A found engine shows which site was visited, so clearing the history
//! takes the ones the person never enabled along.

use std::path::{Path, PathBuf};
use std::time::Duration;

use clast_browser_sdk::HistoryEntry;
use clast_browser_sdk::settings::{self, Key, SEARCH_ENGINES};
use serde_json::{Map, Value, json};
use url::Url;

use crate::address_prefix;
use crate::search::search_url;

const FILE_NAME: &str = "search-engines.json";
const MAX_NAME: usize = 60;
const MAX_KEYWORD: usize = 20;
/// Found engines kept while not enabled; the oldest go first.
const MAX_FOUND: usize = 50;
const MAX_DESCRIPTION: u64 = 64 * 1024;
const DESCRIPTION_TIMEOUT: Duration = Duration::from_secs(5);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum State {
    Active,
    /// Found on a site at this time (ms), and not enabled yet.
    Found(u64),
    /// Found at this time and removed: visiting the site again must not
    /// bring it back.
    Removed(u64),
}

/// What a person can edit. The URL identifies the engine.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Fields {
    pub name: String,
    /// An http(s) address with `%s` for the query.
    pub url: String,
    pub keyword: String,
    /// An OpenSearch suggestions address with `%s`, or empty.
    pub suggest: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Engine {
    pub fields: Fields,
    pub state: State,
}

impl Engine {
    fn read(value: &Value) -> Option<Self> {
        let text = |key: &str| value.get(key).and_then(Value::as_str).unwrap_or_default();
        let at = value.get("found_at").and_then(Value::as_u64).unwrap_or(0);
        let fields = Fields {
            name: text("name").into(),
            url: text("url").into(),
            keyword: text("keyword").into(),
            suggest: text("suggest").into(),
        };
        template(&fields.url, "URL").ok()?;
        Some(Self {
            fields,
            state: match text("state") {
                "active" => State::Active,
                "found" => State::Found(at),
                "removed" => State::Removed(at),
                _ => return None,
            },
        })
    }

    fn write(&self) -> Value {
        let (state, at) = match self.state {
            State::Active => ("active", None),
            State::Found(at) => ("found", Some(at)),
            State::Removed(at) => ("removed", Some(at)),
        };
        let mut value = Map::new();
        for (key, text) in [
            ("name", self.fields.name.as_str()),
            ("url", &self.fields.url),
            ("keyword", &self.fields.keyword),
            ("suggest", &self.fields.suggest),
            ("state", state),
        ] {
            if !text.is_empty() {
                value.insert(key.into(), text.into());
            }
        }
        if let Some(at) = at {
            value.insert("found_at".into(), at.into());
        }
        Value::Object(value)
    }

    pub fn active(&self) -> bool {
        self.state == State::Active
    }
}

pub fn path(state_dir: &Path) -> PathBuf {
    state_dir.join(FILE_NAME)
}

/// The file: every engine, removed ones included, and when the history was
/// last cleared (ms).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct Stored {
    engines: Vec<Engine>,
    cleared_at: u64,
}

/// Every engine in the file, removed ones included.
pub fn load(state_dir: &Path) -> Result<Vec<Engine>, String> {
    read(state_dir).map(|stored| stored.engines)
}

fn read(state_dir: &Path) -> Result<Stored, String> {
    let path = path(state_dir);
    let unreadable = |error: String| format!("{} cannot be read: {error}", path.display());
    let text = match std::fs::read_to_string(&path) {
        Ok(text) => text,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Stored::default()),
        Err(error) => return Err(unreadable(error.to_string())),
    };
    let file: Value = serde_json::from_str(&text).map_err(|e| unreadable(e.to_string()))?;
    let engines = file
        .get("engines")
        .and_then(Value::as_array)
        .ok_or_else(|| unreadable("it has no list of engines".into()))?
        .iter()
        .map(|engine| {
            Engine::read(engine).ok_or_else(|| unreadable(format!("bad engine {engine}")))
        })
        .collect::<Result<_, _>>()?;
    let cleared_at = file.get("cleared_at").and_then(Value::as_u64).unwrap_or(0);
    Ok(Stored {
        engines,
        cleared_at,
    })
}

/// What the address bar searches with, read at each edit and search so a
/// change applies at once.
#[derive(Clone, Debug)]
pub struct Engines {
    /// `search.engine`: a preset or a URL template.
    pub default: String,
    pub active: Vec<Engine>,
}

impl Engines {
    pub fn read(state_dir: Option<&Path>) -> Self {
        Self {
            default: crate::search::search_engine(state_dir),
            active: active(state_dir),
        }
    }

    /// The default, when it is one of the person's engines.
    pub fn active_default(&self) -> Option<&Fields> {
        let mut fields = self.active.iter().map(|engine| &engine.fields);
        fields.find(|fields| fields.url == self.default)
    }
}

/// The engines a search can use; none without a readable file.
fn active(state_dir: Option<&Path>) -> Vec<Engine> {
    let mut engines = state_dir.and_then(|dir| load(dir).ok()).unwrap_or_default();
    engines.retain(Engine::active);
    engines
}

fn update(
    state_dir: &Path,
    change: impl FnOnce(&mut Vec<Engine>) -> Result<(), String>,
) -> Result<(), String> {
    update_stored(state_dir, |stored| change(&mut stored.engines))
}

/// Runs `change` on the file's content under a lock, so two windows keep
/// each other's edits. A file that cannot be read stays as it is.
fn update_stored(
    state_dir: &Path,
    change: impl FnOnce(&mut Stored) -> Result<(), String>,
) -> Result<(), String> {
    let path = path(state_dir);
    let write = |stored: &Stored| {
        let engines: Vec<_> = stored.engines.iter().map(Engine::write).collect();
        let mut file = json!({ "version": 1, "engines": engines });
        if stored.cleared_at > 0 {
            file["cleared_at"] = stored.cleared_at.into();
        }
        let text = format!("{file:#}\n");
        let tmp = path.with_extension(format!("json.{}.tmp", std::process::id()));
        std::fs::write(&tmp, text)
            .and_then(|()| std::fs::rename(&tmp, &path))
            .inspect_err(|_| {
                let _ = std::fs::remove_file(&tmp);
            })
    };
    let lock = std::fs::File::create(path.with_extension("json.lock"))
        .and_then(|lock| lock.lock().map(|()| lock))
        .map_err(|e| e.to_string())?;
    let before = read(state_dir)?;
    let mut stored = before.clone();
    change(&mut stored)?;
    if stored != before {
        write(&stored).map_err(|e| e.to_string())?;
    }
    drop(lock);
    Ok(())
}

/// An http(s) address with `%s` after its host, so a query cannot choose
/// where it is sent.
fn template(text: &str, what: &str) -> Result<Url, String> {
    let error = || format!("The {what} needs to be an http(s) address with %s for the query.");
    let url = Url::parse(&text.replace("%s", "clastquery")).map_err(|_| error())?;
    let host = url.host_str().ok_or_else(error)?;
    let in_authority = [host, url.username(), url.password().unwrap_or_default()]
        .iter()
        .any(|part| part.contains("clastquery"));
    if !matches!(url.scheme(), "http" | "https") || !text.contains("%s") || in_authority {
        return Err(error());
    }
    Ok(url)
}

/// `text` with the lowercase `http(s)://` that `search.engine` wants, which
/// the URL parser does not insist on.
fn spelled(text: &str, url: &Url) -> String {
    let rest = text.split_once(':').map_or(text, |(_, rest)| rest);
    format!(
        "{}://{}",
        url.scheme(),
        rest.trim_start_matches(['/', '\\'])
    )
}

fn same(a: &str, b: &str) -> bool {
    a.to_lowercase() == b.to_lowercase()
}

/// `fields` as they will be kept, or why they cannot be. `own` is the URL
/// of the engine being edited, whose own values are free.
fn checked(engines: &[Engine], fields: &Fields, own: Option<&str>) -> Result<Fields, String> {
    let mut fields = Fields {
        name: fields.name.trim().into(),
        url: fields.url.trim().into(),
        keyword: fields.keyword.trim().into(),
        suggest: fields.suggest.trim().into(),
    };
    if fields.name.is_empty() {
        return Err("Give the engine a name.".into());
    }
    if fields.name.chars().count() > MAX_NAME || fields.name.chars().any(char::is_control) {
        return Err(format!(
            "A name is one line of at most {MAX_NAME} characters."
        ));
    }
    fields.url = spelled(&fields.url, &template(&fields.url, "URL")?);
    if !fields.suggest.is_empty() {
        fields.suggest = spelled(
            &fields.suggest,
            &template(&fields.suggest, "suggestions URL")?,
        );
    }
    let keyword = &fields.keyword;
    if keyword.chars().count() > MAX_KEYWORD
        || !keyword
            .chars()
            .all(|c| c.is_alphanumeric() || matches!(c, '-' | '_'))
    {
        return Err(format!(
            "A keyword is one word of at most {MAX_KEYWORD} letters, digits, - or _."
        ));
    }
    if !keyword.is_empty() && address_prefix::parse(&format!("{keyword}:"), &[]).is_some() {
        return Err(format!("{keyword} is an address bar prefix already."));
    }
    let mut others = engines
        .iter()
        .filter(|engine| !matches!(engine.state, State::Removed(_)))
        .filter(|engine| own != Some(engine.fields.url.as_str()));
    if SEARCH_ENGINES.iter().any(|name| same(name, &fields.name)) {
        return Err(format!("{} is a built-in engine already.", fields.name));
    }
    if let Some(other) = others.find(|other| {
        other.fields.url == fields.url
            || same(&other.fields.name, &fields.name)
            || (!keyword.is_empty() && same(&other.fields.keyword, keyword))
    }) {
        let what = if other.fields.url == fields.url {
            "URL"
        } else if same(&other.fields.name, &fields.name) {
            "name"
        } else {
            "keyword"
        };
        return Err(format!("{} has this {what} already.", other.fields.name));
    }
    Ok(fields)
}

/// Adds an engine, or changes the one at URL `own`, which enables a found
/// one. The default stays the default under a new URL.
pub fn save(state_dir: &Path, own: Option<&str>, fields: &Fields) -> Result<(), String> {
    let mut url = String::new();
    update(state_dir, |engines| {
        let fields = checked(engines, fields, own)?;
        url.clone_from(&fields.url);
        // A removed engine of this URL is the person's again.
        engines.retain(|e| !(matches!(e.state, State::Removed(_)) && e.fields.url == fields.url));
        match own {
            Some(own) => {
                *position(engines, own)? = Engine {
                    fields,
                    state: State::Active,
                }
            }
            None => engines.push(Engine {
                fields,
                state: State::Active,
            }),
        }
        Ok(())
    })?;
    match own {
        Some(own) if own != url && default_engine(state_dir) == own => set_default(state_dir, &url),
        _ => Ok(()),
    }
}

fn position<'a>(engines: &'a mut [Engine], url: &str) -> Result<&'a mut Engine, String> {
    engines
        .iter_mut()
        .find(|engine| engine.fields.url == url && !matches!(engine.state, State::Removed(_)))
        .ok_or_else(|| "This engine is no longer in the list.".to_owned())
}

/// Removes an engine. The default goes back to the built-in one first, so
/// no search still uses an engine the list does not show.
pub fn remove(state_dir: &Path, url: &str, now_ms: u64) -> Result<(), String> {
    if default_engine(state_dir) == url {
        set_default(state_dir, Key::SearchEngine.default_text())?;
    }
    update(state_dir, |engines| {
        let engine = position(engines, url)?;
        engine.state = State::Removed(match engine.state {
            State::Found(at) | State::Removed(at) => at,
            State::Active => now_ms,
        });
        Ok(())
    })
}

/// Makes a preset or an engine's URL the default.
pub fn set_default(state_dir: &Path, engine: &str) -> Result<(), String> {
    settings::set(state_dir, Key::SearchEngine.name(), engine).map_err(|e| e.to_string())
}

fn default_engine(state_dir: &Path) -> String {
    crate::search::search_engine(Some(state_dir))
}

/// Forgets the engines found at or after `since` (or all of them) that the
/// person did not enable, as clearing the history does with visits. A
/// description still being read for a visit before `now_ms` is not added.
pub fn forget_found(state_dir: &Path, since: Option<u64>, now_ms: u64) -> Result<(), String> {
    update_stored(state_dir, |stored| {
        stored.cleared_at = now_ms;
        stored.engines.retain(|engine| match engine.state {
            State::Active => true,
            State::Found(at) | State::Removed(at) => since.is_some_and(|since| at < since),
        });
        Ok(())
    })
}

/// Where to read the description a page links to: `href` on the page's own
/// origin. `None` too when an engine of that origin is built in or in the
/// list, removed ones included, so a site is asked once.
pub fn description_url(engines: &[Engine], page: &str, href: &str) -> Option<Url> {
    let page = Url::parse(page).ok()?;
    let url = page.join(href).ok()?;
    let own = engines.iter().map(|engine| engine.fields.url.clone());
    let built_in = SEARCH_ENGINES.map(|preset| search_url(preset, ""));
    let known = own
        .chain(built_in)
        .any(|engine| Url::parse(&engine).is_ok_and(|known| known.origin() == page.origin()));
    (matches!(page.scheme(), "http" | "https") && url.origin() == page.origin() && !known)
        .then_some(url)
}

/// When the person last visited `origin`, going by the history. An agent's
/// visits are attributed to it there, or not stored.
pub fn last_visit(history: &[HistoryEntry], origin: &url::Origin) -> Option<u64> {
    history
        .iter()
        .filter(|visit| visit.agent.is_none())
        .filter(|visit| Url::parse(&visit.url).is_ok_and(|url| url.origin() == *origin))
        .map(|visit| visit.at)
        .max()
}

/// Reads the description at `url` without cookies and adds its engine as
/// found by the visit at `visited_at` (ms). Blocks; returns whether the
/// list has a new engine.
pub fn discover(state_dir: &Path, url: &Url, visited_at: u64) -> Result<bool, String> {
    let agent: ureq::Agent = ureq::Agent::config_builder()
        .timeout_global(Some(DESCRIPTION_TIMEOUT))
        // Another origin must not answer for this one.
        .max_redirects(0)
        .build()
        .into();
    let text = agent
        .get(url.as_str())
        .call()
        .and_then(|reply| {
            reply
                .into_body()
                .with_config()
                .limit(MAX_DESCRIPTION)
                .read_to_string()
        })
        .map_err(|e| e.to_string())?;
    let Some(fields) = parse_description(&text, url) else {
        return Ok(false);
    };
    let mut added = false;
    update_stored(state_dir, |stored| {
        // The history this visit was in may be gone by now.
        added = visited_at > stored.cleared_at
            && add_found(&mut stored.engines, fields, url, visited_at);
        Ok(())
    })?;
    Ok(added)
}

fn add_found(engines: &mut Vec<Engine>, mut fields: Fields, site: &Url, visited_at: u64) -> bool {
    // Another tab may have added the site since the caller looked.
    if description_url(engines, site.as_str(), "").is_none() {
        return false;
    }
    if checked(engines, &fields, None).is_err() {
        // Two sites may give the same name; the host tells them apart.
        fields.name = site.host_str().unwrap_or_default().into();
    }
    let Ok(fields) = checked(engines, &fields, None) else {
        return false;
    };
    engines.push(Engine {
        fields,
        state: State::Found(visited_at),
    });
    let found = |engine: &Engine| matches!(engine.state, State::Found(_));
    if engines.iter().filter(|engine| found(engine)).count() > MAX_FOUND
        && let Some(oldest) = engines.iter().position(found)
    {
        engines.remove(oldest);
    }
    true
}

/// The engine an OpenSearch description names, when it searches the origin
/// of `site` with a GET address.
fn parse_description(text: &str, site: &Url) -> Option<Fields> {
    // roxmltree refuses a DTD, so no entity can expand.
    let document = roxmltree::Document::parse(text.trim_start_matches('\u{feff}').trim()).ok()?;
    let root = document.root_element();
    if root.tag_name().name() != "OpenSearchDescription" {
        return None;
    }
    let address = |kind: &str| {
        root.children()
            .filter(|node| node.tag_name().name() == "Url")
            .filter(|node| node.attribute("type") == Some(kind))
            .filter(|node| {
                node.attribute("method")
                    .is_none_or(|method| method.eq_ignore_ascii_case("get"))
            })
            .find_map(|node| {
                let url = fill_template(node.attribute("template")?)?;
                (template(&url, "URL").ok()?.origin() == site.origin()).then_some(url)
            })
    };
    let name = root
        .children()
        .find(|node| node.tag_name().name() == "ShortName")
        .and_then(|node| node.text())
        .unwrap_or_default();
    let name = name.split_whitespace().collect::<Vec<_>>().join(" ");
    Some(Fields {
        name: name.chars().take(MAX_NAME).collect(),
        url: address("text/html")?,
        keyword: String::new(),
        suggest: address("application/x-suggestions+json").unwrap_or_default(),
    })
}

/// An OpenSearch template with `%s` for `{searchTerms}`, usual values for
/// the other parameters a search needs, and nothing for optional parameters.
/// `None` when it wants something else.
fn fill_template(template: &str) -> Option<String> {
    if template.contains("%s") {
        return None;
    }
    let mut out = String::new();
    let mut rest = template.trim();
    while let Some((before, after)) = rest.split_once('{') {
        let (name, after) = after.split_once('}')?;
        out.push_str(before);
        out.push_str(match name {
            "searchTerms" => "%s",
            "startIndex" | "startPage" => "1",
            "inputEncoding" | "outputEncoding" => "UTF-8",
            "count" => "20",
            "language" => "*",
            optional if optional.ends_with('?') => "",
            _ => return None,
        });
        rest = after;
    }
    out.push_str(rest);
    out.contains("%s").then_some(out)
}

#[cfg(test)]
mod tests {
    use std::io::{BufRead, BufReader, Write};
    use std::net::TcpListener;

    use super::*;

    fn fields(name: &str, url: &str, keyword: &str) -> Fields {
        Fields {
            name: name.into(),
            url: url.into(),
            keyword: keyword.into(),
            suggest: String::new(),
        }
    }

    const WIKI: &str = "https://wiki.example/w?search=%s";

    fn description(template: &str) -> String {
        format!(
            r#"<?xml version="1.0"?>
<OpenSearchDescription xmlns="http://a9.com/-/spec/opensearch/1.1/">
  <ShortName>Example  Wiki</ShortName>
  <Url type="application/x-suggestions+json" template="https://wiki.example/suggest?q={{searchTerms}}"/>
  <Url type="text/html" method="get" template="{template}"/>
</OpenSearchDescription>"#
        )
    }

    #[test]
    fn a_url_needs_the_query_after_its_host() {
        let dir = tempfile::tempdir().unwrap();
        for bad in [
            "",
            "https://wiki.example/",
            "wiki.example/?q=%s",
            "ftp://wiki.example/%s",
            "javascript:alert('%s')",
            "https://%s.example/",
            "https://%s/",
            "https://%s@wiki.example/",
        ] {
            let error = save(dir.path(), None, &fields("Wiki", bad, "")).unwrap_err();
            assert!(error.contains("%s"), "{bad}: {error}");
        }
        let mut engine = fields("Wiki", WIKI, "w");
        engine.suggest = "https://wiki.example/suggest".into();
        assert!(save(dir.path(), None, &engine).is_err());
        assert!(!path(dir.path()).exists());
        save(dir.path(), None, &fields(" Wiki ", WIKI, " w ")).unwrap();
        assert_eq!(
            load(dir.path()).unwrap(),
            [Engine {
                fields: fields("Wiki", WIKI, "w"),
                state: State::Active
            }]
        );
    }

    #[test]
    fn names_urls_and_keywords_are_unique_and_keywords_are_one_word() {
        let dir = tempfile::tempdir().unwrap();
        let other = "https://other.example/?q=%s";
        save(dir.path(), None, &fields("Wiki", WIKI, "w")).unwrap();
        for (engine, why) in [
            (fields("Other", other, "W"), "keyword"),
            (fields("WIKI", other, "o"), "name"),
            (fields("Other", WIKI, "o"), "URL"),
            (fields("Google", other, "o"), "built-in"),
            (fields("Other", other, "two words"), "one word"),
            (fields("Other", other, "a.b"), "one word"),
            (fields("Other", other, "ch"), "prefix"),
            (fields("Other", other, "Settings"), "prefix"),
            (fields(" ", other, "o"), "name"),
        ] {
            let error = save(dir.path(), None, &engine).unwrap_err();
            assert!(error.contains(why), "{engine:?}: {error}");
        }
        save(dir.path(), None, &fields("Other", other, "")).unwrap();
        // Its own name, keyword and URL are free for the edited engine.
        save(dir.path(), Some(WIKI), &fields("Wiki", WIKI, "wiki")).unwrap();
        assert!(save(dir.path(), Some(WIKI), &fields("Other", WIKI, "")).is_err());
    }

    #[test]
    fn the_default_follows_its_engine() {
        let dir = tempfile::tempdir().unwrap();
        // What the single value held before there was a list.
        settings::set(dir.path(), "search.engine", "kagi").unwrap();
        save(dir.path(), None, &fields("Wiki", WIKI, "w")).unwrap();
        assert_eq!(default_engine(dir.path()), "kagi");
        remove(dir.path(), WIKI, 5).unwrap();
        assert_eq!(default_engine(dir.path()), "kagi");

        save(dir.path(), None, &fields("Wiki", WIKI, "w")).unwrap();
        set_default(dir.path(), WIKI).unwrap();
        let moved = "https://wiki.example/new?q=%s";
        save(dir.path(), Some(WIKI), &fields("Wiki", moved, "w")).unwrap();
        assert_eq!(default_engine(dir.path()), moved);
        remove(dir.path(), moved, 5).unwrap();
        assert_eq!(default_engine(dir.path()), "google");
        assert!(active(Some(dir.path())).is_empty());
    }

    #[test]
    fn every_accepted_url_can_be_the_default() {
        let dir = tempfile::tempdir().unwrap();
        for (n, text) in ["HTTPS://Wiki.example/?q=%s", "https:wiki.example/a?q=%s"]
            .into_iter()
            .enumerate()
        {
            save(dir.path(), None, &fields(&format!("Wiki {n}"), text, "")).unwrap();
            let url = load(dir.path()).unwrap()[n].fields.url.clone();
            set_default(dir.path(), &url).unwrap();
            assert_eq!(default_engine(dir.path()), url);
        }
    }

    #[test]
    fn only_the_persons_visits_to_the_origin_count() {
        let visit = |url: &str, at: u64, agent: Option<&str>| HistoryEntry {
            id: at.to_string(),
            url: url.into(),
            title: String::new(),
            at,
            agent: agent.map(Into::into),
            app_grant: None,
        };
        let origin = Url::parse("https://wiki.example/o.xml").unwrap().origin();
        let agents = [
            visit("https://wiki.example/a", 9, Some("w1")),
            visit("https://other.example/?u=https://wiki.example", 8, None),
        ];
        assert_eq!(last_visit(&agents, &origin), None);
        let mut history = agents.to_vec();
        history.push(visit("https://wiki.example/b#c", 5, None));
        history.push(visit("https://wiki.example/a", 3, None));
        assert_eq!(last_visit(&history, &origin), Some(5));
    }

    #[test]
    fn an_unreadable_file_is_reported_and_kept() {
        let dir = tempfile::tempdir().unwrap();
        for text in ["{", "{}", r#"{"engines":[{"name":"x"}]}"#] {
            std::fs::write(path(dir.path()), text).unwrap();
            assert!(load(dir.path()).is_err(), "{text}");
            assert!(save(dir.path(), None, &fields("Wiki", WIKI, "")).is_err());
            assert_eq!(std::fs::read_to_string(path(dir.path())).unwrap(), text);
            assert!(active(Some(dir.path())).is_empty());
        }
    }

    #[test]
    fn a_description_counts_only_for_its_own_origin() {
        let site = Url::parse("https://wiki.example/opensearch.xml").unwrap();
        let found = parse_description(
            &description(
                "https://wiki.example/w?q={searchTerms}&amp;p={startPage?}&amp;n={startIndex}&amp;l={language}",
            ),
            &site,
        )
        .unwrap();
        assert_eq!(found.name, "Example Wiki");
        assert_eq!(found.url, "https://wiki.example/w?q=%s&p=&n=1&l=*");
        assert_eq!(found.suggest, "https://wiki.example/suggest?q=%s");
        for bad in [
            "https://other.example/?q={searchTerms}",
            "http://wiki.example/?q={searchTerms}",
            "https://wiki.example:8443/?q={searchTerms}",
            "https://{searchTerms}.example/",
            "https://wiki.example/",
            "https://wiki.example/?q={searchTerms}&amp;x={ext:unknown}",
            "https://wiki.example/?q={searchTerms",
            "/w?q={searchTerms}",
        ] {
            assert_eq!(parse_description(&description(bad), &site), None, "{bad}");
        }
        let post =
            description("https://wiki.example/?q={searchTerms}").replace("\"get\"", "\"post\"");
        assert_eq!(parse_description(&post, &site), None);
        let bomb = format!(
            "<!DOCTYPE x [<!ENTITY a \"aaaa\">]>{}",
            description("https://wiki.example/?q={searchTerms}")
                .replace("<?xml version=\"1.0\"?>", "")
        );
        assert_eq!(parse_description(&bomb, &site), None);
        assert_eq!(parse_description("<html></html>", &site), None);
    }

    #[test]
    fn a_page_may_only_point_at_its_own_origin_and_is_asked_once() {
        let page = "https://wiki.example/page";
        let url =
            |engines: &[Engine], page, href| description_url(engines, page, href).map(String::from);
        assert_eq!(
            url(&[], page, "/opensearch.xml").as_deref(),
            Some("https://wiki.example/opensearch.xml")
        );
        for href in [
            "https://other.example/o.xml",
            "//other.example/o.xml",
            "http://localhost:8080/admin",
            "file:///etc/passwd",
        ] {
            assert_eq!(url(&[], page, href), None, "{href}");
        }
        assert_eq!(url(&[], "about:blank", "/o.xml"), None);
        assert_eq!(url(&[], "https://duckduckgo.com/about", "/o.xml"), None);
        for state in [State::Active, State::Found(1), State::Removed(1)] {
            let known = [Engine {
                fields: fields("Wiki", WIKI, ""),
                state,
            }];
            assert_eq!(url(&known, page, "/o.xml"), None, "{state:?}");
        }
    }

    #[test]
    fn found_engines_wait_are_capped_and_go_with_the_history() {
        let mut engines = Vec::new();
        let site = |n: usize| Url::parse(&format!("https://s{n}.example/o.xml")).unwrap();
        let add = |engines: &mut Vec<Engine>, n: usize| {
            let engine = fields("Search", &format!("https://s{n}.example/?q=%s"), "");
            add_found(engines, engine, &site(n), n as u64)
        };
        for n in 0..=MAX_FOUND {
            assert!(add(&mut engines, n));
        }
        assert!(!add(&mut engines, MAX_FOUND), "the site is in the list");
        assert_eq!(engines.len(), MAX_FOUND);
        assert_eq!(engines[0].fields.name, "s1.example", "a taken name");

        let dir = tempfile::tempdir().unwrap();
        update(dir.path(), |list| {
            *list = engines;
            Ok(())
        })
        .unwrap();
        assert!(active(Some(dir.path())).is_empty());
        let url = |n: usize| format!("https://s{n}.example/?q=%s");
        let s3 = load(dir.path()).unwrap()[2].fields.clone();
        assert_eq!(s3.url, url(3));
        save(dir.path(), Some(&url(3)), &s3).unwrap();
        remove(dir.path(), &url(4), 99).unwrap();
        forget_found(dir.path(), Some(6), 100).unwrap();
        assert_eq!(load(dir.path()).unwrap().len(), 5, "s1 to s5");
        forget_found(dir.path(), None, 100).unwrap();
        let left = load(dir.path()).unwrap();
        assert_eq!(left.len(), 1);
        assert_eq!(left[0].fields.url, url(3));
    }

    #[test]
    fn a_site_is_read_over_http_and_a_redirect_is_not_followed() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let origin = format!("http://{}", listener.local_addr().unwrap());
        let body = description(&format!("{origin}/find?q={{searchTerms}}"));
        let server = std::thread::spawn(move || {
            for _ in 0..3 {
                let (mut stream, _) = listener.accept().unwrap();
                let mut request = String::new();
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                reader.read_line(&mut request).unwrap();
                let mut header = String::new();
                while reader.read_line(&mut header).unwrap() > 2 {
                    assert!(!header.to_lowercase().starts_with("cookie"));
                    header.clear();
                }
                let reply = if request.starts_with("GET /moved") {
                    "HTTP/1.1 302 Found\r\nLocation: /o.xml\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_owned()
                } else {
                    format!(
                        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    )
                };
                stream.write_all(reply.as_bytes()).unwrap();
            }
        });
        let dir = tempfile::tempdir().unwrap();
        let url = |path: &str| Url::parse(&format!("{origin}{path}")).unwrap();
        assert!(!matches!(discover(dir.path(), &url("/moved"), 7), Ok(true)));
        // The history was cleared while the description was on its way.
        forget_found(dir.path(), None, 6).unwrap();
        assert_eq!(discover(dir.path(), &url("/o.xml"), 6), Ok(false));
        assert!(load(dir.path()).unwrap().is_empty());
        assert_eq!(discover(dir.path(), &url("/o.xml"), 7), Ok(true));
        server.join().unwrap();
        let engines = load(dir.path()).unwrap();
        assert_eq!(engines.len(), 1);
        assert_eq!(engines[0].state, State::Found(7));
        assert_eq!(engines[0].fields.url, format!("{origin}/find?q=%s"));
        // The description names another origin for suggestions.
        assert_eq!(engines[0].fields.suggest, "");
    }
}
