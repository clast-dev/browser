//! Renders Chromium's accessibility tree (`Accessibility.getFullAXTree`) as
//! compact indented lines, `- role "name" [ref=eN]`. Only elements an agent can
//! act on get a ref. Each frame has a tree of its own, which shows under the
//! line of its frame element.

use std::cell::Cell;
use std::collections::{BTreeMap, HashMap, HashSet};

use serde_json::{Value, json};

/// Roles that get a ref: the ones a click, typed text or pointer is meant
/// for.
const INTERACTIVE: &[&str] = &[
    "button",
    "link",
    "textbox",
    "searchbox",
    "checkbox",
    "radio",
    "combobox",
    "listbox",
    "option",
    "menuitem",
    "menuitemcheckbox",
    "menuitemradio",
    "tab",
    "switch",
    "slider",
    "spinbutton",
    "treeitem",
    // Drawn on with pointer input at points inside it (#817).
    "Canvas",
];

/// Roles with no meaning of their own: their children are lifted one level.
const TRANSPARENT: &[&str] = &[
    "none",
    "generic",
    "presentation",
    "InlineTextBox",
    "LineBreak",
];

/// Roles of an element that shows another document.
const FRAMES: &[&str] = &["Iframe", "IframePresentational"];

/// Where the name a draggable element gets from its text is cut, as in
/// WebKit's `page_dom.js`.
const MAX_TEXT_NAME: usize = 256;

/// The shortest earlier password that is hidden inside a longer text. Shorter,
/// it would take letters off ordinary text for as long as the tab is open: the
/// rule of the service's replies about traffic.
const MIN_COPIED: usize = 4;

struct Node<'a> {
    role: &'a str,
    name: &'a str,
    value: Option<String>,
    ignored: bool,
    draggable: bool,
    backend: Option<i64>,
    children: Vec<&'a str>,
    props: Vec<(&'a str, &'a Value)>,
}

/// Ignored can mean either hidden or a visible element with no AX role.
pub fn draggable_in_ax(node: &Value) -> bool {
    node["ignoredReasons"].as_array().is_none_or(|reasons| {
        reasons.iter().all(|reason| {
            matches!(
                reason["name"].as_str(),
                Some("uninteresting" | "presentationalRole" | "emptyAlt")
            )
        })
    })
}

/// Restores omitted draggables using the flat DOM preorder of `document`, an
/// entry of a `DOMSnapshot.captureSnapshot` reply's `documents`.
/// The AX tree promotes their children, so move the children back under the
/// restored node while keeping existing AX siblings in their original order.
pub fn restore_draggables(nodes: &mut Vec<Value>, missing: &HashMap<i64, Value>, document: &Value) {
    let document = &document["nodes"];
    let (Some(backends), Some(parents)) = (
        document["backendNodeId"].as_array(),
        document["parentIndex"].as_array(),
    ) else {
        return;
    };
    let parent = |i: usize| parents[i].as_u64().map(|p| p as usize);
    let dom_indices: HashMap<_, _> = backends
        .iter()
        .enumerate()
        .filter_map(|(i, id)| Some((id.as_i64()?, i)))
        .collect();
    let mut subtree_end: Vec<_> = (1..=backends.len()).collect();
    for i in (0..backends.len()).rev() {
        if let Some(p) = parent(i) {
            subtree_end[p] = subtree_end[p].max(subtree_end[i]);
        }
    }
    let mut ax_indices = vec![None; backends.len()];
    let mut positions = HashMap::new();
    for (ax, node) in nodes.iter().enumerate() {
        if let Some(dom) = node["backendDOMNodeId"]
            .as_i64()
            .and_then(|id| dom_indices.get(&id).copied())
            && let Some(id) = node["nodeId"].as_str()
        {
            ax_indices[dom].get_or_insert(ax);
            positions.insert(id.to_owned(), dom);
        }
    }
    for (i, backend) in backends.iter().enumerate() {
        let Some(node) = backend.as_i64().and_then(|id| missing.get(&id)) else {
            continue;
        };
        let Some(ax_parent) =
            std::iter::successors(parent(i), |&p| parent(p)).find_map(|p| ax_indices[p])
        else {
            continue;
        };
        let Some(id) = node["nodeId"].as_str().filter(|id| *id != "0") else {
            continue;
        };
        let siblings = &mut nodes[ax_parent]["childIds"];
        if siblings.is_null() {
            *siblings = json!([]);
        }
        let Some(siblings) = siblings.as_array_mut() else {
            continue;
        };
        let position_of = |child: &Value| child.as_str().and_then(|id| positions.get(id).copied());
        let at = siblings
            .iter()
            .position(|child| position_of(child).is_some_and(|p| p > i))
            .unwrap_or(siblings.len());
        let mut children = Vec::new();
        siblings.retain(|child| {
            let inside = position_of(child).is_some_and(|p| (i + 1..subtree_end[i]).contains(&p));
            if inside {
                children.push(child.clone());
            }
            !inside
        });
        siblings.insert(at, json!(id));

        let mut node = node.clone();
        node["childIds"] = Value::Array(children);
        ax_indices[i] = Some(nodes.len());
        positions.insert(id.to_owned(), i);
        nodes.push(node);
    }
}

