//! What a built-in accessibility check of a page found (#626). A report
//! quotes nothing that the page chooses, so it needs no redaction.

use serde::{Deserialize, Serialize};

/// Most findings in one report, and most skipped parts.
pub const MAX_ACCESSIBILITY_ITEMS: usize = 100;

/// What [`Op::CheckAccessibility`](crate::Op::CheckAccessibility) found.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct AccessibilityReport {
    /// The check read all of the page: `skipped` is empty. Without findings,
    /// only a complete report says that the rules found nothing wrong.
    pub complete: bool,
    /// How many elements a rule applied to, the document included.
    pub checked: u64,
    /// In page order, at most [`MAX_ACCESSIBILITY_ITEMS`].
    pub findings: Vec<AccessibilityFinding>,
    /// Findings past that limit.
    #[serde(default, skip_serializing_if = "crate::is_zero")]
    pub findings_omitted: u64,
    /// What the check could not read, with the same limit.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub skipped: Vec<AccessibilitySkip>,
    #[serde(default, skip_serializing_if = "crate::is_zero")]
    pub skipped_omitted: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AccessibilityFinding {
    pub rule: AccessibilityRule,
    /// The element's role as Chromium computes it.
    pub role: String,
    /// Works like a ref from a snapshot, such as in
    /// [`Op::Inspect`](crate::Op::Inspect). None for the document itself.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub r#ref: Option<String>,
    /// The element is in a frame of the page.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub in_frame: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum AccessibilityRule {
    /// The page has no title.
    DocumentTitle,
    /// An image without alternative text. An empty `alt` marks a decorative
    /// one and passes, and so does an `<svg>` without a role.
    ImageAlt,
    ButtonName,
    LinkName,
    /// A form field without a label.
    FieldLabel,
    /// A tab, menu item or tree item without a name.
    ItemName,
    FrameTitle,
    /// A rule this version of the protocol does not know.
    #[serde(other)]
    Unknown,
}

impl AccessibilityRule {
    /// The name it has on the wire.
    pub fn name(self) -> &'static str {
        match self {
            Self::DocumentTitle => "document_title",
            Self::ImageAlt => "image_alt",
            Self::ButtonName => "button_name",
            Self::LinkName => "link_name",
            Self::FieldLabel => "field_label",
            Self::ItemName => "item_name",
            Self::FrameTitle => "frame_title",
            Self::Unknown => "unknown",
        }
    }

    /// What is wrong, how to fix it and the WCAG 2.2 success criterion.
    pub fn explain(self) -> &'static str {
        match self {
            Self::DocumentTitle => "the page has no title; add a <title> (WCAG 2.4.2)",
            Self::ImageAlt => {
                "the image has no alternative text; add alt, or alt=\"\" if it is decorative (WCAG 1.1.1)"
            }
            Self::ButtonName => "the button has no name; add text or aria-label (WCAG 4.1.2)",
            Self::LinkName => {
                "the link has no name; add text, or alt to the image in it (WCAG 2.4.4, 4.1.2)"
            }
            Self::FieldLabel => {
                "the field has no label; add a <label> or aria-label (WCAG 1.3.1, 4.1.2)"
            }
            Self::ItemName => "the item has no name; add text or aria-label (WCAG 4.1.2)",
            Self::FrameTitle => "the frame has no name; add title (WCAG 4.1.2)",
            Self::Unknown => "a rule this client does not know",
        }
    }
}

/// A part of the page the check could not judge.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AccessibilitySkip {
    pub reason: AccessibilitySkipReason,
    /// The element that holds the part, as [`AccessibilityFinding::ref`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub r#ref: Option<String>,
    /// As [`AccessibilityFinding::in_frame`].
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub in_frame: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum AccessibilitySkipReason {
    /// A frame whose page could not be read: it did not load, is a PDF, did
    /// not answer in time, changed meanwhile, has a role that hides it, or the
    /// page has too many frames.
    FrameUnread,
    /// Nothing tells what a canvas shows.
    Canvas,
    /// What an `<object>` or `<embed>` shows can be anything.
    Embedded,
    /// A reason this version of the protocol does not know.
    #[serde(other)]
    Unknown,
}

impl AccessibilitySkipReason {
    pub fn explain(self) -> &'static str {
        match self {
            Self::FrameUnread => "a frame that could not be read",
            Self::Canvas => "what a canvas shows",
            Self::Embedded => "what an <object> or <embed> shows",
            Self::Unknown => "a part for a reason this client does not know",
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn a_report_keeps_its_rules_by_name_and_accepts_later_ones() {
        for rule in [
            AccessibilityRule::DocumentTitle,
            AccessibilityRule::ImageAlt,
            AccessibilityRule::ButtonName,
            AccessibilityRule::LinkName,
            AccessibilityRule::FieldLabel,
            AccessibilityRule::ItemName,
            AccessibilityRule::FrameTitle,
        ] {
            assert_eq!(serde_json::to_value(rule).unwrap(), rule.name());
        }
        let report: AccessibilityReport = serde_json::from_value(json!({
            "complete": false, "checked": 3,
            "findings": [{ "rule": "later", "role": "button", "ref": "e1" }],
            "skipped": [{ "reason": "later" }]
        }))
        .unwrap();
        assert_eq!(report.findings[0].rule, AccessibilityRule::Unknown);
        assert_eq!(report.skipped[0].reason, AccessibilitySkipReason::Unknown);
    }
}
