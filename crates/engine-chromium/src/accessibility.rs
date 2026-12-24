//! A small accessibility check over the trees a snapshot reads. Chromium
//! computes each element's role and name, so the rules only ask whether what
//! needs a name has one. One DOM snapshot per renderer tells what the trees
//! leave out: tags, closed shadow roots and frames under another role.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use clast_browser_engine::{
    AccessibilityFinding, AccessibilityReport, AccessibilityRule as Rule, AccessibilitySkip,
    AccessibilitySkipReason as Reason, EngineError, MAX_ACCESSIBILITY_ITEMS, Result,
};
use futures_util::future::{join_all, try_join_all};
use serde_json::{Value, json};

use crate::frames::{Element, READ_WITHIN};
use crate::snapshot::{Document, str_at};
use crate::{Shared, Tab, TabId};

/// Roles whose children ARIA calls presentational and whose name a rule
/// checks: to a screen reader the element is one thing, and what an image in
/// it says is part of its name. Only what can take the focus is still there by
/// itself.
const WHOLE: &[&str] = &[
    "button",
    "checkbox",
    "image",
    "img",
    "menuitemcheckbox",
    "menuitemradio",
    "meter",
    "progressbar",
    "radio",
    "slider",
    "switch",
    "tab",
];

/// The rule for elements of `role`, as Chromium names it. Roles in capitals
/// are its own, for elements ARIA has no role for.
fn rule_for(role: &str) -> Option<Rule> {
    Some(match role {
        "image" | "img" => Rule::ImageAlt,
        "button" | "DisclosureTriangle" => Rule::ButtonName,
        "link" => Rule::LinkName,
        "textbox" | "searchbox" | "combobox" | "listbox" | "checkbox" | "radio" | "switch"
        | "slider" | "spinbutton" | "ColorWell" | "Date" | "DateTime" | "InputTime" => {
            Rule::FieldLabel
        }
        "tab" | "menuitem" | "menuitemcheckbox" | "menuitemradio" | "treeitem" | "progressbar"
        | "meter" => Rule::ItemName,
        "Iframe" => Rule::FrameTitle,
        _ => return None,
    })
}

/// An element a rule applies to.
struct Applied {
    document: usize,
    /// None for the document itself.
    node: Option<i64>,
    rule: Rule,
    role: String,
    named: bool,
}

#[derive(Default)]
struct Read {
    applied: Vec<Applied>,
    /// What could not be read, by document and backend DOM node id.
    skipped: Vec<(Reason, usize, i64)>,
    /// The elements of a [`WHOLE`] role, by the same.
    whole: HashSet<(usize, i64)>,
    /// The documents the page shows, each with the document and the frame
    /// element around it.
    shown: Vec<(usize, Option<(usize, i64)>)>,
}

/// Goes through the page's document, the first of `documents`, and the
/// frames in it, in tree order.
fn read(documents: &[Document]) -> Read {
    let trees: Vec<HashMap<&str, &Value>> = documents
        .iter()
        .map(|d| {
            d.nodes
                .iter()
                .map(|n| (str_at(n, &["nodeId"]), n))
                .collect()
        })
        .collect();
    let mut read = Read::default();
    // Each with whether it is inside a [`WHOLE`] element.
    let mut waiting = Vec::new();
    let enter = |document: usize, around, read: &mut Read, waiting: &mut Vec<_>| {
        read.shown.push((document, around));
        if let Some(root) = documents[document].nodes.first() {
            waiting.push((document, str_at(root, &["nodeId"]), false));
        }
    };
    if !documents.is_empty() {
        enter(0, None, &mut read, &mut waiting);
    }
    while let Some((document, id, inside)) = waiting.pop() {
        let Some(node) = trees[document].get(id) else {
            continue;
        };
        let role = str_at(node, &["role", "value"]);
        let ignored = node["ignored"] == true;
        let whole = !ignored && WHOLE.contains(&role);
        let children = node["childIds"].as_array().into_iter().flatten().rev();
        waiting.extend(children.filter_map(|id| Some((document, id.as_str()?, inside || whole))));
        if ignored {
            continue;
        }
        let backend = node["backendDOMNodeId"].as_i64();
        if let Some(backend) = backend {
            if whole {
                read.whole.insert((document, backend));
            }
            match documents[document].frames.get(&backend) {
                Some(Some(shown)) => {
                    enter(*shown, Some((document, backend)), &mut read, &mut waiting);
                }
                Some(None) => read.skipped.push((Reason::FrameUnread, document, backend)),
                None => {}
            }
        }
        // A frame's title is the name of its element.
        let is_page = document == 0 && role == "RootWebArea";
        let rule = match rule_for(role) {
            Some(Rule::ImageAlt) if inside && !takes_focus(node) => continue,
            Some(rule) => rule,
            None if is_page => Rule::DocumentTitle,
            None => continue,
        };
        read.applied.push(Applied {
            document,
            node: backend.filter(|_| !is_page),
            rule,
            role: role.to_owned(),
            named: !str_at(node, &["name", "value"]).trim().is_empty(),
        });
    }
    read
}

