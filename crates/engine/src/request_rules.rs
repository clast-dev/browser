//! A tab's request rules (#617): which of them applies to a request.

use clast_browser_protocol::{
    MAX_REQUEST_RULES, RequestAction, RequestRule, RequestRules, RuleInfo, RuleKind,
};

/// A change to a tab's rules, or a look at them.
#[derive(Debug, Clone)]
pub enum RuleChange {
    Add(RequestRule),
    /// One rule by its id, or all of them.
    Remove(Option<String>),
    List,
}

#[derive(Debug, Clone, Default)]
pub struct Rules {
    /// The newest last.
    rules: Vec<Active>,
    /// How many the tab ever had: ids count on.
    added: u64,
}

#[derive(Debug, Clone)]
struct Active {
    id: String,
    rule: RequestRule,
    matched: u64,
}

impl Rules {
    pub fn is_empty(&self) -> bool {
        self.rules.is_empty()
    }

    /// Makes `change` and answers the rules after it. A refused change
    /// changes nothing: the error says why.
    pub fn change(&mut self, change: RuleChange) -> Result<RequestRules, String> {
        let mut added = None;
        match change {
            RuleChange::Add(rule) => {
                let rule = rule.checked()?;
                if self.rules.len() == MAX_REQUEST_RULES {
                    return Err(format!("a tab has at most {MAX_REQUEST_RULES} rules"));
                }
                self.added += 1;
                let id = format!("r{}", self.added);
                added = Some(id.clone());
                self.rules.push(Active {
                    id,
                    rule,
                    matched: 0,
                });
            }
            RuleChange::Remove(None) => self.rules.clear(),
            RuleChange::Remove(Some(id)) => {
                let Some(at) = self.rules.iter().position(|r| r.id == id) else {
                    return Err("the tab has no rule with this id".into());
                };
                self.rules.remove(at);
            }
            RuleChange::List => {}
        }
        Ok(RequestRules {
            added,
            ..self.list()
        })
    }

    pub fn list(&self) -> RequestRules {
        RequestRules {
            rules: self.rules.iter().rev().map(Active::info).collect(),
            added: None,
        }
    }

    /// What happens to a request, if a rule matches it: the newest does.
    /// `url` has no fragment.
    pub fn apply(&mut self, method: &str, url: &str) -> Option<&RequestAction> {
        let applies = |r: &&mut Active| {
            let wanted = r.rule.method.as_deref();
            wanted.is_none_or(|m| m.eq_ignore_ascii_case(method)) && matches(&r.rule.url, url)
        };
        let rule = self.rules.iter_mut().rev().find(applies)?;
        rule.matched += 1;
        Some(&rule.rule.action)
    }
}

impl Active {
    fn info(&self) -> RuleInfo {
        let mut info = RuleInfo {
            id: self.id.clone(),
            url: self.rule.url.clone(),
            method: self.rule.method.clone(),
            kind: RuleKind::Block,
            status: None,
            set_headers: Vec::new(),
            remove_headers: Vec::new(),
            body_bytes: None,
            matched: self.matched,
        };
        match &self.rule.action {
            RequestAction::Block => {}
            RequestAction::Mock(mock) => {
                info.kind = RuleKind::Mock;
                info.status = Some(mock.status);
                info.set_headers = mock.headers.keys().cloned().collect();
                info.body_bytes = Some(mock.body.len() as u64);
            }
            RequestAction::Modify(modify) => {
                info.kind = RuleKind::Modify;
                info.set_headers = modify.set_headers.keys().cloned().collect();
                info.remove_headers = modify.remove_headers.clone();
                info.body_bytes = modify.body.as_ref().map(|b| b.len() as u64);
            }
        }
        info
    }
}