/// One document of a page: its own, or that of a frame.
#[derive(Default)]
pub struct Document {
    /// The `nodes` array of `getFullAXTree`.
    pub nodes: Vec<Value>,
    /// Draggable elements, by backend DOM node id: each is actionable
    /// whatever its role, and named by its text if by nothing else.
    pub draggable: HashSet<i64>,
    /// Password fields, whose AX value and text subtree do not show.
    pub passwords: HashSet<i64>,
    /// `scheme://host:port`, or `null` for one with no origin of its own.
    pub origin: String,
    /// Its frame elements, each with the index of the document it shows;
    /// `None` for one that was not read.
    pub frames: HashMap<i64, Option<usize>>,
}

/// The frame elements in a `getFullAXTree` reply's `nodes`, by backend DOM
/// node id. A hidden frame has no node.
pub fn frame_elements(nodes: &[Value]) -> impl Iterator<Item = i64> {
    let framed =
        |n: &&Value| n["ignored"] != true && FRAMES.contains(&str_at(n, &["role", "value"]));
    (nodes.iter().filter(framed)).filter_map(|n| n["backendDOMNodeId"].as_i64())
}

/// A document's nodes by their AX id, and the id of its root.
type Tree<'a> = (HashMap<&'a str, Node<'a>>, Option<&'a str>);

/// Renders the page's document, the first of `documents`, and its frames
/// inside it, calling `assign` with the document and backend DOM node id of
/// every actionable element to get its ref. With `root`, from the node of
/// that element down instead. `None` when no node of the tree belongs to the
/// element, or the tree is empty. `hidden` is what
/// [`redact_copied_password_values`] returned.
pub fn render(
    documents: &[Document],
    hidden: &Hidden,
    root: Option<(usize, i64)>,
    mut assign: impl FnMut(usize, i64) -> String,
) -> Option<String> {
    let trees: Vec<_> = documents.iter().map(tree).collect();
    let (document, start) = match root {
        None => (0, trees.first()?.1?),
        // The first in tree order, should two nodes share the element.
        Some((document, backend)) => {
            let nodes = &documents.get(document)?.nodes;
            let start = nodes.iter().find_map(|n| {
                let id = n.get("nodeId")?.as_str()?;
                (trees[document].0.get(id)?.backend == Some(backend)).then_some(id)
            })?;
            (document, start)
        }
    };
    let page = Page {
        documents,
        hidden,
        trees,
    };
    let mut out = String::new();
    walk(&page, document, start, 0, "", &mut assign, &mut out);
    Some(out)
}