/// Whether the keyboard reaches the element of a node of the tree.
fn takes_focus(node: &Value) -> bool {
    let properties = node["properties"].as_array().into_iter().flatten();
    let mut focusable = properties.filter(|p| p["name"] == "focusable");
    focusable.any(|p| p["value"]["value"] == true)
}

/// One document in a `DOMSnapshot.captureSnapshot` reply.
struct Dom<'a> {
    strings: &'a Value,
    document: &'a Value,
}

impl<'a> Dom<'a> {
    /// The document of `frame`, or the first one, in `reply`. None unless its
    /// root is the node `root`: another document took its place.
    fn of(reply: &'a Value, frame: Option<&str>, root: i64) -> Option<Self> {
        let strings = &reply["strings"];
        let document = reply["documents"].as_array()?.iter().find(|document| {
            frame.is_none_or(|frame| text(strings, &document["frameId"]) == frame)
        })?;
        (document["nodes"]["backendNodeId"][0] == root).then_some(Self { strings, document })
    }

    fn url(&self) -> &'a str {
        text(self.strings, &self.document["documentURL"])
    }

    /// Each element's index and backend node id.
    fn nodes(&self) -> impl Iterator<Item = (usize, i64)> + 'a {
        let ids = self.document["nodes"]["backendNodeId"].as_array();
        let ids = ids.into_iter().flatten().enumerate();
        ids.filter_map(|(i, id)| Some((i, id.as_i64()?)))
    }

    fn tag(&self, i: usize) -> &'a str {
        text(self.strings, &self.document["nodes"]["nodeName"][i])
    }

    fn attribute(&self, i: usize, name: &str) -> Option<&'a str> {
        let pairs = self.document["nodes"]["attributes"][i].as_array()?;
        let (pairs, _) = pairs.as_chunks::<2>();
        let [_, value] = pairs
            .iter()
            .find(|[key, _]| text(self.strings, key) == name)?;
        Some(text(self.strings, value))
    }

    /// The nodes around the one at `i`, the nearest first.
    fn around(&self, i: usize) -> impl Iterator<Item = usize> + 'a {
        let parents = &self.document["nodes"]["parentIndex"];
        let parent = |&i: &usize| parents[i].as_u64().map(|parent| parent as usize);
        std::iter::successors(parent(&i), parent)
    }
}

/// A string of a DOM snapshot, which writes an empty one as -1.
fn text<'a>(strings: &'a Value, index: &Value) -> &'a str {
    let index = index.as_u64().map(|i| i as usize);
    index.and_then(|i| strings[i].as_str()).unwrap_or_default()
}

/// Whether an image without a name is content. Chromium calls every drawn
/// `<svg>` an image, and most are icons: one says by its role that it is
/// not. An empty `alt` says that the image is decorative.
fn is_content(dom: &Dom, i: usize) -> bool {
    let icon = dom.tag(i) == "svg" && dom.attribute(i, "role").is_none();
    !icon && dom.attribute(i, "alt") != Some("")
}