/// Whether `pattern` covers all of `url`; `*` stands for any text.
fn matches(pattern: &str, url: &str) -> bool {
    let Some((start, rest)) = pattern.split_once('*') else {
        return pattern == url;
    };
    let Some(mut url) = url.strip_prefix(start) else {
        return false;
    };
    let (middle, end) = rest.rsplit_once('*').unwrap_or(("", rest));
    // The first place each part fits leaves the most for the ones after it.
    for part in middle.split('*') {
        match url.find(part) {
            Some(at) => url = &url[at + part.len()..],
            None => return false,
        }
    }
    url.ends_with(end)
}

#[cfg(test)]
mod tests {
    use super::*;
    use clast_browser_protocol::MockResponse;

    fn rule(url: &str, method: Option<&str>, status: Option<u16>) -> RuleChange {
        RuleChange::Add(RequestRule {
            url: url.into(),
            method: method.map(str::to_owned),
            action: match status {
                None => RequestAction::Block,
                Some(status) => RequestAction::Mock(MockResponse {
                    status,
                    headers: Default::default(),
                    body: String::new(),
                }),
            },
        })
    }

    #[test]
    fn a_star_stands_for_any_text() {
        for (pattern, url, fits) in [
            ("http://a/", "http://a/", true),
            ("http://a/", "http://a/b", false),
            ("http://a/*", "http://a/", true),
            ("*/api/*", "http://a/api/b?c=d", true),
            ("*/api/*", "http://a/apix", false),
            ("*.png", "http://a/b.png", true),
            ("*.png", "http://a/b.png?v=1", false),
            ("http://*/x*y*z", "http://a/x1y2z", true),
            ("http://*/x*y*z", "http://a/x1z2y", false),
            ("a*a", "a", false),
            ("*ab*ab", "ab", false),
            ("http://a/?q=*", "http://a/xq=1", false),
            ("*", "", true),
            ("**", "x", true),
        ] {
            assert_eq!(matches(pattern, url), fits, "{pattern} {url}");
        }
    }

    #[test]
    fn the_newest_rule_that_matches_applies_alone() {
        let mut rules = Rules::default();
        assert_eq!(rules.apply("GET", "http://a/x"), None);
        rules.change(rule("*", None, None)).unwrap();
        let now = rules.change(rule("*/x", Some("post"), Some(503))).unwrap();
        assert_eq!(now.added.as_deref(), Some("r2"));
        let tried: Vec<_> = now.rules.iter().map(|r| &*r.id).collect();
        assert_eq!(tried, ["r2", "r1"]);
        let mocked = rules.apply("POST", "http://a/x");
        assert!(matches!(mocked, Some(RequestAction::Mock(m)) if m.status == 503));
        let blocked = rules.apply("GET", "http://a/x");
        assert_eq!(blocked, Some(&RequestAction::Block));

        let left = rules.change(RuleChange::Remove(Some("r2".into()))).unwrap();
        assert_eq!((left.rules.len(), left.rules[0].matched), (1, 1));
        assert_eq!(
            rules.apply("POST", "http://a/x"),
            Some(&RequestAction::Block)
        );
        assert!(rules.change(RuleChange::Remove(Some("r2".into()))).is_err());
        assert!(!rules.is_empty(), "a refused change changes nothing");
        assert_eq!(
            rules.change(RuleChange::Remove(None)).unwrap().rules,
            Vec::new()
        );
        let again = rules.change(rule("*", None, None)).unwrap();
        assert_eq!(again.added.as_deref(), Some("r3"), "ids are not reused");
    }

    #[test]
    fn a_tab_has_a_bounded_number_of_rules() {
        let mut rules = Rules::default();
        for _ in 0..MAX_REQUEST_RULES {
            rules.change(rule("*", None, None)).unwrap();
        }
        assert!(rules.change(rule("*", None, None)).is_err());
        let listed = rules.change(RuleChange::List).unwrap();
        assert_eq!(listed.rules.len(), MAX_REQUEST_RULES);
        assert!(rules.change(rule("ftp://a/", None, None)).is_err());
    }
}
