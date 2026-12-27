//! The reply about one inspected element. The engine's script reads the
//! page; here its credentials are hidden, its selectors are put in order and
//! its tree becomes HTML, which is cut only then, so that no cut leaves part
//! of a hidden value.

use std::fmt::Write as _;

use clast_browser_engine::{
    Context, EngineError, InspectOptions, InspectTarget, Inspected as Found, InspectedCandidate,
    InspectedChild, InspectedKind, InspectedNode, InspectedPlace, TabId, unescaped_selector,
};
use clast_browser_protocol::{
    ElementPlace, FindBy, Inspected, SECRET_MARK, SelectorCandidate, SelectorMatches,
};

use crate::secrets::Redactor;
use crate::{redact, scope, traffic};

pub(crate) const DEFAULT_DEPTH: u32 = 3;
/// What the script caps `depth` at.
pub(crate) const MAX_DEPTH: u32 = 24;
pub(crate) const DEFAULT_HTML: u64 = 8 << 10;
pub(crate) const MAX_HTML: u64 = 256 << 10;
/// Longest attribute value and text shown.
const MAX_VALUE: usize = 200;
const MAX_TEXT: usize = 400;
/// Most HTML of each of the first matches.
const MAX_PREVIEW: usize = 500;

/// Elements without an end tag.
const VOID: &[&str] = &[
    "area", "base", "br", "col", "embed", "hr", "img", "input", "link", "meta", "source", "track",
    "wbr",
];

/// Reads `target`, `None` when its selector matches nothing, and its role
/// candidate. Only a snapshot knows roles and names, and it needs a ref; the
/// reply is complete without one, so failing to get it is fine.
pub(crate) async fn read<C: Context>(
    ws: &C,
    tab: &TabId,
    target: &InspectTarget,
    depth: u32,
) -> Result<Option<(Found, Option<SelectorCandidate>)>, EngineError> {
    let mut options = InspectOptions { depth, name: None };
    let (first, r) = match target {
        InspectTarget::Ref(r) => (None, r.clone()),
        InspectTarget::Selector(s) => {
            let Some(found) = ws.inspect(tab, target, &options).await? else {
                return Ok(None);
            };
            let located = match found.place {
                InspectedPlace::Document => ws.locate(tab, s).await.ok().flatten(),
                _ => None,
            };
            match located {
                Some(located) => (Some(found), located.r#ref),
                None => return Ok(Some((found, None))),
            }
        }
    };
    let named = named(ws, tab, &r, first.as_ref()).await;
    options.name = named.as_ref().map(|n| n.name.clone());
    // By its ref, so that what is read and what is named are one element:
    // the page may have put another one first meanwhile.
    let again = ws.inspect(tab, &InspectTarget::Ref(r), &options).await;
    let found = match (again, first) {
        (Ok(Some(again)), Some(first)) => Found {
            matched: first.matched,
            ..again
        },
        (_, Some(first)) => return Ok(Some((first, None))),
        (again, None) => match again? {
            Some(found) => found,
            None => return Ok(None),
        },
    };
    let role = named
        .filter(|n| !found.hides_name && (n.has_ref || plain_role(&found.tree).contains(&&*n.role)))
        .map(|n| SelectorCandidate {
            by: FindBy::Role {
                role: n.role,
                name: n.name,
            },
            matches: n.matches,
            unique: false,
            generated: false,
        });
    Ok(Some((found, role)))
}

struct Named {
    role: String,
    name: String,
    matches: u32,
    /// Otherwise it may be the role of an element inside: one without a role
    /// shows as what it contains.
    has_ref: bool,
}

/// The role and name of the element `r`. Only elements to act on have a ref
/// in a snapshot; a heading or an image is told by a snapshot of it alone.
async fn named<C: Context>(ws: &C, tab: &TabId, r: &str, known: Option<&Found>) -> Option<Named> {
    let page = ws.snapshot(tab).await.ok()?.text;
    let with_ref = scope::refs(&page).find(|found| found.reference == r);
    let has_ref = with_ref.is_some();
    let (role, name) = match with_ref {
        Some(found) => (found.role.to_owned(), found.name?),
        None if known.is_some_and(|k| plain_role(&k.tree).is_empty()) => return None,
        None => {
            let alone = ws.snapshot_root(tab, r).await.ok()?.text;
            let (role, name) = scope::named(alone.lines().next()?).next()?;
            (role.to_owned(), name)
        }
    };
    let same = |(other, n): &(&str, String)| *other == role && *n == name;
    Some(Named {
        matches: scope::named(&page).filter(same).count() as u32,
        role,
        name,
        has_ref,
    })
}

/// What snapshots call the role of an element that gets no ref, for the ones
/// people look for by name.
fn plain_role(node: &InspectedNode) -> &'static [&'static str] {
    match node.tag.as_str() {
        _ if node.attributes.iter().any(|(name, _)| name == "role") => &[],
        "h1" | "h2" | "h3" | "h4" | "h5" | "h6" => &["heading"],
        "img" => &["image", "img"],
        _ => &[],
    }
}