fn tree(document: &Document) -> Tree<'_> {
    let Document {
        nodes,
        draggable,
        passwords,
        ..
    } = document;
    let mut by_id: HashMap<&str, Node> = HashMap::new();
    let mut first = None;
    for n in nodes {
        let Some(id) = n.get("nodeId").and_then(Value::as_str) else {
            continue;
        };
        first.get_or_insert(id);
        let backend = n.get("backendDOMNodeId").and_then(Value::as_i64);
        let draggable = backend.is_some_and(|b| draggable.contains(&b)) && draggable_in_ax(n);
        let password = backend.is_some_and(|b| passwords.contains(&b));
        let empty_image = draggable
            && n["ignoredReasons"]
                .as_array()
                .is_some_and(|reasons| reasons.iter().any(|reason| reason["name"] == "emptyAlt"));
        by_id.insert(
            id,
            Node {
                role: if empty_image {
                    "img"
                } else {
                    str_at(n, &["role", "value"])
                },
                name: str_at(n, &["name", "value"]),
                value: if password {
                    Some("[secret]".into())
                } else {
                    n.pointer("/value/value").and_then(|v| match v {
                        Value::String(s) => Some(s.clone()),
                        Value::Number(x) => Some(x.to_string()),
                        _ => None,
                    })
                },
                ignored: !empty_image && n["ignored"] == true,
                draggable,
                backend,
                children: if password {
                    Vec::new()
                } else {
                    n["childIds"]
                        .as_array()
                        .map(|a| a.iter().filter_map(Value::as_str).collect())
                        .unwrap_or_default()
                },
                props: n
                    .get("properties")
                    .and_then(Value::as_array)
                    .map(|a| {
                        a.iter()
                            .filter_map(|p| {
                                Some((p.get("name")?.as_str()?, p.pointer("/value/value")?))
                            })
                            .collect()
                    })
                    .unwrap_or_default(),
            },
        );
    }
    (by_id, first)
}

/// Chromium can include an embedded textbox's value in another node's name,
/// and a page can show what was typed into one of its frames, or into a field
/// it removed: `held` is what the tab's password fields held so far. Check
/// every full AX tree before picking the scope and quoting its text. Returns
/// the values, for [`render`] to hide in the names it puts together.
pub fn redact_copied_password_values(documents: &mut [Document], held: &[String]) -> Hidden {
    let mut hidden = Hidden::default();
    for document in documents.iter() {
        for node in &document.nodes {
            if (node["backendDOMNodeId"].as_i64())
                .is_some_and(|id| document.passwords.contains(&id))
            {
                hidden.add(str_at(node, &["value", "value"]), 1);
            }
        }
    }
    for value in held {
        hidden.add(value, MIN_COPIED);
    }
    if hidden.anywhere.is_empty() && hidden.whole.is_empty() {
        return hidden;
    }
    for node in documents.iter_mut().flat_map(|d| &mut d.nodes) {
        for field in ["/name/value", "/value/value"] {
            let Some(value) = node.pointer_mut(field) else {
                continue;
            };
            let redacted = match value {
                Value::String(s) => hidden.redact(s),
                // A slider or a number field shows it too.
                Value::Number(n) => hidden.redact(&n.to_string()),
                _ => None,
            };
            if let Some(redacted) = redacted {
                *value = Value::String(redacted);
            }
        }
    }
    // A page can copy one into the host of a frame, which is lowercase.
    let lowercase = hidden.lowercase();
    for document in documents {
        if let Some(redacted) = lowercase.redact(&document.origin) {
            document.origin = redacted;
        }
    }
    hidden
}

/// How many bytes one snapshot may search for its passwords, each value
/// counted: a page chooses both, and could hold a thread for seconds. It takes
/// a few hundred values on a page of hundreds of kilobytes to get there.
const MAX_SEARCHED: usize = 64 << 20;

/// Password values to hide in page text.
#[derive(Default)]
pub struct Hidden {
    anywhere: HashSet<String>,
    /// Hidden only where one is all of a text.
    whole: HashSet<String>,
    searched: Cell<usize>,
}

impl Hidden {
    /// Hides `value` inside a longer text if it has `min` characters.
    fn add(&mut self, value: &str, min: usize) {
        // Accessible names collapse whitespace in embedded values.
        let normalized = value.split_ascii_whitespace().collect::<Vec<_>>().join(" ");
        for form in [value.to_owned(), normalized] {
            if form.chars().nth(min - 1).is_some() {
                self.anywhere.insert(form);
            } else if !form.is_empty() {
                self.whole.insert(form);
            }
        }
    }

    fn lowercase(&self) -> Self {
        let lower = |all: &HashSet<String>| all.iter().map(|v| v.to_ascii_lowercase()).collect();
        Self {
            anywhere: lower(&self.anywhere),
            whole: lower(&self.whole),
            searched: self.searched.clone(),
        }
    }

