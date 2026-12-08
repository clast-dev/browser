use clast_browser_engine::passwords::Passwords;
use clast_browser_engine::{ConsoleMessage, NetworkRequest};

use crate::passwords::hide;

/// What a tab recorded since it opened, without the passwords typed in it.
pub struct TabRecords {
    pub console: Vec<ConsoleMessage>,
    /// `None` on a WebKit that does not report them.
    pub network: Option<Vec<NetworkRequest>>,
}

/// [`TabRecords`] as AppKit hands them over, and the passwords still to hide.
pub(super) struct RawRecords {
    pub(super) records: TabRecords,
    pub(super) passwords: Passwords,
}

impl RawRecords {
    /// Off the AppKit thread: there can be a lot of text.
    pub(super) fn hidden(self) -> TabRecords {
        let mut records = self.records;
        let passwords = self.passwords.values();
        if passwords.is_empty() {
            return records;
        }
        for message in &mut records.console {
            message.text = hide(&message.text, &passwords);
            if let Some(url) = &mut message.url {
                *url = hide(url, &passwords);
            }
        }
        for request in records.network.iter_mut().flatten() {
            let answer = [&mut request.mime_type, &mut request.failure];
            let sent = [&mut request.method, &mut request.url];
            for text in sent.into_iter().chain(answer.into_iter().flatten()) {
                *text = hide(text, &passwords);
            }
        }
        records
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_request_shows_a_typed_password_nowhere() {
        let typed = "hunter22".to_owned();
        let mut passwords = Passwords::default();
        passwords.record(&format!(r#"["f", "{typed}", true]"#));
        let request = NetworkRequest {
            id: "1".into(),
            method: typed.clone(),
            url: format!("http://a/{typed}"),
            resource_type: "Fetch".into(),
            status: None,
            mime_type: Some(format!("text/{typed}")),
            failure: Some(format!("cannot load http://a/{typed}")),
            script: None,
            messages: None,
        };
        let records = TabRecords {
            console: Vec::new(),
            network: Some(vec![request]),
        };
        let shown = RawRecords { records, passwords }.hidden().network.unwrap();
        let shown = format!("{shown:?}");
        assert!(!shown.contains(&typed), "{shown}");
        assert_eq!(shown.matches("[secret]").count(), 4, "{shown}");
    }
}
