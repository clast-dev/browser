//! #920: a snapshot of the same page reads and acts the same in every
//! engine. Each fixture under `fixtures/parity/` lists the actionable
//! elements an agent should get, in document order, and the structural lines
//! it should see; every engine's snapshot is diffed against that, and each
//! actionable element is clicked through its ref to check the click reaches
//! that element and no other. Main-frame scope is the baseline.
//!
//! A difference that remains is listed with its reason in
//! `fixtures/parity/known_differences.rs`; an unlisted one, or a listed one
//! that no longer occurs, fails. A ref that acts on another element is never
//! listable.

use clast_browser_engine::{Context, TabId};

#[path = "../../fixtures/parity/known_differences.rs"]
mod known_differences;

/// An element that gets a ref. `hit` is the `data-id` a click through the
/// ref must reach; `None` for one a click is not the way to use.
struct Actionable {
    role: &'static str,
    name: &'static str,
    hit: Option<&'static str>,
}

const fn act(role: &'static str, name: &'static str, hit: &'static str) -> Actionable {
    Actionable {
        role,
        name,
        hit: Some(hit),
    }
}

const fn listed(role: &'static str, name: &'static str) -> Actionable {
    Actionable {
        role,
        name,
        hit: None,
    }
}

struct Fixture {
    file: &'static str,
    actionable: &'static [Actionable],
    /// Lines that must show, as the start of the line after its `- `.
    structure: &'static [&'static str],
    /// Text that must not show anywhere in the snapshot.
    hidden: &'static [&'static str],
    /// Text typed into, or options chosen in, elements through their refs.
    edits: &'static [Edit],
}