    /// `None` for a text that holds none of the values. Past
    /// [`MAX_SEARCHED`], no text shows.
    fn redact(&self, text: &str) -> Option<String> {
        if self.whole.contains(text.trim()) {
            return Some("[secret]".into());
        }
        // Where a value starts in the text, and where the longest there ends.
        let mut matches = BTreeMap::new();
        // A searcher costs the value's length to set up.
        for value in self.anywhere.iter().filter(|v| v.len() <= text.len()) {
            let searched = self.searched.get() + text.len();
            // Once spent, it stays so: a shorter text does not show either.
            self.searched.set(searched.min(MAX_SEARCHED));
            if searched > MAX_SEARCHED {
                return Some("[secret]".into());
            }
            for (start, value) in text.match_indices(value.as_str()) {
                let end = matches.entry(start).or_insert(0);
                *end = (*end).max(start + value.len());
            }
        }
        if matches.is_empty() {
            return None;
        }
        // A mark that is there stays as it is, also for the password `secret`.
        for (start, mark) in text.match_indices("[secret]") {
            let end = matches.entry(start).or_insert(0);
            *end = (*end).max(start + mark.len());
        }
        let mut out = String::new();
        let mut end = 0;
        for (start, stop) in matches {
            if start >= end {
                out.push_str(&text[end..start]);
                out.push_str("[secret]");
            }
            end = end.max(stop);
        }
        out.push_str(&text[end..]);
        Some(out)
    }
}

/// Adds the text inside the node to `text`, up to [`MAX_TEXT_NAME`]
/// characters, without what its fields hold.
fn add_text(nodes: &HashMap<&str, Node>, id: &str, text: &mut String) {
    let Some(node) = nodes.get(id) else { return };
    if node.role == "StaticText" {
        for word in node.name.split_whitespace() {
            if !text.is_empty() {
                text.push(' ');
            }
            text.push_str(word);
        }
        if let Some((end, _)) = text.char_indices().nth(MAX_TEXT_NAME) {
            text.truncate(end);
        }
        return;
    }
    if node.value.is_some() {
        return;
    }
    for c in &node.children {
        if text.chars().count() >= MAX_TEXT_NAME {
            return;
        }
        add_text(nodes, c, text);
    }
}

struct Page<'a> {
    documents: &'a [Document],
    hidden: &'a Hidden,
    trees: Vec<Tree<'a>>,
}

fn walk(
    page: &Page,
    document: usize,
    id: &str,
    depth: usize,
    parent_name: &str,
    assign: &mut impl FnMut(usize, i64) -> String,
    out: &mut String,
) {
    let nodes = &page.trees[document].0;
    let Some(node) = nodes.get(id) else { return };
    let lifted = node.ignored || TRANSPARENT.contains(&node.role);
    if lifted && !node.draggable {
        for c in &node.children {
            walk(page, document, c, depth, parent_name, assign, out);
        }
        return;
    }
    // A top line of a part of a frame: no line above it names the frame.
    let in_frame = match depth == 0 && document > 0 {
        true => format!(" [in frame={}]", page.documents[document].origin),
        false => String::new(),
    };
    if node.role == "StaticText" {
        // A label's own text repeats its parent's name; say it once.
        if !node.name.trim().is_empty() && node.name != parent_name {
            line(out, depth, "text", node.name, &in_frame);
        }
        return;
    }

    let role = match node.role {
        // What Chromium itself calls a draggable <div>; a <span> has no role.
        _ if lifted => "group",
        "RootWebArea" => "document",
        // A <summary>: it toggles its <details> when clicked, and the WebKit
        // engine shows it as a button too (#920).
        "DisclosureTriangle" => "button",
        role => role,
    };
    let mut attrs = String::new();
    for (k, v) in &node.props {
        match (*k, v) {
            ("level", Value::Number(n)) => attrs.push_str(&format!(" [level={n}]")),
            ("checked", Value::String(s)) if s == "true" => attrs.push_str(" [checked]"),
            ("checked", Value::Bool(true)) => attrs.push_str(" [checked]"),
            ("disabled", Value::Bool(true)) => attrs.push_str(" [disabled]"),
            ("expanded", Value::Bool(b)) => attrs.push_str(&format!(" [expanded={b}]")),
            _ => {}
        }
    }
    let frame = (node.backend).and_then(|b| page.documents[document].frames.get(&b).copied());
    match frame {
        Some(Some(shown)) => {
            attrs.push_str(&format!(" [frame={}]", page.documents[shown].origin));
        }
        Some(None) => attrs.push_str(" [frame unread]"),
        None => {}
    }
    attrs.push_str(&in_frame);
    if node.draggable {
        attrs.push_str(" [draggable]");
    }
    if (INTERACTIVE.contains(&role) || node.draggable)
        && let Some(backend) = node.backend
    {
        attrs.push_str(&format!(" [ref={}]", assign(document, backend)));
    }
    if let Some(v) = node.value.as_deref().filter(|v| !v.is_empty()) {
        attrs.push_str(&format!(": {}", quote(v)));
    }
    let mut text = String::new();
    let name = if node.draggable && node.name.is_empty() && node.value.is_none() {
        for c in &node.children {
            add_text(nodes, c, &mut text);
        }
        // Its parts are clean, but they can be a value together.
        if let Some(redacted) = page.hidden.redact(&text) {
            text = redacted;
        }
        &text
    } else {
        node.name
    };
    line(out, depth, role, name, &attrs);
    for c in &node.children {
        walk(page, document, c, depth + 1, name, assign, out);
    }
    if let Some(Some(shown)) = frame
        && let Some(root) = page.trees[shown].1
    {
        let start = out.len();
        walk(page, shown, root, depth + 1, "", assign, out);
        // A blank frame says nothing.
        if out[start..].trim() == "- document" {
            out.truncate(start);
        }
    }
}

