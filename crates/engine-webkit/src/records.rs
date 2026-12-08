use clast_browser_engine::ConsoleMessage;
use clast_browser_engine::passwords::Passwords;

use crate::passwords::hide;

/// What a tab recorded since it opened, without the passwords typed in it.
pub struct TabRecords {
    pub console: Vec<ConsoleMessage>,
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
        records
    }
}
