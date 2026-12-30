//! #690: a snapshot by `page_dom.js`, the reader WebKit and Firefox share,
//! says when its 64 KiB leave a part of the page out.

use clast_browser_engine::Context;

const BUDGET: usize = 64 * 1024;
const NOTE: &str = "  - note \"Snapshot truncated\"\n";

/// A page of text lines that use up the budget exactly, then `rest`.
fn full_page(rest: &str) -> String {
    let left = BUDGET - "- document \"Full\"\n".len();
    let around = "  - text \"\"\n".len();
    // The reader cuts a text after 256 characters.
    let long = 256 + around;
    let long_text = format!("<div>{}</div>", "x".repeat(256)).repeat(left / long);
    let last_text = "y".repeat(left % long - around);
    format!("data:text/html,<title>Full</title>{long_text}<div>{last_text}</div>{rest}")
}

pub async fn assert_says_when_it_is_cut(context: &impl Context) {
    for (rest, cut) in [
        ("", false),
        // Nothing of these would show.
        ("<!-- end --> <div hidden>Hidden</div>", false),
        ("<div>Left out</div>", true),
    ] {
        let tab = context.open_tab(Some(&full_page(rest))).await.unwrap();
        let text = context.snapshot(&tab).await.unwrap().text;
        let shown = text.strip_suffix(NOTE);
        assert_eq!(shown.is_some(), cut, "after {rest:?}");
        assert_eq!(shown.unwrap_or(&text).len(), BUDGET, "after {rest:?}");
        context.close_tab(&tab).await.unwrap();
    }
}
