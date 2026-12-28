use clast_browser_engine::passwords::Passwords;
use clast_browser_engine::shown::traffic::{hide_message, hide_request};
use clast_browser_engine::{ConsoleMessage, NetworkRequest};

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
            hide_message(message, &passwords);
        }
        for request in records.network.iter_mut().flatten() {
            hide_request(request, &passwords);
        }
        records
    }
}