/// An edit through a ref, after which the element's line shows `value`.
enum Edit {
    /// Types the text into the element.
    Type(&'static str, &'static str, &'static str),
    /// Chooses the option of a select by its label.
    Choose(&'static str, &'static str, &'static str),
}

const FIXTURES: &[Fixture] = &[
    Fixture {
        file: "forms",
        actionable: &[
            act("textbox", "Full name", "name"),
            act("checkbox", "Accept terms", "terms"),
            act("radio", "Small", "small"),
            act("radio", "Large", "large"),
            act("combobox", "Color", "color"),
            // Chosen with select_option, not clicked.
            listed("option", "Red"),
            listed("option", "Blue"),
            act("textbox", "Notes", "notes"),
            act("searchbox", "Query", "query"),
            act("textbox", "Email", "email"),
            act("spinbutton", "Count", "count"),
            act("slider", "Volume", "volume"),
            act("button", "Preview", "preview"),
            act("button", "Send", "send"),
        ],
        structure: &[r#"group "Size""#, r#"button "Locked" [disabled]"#],
        hidden: &["secret"],
        edits: &[
            Edit::Type("textbox", "Notes", "Hello"),
            Edit::Choose("combobox", "Color", "Red"),
        ],
    },
    Fixture {
        file: "lists",
        actionable: &[
            act("link", "Home", "home"),
            act("link", "Docs", "docs"),
            act("button", "First step", "first"),
            act("button", "Second step", "second"),
            act("tab", "Board", "board"),
            act("tab", "Table", "table"),
            act("menuitem", "Rename", "rename"),
            act("menuitemcheckbox", "Pinned", "pin"),
            act("treeitem", "src", "src"),
            act("listbox", "Fruit", "fruit"),
            act("option", "Apple", "apple"),
        ],
        structure: &[
            r#"navigation "Sections""#,
            "list",
            "listitem",
            r#"tablist "Views""#,
            r#"menu "Actions""#,
            r#"tree "Files""#,
        ],
        hidden: &[],
        edits: &[],
    },
    Fixture {
        file: "dialogs",
        actionable: &[
            act("button", "Outside", "outside"),
            act("button", "Save", "save"),
            act("button", "Confirm", "confirm"),
            act("button", "More", "more"),
        ],
        structure: &[
            r#"dialog "Settings""#,
            r#"heading "Settings""#,
            r#"dialog "Confirm""#,
        ],
        hidden: &["Never shown", "Folded"],
        edits: &[],
    },
    Fixture {
        file: "shadow",
        actionable: &[
            act("button", "Before", "before"),
            act("button", "Inner", "inner"),
            act("textbox", "Code", "code"),
            // Labelled by an element in its own shadow root, not the
            // document's element with the same id.
            act("textbox", "Lookup", "lookup"),
            act("combobox", "Mode", "mode"),
            listed("option", "One"),
            listed("option", "Two"),
            // Named by the text slotted into it, not the slot's fallback.
            act("button", "Save", "save"),
            act("button", "Slotted", "slotted"),
            act("button", "After", "after"),
        ],
        structure: &[r#"heading "Card""#],
        hidden: &["Fallback"],
        edits: &[
            Edit::Type("textbox", "Code", "abc"),
            Edit::Choose("combobox", "Mode", "Two"),
        ],
    },
    Fixture {
        file: "draggable",
        actionable: &[
            // Named by its text, having no other name.
            act("group", "Plain", "plain"),
            act("group", "Card", "card"),
            act("group", "Inline", "inline"),
            // Dragged, not clicked.
            listed("group", "Disabled card"),
            // Its text as rendered, without what is folded away.
            listed("group", "Folded card More"),
            act("button", "More", "more"),
            act("listitem", "Item", "item"),
            act("link", "Moved link", "moved"),
            listed("group", "Outer Inner Nested"),
            act("group", "Inner", "inner"),
            act("button", "Nested", "nested"),
            act("img", "", "empty-image"),
            act("group", "Shadow card", "shadow"),
            act("img", "", "shadow-image"),
            act("group", "Shadow anchor", "shadow-anchor"),
            act("link", "Default link", "link"),
            act("button", "Visible child", "visible-child"),
            act("button", "Labelled", "labelled"),
        ],
        structure: &[
            r#"group "Plain" [draggable] [ref="#,
            r#"group "Card" [draggable] [ref="#,
            r#"link "Moved link" [draggable] [ref="#,
            r#"group "Outer Inner Nested" [draggable] [ref="#,
            r#"group "Inner" [draggable] [ref="#,
            "img [draggable] [ref=",
            r#"group "Shadow card" [draggable] [ref="#,
            r#"group "Shadow anchor" [draggable] [ref="#,
            r#"link "Default link" [ref="#,
        ],
        hidden: &[
            r#""Default image" [draggable]"#,
            "Closed details",
            "Skipped content",
            "Hidden card",
            "Aria hidden card",
            "Display hidden drag",
            "Visibility hidden drag",
            "Aria hidden ancestor drag",
            "Inert drag",
            "Inert ancestor drag",
            "Frame drag",
            "Slot fallback drag",
        ],
        edits: &[],
    },
    Fixture {
        file: "iframe",
        actionable: &[act("button", "Top", "top"), act("button", "Below", "below")],
        structure: &[],
        // Main-frame scope: frame contents are not walked.
        hidden: &["In frame"],
        edits: &[],
    },
    Fixture {
        file: "hidden",
        actionable: &[
            act("button", "Shown", "shown"),
            act("button", "Revealed", "revealed"),
            // Outside the page's scrollable area: listed, but no engine can
            // bring it into view to click.
            listed("button", "Offscreen"),
        ],
        structure: &[],
        hidden: &[
            "Display none",
            "Visibility hidden",
            "Hidden attribute",
            "Aria hidden",
            "Inert",
        ],
        edits: &[],
    },
];

/// One snapshot line: indent depth, role, name, ref.
struct Line<'a> {
    text: &'a str,
    role: &'a str,
    name: String,
    reference: Option<&'a str>,
}

fn parse(text: &str) -> Vec<Line<'_>> {
    text.lines()
        .filter_map(|text| {
            let rest = text.trim_start().strip_prefix("- ")?;
            let (role, rest) = rest.split_once(' ').unwrap_or((rest, ""));
            let name = if rest.starts_with('"') {
                let mut stream = serde_json::Deserializer::from_str(rest).into_iter::<String>();
                stream.next().and_then(Result::ok).unwrap_or_default()
            } else {
                String::new()
            };
            let reference = rest
                .split_once("[ref=")
                .and_then(|(_, after)| after.split_once(']'))
                .map(|(reference, _)| reference);
            Some(Line {
                text,
                role,
                name,
                reference,
            })
        })
        .collect()
}

fn label(role: &str, name: &str) -> String {
    if name.is_empty() {
        role.to_owned()
    } else {
        format!("{role} {name:?}")
    }
}

/// Lines `a` holds that `b` lacks, in `a`'s order, counting repeats.
fn missing_from(a: &[String], b: &[String]) -> Vec<String> {
    let mut left = b.to_vec();
    a.iter()
        .filter(|item| match left.iter().position(|other| other == *item) {
            Some(at) => {
                left.remove(at);
                false
            }
            None => true,
        })
        .cloned()
        .collect()
}

/// Runs every fixture on `context` and returns this engine's differences
/// from the expectations. Panics when a ref acts on another element.
async fn differences<C: Context>(context: &C, url_of: &impl Fn(&str) -> String) -> Vec<String> {
    let mut found = Vec::new();
    for fixture in FIXTURES {
        let tab = context
            .open_tab(Some(&url_of(&format!("parity/{}.html", fixture.file))))
            .await
            .unwrap_or_else(|error| panic!("open {}: {error}", fixture.file));
        let snapshot = context.snapshot(&tab).await.unwrap().text;
        if std::env::var_os("CLAST_PARITY_PRINT").is_some() {
            println!("=== {}\n{snapshot}", fixture.file);
        }
        let lines = parse(&snapshot);
        let actual: Vec<String> = lines
            .iter()
            .filter(|line| line.reference.is_some())
            .map(|line| label(line.role, &line.name))
            .collect();
        let expected: Vec<String> = fixture
            .actionable
            .iter()
            .map(|element| label(element.role, element.name))
            .collect();
        let missing = missing_from(&expected, &actual);
        let unexpected = missing_from(&actual, &expected);
        // The elements both have must also come in the same order, or a
        // positional choice ("the second button") picks another element.
        if missing_from(&expected, &missing) != missing_from(&actual, &unexpected) {
            found.push(format!(
                "{}: refs out of order: {}",
                fixture.file,
                actual.join(", ")
            ));
        }
        for line in missing {
            found.push(format!("{}: no ref for {line}", fixture.file));
        }
        for line in unexpected {
            found.push(format!("{}: unexpected ref for {line}", fixture.file));
        }
        for wanted in fixture.structure {
            let shown = lines
                .iter()
                .any(|line| line.text.trim_start()[2..].starts_with(wanted));
            if !shown {
                found.push(format!("{}: no line {wanted}", fixture.file));
            }
        }
        for text in fixture.hidden {
            if snapshot.contains(text) {
                found.push(format!("{}: hidden text shows {text:?}", fixture.file));
            }
        }
        click_through(context, &tab, fixture).await;
        found.extend(edit_through(context, &tab, fixture).await);
        context.close_tab(&tab).await.unwrap();
    }
    found
}

/// Runs the fixture's edits through refs from fresh snapshots and returns
/// each edit that failed or left another value on the element's line.
async fn edit_through<C: Context>(context: &C, tab: &TabId, fixture: &Fixture) -> Vec<String> {
    let mut found = Vec::new();
    for edit in fixture.edits {
        let (Edit::Type(role, name, input) | Edit::Choose(role, name, input)) = *edit;
        let wanted = label(role, name);
        let line_of = |snapshot: &str| {
            snapshot
                .lines()
                .find(|line| {
                    parse(line).first().is_some_and(|line| {
                        line.reference.is_some() && label(line.role, &line.name) == wanted
                    })
                })
                .map(str::to_owned)
        };
        let snapshot = context.snapshot(tab).await.unwrap().text;
        let Some(line) = line_of(&snapshot) else {
            // Reported as a missing ref already.
            continue;
        };
        let reference = parse(&line)[0].reference.unwrap().to_owned();
        let done = match edit {
            Edit::Type(..) => context.type_text(tab, &reference, input).await,
            Edit::Choose(..) => context
                .select_option(tab, &reference, input)
                .await
                .map(drop),
        };
        if let Err(error) = done {
            found.push(format!(
                "{}: {wanted} refused {input:?}: {error}",
                fixture.file
            ));
            continue;
        }
        let after = context.snapshot(tab).await.unwrap().text;
        let shown = line_of(&after).unwrap_or_default();
        if !shown.ends_with(&format!(": {}", serde_json::to_string(input).unwrap())) {
            found.push(format!(
                "{}: {wanted} shows {shown:?} after {input:?}",
                fixture.file
            ));
        }
    }
    found
}

/// Clicks each expected element through the ref its line has in a fresh
/// snapshot, as an agent would, and checks which element the click reached.
async fn click_through<C: Context>(context: &C, tab: &TabId, fixture: &Fixture) {
    let mut clicks = 0u32;
    for (index, element) in fixture.actionable.iter().enumerate() {
        let Some(hit) = element.hit else { continue };
        let wanted = label(element.role, element.name);
        // Which occurrence of this role and name the element is.
        let nth = fixture.actionable[..index]
            .iter()
            .filter(|earlier| label(earlier.role, earlier.name) == wanted)
            .count();
        let snapshot = context.snapshot(tab).await.unwrap().text;
        let Some(reference) = parse(&snapshot)
            .iter()
            .filter(|line| line.reference.is_some() && label(line.role, &line.name) == wanted)
            .nth(nth)
            .and_then(|line| line.reference)
            .map(str::to_owned)
        else {
            // Reported as a missing ref already.
            continue;
        };
        context
            .click(tab, &reference)
            .await
            .unwrap_or_else(|error| panic!("{}: click {wanted}: {error}", fixture.file));
        let after = context.snapshot(tab).await.unwrap().text;
        // `hit.js` writes `hit <count> <ids>`: the clicks so far, and the
        // marked elements the last one passed through, innermost first. The
        // count must rise by exactly one, so a click that dispatched nothing
        // cannot pass on the previous click's record. A click at the
        // element's centre may land on a child of it (an option in its
        // listbox); it must pass through the element itself.
        let record = after
            .lines()
            .find_map(|line| {
                let start = line.find("\"hit ")?;
                line[start + 5..].split('"').next()
            })
            .unwrap_or("nothing");
        let (count, reached) = record.split_once(' ').unwrap_or(("", record));
        clicks += 1;
        assert!(
            count == clicks.to_string() && reached.split('>').any(|id| id == hit),
            "{}: click {clicks} on {wanted} through {reference} recorded {record:?}, not {hit}\n{after}",
            fixture.file
        );
    }
}

/// Asserts that fill never returns a password field's value: not the
/// person's password a page kept by refusing the edit, and not after the
/// page turned the field into a text field, on focus or after an edit.
/// Other fields still read back.
async fn assert_fill_hides_passwords<C: Context>(
    engine: &str,
    context: &C,
    url_of: &impl Fn(&str) -> String,
) {
    let tab = context
        .open_tab(Some(&url_of("parity/password.html")))
        .await
        .unwrap();
    let snapshot = context.snapshot(&tab).await.unwrap().text;
    let ref_named = |name: &str| {
        parse(&snapshot)
            .into_iter()
            .find(|line| line.name == name)
            .and_then(|line| line.reference)
            .unwrap_or_else(|| panic!("{engine}: no ref for {name:?} in\n{snapshot}"))
            .to_owned()
    };
    for (name, text) in [
        ("Kept password", "agent text"),
        ("Kept password", ""),
        ("New password", "agent text"),
        ("Focus password", "agent text"),
        // The first fill turns it into a text field holding the password.
        ("Shown password", "agent text"),
        ("Shown password", "agent text"),
    ] {
        let value = context.fill(&tab, &ref_named(name), text).await.unwrap();
        assert_eq!(value, "", "{engine}: fill on {name:?} returned its value");
    }
    let nickname = context.fill(&tab, &ref_named("Nickname"), "Ada").await;
    assert_eq!(nickname.unwrap(), "Ada", "{engine}");
    context.close_tab(&tab).await.unwrap();
}

async fn assert_snapshots_hide_revealed_passwords<C: Context>(
    engine: &str,
    context: &C,
    url_of: &impl Fn(&str) -> String,
) {
    let tab = context
        .open_tab(Some(&url_of("parity/password.html")))
        .await
        .unwrap();
    let snapshot = context.snapshot(&tab).await.unwrap().text;
    let reference = |name| {
        parse(&snapshot)
            .into_iter()
            .find(|line| line.name == name)
            .and_then(|line| line.reference)
            .unwrap_or_else(|| panic!("{engine}: no ref for {name:?} in\n{snapshot}"))
    };
    let container = parse(&snapshot)
        .into_iter()
        .find(|line| line.role == "button" && line.name.starts_with("Password control"))
        .and_then(|line| line.reference)
        .expect("password's enclosing button");
    for (name, show, secret, container) in [
        (
            "New password",
            "Show new password",
            "agent-test-password",
            Some(container),
        ),
        (
            "Switched password",
            "Show switched password",
            "switch-test-password",
            None,
        ),
    ] {
        let field = reference(name);
        assert_eq!(context.fill(&tab, field, secret).await.unwrap(), "");
        context.click(&tab, reference(show)).await.unwrap();
        for root in [None, Some(field)].into_iter().chain(container.map(Some)) {
            let hidden = match root {
                None => context.snapshot(&tab).await.unwrap(),
                Some(r) => context.snapshot_root(&tab, r).await.unwrap(),
            };
            assert!(hidden.text.contains(name), "{engine}: {hidden:?}");
            assert!(!hidden.text.contains(secret), "{engine}: {hidden:?}");
            let revealed = context
                .snapshot_with_revealed_passwords(&tab, root)
                .await
                .unwrap();
            assert!(revealed.text.contains(secret), "{engine}: {revealed:?}");
        }
    }
    let masked = context
        .snapshot_with_revealed_passwords(&tab, Some(reference("Kept password")))
        .await
        .unwrap();
    assert!(masked.text.contains("[secret]"), "{engine}: {masked:?}");
    assert!(
        !masked.text.contains("person-typed-secret"),
        "{engine}: {masked:?}"
    );
    context.close_tab(&tab).await.unwrap();
}

/// Asserts this engine's differences are exactly the listed ones.
pub async fn assert_parity<C: Context>(engine: &str, context: &C, url_of: impl Fn(&str) -> String) {
    assert_fill_hides_passwords(engine, context, &url_of).await;
    assert_snapshots_hide_revealed_passwords(engine, context, &url_of).await;
    let found = differences(context, &url_of).await;
    let listed: Vec<String> = known_differences::KNOWN
        .iter()
        .filter(|known| known.engine == engine)
        .map(|known| known.difference.to_owned())
        .collect();
    let unlisted = missing_from(&found, &listed);
    let stale = missing_from(&listed, &found);
    assert!(
        unlisted.is_empty() && stale.is_empty(),
        "{engine} snapshot parity (#920)\n\
         unlisted differences (fix them, or list them with a reason in \
         fixtures/parity/known_differences.rs):\n  {}\n\
         listed differences that no longer occur (remove them):\n  {}",
        unlisted.join("\n  "),
        stale.join("\n  "),
    );
}
