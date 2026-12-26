//! What any browser UI needs besides its widgets: page input and popups,
//! the loop that drives a watched tab, the open tabs and when they sleep,
//! the address bar's search and suggestions, and saved logins. Nothing here depends on a windowing
//! toolkit or a native UI framework.

pub mod address_prefix;
pub mod drive;
pub mod logins;
#[cfg(any(test, target_os = "linux", windows))]
pub mod popup_panel;
pub mod search;
pub mod search_engines;
pub mod sleep;
pub mod suggest;
pub mod tab_control;
pub mod tabs;
pub mod watched_input;

use clast_browser_sdk::Error;

#[derive(Debug, thiserror::Error)]
pub enum ActionError {
    #[error("Enter an HTTP or HTTPS address.")]
    InvalidAddress,
    #[error("This tab cannot {0}.")]
    Unsupported(tabs::Ability),
    #[error(transparent)]
    Sdk(#[from] Error),
}

pub fn navigation_url(address: &str) -> std::result::Result<String, ActionError> {
    let address = address.trim();
    let full = if has_scheme(address) || address == "about:blank" {
        address.to_owned()
    } else {
        format!("https://{address}")
    };
    let url = url::Url::parse(&full).map_err(|_| ActionError::InvalidAddress)?;
    match url.scheme() {
        "http" | "https" => Ok(url.into()),
        "about" if address == "about:blank" => Ok(full),
        _ => Err(ActionError::InvalidAddress),
    }
}

/// A scheme only counts at the start, so a bare host may carry a URL in its query.
fn has_scheme(address: &str) -> bool {
    address.split_once("://").is_some_and(|(scheme, _)| {
        scheme.starts_with(|c: char| c.is_ascii_alphabetic())
            && scheme
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.'))
    })
}
