//! Keeps what a tab's password fields held out of the replies about the tab.
//! The service hides it where the engine tells it. An app that keeps it is
//! asked for each text instead ([`Context::hidden_by_app`]).

use clast_browser_engine::{Context, EngineError, Result, ShownText, TabId};
use clast_browser_protocol::{Dialog, ErrorBody, ErrorCode, SECRET_MARK, Untrusted};

use crate::scope::hide_marked_address;
use crate::secrets::{self, Redactor};

/// Hides in a page's address what the tab's password fields held and the
/// values of `known`.
pub(crate) async fn address<C: Context>(
    ws: &C,
    tab: &TabId,
    known: Option<&Redactor>,
    url: &mut String,
) -> Result<()> {
    let passwords = ws.typed_passwords(tab).await?;
    let read = [ShownText::Address(url.clone())];
    let by_app = ws.hidden_by_app(tab, &read).await?;
    secrets::hide_address(&passwords, known, url);
    join(&read, by_app, [url]);
    Ok(())
}

/// The same for a page's address and its title.
pub(crate) async fn page<C: Context>(
    ws: &C,
    tab: &TabId,
    known: Option<&Redactor>,
    url: &mut String,
    title: &mut String,
) -> Result<()> {
    let passwords = ws.typed_passwords(tab).await?;
    let named = match secrets::is_address(title, url) {
        true => ShownText::Address(title.clone()),
        false => ShownText::Title(title.clone()),
    };
    let read = [ShownText::Address(url.clone()), named];
    let by_app = ws.hidden_by_app(tab, &read).await?;
    secrets::hide_page(&passwords, known, url, title);
    join(&read, by_app, [url, title]);
    Ok(())
}

pub(crate) const TAB_CLOSED: &str = "the tab closed during the call";

/// The same for the error `e` of a call on a tab, which can name an address or
/// an element of the page. When what to hide is not known, why is all the error
/// says next to its code.
pub(crate) async fn error<C: Context>(
    ws: &C,
    tab: &TabId,
    known: Option<&Redactor>,
    mut e: ErrorBody,
) -> ErrorBody {
    // The service's and the browser's own words.
    if matches!(
        e.code,
        ErrorCode::UnknownTab
            | ErrorCode::TabClosed
            | ErrorCode::BrowserCrashed
            | ErrorCode::PageCrashed
            | ErrorCode::HostUnavailable
            | ErrorCode::UnderHumanControl
            | ErrorCode::StaleRef
            | ErrorCode::UnknownRef
    ) {
        return e;
    }
    let read = [ShownText::Error(e.message.clone())];
    let told = async {
        let passwords = ws.typed_passwords(tab).await?;
        Ok((passwords, ws.hidden_by_app(tab, &read).await?))
    };
    match told.await {
        Ok((passwords, by_app)) => {
            secrets::hide_error(&passwords, known, &mut e);
            join(&read, by_app, [&mut e.message]);
        }
        Err(EngineError::UnknownTab(_)) => e.message = TAB_CLOSED.into(),
        Err(gone) => e.message = crate::error(gone).message,
    }
    e
}

/// The same for each of `texts`, which a page says. `known` has what the
/// service knows of the password fields too.
pub(crate) async fn texts<C: Context>(
    ws: &C,
    tab: &TabId,
    known: Option<&Redactor>,
    texts: &mut [String],
) -> Result<()> {
    let read: Vec<_> = texts.iter().cloned().map(ShownText::Page).collect();
    let by_app = ws.hidden_by_app(tab, &read).await?;
    if let Some(known) = known {
        // An app hides in an anchor before the service has it. Next to its mark
        // can be the rest of a value.
        let marked = |text: &&mut String| by_app.is_some() && text.contains(SECRET_MARK);
        (texts.iter_mut().filter(marked)).for_each(|text| SECRET_MARK.clone_into(text));
        texts.iter_mut().for_each(|text| known.str(text));
    }
    join(&read, by_app, texts);
    Ok(())
}

/// The same for a dialog, and the origin it names.
pub(crate) async fn dialog<C: Context>(
    ws: &C,
    tab: &TabId,
    known: Option<&Redactor>,
    dialog: &mut Dialog,
) -> Result<()> {
    let said = [Some(&mut dialog.message), dialog.default_prompt.as_mut()];
    let said: Vec<&mut Untrusted> = said.into_iter().flatten().collect();
    let read: Vec<_> = (said.iter())
        .flat_map(|said| {
            let origin = ShownText::Address(said.origin.clone());
            [origin, ShownText::Page(said.text.clone())]
        })
        .collect();
    let by_app = ws.hidden_by_app(tab, &read).await?;
    let mut texts: Vec<&mut String> = (said.into_iter())
        .flat_map(|said| [&mut said.origin, &mut said.text])
        .collect();
    if let Some(known) = known {
        texts.iter_mut().for_each(|text| known.str(text));
    }
    join(&read, by_app, texts);
    Ok(())
}

/// Hides in `shown`, the texts `read` as the service shows them, what an app
/// hid too. Where each hid something else, next to a mark can be the rest of a
/// value that has the other's in it, so more goes.
fn join<'a>(
    read: &[ShownText],
    by_app: Option<Vec<String>>,
    shown: impl IntoIterator<Item = &'a mut String>,
) {
    let by_app = by_app.into_iter().flatten();
    for ((read, by_app), shown) in read.iter().zip(by_app).zip(shown) {
        if by_app == read.text() || by_app == *shown {
            continue;
        }
        if *shown == read.text() {
            *shown = by_app;
            continue;
        }
        let origins = [&by_app, &*shown].map(|url| hide_marked_address(url));
        *shown = match (read, origins) {
            (ShownText::Address(_), [one, other]) if one == other => one,
            _ => SECRET_MARK.to_owned(),
        };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_text_that_app_and_service_hid_differently_shows_no_rest_of_a_value() {
        let address = |url: &str| ShownText::Address(url.to_owned());
        let joined = |read: ShownText, by_app: &str, shown: &str| {
            let mut shown = shown.to_owned();
            join(&[read], Some(vec![by_app.to_owned()]), [&mut shown]);
            shown
        };
        let plain = "https://a.test/#Hunter22";
        let hidden = "https://a.test/#[secret]";
        assert_eq!(joined(address(plain), hidden, plain), hidden);
        assert_eq!(joined(address(plain), plain, hidden), hidden);
        assert_eq!(joined(address(plain), hidden, hidden), hidden);
        assert_eq!(joined(address(plain), plain, plain), plain);
        // The service hides `Key-Hunter`, of which `Hunter22` starts inside.
        let read = address("https://a.test/Key-Hunter22");
        let shown = joined(
            read.clone(),
            "https://a.test/Key-[secret]",
            "https://a.test/[secret]22",
        );
        assert_eq!(shown, "https://a.test/[secret]");
        let shown = joined(read, "https://[secret].test/", "https://a.test/[secret]");
        assert_eq!(shown, "[secret]");
        let title = ShownText::Title("Key-Hunter22".into());
        assert_eq!(joined(title, "Key-[secret]", "[secret]22"), "[secret]");
        let mut shown = plain.to_owned();
        join(&[address(plain)], None, [&mut shown]);
        assert_eq!(shown, plain);
    }
}
