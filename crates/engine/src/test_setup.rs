//! What waits in a tab for its next documents (#618).

use clast_browser_protocol::{
    MAX_SETUP_ITEMS, SetupInfo, SetupItem, SetupKind, SetupLocation, SetupStorage, TestSetup,
};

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
    /// In the order they apply. Never a cookie or a permission.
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

/// Where a tab's pages are told they are.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Place {
    pub timezone: Option<String>,
    pub language: Option<String>,
    pub location: Option<SetupLocation>,
}

/// Whether `item` is part of the tab's [`Place`], which has one of each.
pub fn in_place(item: &SetupItem) -> bool {
    use SetupItem::{Language, Location, Timezone};
    matches!(item, Timezone(_) | Language(_) | Location(_))
}

impl Setup {
    pub fn place(&self) -> Place {
        let mut place = Place::default();
        for waiting in &self.items {
            match &waiting.item {
                SetupItem::Timezone(name) => place.timezone = Some(name.clone()),
                SetupItem::Language(tag) => place.language = Some(tag.clone()),
                SetupItem::Location(location) => place.location = Some(*location),
                _ => {}
            }
        }
        place
    }

    /// Takes the items of the [`Place`] of `other` for its own. The rest stays.
    pub fn take_place(&mut self, other: &Self) {
        let ids = |setup: &Self| -> Vec<String> {
            let place = setup.items.iter().filter(|i| in_place(&i.item));
            place.map(|i| i.id.clone()).collect()
        };
        if ids(self) != ids(other) {
            self.items.retain(|i| !in_place(&i.item));
            let place = other.items.iter().filter(|i| in_place(&i.item));
            self.items.extend(place.cloned());
        }
        self.added = self.added.max(other.added);
    }

    /// Removes what `id` names of the [`Place`], or with `None` all of it.
    pub fn leave_place(&mut self, id: Option<&str>) {
        (self.items).retain(|i| !in_place(&i.item) || id.is_some_and(|id| id != i.id));
    }

    pub fn items(&self) -> &[Waiting] {
        &self.items
    }

    /// Adds an item that waits and answers its id. A timezone, language or
    /// location replaces the one before.
    pub fn add(&mut self, item: SetupItem) -> Result<String, String> {
        if in_place(&item) {
            let same = std::mem::discriminant(&item);
            (self.items).retain(|i| std::mem::discriminant(&i.item) != same);
        }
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

    /// An item ran and ended, with an error or without.
    pub fn ended(&mut self, id: &str, error: Option<String>) {
        if let Some(item) = self.items.iter_mut().find(|i| i.id == id) {
            item.error = error;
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
            value: None,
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
            SetupItem::Timezone(name) => {
                info.kind = SetupKind::Timezone;
                info.value = Some(name.clone());
            }
            SetupItem::Language(tag) => {
                info.kind = SetupKind::Language;
                info.value = Some(tag.clone());
            }
            SetupItem::Location(at) => {
                info.kind = SetupKind::Location;
                let (latitude, longitude) = (at.latitude, at.longitude);
                let accuracy = at.accuracy();
                info.value = Some(format!("{latitude}, {longitude} within {accuracy} m"));
            }
            SetupItem::Cookie(_) | SetupItem::LocationPermission(_) => {}
        }
        info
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

    #[test]
    fn a_tab_has_one_timezone_and_gets_it_back() {
        let zone = |name: &str| SetupItem::Timezone(name.into());
        let mut setup = Setup::default();
        for _ in 1..MAX_SETUP_ITEMS {
            setup.add(script()).unwrap();
        }
        setup.add(zone("Asia/Tokyo")).unwrap();
        let before = setup.clone();
        setup.add(zone("Europe/Berlin")).unwrap();
        assert_eq!(setup.items().len(), MAX_SETUP_ITEMS);
        assert_eq!(setup.place().timezone.as_deref(), Some("Europe/Berlin"));
        setup.remove("s1");
        setup.take_place(&before);
        assert_eq!(setup.place(), before.place());
        assert_eq!(setup.items().len(), MAX_SETUP_ITEMS - 1);
        // The same timezone again is an item of its own.
        let mut again = setup.clone();
        let id = again.add(zone("Asia/Tokyo")).unwrap();
        setup.take_place(&again);
        assert_eq!(setup.list().items.last().unwrap().id, id);
        setup.leave_place(Some("s2"));
        assert_eq!(setup.items().len(), MAX_SETUP_ITEMS - 1, "a script");
        setup.leave_place(None);
        assert_eq!(setup.place(), Place::default());
        let next = format!("s{}", MAX_SETUP_ITEMS + 3);
        assert_eq!(setup.add(zone("UTC")), Ok(next));
    }
}
