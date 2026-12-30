//! Cuts a snapshot's lines down to a [`SnapshotScope`]'s `depth`,
//! `interactive` and `max_items`, the same way for every engine. The text
//! is the engines' common format: one `- role "name" [attrs]: "value"` line
//! per element, indented two spaces per level, names and values JSON-quoted.

use clast_browser_protocol::{SECRET_MARK, SnapshotScope};

pub(crate) struct Scoped {
    pub(crate) text: String,
    /// How many lines the scope left out.
    pub(crate) omitted: u64,
    /// Whether `max_items`, or the engine before it, cut lines off the end.
    pub(crate) truncated: bool,
    /// Whether the engine did. It cuts before the scope's limits apply, so
    /// only another root gets around that.
    pub(crate) engine_cut: bool,
}

/// The last line of a snapshot that WebKit's and Firefox's reader cut short.
const CUT: &str = "  - note \"Snapshot truncated\"";

pub(crate) fn apply(text: &str, scope: &SnapshotScope) -> Scoped {
    let lines: Vec<Line> = text.lines().map(Line::parse).collect();
    let total = lines.len();
    let mut kept = match scope.depth {
        Some(depth) => cut_depth(lines, depth as usize),
        None => lines,
    };
    if scope.interactive {
        kept = controls_only(kept);
    }
    let within = kept.len();
    if let Some(max) = scope.max_items {
        kept.truncate(max as usize);
    }
    let mut out = String::new();
    for line in &kept {
        for _ in 0..line.level {
            out.push_str("  ");
        }
        out.push_str(line.body);
        if line.cut > 0 {
            out.push_str(&format!(" [+{}]", line.cut));
        }
        out.push('\n');
    }
    let engine_cut = engine_cut(text);
    Scoped {
        text: out,
        omitted: (total - kept.len()) as u64,
        truncated: kept.len() < within || engine_cut,
        engine_cut,
    }
}

/// Whether the engine reached a limit of its own in this whole snapshot.
pub(crate) fn engine_cut(text: &str) -> bool {
    text.lines().next_back() == Some(CUT)
}

/// How deep a line is.
pub(crate) fn level(line: &str) -> usize {
    Line::parse(line).level
}

/// For each line, which one contains it.
pub(crate) fn parents(lines: &[&str]) -> Vec<Option<usize>> {
    // The lines around the current one, with their levels.
    let mut around: Vec<(usize, usize)> = Vec::new();
    let each = lines.iter().enumerate().map(|(at, line)| {
        let level = level(line);
        while around.last().is_some_and(|(l, _)| *l >= level) {
            around.pop();
        }
        let parent = around.last().map(|(_, at)| *at);
        around.push((level, at));
        parent
    });
    each.collect()
}

/// How many lines below a nameless one [`heading`] looks for a control.
const NEAR: usize = 8;

/// The first line's role and name. A nameless one, such as a list's row, is
/// told by the first named control in it. A name of more than `max` bytes is
/// left out.
pub(crate) fn heading(lines: &[&str], max: usize) -> String {
    let named = |line: &str| {
        let (role, name, _) = Line::parse(line).parts()?;
        let name = name.filter(|name| name.len() <= max)?;
        Some(format!("{role} {name}"))
    };
    let Some((first, below)) = lines.split_first() else {
        return String::new();
    };
    if let Some(named) = named(first) {
        return named;
    }
    let line = Line::parse(first);
    let body = line.body.trim_start_matches("- ");
    let role = line.parts().map_or(body, |(role, ..)| role);
    let inside = below
        .iter()
        .take(NEAR)
        .take_while(|l| level(l) > line.level);
    let control = inside
        .filter(|l| Line::parse(l).has_ref())
        .find_map(|l| named(l));
    match control {
        Some(control) => format!("{role} with {control}"),
        None => role.to_owned(),
    }
}

struct Line<'a> {
    level: usize,
    /// The line without its indentation.
    body: &'a str,
    /// Descendant lines a depth limit removed.
    cut: usize,
}

impl<'a> Line<'a> {
    fn parse(raw: &'a str) -> Self {
        let body = raw.trim_start_matches(' ');
        Line {
            level: (raw.len() - body.len()) / 2,
            body,
            cut: 0,
        }
    }

    /// Whether the element carries a ref. Only the attributes count: a
    /// name or value is quoted page text and may contain anything.
    fn has_ref(&self) -> bool {
        self.element().is_some()
    }