/// `found` as a client may see it. `selector` is the one it was found by and
/// `known` the values the service knows to be secret. With `marked`, a text with
/// a mark in it already is hidden whole.
pub(crate) fn reply(
    found: Found,
    role: Option<SelectorCandidate>,
    selector: Option<String>,
    (known, marked): (Option<&Redactor>, bool),
    nonce: String,
    max_bytes: usize,
) -> Inspected {
    let hide = |s: &mut String| {
        if marked && s.contains(SECRET_MARK) {
            SECRET_MARK.clone_into(s);
        }
        if let Some(known) = known {
            known.str(s);
        }
        redact::text(s);
    };
    // A selector with a hidden value in it would find nothing. The HTML hides
    // an attribute's value by the attribute's name, and so does this.
    let shown = |s: &str| {
        let mut attributes = s.split('[').skip(1).filter_map(|a| a.split_once('='));
        !attributes.any(|(name, _)| redact::is_secret(name))
            && [s.to_owned(), unescaped_selector(s)].into_iter().all(|s| {
                let mut hidden = s.clone();
                hide(&mut hidden);
                hidden == s
            })
    };
    let mut candidates: Vec<_> = found.candidates.into_iter().map(candidate).collect();
    candidates.extend(role);
    candidates.retain(|c| match &c.by {
        // From a snapshot, which hides values itself.
        FindBy::Role { name, .. } => !name.contains(SECRET_MARK) && shown(name),
        FindBy::TestId { selector }
        | FindBy::Id { selector }
        | FindBy::Attribute { selector }
        | FindBy::Class { selector }
        | FindBy::Structure { selector } => shown(selector),
    });
    candidates.sort_by_key(|c| (c.generated, c.matches != 1, rank(&c.by)));

    let similar = found.similar.filter(|s| shown(&s.selector));
    let html_of = |node: &InspectedNode| {
        let mut html = String::new();
        write_node(&mut html, node, 0, &hide);
        html
    };
    let mut html = html_of(&found.tree);
    let truncated = traffic::cut_text(&mut html, max_bytes);
    // What a selector matches is shown to tell the matches apart.
    let preview = |node: &InspectedNode| {
        let mut html = html_of(node);
        if traffic::cut_text(&mut html, max_bytes.min(MAX_PREVIEW)) {
            html.push('…');
        }
        html
    };
    let mut path = found.path;
    for name in path.iter_mut().filter(|name| !shown(name)) {
        *name = unescaped_selector(name);
        hide(name);
    }
    // A frame's host is the page's choice, and always lowercase.
    let mut origin = crate::origin(&found.url);
    if let Some(known) = known.and_then(Redactor::for_host) {
        known.str(&mut origin);
    }
    if marked && origin.contains(SECRET_MARK) {
        SECRET_MARK.clone_into(&mut origin);
    }
    Inspected {
        origin,
        nonce,
        place: match found.place {
            InspectedPlace::Document => ElementPlace::Document,
            InspectedPlace::Shadow => ElementPlace::Shadow,
            InspectedPlace::Frame => ElementPlace::Frame,
        },
        path,
        html,
        truncated,
        candidates,
        similar: similar.map(|s| SelectorMatches {
            selector: s.selector,
            matches: s.matches,
            first: Vec::new(),
        }),
        matched: (found.matched.zip(selector)).map(|(m, selector)| SelectorMatches {
            selector,
            matches: m.count,
            first: m.first.iter().map(preview).collect(),
        }),
    }
}

fn candidate(c: InspectedCandidate) -> SelectorCandidate {
    let selector = c.selector;
    SelectorCandidate {
        by: match c.kind {
            InspectedKind::TestId => FindBy::TestId { selector },
            InspectedKind::Id => FindBy::Id { selector },
            InspectedKind::Attribute => FindBy::Attribute { selector },
            InspectedKind::Class => FindBy::Class { selector },
            InspectedKind::Structure => FindBy::Structure { selector },
        },
        matches: c.matches,
        unique: c.unique,
        generated: c.generated,
    }
}

/// The most stable first.
fn rank(by: &FindBy) -> u8 {
    match by {
        FindBy::TestId { .. } => 0,
        FindBy::Id { .. } => 1,
        FindBy::Role { .. } => 2,
        FindBy::Attribute { .. } => 3,
        FindBy::Class { .. } => 4,
        FindBy::Structure { .. } => 5,
    }
}