/// Whether the frame element at `i` of `around` asked for a page that the
/// document at `url` is not: a PDF, a lazy frame or a failed load.
fn shows_another(around: &Dom, i: usize, url: &str) -> bool {
    let src = around.attribute(i, "src").unwrap_or_default().trim();
    let asked = !src.is_empty() && !src.starts_with("about:") && !src.starts_with("javascript:");
    url.starts_with("chrome-error:") || (url == "about:blank" && asked)
}

impl Shared {
    pub(crate) async fn check_accessibility(
        self: &Arc<Self>,
        tab: &TabId,
    ) -> Result<AccessibilityReport> {
        let tab = self.tab(tab).await?;
        let _busy = tab.busy.lock().await;
        let revision = tab.revision.get();
        let (documents, gone) =
            tokio::join!(self.documents(&tab, false), self.gone_documents(&tab));
        let (documents, frames, _) = documents?;
        let Read {
            mut applied,
            mut skipped,
            whole,
            shown,
        } = read(&documents);
        let within = |i: usize, node| Element {
            node,
            frame: frames[i].clone(),
        };
        let sessions: HashSet<_> = (shown.iter())
            .map(|&(i, _)| within(i, 0).session(&tab).to_owned())
            .collect();
        let replies = sessions.into_iter().map(|session| {
            let tab = &tab;
            async move { Ok((self.dom_of(tab, &session).await?, session)) }
        });
        let replies = try_join_all(replies).await?;
        let mut doms: HashMap<usize, Dom> = HashMap::new();
        let mut unread = HashSet::new();
        for &(i, around) in &shown {
            let session = within(i, 0).session(&tab).to_owned();
            let frame = frames[i].as_ref().map(|frame| frame.id());
            let root = documents[i].nodes.first();
            let dom = root
                .and_then(|root| root["backendDOMNodeId"].as_i64())
                .zip(replies.iter().find(|(_, of)| *of == session))
                .and_then(|(root, (reply, _))| Dom::of(reply.as_ref()?, frame, root));
            let Some((parent, element)) = around else {
                doms.extend(dom.map(|dom| (i, dom)));
                continue;
            };
            if unread.contains(&parent) {
                unread.insert(i);
                continue;
            }
            let other = |dom: &Dom| {
                doms.get(&parent).is_none_or(|around| {
                    let at = around.nodes().find(|&(_, node)| node == element);
                    at.is_none_or(|(at, _)| shows_another(around, at, dom.url()))
                })
            };
            match dom.filter(|dom| !other(dom)) {
                Some(dom) => {
                    doms.insert(i, dom);
                }
                None => {
                    unread.insert(i);
                    skipped.push((Reason::FrameUnread, parent, element));
                }
            }
        }
        if tab.revision.get() != revision || !doms.contains_key(&0) {
            return Err(navigated());
        }
        applied.retain(|a| !unread.contains(&a.document));
        skipped.retain(|(_, document, _)| !unread.contains(document));

        let mut asked = Vec::new();
        for (&i, dom) in &doms {
            let decorative: HashSet<i64> = (dom.nodes())
                .filter(|&(at, _)| !is_content(dom, at))
                .map(|(_, node)| node)
                .collect();
            applied.retain(|a| {
                a.document != i
                    || a.named
                    || a.rule != Rule::ImageAlt
                    || a.node.is_none_or(|node| !decorative.contains(&node))
            });
            let ids: Vec<i64> = dom.nodes().map(|(_, node)| node).collect();
            asked.extend(dom.nodes().filter_map(|(at, node)| {
                let reason = match dom.tag(at) {
                    "CANVAS" => Reason::Canvas,
                    "IFRAME" | "FRAME" if !documents[i].frames.contains_key(&node) => {
                        Reason::FrameUnread
                    }
                    "OBJECT" | "EMBED" => Reason::Embedded,
                    _ => return None,
                };
                let inside = dom.around(at).any(|at| whole.contains(&(i, ids[at])));
                Some((reason, i, node, inside))
            }));
        }
        asked.sort_unstable_by_key(|&(_, document, node, _)| (document, node));
        // All at once would hold up the browser's other tabs.
        for asked in asked.chunks(64) {
            let shown = asked.iter().map(|&(reason, i, node, inside)| {
                let (tab, element) = (&tab, within(i, node));
                async move { self.is_exposed(tab, &element, reason, inside).await }
            });
            for (&(reason, i, node, _), shown) in asked.iter().zip(join_all(shown).await) {
                if shown? {
                    skipped.push((reason, i, node));
                }
            }
        }
        // As for a snapshot: the refs would point into another document.
        if tab.revision.get() != revision {
            return Err(navigated());
        }
        let mut refs = tab.refs.lock().await;
        refs.enter(revision);
        refs.retire(&gone);
        let mut assign = |document: usize, node| refs.assign(within(document, node));
        let problems = applied.iter().filter(|a| !a.named);
        let mut report = AccessibilityReport::default();
        report.checked = applied.len() as u64;
        report.complete = skipped.is_empty();
        report.findings_omitted = problems
            .clone()
            .count()
            .saturating_sub(MAX_ACCESSIBILITY_ITEMS) as u64;
        report.findings = problems
            .take(MAX_ACCESSIBILITY_ITEMS)
            .map(|a| AccessibilityFinding {
                rule: a.rule,
                role: a.role.clone(),
                r#ref: a.node.map(|node| assign(a.document, node)),
                in_frame: a.document > 0,
            })
            .collect();
        report.skipped_omitted = skipped.len().saturating_sub(MAX_ACCESSIBILITY_ITEMS) as u64;
        report.skipped = skipped
            .into_iter()
            .take(MAX_ACCESSIBILITY_ITEMS)
            .map(|(reason, document, node)| AccessibilitySkip {
                reason,
                r#ref: Some(assign(document, node)),
                in_frame: document > 0,
            })
            .collect();
        Ok(report)
    }

