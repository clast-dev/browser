//! #201: inspecting an element answers the same in every engine that can:
//! its markup without the values of its fields, selectors that find it, and
//! nothing changed on the page. Runs on `fixtures/inspect.html`, whose
//! scripts replace the DOM functions an inspection would call.

use clast_browser_engine::{
    Context, EngineError, InspectOptions, InspectTarget, Inspected, InspectedCandidate,
    InspectedPlace, TabId,
};

fn levels(depth: u32) -> InspectOptions {
    InspectOptions { depth, name: None }
}

async fn inspect<C: Context>(context: &C, tab: &TabId, selector: &str) -> Inspected {
    let target = InspectTarget::Selector(selector.into());
    let found = context.inspect(tab, &target, &levels(3)).await;
    found
        .unwrap_or_else(|e| panic!("{selector}: {e}"))
        .unwrap_or_else(|| panic!("{selector} matches nothing"))
}

fn selectors(found: &Inspected, kept: impl Fn(&InspectedCandidate) -> bool) -> Vec<&str> {
    let kept = found.candidates.iter().filter(|c| kept(c));
    kept.map(|c| c.selector.as_str()).collect()
}

/// `url` is the fixture's.
pub async fn assert_inspects<C: Context>(context: &C, url: &str) {
    let tab = context.open_tab(Some(url)).await.unwrap();

    // Generated names are told apart, whoever made them up.
    let buy = inspect(context, &tab, "button").await;
    let stable = selectors(&buy, |c| c.unique && !c.generated);
    assert_eq!(stable[0], r#"[data-testid="buy"]"#);
    assert!(stable.contains(&"button.primary"), "{stable:?}");
    let generated = selectors(&buy, |c| c.generated);
    assert_eq!(generated, ["#\\:r5\\:", "button.css-1x2y3z"]);
    // The submit button is in the document too, the shadowed one is not.
    assert_eq!(buy.matched.as_ref().unwrap().count, 2);

    // An element with nothing but generated classes, and no role.
    let price = inspect(context, &tab, "span").await;
    let stable = selectors(&price, |c| c.unique && !c.generated);
    assert_eq!(stable, ["#shop span", "#shop > div:nth-of-type(1) > span"]);
    let generated = selectors(&price, |c| c.generated);
    assert_eq!(generated, ["span.Price_amount__3kF2a.Text___MAuNs"]);

    // An item offers its list, whatever state one of the items is in, and a
    // part of an item offers that part of each.
    for (selector, all) in [
        ("li:nth-child(2)", "#results > li"),
        ("li.active", "#results > li"),
        ("li:nth-child(2) a", "#results > li > a"),
        ("#mixed > li", "#mixed > li"),
    ] {
        let item = inspect(context, &tab, selector).await;
        let similar = item.similar.as_ref().unwrap();
        assert_eq!((similar.selector.as_str(), similar.matches), (all, 3));
    }

    // Each selector called unique finds its element and no other, as a
    // workflow looks for it.
    for target in ["button", "span", "li:nth-child(2)", "li a", "form", "i"] {
        let wanted = context.locate(&tab, target).await.unwrap().unwrap();
        let found = inspect(context, &tab, target).await;
        let unique = selectors(&found, |c| c.unique);
        assert!(!unique.is_empty(), "{target}");
        for selector in unique {
            let located = context.locate(&tab, selector).await.unwrap().unwrap();
            assert_eq!(located.r#ref, wanted.r#ref, "{target}: {selector}");
            assert!(!located.more, "{target}: {selector}");
        }
        // The same element by its ref reads the same.
        let by_ref = InspectTarget::Ref(wanted.r#ref);
        let by_ref = context.inspect(&tab, &by_ref, &levels(3)).await;
        let by_ref = by_ref.unwrap().unwrap();
        assert!(by_ref.matched.is_none());
        assert_eq!(by_ref.path, found.path);
    }

    // No field's value, wherever the page repeats it; a choice's own stays.
    let form = inspect(context, &tab, "form").await;
    assert_eq!(form.path, ["html", "body", "main#shop", "form"]);
    assert!(selectors(&form, |c| c.unique).contains(&r#"form[name="login"]"#));
    let form = form.to_json();
    assert!(!form.contains("fixture-"), "{form}");
    assert!(form.contains(r#"["value","large"]"#), "{form}");
    assert!(form.contains("You typed [secret]"), "{form}");

    // Also from a field inside a shadow root below the element. One whose tag
    // and attributes are named after a password is found by its place.
    for selector in ["x-login", "#named", "ol > *", "u"] {
        let found = inspect(context, &tab, selector).await;
        assert!(!selectors(&found, |c| c.unique).is_empty(), "{selector}");
        let json = found.to_json();
        assert!(!json.contains("fixture-"), "{json}");
    }
    let inner = inspect(context, &tab, "x-login").await.to_json();
    assert!(inner.contains("Inner [secret]"), "{inner}");

    // A name the service read elsewhere is checked, not shown.
    for (name, hides) in [
        ("Buy now", false),
        ("Show fixture-inner", true),
        ("fixture%2Dpassword", true),
        (&*"long ".repeat(50), true),
    ] {
        let options = InspectOptions {
            depth: 0,
            name: Some(name.to_owned()),
        };
        let target = InspectTarget::Selector("button".into());
        let found = context.inspect(&tab, &target, &options).await;
        assert_eq!(found.unwrap().unwrap().hides_name, hides, "{name}");
    }

    // However the page encoded the copy; other encoded text stays.
    let json = inspect(context, &tab, "#encoded").await.to_json();
    assert!(!json.contains("steen"), "{json}");
    assert_eq!(json.matches(r#""[secret]""#).count(), 6, "{json}");
    assert!(json.contains("kept 100% & a+b"), "{json}");

    // Passwords that overlap are hidden as one.
    let json = inspect(context, &tab, "#overlapping").await.to_json();
    for part in ["durian", "kiwi", "lime"] {
        assert!(!json.contains(part), "{json}");
    }
    assert_eq!(json.matches(r#""a [secret] b""#).count(), 2, "{json}");
    assert_eq!(json.matches(r#""[secret]""#).count(), 2, "{json}");

    // A string too long to show leaves room for what follows it, here and in
    // the list of matches.
    for selector in ["#big", "#big *"] {
        let json = inspect(context, &tab, selector).await.to_json();
        assert!(json.contains("[3000000 characters]"), "{selector}");
        assert!(json.contains("After a long attribute"), "{json}");
    }
    // However much a page holds, the reply fits a host's line.
    let huge = inspect(context, &tab, "x-huge").await;
    assert_eq!(huge.matched.as_ref().unwrap().first.len(), 5);
    let size = huge.to_json().len();
    assert!(size < 8 << 20, "{size}");

    // Depth stops the walk and says so.
    let deep = InspectTarget::Selector("#deep".into());
    for (depth, shown, omitted) in [(1, 1, 1), (9, 4, 0)] {
        let found = context.inspect(&tab, &deep, &levels(depth)).await;
        let json = found.unwrap().unwrap().to_json();
        assert_eq!(json.matches(r#""tag":"section""#).count(), shown, "{json}");
        assert_eq!(json.matches(r#""omitted":1"#).count(), omitted, "{json}");
    }

    // Where a selector run on the document does not reach.
    for (selector, place, through) in [
        (".inner", InspectedPlace::Shadow, "(shadow root)"),
        (".framed", InspectedPlace::Frame, "(frame)"),
    ] {
        assert!(context.locate(&tab, selector).await.unwrap().is_none());
        let found = inspect(context, &tab, selector).await;
        assert_eq!(found.place, place);
        assert!(found.path.iter().any(|p| p == through), "{:?}", found.path);
        assert!(!found.candidates.is_empty());
        assert!(selectors(&found, |c| c.unique).is_empty(), "{selector}");
    }

    let none = InspectTarget::Selector("video".into());
    let none = context.inspect(&tab, &none, &levels(3)).await;
    assert!(none.unwrap().is_none());
    let invalid = InspectTarget::Selector("a[".into());
    assert!(matches!(
        context.inspect(&tab, &invalid, &levels(3)).await,
        Err(EngineError::InvalidSelector(s)) if s == "a["
    ));
    let unknown = InspectTarget::Ref("e999999".into());
    assert!(matches!(
        context.inspect(&tab, &unknown, &levels(3)).await,
        Err(EngineError::UnknownRef(_))
    ));

    assert_eq!(context.tab_info(&tab).await.unwrap().title, "unchanged");

    // The mark that hides a password is not searched for passwords.
    let marks = url.replace("inspect.html", "inspect-marks.html");
    context.navigate(&tab, &marks).await.unwrap();
    let json = inspect(context, &tab, "#text").await.to_json();
    // An app then looks for what the tab held too, and a password that reaches
    // from one mark into the next makes them one.
    let by_app = context.hidden_by_app(&tab, &[]).await.unwrap().is_some();
    let marks = "[secret]".repeat(if by_app { 1 } else { 4096 });
    assert!(json.contains(&format!("\"{marks}\"")), "{json}");
    assert!(json.len() < 40_000, "{}", json.len());
    context.close_tab(&tab).await.unwrap();
}
