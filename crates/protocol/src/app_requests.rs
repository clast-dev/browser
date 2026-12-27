use serde::{Deserialize, Serialize};

/// What a tab needs its app to answer.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum AppWant {
    Download {
        url: String,
        filename: String,
    },
    Files {
        multiple: bool,
    },
    #[serde(other)]
    Unknown,
}

/// An app's answer. Paths are absolute and refer to the service's machine.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum AppAnswer {
    Save {
        path: crate::SecretValue,
        replace: bool,
    },
    Files {
        paths: Vec<crate::SecretValue>,
    },
    Refuse,
    #[serde(other)]
    Unknown,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum AppRequestEnd {
    Answered,
    Refused,
    Timeout,
    Cancelled,
    #[serde(other)]
    Unknown,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum FileActivity {
    Download,
    FilePicker,
    #[serde(other)]
    Unknown,
}

impl AppWant {
    pub fn activity(&self) -> FileActivity {
        match self {
            Self::Download { .. } => FileActivity::Download,
            Self::Files { .. } => FileActivity::FilePicker,
            Self::Unknown => FileActivity::Unknown,
        }
    }
}

/// What the workspace can know about the outcome, without local paths.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum FileOutcome {
    NoApp,
    Refused,
    Timeout,
    Finished,
    Failed,
    #[serde(other)]
    Unknown,
}

/// A download of the workspace, as its agents may know it
/// ([`crate::Op::ListDownloads`]).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Download {
    /// Grows with each download of the workspace.
    pub id: u64,
    /// The tab whose page began it. It may have closed since.
    pub tab: String,
    pub state: DownloadState,
    /// Where the whole file is, on the service's machine. Only of a finished
    /// download whose app shared it ([`crate::Op::AnswerAppRequest`]).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum DownloadState {
    /// An app is to say whether it may be saved.
    Asked,
    /// An app said yes, and the file is not at its place yet.
    Saving,
    Finished,
    /// No app was attached.
    NoApp,
    Refused,
    Timeout,
    /// Its page went before an app answered.
    Cancelled,
    /// It broke off or could not be saved.
    Failed,
    #[serde(other)]
    Unknown,
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{from_value, json, to_value};

    #[test]
    fn app_request_wire_values_keep_paths_private_in_debug_and_read_new_kinds() {
        let answer = AppAnswer::Save {
            path: crate::SecretValue("/private-fixture/file.txt".into()),
            replace: false,
        };
        assert_eq!(
            to_value(&answer).unwrap(),
            json!({ "kind": "save", "path": "/private-fixture/file.txt", "replace": false }),
        );
        assert!(!format!("{answer:?}").contains("/private-fixture"));
        assert_eq!(
            from_value::<AppWant>(json!({ "kind": "future", "details": true })).unwrap(),
            AppWant::Unknown
        );
        let download = json!({ "kind": "download", "url": "blob:", "filename": "test.txt" });
        let mut with_extra_field = download.clone();
        with_extra_field["size"] = json!(5);
        assert_eq!(
            to_value(from_value::<AppWant>(with_extra_field).unwrap()).unwrap(),
            download
        );
        assert_eq!(
            from_value::<AppAnswer>(json!({ "kind": "future" })).unwrap(),
            AppAnswer::Unknown
        );
        assert_eq!(
            from_value::<AppRequestEnd>(json!("future")).unwrap(),
            AppRequestEnd::Unknown
        );
    }
}