fn write_node(out: &mut String, node: &InspectedNode, level: usize, hide: &impl Fn(&mut String)) {
    let indent = "  ".repeat(level);
    let mut tag = node.tag.clone();
    hide(&mut tag);
    let _ = write!(out, "{indent}<{tag}");
    // `<meta name="csrf-token" content="...">` names its value elsewhere.
    let names_secret = node.attributes.iter().any(|(name, value)| {
        matches!(name.as_str(), "name" | "id" | "property" | "itemprop") && redact::is_secret(value)
    });
    for (name, value) in &node.attributes {
        let mut value = value.clone();
        hide(&mut value);
        redact::header(name, &mut value);
        if names_secret && matches!(name.as_str(), "content" | "value") {
            redact::header("secret", &mut value);
        }
        let mut name = name.clone();
        hide(&mut name);
        let _ = write!(out, " {name}");
        if !value.is_empty() {
            let _ = write!(
                out,
                "=\"{}\"",
                escaped(&value, MAX_VALUE).replace('"', "&quot;")
            );
        }
    }
    out.push('>');
    if VOID.contains(&tag.as_str()) {
        return;
    }
    let text = |text: &String| {
        let mut text = text.clone();
        hide(&mut text);
        escaped(&text, MAX_TEXT)
    };
    match node.children.as_slice() {
        [] if node.omitted == 0 => {}
        [InspectedChild::Text(only)] if node.omitted == 0 => out.push_str(&text(only)),
        children => {
            for child in children {
                out.push('\n');
                match child {
                    InspectedChild::Text(t) => {
                        let _ = write!(out, "{indent}  {}", text(t));
                    }
                    InspectedChild::Element(node) => write_node(out, node, level + 1, hide),
                }
            }
            if node.omitted > 0 {
                let _ = write!(out, "\n{indent}  <!-- {} more -->", node.omitted);
            }
            let _ = write!(out, "\n{indent}");
        }
    }
    let _ = write!(out, "</{tag}>");
}