    /// A DOM snapshot of the documents of one renderer, or None for one of
    /// frames that does not answer.
    async fn dom_of(&self, tab: &Tab, session: &str) -> Result<Option<Value>> {
        let params = json!({ "computedStyles": [] });
        let dom = self.frame_call(tab, Some(session), "DOMSnapshot.captureSnapshot", params);
        if session == tab.session {
            return dom.await.map(Some);
        }
        match tokio::time::timeout(READ_WITHIN, dom).await {
            Ok(Err(e)) if ends_check(&e, true) => Err(e),
            Ok(dom) => Ok(dom.ok()),
            Err(_) => Ok(None),
        }
    }

    /// Whether a canvas, a frame or an embed is there for a
    /// screen reader: not hidden, inert or behind a dialog, and for a canvas,
    /// not under the role of an image or of nothing.
    async fn is_exposed(
        &self,
        tab: &Tab,
        element: &Element,
        reason: Reason,
        inside: bool,
    ) -> Result<bool> {
        let params = json!({ "backendNodeId": element.node, "fetchRelatives": false });
        let session = Some(element.session(tab));
        let tree = self.frame_call(tab, session, "Accessibility.getPartialAXTree", params);
        let tree = match tree.await {
            Ok(tree) => tree,
            Err(e) if ends_check(&e, element.session(tab) != tab.session) => return Err(e),
            // It is gone, or its frame does not answer: not checked.
            Err(_) => return Ok(true),
        };
        let node = &tree["nodes"][0];
        if inside && reason == Reason::Canvas && !takes_focus(node) {
            return Ok(false);
        }
        if node["ignored"] != true {
            // Under the role of an image or a control its name says it all.
            let role = str_at(node, &["role", "value"]);
            return Ok(reason != Reason::Canvas || !WHOLE.contains(&role));
        }
        let reasons = node["ignoredReasons"].as_array();
        Ok(reasons.is_some_and(|r| r.iter().all(|r| r["name"] == "uninteresting")))
    }
}

/// Whether an error is about the whole page and not one part of it, such as a
/// frame with a renderer of its own that crashed or hangs.
fn ends_check(e: &EngineError, own_renderer: bool) -> bool {
    match e {
        EngineError::DialogOpen(_) | EngineError::DialogOpened(_) | EngineError::Crashed(_) => true,
        EngineError::PageCrashed | EngineError::Timeout(_) => !own_renderer,
        _ => false,
    }
}

fn navigated() -> EngineError {
    EngineError::Engine("page navigated during the accessibility check; retry".into())
}