    /// The origin of the document that shows below a frame element.
    fn frame(&self) -> Option<&'a str> {
        self.origin("[frame=")
    }

    /// The value of an attribute that holds an origin, whose host can have
    /// brackets itself.
    fn origin(&self, attribute: &str) -> Option<&'a str> {
        let (.., attrs) = self.parts()?;
        let attrs = attrs.split(": \"").next()?;
        let (_, tail) = attrs.split_once(attribute)?;
        Some(tail.split_once("] ").map_or_else(
            || tail.strip_suffix(']').unwrap_or(tail),
            |(origin, _)| origin,
        ))
    }

    /// Its role, its name as JSON, and what follows them.
    fn parts(&self) -> Option<(&'a str, Option<&'a str>, &'a str)> {
        let rest = self.body.strip_prefix("- ").unwrap_or(self.body);
        let (role, rest) = rest.split_once(' ')?;
        Some(match rest.strip_prefix('"') {
            Some(quoted) => {
                let attrs = after_quote(quoted);
                (role, rest.get(..rest.len() - attrs.len()), attrs)
            }
            None => (role, None, rest),
        })
    }

    fn element(&self) -> Option<(&'a str, Option<&'a str>, &'a str)> {
        let (role, name, attrs) = self.parts()?;
        let attrs = attrs.split(": \"").next()?;
        let (_, tail) = attrs.split_once("[ref=")?;
        let (reference, _) = tail.split_once(']')?;
        Some((role, name, reference))
    }
}

#[derive(Debug, PartialEq)]
pub(crate) struct Ref<'a> {
    pub(crate) role: &'a str,
    pub(crate) name: Option<String>,
    pub(crate) reference: &'a str,
    /// The origin of the frame document the element is in; none for one in
    /// the page's own.
    pub(crate) frame: Option<&'a str>,
}

pub(crate) fn refs(text: &str) -> impl Iterator<Item = Ref<'_>> {
    // The frames around the current line: their level and origin.
    let mut frames: Vec<(usize, &str)> = Vec::new();
    text.lines().filter_map(move |raw| {
        let line = Line::parse(raw);
        while frames.last().is_some_and(|(level, _)| *level >= line.level) {
            frames.pop();
        }
        if let Some(origin) = line.origin("[in frame=") {
            frames.push((line.level, origin));
        }
        let frame = frames.last().map(|(_, origin)| *origin);
        if let Some(origin) = line.frame() {
            frames.push((line.level, origin));
        }
        let (role, name, reference) = line.element()?;
        Some(Ref {
            role,
            name: name.and_then(|json| serde_json::from_str(json).ok()),
            reference,
            frame,
        })
    })
}

/// The part of a snapshot below one element without what the frames in it
/// show, and the origin of the frame the element itself is in.
pub(crate) fn own_text(text: &str) -> (Option<&str>, String) {
    let mut origin = None;
    let mut frame = usize::MAX;
    let mut own = String::new();
    for raw in text.lines() {
        let line = Line::parse(raw);
        if line.level > frame {
            continue;
        }
        frame = line.frame().map_or(usize::MAX, |_| line.level);
        origin = origin.or_else(|| line.origin("[in frame="));
        own.push_str(raw);
        own.push('\n');
    }
    (origin, own)
}

/// A snapshot in which an app hid passwords it does not tell, with each name or
/// value that has a mark hidden whole: next to the mark can be the rest of a
/// secret that the service has to hide, which it would not know there.
pub(crate) fn hide_marked(snapshot: &str) -> String {
    let mut shown = String::with_capacity(snapshot.len());
    let mut rest = snapshot;
    while let Some(start) = rest.find('"') {
        let end = rest.len() - after_quote(&rest[start + 1..]).len();
        shown.push_str(&rest[..start]);
        match &rest[start..end] {
            quoted if quoted.contains(SECRET_MARK) => {
                shown.push('"');
                shown.push_str(SECRET_MARK);
                shown.push('"');
            }
            quoted => shown.push_str(quoted),
        }
        rest = &rest[end..];
    }
    shown.push_str(rest);
    shown
}

/// The same for the address of the page: its origin is left when no mark is in
/// it.
pub(crate) fn hide_marked_address(url: &str) -> String {
    if !url.contains(SECRET_MARK) {
        return url.to_owned();
    }
    let host = url.find("://").map_or(0, |at| at + 3);
    let end = url[host..].find(['/', '?', '#']);
    match end.map(|end| &url[..host + end]) {
        Some(origin) if !origin.contains(SECRET_MARK) => format!("{origin}/{SECRET_MARK}"),
        _ => SECRET_MARK.to_owned(),
    }
}

