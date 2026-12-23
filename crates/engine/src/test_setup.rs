//! What waits in a tab for its next documents (#618).

use clast_browser_protocol::{
    CookieSameSite, MAX_SETUP_ITEMS, SetupCookie, SetupInfo, SetupItem, SetupKind, SetupStorage,
    TestSetup,
};

use crate::{Cookie, SameSite};

/// A change to a tab's setup, or a look at it.
#[derive(Debug, Clone)]
pub enum SetupChange {
    Add(SetupItem),
    /// One item by its id, or all of them.
    Remove(Option<String>),
    List,
}

#[derive(Debug, Clone, Default)]
pub struct Setup {
    /// In the order they apply. Never a cookie.
    items: Vec<Waiting>,
    /// How many the tab ever had: ids count on.
    added: u64,
}

#[derive(Debug, Clone)]
pub struct Waiting {
    pub id: String,
    pub item: SetupItem,
    pub error: Option<String>,
}

impl Setup {
    pub fn items(&self) -> &[Waiting] {
        &self.items
    }

    /// Adds an item that waits and answers its id.
    pub fn add(&mut self, item: SetupItem) -> Result<String, String> {
        if self.items.len() == MAX_SETUP_ITEMS {
            return Err(format!(
                "a tab has at most {MAX_SETUP_ITEMS} setup items; remove one first"
            ));
        }
        self.added += 1;
        let id = format!("s{}", self.added);
        self.items.push(Waiting {
            id: id.clone(),
            item,
            error: None,
        });
        Ok(id)
    }

    /// The ids `id` stands for: one, or with `None` all.
    pub fn named(&self, id: Option<&str>) -> Result<Vec<String>, String> {
        let ids = self.items.iter().map(|i| i.id.clone());
        let named: Vec<_> = ids.filter(|i| id.is_none_or(|id| id == i)).collect();
        match id.is_some() && named.is_empty() {
            true => Err("the tab has no setup item with this id".into()),
            false => Ok(named),
        }
    }

    pub fn remove(&mut self, id: &str) {
        self.items.retain(|i| i.id != id);
    }

    /// An item ran and ended with an error.
    pub fn failed(&mut self, id: &str, error: String) {
        if let Some(item) = self.items.iter_mut().find(|i| i.id == id) {
            item.error = Some(error);
        }
    }

    pub fn list(&self) -> TestSetup {
        TestSetup {
            items: self.items.iter().map(Waiting::info).collect(),
            added: None,
        }
    }
}

impl Waiting {
    fn info(&self) -> SetupInfo {
        let mut info = SetupInfo {
            id: self.id.clone(),
            kind: SetupKind::Script,
            origin: None,
            keys: Vec::new(),
            source_bytes: None,
            error: self.error.clone(),
        };
        let mut storage = |kind, storage: &SetupStorage| {
            info.kind = kind;
            info.origin = Some(storage.origin.clone());
            info.keys = storage.items.keys().cloned().collect();
        };
        match &self.item {
            SetupItem::LocalStorage(items) => storage(SetupKind::LocalStorage, items),
            SetupItem::SessionStorage(items) => storage(SetupKind::SessionStorage, items),
            SetupItem::Script(script) => {
                info.origin = script.origin.clone();
                info.source_bytes = Some(script.source.len() as u64);
            }
            SetupItem::Cookie(_) => {}
        }
        info
    }
}

impl From<&SetupCookie> for Cookie {
    fn from(cookie: &SetupCookie) -> Self {
        Self {
            name: cookie.name.clone(),
            value: cookie.value.clone(),
            domain: match &cookie.domain {
                Some(domain) => format!(".{domain}"),
                None => cookie.host().to_owned(),
            },
            path: cookie.path.clone().unwrap_or_else(|| "/".into()),
            expires: cookie.expires,
            secure: cookie.secure,
            http_only: cookie.http_only,
            same_site: cookie.same_site.map(|same_site| match same_site {
                CookieSameSite::Strict => SameSite::Strict,
                CookieSameSite::Lax => SameSite::Lax,
                CookieSameSite::None => SameSite::None,
            }),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use clast_browser_protocol::SetupScript;

    fn script() -> SetupItem {
        SetupItem::Script(SetupScript {
            source: "x".into(),
            origin: None,
        })
    }

    #[test]
    fn ids_count_on_and_a_tab_holds_a_bounded_number() {
        let mut setup = Setup::default();
        for _ in 0..MAX_SETUP_ITEMS {
            setup.add(script()).unwrap();
        }
        assert!(setup.add(script()).is_err());
        assert_eq!(setup.named(None).unwrap().len(), MAX_SETUP_ITEMS);
        assert_eq!(setup.named(Some("s2")).unwrap(), ["s2"]);
        setup.remove("s2");
        assert!(setup.named(Some("s2")).is_err());
        let next = format!("s{}", MAX_SETUP_ITEMS + 1);
        assert_eq!(setup.add(script()), Ok(next.clone()));
        assert_eq!(setup.list().items.last().unwrap().id, next);
    }
}