fn line(out: &mut String, depth: usize, role: &str, name: &str, attrs: &str) {
    for _ in 0..depth {
        out.push_str("  ");
    }
    out.push_str("- ");
    out.push_str(role);
    if !name.is_empty() {
        out.push(' ');
        out.push_str(&quote(name));
    }
    out.push_str(attrs);
    out.push('\n');
}

/// JSON string quoting: page text cannot break out of its line or quotes.
fn quote(s: &str) -> String {
    serde_json::to_string(s).expect("strings serialize")
}

fn str_at<'a>(v: &'a Value, path: &[&str]) -> &'a str {
    path.iter()
        .try_fold(v, |v, k| v.get(k))
        .and_then(Value::as_str)
        .unwrap_or("")
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn render(nodes: &[Value], assign: impl FnMut(i64) -> String) -> String {
        render_from(nodes, None, &HashSet::new(), &HashSet::new(), assign).unwrap()
    }

    /// A page without frames.
    fn render_from(
        nodes: &[Value],
        root: Option<i64>,
        draggable: &HashSet<i64>,
        passwords: &HashSet<i64>,
        mut assign: impl FnMut(i64) -> String,
    ) -> Option<String> {
        let page = Document {
            nodes: nodes.to_vec(),
            draggable: draggable.clone(),
            passwords: passwords.clone(),
            ..Document::default()
        };
        let hidden = Hidden::default();
        super::render(&[page], &hidden, root.map(|b| (0, b)), |_, b| assign(b))
    }

    #[test]
    fn a_frames_document_shows_under_its_element() {
        let framed = |name: &str, button: i64, frames: &[(i64, Option<usize>)]| Document {
            nodes: vec![
                json!({"nodeId":"1","role":{"value":"RootWebArea"},"name":{"value":name},"childIds":["2","3","4"]}),
                json!({"nodeId":"2","role":{"value":"button"},"name":{"value":"Send"},"backendDOMNodeId":button}),
                json!({"nodeId":"3","role":{"value":"Iframe"},"name":{"value":"Pay"},"backendDOMNodeId":3}),
                json!({"nodeId":"4","role":{"value":"Iframe"},"name":{"value":"Ad"},"backendDOMNodeId":4}),
            ],
            origin: format!("https://{name}.test"),
            frames: frames.iter().copied().collect(),
            ..Document::default()
        };
        let blank = Document {
            nodes: vec![json!({"nodeId":"1","role":{"value":"RootWebArea"},"name":{"value":""}})],
            origin: "null".into(),
            ..Document::default()
        };
        // Both documents number their nodes on their own.
        let mut documents = [
            framed("shop", 2, &[(3, Some(1)), (4, Some(2))]),
            framed("bank", 2, &[(3, None)]),
            blank,
        ];
        assert_eq!(
            frame_elements(&documents[0].nodes).collect::<Vec<_>>(),
            [3, 4]
        );
        let assign = |document: usize, node: i64| format!("e{document}{node}");
        assert_eq!(
            super::render(&documents, &Hidden::default(), None, assign).unwrap(),
            "- document \"shop\"\n  - button \"Send\" [ref=e02]\n  \
             - Iframe \"Pay\" [frame=https://bank.test]\n    - document \"bank\"\n      \
             - button \"Send\" [ref=e12]\n      - Iframe \"Pay\" [frame unread]\n      \
             - Iframe \"Ad\"\n  - Iframe \"Ad\" [frame=null]\n"
        );
        assert_eq!(
            super::render(&documents, &Hidden::default(), Some((1, 2)), assign).unwrap(),
            "- button \"Send\" [in frame=https://bank.test] [ref=e12]\n"
        );

        // A root without a line of its own: its text names the frame.
        let plain = Document {
            nodes: vec![
                json!({"nodeId":"1","role":{"value":"generic"},"childIds":["2"],"backendDOMNodeId":9}),
                json!({"nodeId":"2","role":{"value":"StaticText"},"name":{"value":"Due"}}),
            ],
            origin: "https://bank.test".into(),
            ..Document::default()
        };
        assert_eq!(
            super::render(
                &[Document::default(), plain],
                &Hidden::default(),
                Some((1, 9)),
                assign
            )
            .unwrap(),
            "- text \"Due\" [in frame=https://bank.test]\n"
        );

        // The page shows what was typed into its frame.
        documents[1].nodes[1]["value"] = json!({"value": "Hunter22"});
        documents[1].passwords.insert(2);
        documents[0].nodes[1]["name"]["value"] = json!("Send Hunter22");
        // A host is lowercase, however the value was typed.
        documents[1].origin = "https://hunter22.test".into();
        let hidden = redact_copied_password_values(&mut documents, &[]);
        let text = super::render(&documents, &hidden, None, assign).unwrap();
        assert!(
            text.contains("\"Send [secret]\"")
                && text.contains("[frame=https://[secret].test]")
                && !text.to_ascii_lowercase().contains("hunter22"),
            "{text}"
        );
        assert_eq!(
            super::render(&documents, &Hidden::default(), Some((1, 2)), assign).unwrap(),
            "- button \"Send\" [in frame=https://[secret].test] [ref=e12]: \"[secret]\"\n"
        );
    }

    #[test]
    fn a_root_renders_its_subtree_at_depth_zero() {
        let nodes = vec![
            json!({"nodeId":"1","role":{"value":"RootWebArea"},"name":{"value":"Page"},"childIds":["2","4"]}),
            json!({"nodeId":"2","role":{"value":"form"},"name":{"value":"Order"},"childIds":["3"],"backendDOMNodeId":20}),
            json!({"nodeId":"3","role":{"value":"button"},"name":{"value":"Send"},"backendDOMNodeId":30}),
            json!({"nodeId":"4","role":{"value":"link"},"name":{"value":"Away"},"backendDOMNodeId":40}),
        ];
        let from = |root| {
            render_from(&nodes, Some(root), &HashSet::new(), &HashSet::new(), |b| {
                format!("e{b}")
            })
        };
        assert_eq!(
            from(20).unwrap(),
            "- form \"Order\"\n  - button \"Send\" [ref=e30]\n"
        );
        assert_eq!(from(99), None);
    }

    #[test]
    fn renders_roles_names_and_refs_for_actionable_elements() {
        let nodes = vec![
            json!({"nodeId":"1","role":{"value":"RootWebArea"},"name":{"value":"Fixture"},"childIds":["2"],"backendDOMNodeId":1}),
            json!({"nodeId":"2","role":{"value":"generic"},"ignored":false,"childIds":["3","4","6"]}),
            json!({"nodeId":"3","role":{"value":"heading"},"name":{"value":"Count: 0"},"properties":[{"name":"level","value":{"type":"integer","value":1}}],"childIds":["5"],"backendDOMNodeId":3}),
            json!({"nodeId":"5","role":{"value":"StaticText"},"name":{"value":"Count: 0"}}),
            json!({"nodeId":"4","role":{"value":"button"},"name":{"value":"Add \"one\"\n"},"backendDOMNodeId":4}),
            json!({"nodeId":"6","role":{"value":"textbox"},"name":{"value":"Name"},"value":{"type":"string","value":"x"},"backendDOMNodeId":6}),
        ];
        let mut seen = vec![];
        let text = render(&nodes, |b| {
            seen.push(b);
            format!("e{b}")
        });
        assert_eq!(
            text,
            "- document \"Fixture\"\n  - heading \"Count: 0\" [level=1]\n  - button \"Add \\\"one\\\"\\n\" [ref=e4]\n  - textbox \"Name\" [ref=e6]: \"x\"\n"
        );
        assert_eq!(seen, vec![4, 6]);
    }

    #[test]
    fn redacts_a_normalized_password_in_a_scoped_accessible_name() {
        let mut page = [Document {
            nodes: vec![
                json!({"nodeId":"1","role":{"value":"button"},"name":{"value":"Code élan \"demo\""},"backendDOMNodeId":1}),
                json!({"nodeId":"2","role":{"value":"textbox"},"value":{"value":"élan  \"demo\""},"backendDOMNodeId":2}),
            ],
            passwords: HashSet::from([2]),
            ..Document::default()
        }];
        let hidden = redact_copied_password_values(&mut page, &[]);
        let hidden = super::render(&page, &hidden, Some((0, 1)), |_, b| format!("e{b}"));
        assert_eq!(
            hidden.as_deref(),
            Some("- button \"Code [secret]\" [ref=e1]\n")
        );
    }

    #[test]
    fn a_password_whose_field_is_gone_is_hidden_without_blanking_other_text() {
        let text = |name: &str| json!({"nodeId":"1","role":{"value":"StaticText"},"name":{"value":name},"backendDOMNodeId":1});
        let held = ["Hunter22", "12", "Password1"].map(str::to_owned);
        for (name, shown) in [
            ("Typed Hunter22.", "Typed [secret]."),
            ("12", "[secret]"),
            (" 12 ", "[secret]"),
            // Too short to look for inside a text, and only a value's start.
            ("12 items, 120 left", "12 items, 120 left"),
            ("Password", "Password"),
        ] {
            let mut page = [Document {
                nodes: vec![text(name)],
                origin: "https://hunter22.test:12".into(),
                ..Document::default()
            }];
            redact_copied_password_values(&mut page, &held);
            assert_eq!(page[0].nodes[0]["name"]["value"], shown);
            assert_eq!(page[0].origin, "https://[secret].test:12");
        }
    }

    #[test]
    fn a_password_in_a_number_or_in_a_name_put_together_is_hidden() {
        let mut page = [Document {
            nodes: vec![
                json!({"nodeId":"1","role":{"value":"group"},"name":{"value":""},"childIds":["2","3","4"],"backendDOMNodeId":1}),
                json!({"nodeId":"2","role":{"value":"StaticText"},"name":{"value":"A "}}),
                json!({"nodeId":"3","role":{"value":"StaticText"},"name":{"value":"card"}}),
                json!({"nodeId":"4","role":{"value":"slider"},"name":{"value":"Size"},"value":{"value":4711},"backendDOMNodeId":4}),
            ],
            draggable: HashSet::from([1]),
            ..Document::default()
        }];
        let held = ["A card", "4711", "secret"].map(str::to_owned);
        let hidden = redact_copied_password_values(&mut page, &held);
        // A value can be a part of the mark.
        for (text, shown) in [
            ("secret-key", "[secret]-key"),
            ("[secret]-key secret", "[secret]-key [secret]"),
        ] {
            assert_eq!(hidden.redact(text).as_deref(), Some(shown));
        }
        let text = super::render(&page, &hidden, None, |_, b| format!("e{b}")).unwrap();
        assert!(
            text.starts_with("- group \"[secret]\" [draggable]")
                && text.contains("- slider \"Size\" [ref=e4]: \"[secret]\""),
            "{text}"
        );
    }

    /// A page chooses both the values and the text.
    #[test]
    fn a_page_of_repeated_passwords_is_searched_for_a_bounded_time() {
        let held: Vec<_> = (4..260).map(|n| "a".repeat(n)).collect();
        let text = json!({"nodeId":"1","role":{"value":"StaticText"},"name":{"value":"a".repeat(1 << 20)}});
        let other = json!({"nodeId":"2","role":{"value":"StaticText"},"name":{"value":"b".repeat(1 << 10)}});
        let mut page = [Document {
            nodes: vec![text, other],
            ..Document::default()
        }];
        let hidden = redact_copied_password_values(&mut page, &held);
        assert_eq!(hidden.searched.get(), MAX_SEARCHED);
        for node in &page[0].nodes {
            assert_eq!(node["name"]["value"], "[secret]");
        }
    }

    #[test]
    fn a_summary_is_a_button_with_a_ref() {
        let nodes = vec![
            json!({"nodeId":"1","role":{"value":"RootWebArea"},"name":{"value":""},"childIds":["2"]}),
            json!({"nodeId":"2","role":{"value":"DisclosureTriangle"},"name":{"value":"More"},"properties":[{"name":"expanded","value":{"type":"boolean","value":false}}],"backendDOMNodeId":7}),
        ];
        assert_eq!(
            render(&nodes, |b| format!("e{b}")),
            "- document\n  - button \"More\" [expanded=false] [ref=e7]\n"
        );
    }

    #[test]
    fn a_draggable_element_gets_a_line_and_a_ref_whatever_its_role() {
        let draggable = HashSet::from([2, 3, 6]);
        let nodes = vec![
            json!({"nodeId":"1","role":{"value":"RootWebArea"},"name":{"value":""},"childIds":["2","3","4","6"]}),
            json!({"nodeId":"2","role":{"value":"group"},"name":{"value":""},"childIds":["5","7","8"],"backendDOMNodeId":2}),
            json!({"nodeId":"5","role":{"value":"StaticText"},"name":{"value":"A "}}),
            json!({"nodeId":"7","role":{"value":"textbox"},"name":{"value":"Note"},"value":{"value":"typed"},"childIds":["9"],"backendDOMNodeId":7}),
            json!({"nodeId":"9","role":{"value":"StaticText"},"name":{"value":"typed"}}),
            json!({"nodeId":"8","role":{"value":"StaticText"},"name":{"value":"card"}}),
            json!({"nodeId":"3","role":{"value":"none"},"ignored":true,"backendDOMNodeId":3}),
            json!({"nodeId":"4","role":{"value":"group"},"name":{"value":""},"backendDOMNodeId":4}),
            json!({"nodeId":"6","role":{"value":"link"},"name":{"value":"Card"},"backendDOMNodeId":6}),
        ];
        let text = render_from(&nodes, None, &draggable, &HashSet::new(), |b| {
            format!("e{b}")
        })
        .unwrap();
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(
            lines,
            [
                "- document",
                "  - group \"A card\" [draggable] [ref=e2]",
                "    - text \"A \"",
                "    - textbox \"Note\" [ref=e7]: \"typed\"",
                "      - text \"typed\"",
                "    - text \"card\"",
                "  - group [draggable] [ref=e3]",
                "  - group",
                "  - link \"Card\" [draggable] [ref=e6]",
            ]
        );
    }

    #[test]
    fn a_draggable_elements_text_name_is_cut() {
        let nodes = vec![
            json!({"nodeId":"1","role":{"value":"group"},"name":{"value":""},"childIds":["2"],"backendDOMNodeId":1}),
            json!({"nodeId":"2","role":{"value":"paragraph"},"name":{"value":""},"childIds":["3","4"]}),
            json!({"nodeId":"3","role":{"value":"StaticText"},"name":{"value":"é".repeat(200)}}),
            json!({"nodeId":"4","role":{"value":"StaticText"},"name":{"value":"é".repeat(200)}}),
        ];
        let text = render_from(&nodes, None, &HashSet::from([1]), &HashSet::new(), |_| {
            "e1".into()
        })
        .unwrap();
        let name = format!("{} {}", "é".repeat(200), "é".repeat(MAX_TEXT_NAME - 201));
        assert!(
            text.starts_with(&format!("- group \"{name}\" [draggable]")),
            "{text}"
        );
    }

    #[test]
    fn ignored_nodes_lift_their_children() {
        let nodes = vec![
            json!({"nodeId":"1","role":{"value":"RootWebArea"},"name":{"value":""},"childIds":["2"]}),
            json!({"nodeId":"2","role":{"value":"div"},"ignored":true,"childIds":["3"]}),
            json!({"nodeId":"3","role":{"value":"link"},"name":{"value":"Next"},"backendDOMNodeId":9}),
        ];
        assert_eq!(
            render(&nodes, |_| "e1".into()),
            "- document\n  - link \"Next\" [ref=e1]\n"
        );
    }
}