/// The role and name of every line that has a name, with or without a ref.
pub(crate) fn named(text: &str) -> impl Iterator<Item = (&str, String)> {
    text.lines().filter_map(|raw| {
        let (role, name, _) = Line::parse(raw).parts()?;
        Some((role, serde_json::from_str(name?).ok()?))
    })
}

/// What follows the closing quote of a JSON string whose opening quote was
/// already consumed.
fn after_quote(s: &str) -> &str {
    let mut escaped = false;
    for (i, c) in s.char_indices() {
        match c {
            _ if escaped => escaped = false,
            '\\' => escaped = true,
            '"' => return &s[i + 1..],
            _ => {}
        }
    }
    ""
}

fn cut_depth(lines: Vec<Line<'_>>, depth: usize) -> Vec<Line<'_>> {
    let mut kept: Vec<Line> = Vec::with_capacity(lines.len());
    for line in lines {
        if line.level <= depth {
            kept.push(line);
        } else if let Some(parent) = kept.last_mut() {
            // Levels grow one at a time, so the last kept line is the
            // ancestor at `depth`.
            parent.cut += 1;
        }
    }
    kept
}

/// The controls, and the frames that hold one: a control in a frame can
/// look just like one of the page.
fn controls_only(lines: Vec<Line<'_>>) -> Vec<Line<'_>> {
    // Original levels of the kept lines that contain the current one.
    let mut open: Vec<usize> = Vec::new();
    // Frames that contain the current line and no control so far.
    let mut frames: Vec<Line> = Vec::new();
    let mut kept = Vec::new();
    for line in lines {
        while open.last().is_some_and(|&l| l >= line.level) {
            open.pop();
        }
        while frames.last().is_some_and(|f| f.level >= line.level) {
            frames.pop();
        }
        if line.has_ref() {
            for mut line in frames.drain(..).chain([line]) {
                // A depth cut under a kept control still shows on it.
                open.push(std::mem::replace(&mut line.level, open.len()));
                kept.push(line);
            }
        } else if line.frame().is_some() {
            frames.push(line);
        }
    }
    kept
}

#[cfg(test)]
mod tests {
    use super::*;
    use clast_browser_protocol::SnapshotScope;

    const PAGE: &str = "- document \"Shop\"
  - heading \"Items\" [level=1]
  - list
    - listitem
      - text \"[ref=e99]\"
    - listitem
      - link \"Two\" [ref=e2]
  - form \"Order\"
    - textbox \"Name\" [ref=e3]: \"[ref=e98]\"
    - listbox \"Size\" [ref=e4]
      - option \"S\" [ref=e5]
    - button \"Send\" [ref=e6]
";

    fn scoped(scope: SnapshotScope) -> (String, u64) {
        let scoped = apply(PAGE, &scope);
        (scoped.text, scoped.omitted)
    }

    #[test]
    fn the_default_scope_keeps_everything() {
        assert_eq!(scoped(SnapshotScope::default()), (PAGE.to_owned(), 0));
    }

    #[test]
    fn depth_cuts_deeper_lines_and_counts_them_on_their_parent() {
        let (text, omitted) = scoped(SnapshotScope {
            depth: Some(1),
            ..Default::default()
        });
        assert_eq!(
            text,
            "- document \"Shop\"\n  - heading \"Items\" [level=1]\n  - list [+4]\n  - form \"Order\" [+4]\n"
        );
        assert_eq!(omitted, 8);
    }

    #[test]
    fn a_snapshot_the_engine_cut_is_truncated() {
        let cut = format!("{PAGE}{CUT}\n");
        let all = SnapshotScope::default();
        assert!(!apply(PAGE, &all).truncated && !apply(PAGE, &all).engine_cut);
        let limits = SnapshotScope {
            depth: Some(1),
            interactive: true,
            max_items: Some(1),
            ..Default::default()
        };
        for scope in [&all, &limits] {
            let scoped = apply(&cut, scope);
            assert!(scoped.truncated && scoped.engine_cut);
        }
        let own = SnapshotScope {
            max_items: Some(1),
            ..Default::default()
        };
        let scoped = apply(PAGE, &own);
        assert!(scoped.truncated && !scoped.engine_cut);
    }

    #[test]
    fn interactive_keeps_refs_only_and_ignores_refs_in_page_text() {
        let (text, omitted) = scoped(SnapshotScope {
            interactive: true,
            ..Default::default()
        });
        assert_eq!(
            text,
            "- link \"Two\" [ref=e2]\n- textbox \"Name\" [ref=e3]: \"[ref=e98]\"\n- listbox \"Size\" [ref=e4]\n  - option \"S\" [ref=e5]\n- button \"Send\" [ref=e6]\n"
        );
        assert_eq!(omitted, 7);
    }

    #[test]
    fn own_text_leaves_out_what_frames_inside_show() {
        let page = "- main\n  - heading \"Cart\" [level=1]\n  \
                    - Iframe \"Pay\" [frame=https://pay.test]\n    - button \"Buy\" [ref=e1]\n  \
                    - text \"Total\"\n";
        let (origin, own) = own_text(page);
        assert_eq!(origin, None);
        assert_eq!(
            own,
            "- main\n  - heading \"Cart\" [level=1]\n  \
             - Iframe \"Pay\" [frame=https://pay.test]\n  - text \"Total\"\n"
        );
        let part = "- form [in frame=https://[secret].test]\n  - textbox \"[frame=x]\" [ref=e2]\n";
        assert_eq!(
            own_text(part),
            (Some("https://[secret].test"), part.to_owned())
        );
    }

    #[test]
    fn a_text_next_to_a_mark_is_hidden_with_it() {
        let page = "- document \"Shop\"\n  - button \"Key [secret]-9 \\\" x\" [ref=e1]: \"[secret]\"\n  \
                    - text \"Free\"\n";
        assert_eq!(
            hide_marked(page),
            "- document \"Shop\"\n  - button \"[secret]\" [ref=e1]: \"[secret]\"\n  - text \"Free\"\n"
        );
    }

    #[test]
    fn an_address_with_a_mark_keeps_only_its_origin() {
        for (url, shown) in [
            ("https://a.test/x?y#z", "https://a.test/x?y#z"),
            ("https://a.test/[secret]-9/x", "https://a.test/[secret]"),
            ("https://a.test?q=[secret]", "https://a.test/[secret]"),
            ("https://[secret]-9.test/x", "[secret]"),
            ("https://[secret]-9.test", "[secret]"),
        ] {
            assert_eq!(hide_marked_address(url), shown);
        }
    }

    #[test]
    fn interactive_names_the_frames_that_hold_a_control() {
        let page = "- document \"Shop\"
  - button \"Pay\" [ref=e1]
  - Iframe \"Ad [frame=x]\" [frame=https://ads.test]
    - document \"Ad\"
  - text \"[frame=y]\"
  - Iframe \"Card\" [frame=https://pay.test]
    - document \"Card\"
      - Iframe [frame=https://bank.test]
        - document
          - button \"Pay\" [ref=e2]
      - button \"Pay\" [ref=e3]
  - button \"Pay\" [ref=e4]
";
        let scope = SnapshotScope {
            interactive: true,
            ..Default::default()
        };
        let Scoped { text, omitted, .. } = apply(page, &scope);
        assert_eq!(
            text,
            "- button \"Pay\" [ref=e1]
- Iframe \"Card\" [frame=https://pay.test]
  - Iframe [frame=https://bank.test]
    - button \"Pay\" [ref=e2]
  - button \"Pay\" [ref=e3]
- button \"Pay\" [ref=e4]
"
        );
        assert_eq!(omitted, 6);
    }

    #[test]
    fn a_control_keeps_its_depth_cut_marker_when_interactive() {
        let (text, omitted) = scoped(SnapshotScope {
            depth: Some(2),
            interactive: true,
            ..Default::default()
        });
        assert_eq!(
            text,
            "- textbox \"Name\" [ref=e3]: \"[ref=e98]\"\n- listbox \"Size\" [ref=e4] [+1]\n- button \"Send\" [ref=e6]\n"
        );
        assert_eq!(omitted, 9);
    }

    #[test]
    fn max_items_keeps_the_first_lines() {
        let (text, omitted) = scoped(SnapshotScope {
            max_items: Some(2),
            ..Default::default()
        });
        assert_eq!(
            text,
            "- document \"Shop\"\n  - heading \"Items\" [level=1]\n"
        );
        assert_eq!(omitted, 10);
    }
}