/// The first `max` characters of `s` as HTML text.
fn escaped(s: &str, max: usize) -> String {
    let mut short: String = s.chars().take(max).collect();
    if short.len() < s.len() {
        short.push('…');
    }
    short.replace('&', "&amp;").replace('<', "&lt;")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn element(tag: &str, attributes: &[(&str, &str)], text: &str) -> InspectedNode {
        InspectedNode {
            tag: tag.into(),
            attributes: attributes
                .iter()
                .map(|(n, v)| ((*n).into(), (*v).into()))
                .collect(),
            children: vec![InspectedChild::Text(text.into())],
            omitted: 0,
        }
    }

    fn found(tree: InspectedNode, selectors: &[(InspectedKind, &str, u32, bool)]) -> Found {
        Found {
            url: "https://shop.test/a".into(),
            place: InspectedPlace::Document,
            path: vec!["html".into()],
            tree,
            candidates: selectors
                .iter()
                .map(|&(kind, selector, matches, generated)| InspectedCandidate {
                    kind,
                    selector: selector.into(),
                    matches,
                    unique: matches == 1,
                    generated,
                })
                .collect(),
            hides_name: false,
            similar: None,
            matched: None,
        }
    }

    /// `Key-Hunter22` is a workflow's secret, and the app hid its end.
    #[test]
    fn a_text_in_which_an_app_hid_something_shows_no_rest_of_a_secret() {
        let html = |marked| {
            let tree = element("b", &[("id", "Key-[secret]")], "Use Key-[secret]");
            let known = Redactor::from_values(["Key-Hunter22"].into_iter());
            let known = (known.as_deref(), marked);
            let mut found = found(tree, &[]);
            found.url = "https://key-[secret].test/".into();
            let shown = reply(found, None, None, known, "n".into(), 1000);
            let origin = if marked {
                "[secret]"
            } else {
                "https://key-[secret].test"
            };
            assert_eq!(shown.origin, origin);
            shown.html
        };
        assert_eq!(html(true), r#"<b id="[secret]">[secret]</b>"#);
        // The service's own Chromium: only the page's words can be next to it.
        assert_eq!(html(false), r#"<b id="Key-[secret]">Use Key-[secret]</b>"#);
    }

    /// A name the page made of a known value, in each place a name shows.
    #[test]
    fn known_values_in_names_are_hidden_however_css_escapes_them() {
        let secret = "9hunt.er:2";
        let tree = element("b", &[("id", secret), (secret, "1")], "");
        let escaped = r"#\39 hunt\.er\:2";
        assert_eq!(unescaped_selector(escaped), format!("#{secret}"));
        let mut found = found(tree, &[(InspectedKind::Id, escaped, 1, false)]);
        found.path = vec![format!("b{escaped}")];
        let known = Redactor::from_values([secret].into_iter());
        let shown = reply(
            found,
            None,
            None,
            (known.as_deref(), false),
            "n".into(),
            1000,
        );
        assert_eq!(shown.candidates, []);
        assert_eq!(shown.path, ["b#[secret]"]);
        assert_eq!(shown.html, r#"<b id="[secret]" [secret]="1"></b>"#);
    }

    fn html(tree: InspectedNode, known: &[&str], max: usize) -> Inspected {
        let known = Redactor::from_values(known.iter().copied());
        let found = found(tree, &[]);
        reply(
            found,
            None,
            None,
            (known.as_deref(), false),
            "n".into(),
            max,
        )
    }

    #[test]
    fn values_under_secret_names_and_known_values_are_hidden() {
        let shown = html(
            element("meta", &[("name", "csrf-token"), ("content", "Zx81kk")], ""),
            &[],
            1000,
        );
        assert_eq!(
            shown.html,
            r#"<meta name="csrf-token" content="[redacted]">"#
        );
        let shown = html(
            element(
                "a",
                &[
                    ("data-access-token", "Zx81kk"),
                    ("href", "/a?api_key=Zx81kk&b=1"),
                ],
                "hunter22 & <more>",
            ),
            &["hunter22"],
            1000,
        );
        assert_eq!(
            shown.html,
            r#"<a data-access-token="[redacted]" href="/a?api_key=[redacted]&amp;b=1">[secret] &amp; &lt;more></a>"#
        );
    }

    #[test]
    fn a_known_value_in_a_frames_host_is_hidden() {
        let origin = |url: &str| {
            let mut found = found(element("p", &[], ""), &[]);
            found.url = url.into();
            let known = Redactor::from_values(["Hunter22"].into_iter());
            reply(
                found,
                None,
                None,
                (known.as_deref(), false),
                String::new(),
                1000,
            )
            .origin
        };
        assert_eq!(origin("https://pay.test/a"), "https://pay.test");
        assert_eq!(origin("https://hunter22.test/a"), "https://[secret].test");
    }

    /// Cutting first would leave a start of the value that matches nothing.
    #[test]
    fn a_known_value_across_a_cut_leaves_no_part_of_it() {
        let text = format!("{}hunter22", "x".repeat(MAX_TEXT - 4));
        let shown = html(element("p", &[], &text), &["hunter22"], 1000);
        assert!(!shown.html.contains("hunt"), "{}", shown.html);
        let shown = html(element("p", &[], "ab hunter22"), &["hunter22"], 10);
        assert!(shown.truncated);
        assert_eq!(shown.html, "<p>ab [sec");
    }

    #[test]
    fn selectors_that_match_alone_come_first_and_generated_names_last() {
        use InspectedKind::*;
        let found = found(
            element("button", &[], "Buy"),
            &[
                (Class, "button.css-1x2y3z", 1, true),
                (Structure, "main > button", 1, false),
                (Attribute, r#"button[type="button"]"#, 3, false),
                (TestId, r#"[data-testid="row"]"#, 4, false),
                (Attribute, r#"button[data-ref="hunter22"]"#, 1, false),
                (Attribute, r#"button[data-otp="918273"]"#, 1, false),
                (Structure, r#"p[data-pin="4711"] > button"#, 1, false),
                (Id, "#buy", 1, false),
            ],
        );
        let known = Redactor::from_values(["hunter22"].into_iter());
        let role = SelectorCandidate {
            by: FindBy::Role {
                role: "button".into(),
                name: "Buy".into(),
            },
            matches: 1,
            unique: false,
            generated: false,
        };
        let shown = reply(
            found,
            Some(role),
            None,
            (known.as_deref(), false),
            "n".into(),
            100,
        );
        let order: Vec<_> = shown
            .candidates
            .iter()
            .map(|c| match &c.by {
                FindBy::Role { role, name } => format!("{role} {name}"),
                FindBy::TestId { selector }
                | FindBy::Id { selector }
                | FindBy::Attribute { selector }
                | FindBy::Class { selector }
                | FindBy::Structure { selector } => selector.clone(),
            })
            .collect();
        assert_eq!(
            order,
            [
                "#buy",
                "button Buy",
                "main > button",
                r#"[data-testid="row"]"#,
                r#"button[type="button"]"#,
                "button.css-1x2y3z",
            ]
        );
    }
}
