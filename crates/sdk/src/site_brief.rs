use std::fmt::Write as _;

use crate::{BriefField, BriefSource, SiteBrief, Untrusted};

/// Short agent-facing view of a site brief. The JSON retains additional
/// evidence if the text reaches its limit.
pub fn describe_site_brief(brief: &SiteBrief) -> String {
    const LIMIT: usize = 8 << 10;
    const PAGE_LIMIT: usize = 1 << 10;

    let mut text = String::new();
    let mut page_count = 0;
    for page in &brief.pages {
        let prefix = if page_count == 0 { "Pages: " } else { ", " };
        if text.len() + prefix.len() + page.len() > PAGE_LIMIT {
            break;
        }
        let _ = write!(text, "{prefix}{page}");
        page_count += 1;
    }
    if page_count != 0 {
        text.push('\n');
    }
    let pages_end = text.len();
    let mut endpoint_ends = Vec::new();
    for (index, endpoint) in brief.endpoints.iter().enumerate() {
        let source = match endpoint.source {
            BriefSource::Traffic => "observed in traffic",
            BriefSource::Script => "only found in a script",
            BriefSource::Unknown => "unknown source",
        };
        let method = endpoint.method.as_deref().unwrap_or("unknown method");
        let origin = endpoint.origin.as_deref().unwrap_or_default();
        let _ = write!(text, "[{index}] {method} {origin}{}", endpoint.path);
        if let Some(operation) = endpoint.operation {
            let _ = write!(text, " (GraphQL operation {operation}");
            if let Some(name) = &endpoint.operation_name {
                let _ = write!(text, " {name}");
            }
            text.push(')');
        }
        let _ = writeln!(text, " [{source}]");
        if !endpoint.parameters.is_empty() {
            let _ = writeln!(text, "  Query: {}", endpoint.parameters.join(", "));
        }
        if !endpoint.statuses.is_empty() {
            let _ = writeln!(text, "  Status: {:?}", endpoint.statuses);
        }
        for (label, fields) in [
            ("Request", &endpoint.request),
            ("Response", &endpoint.response),
        ] {
            if !fields.is_empty() {
                let _ = writeln!(text, "  {label}: {}", describe_fields(fields));
            }
        }
        endpoint_ends.push(text.len());
    }
    let mut actions_and_selectors = String::new();
    for action in &brief.actions {
        let _ = write!(actions_and_selectors, "After {}", action.kind);
        if let Some(id) = &action.id {
            let _ = write!(actions_and_selectors, " ({id})");
        }
        let _ = writeln!(actions_and_selectors, ": endpoints {:?}", action.requests);
    }
    for element in &brief.elements {
        let word = if element.matches == 1 {
            "match"
        } else {
            "matches"
        };
        let _ = writeln!(
            actions_and_selectors,
            "Selector {} on {}: {} {word}",
            element.selector, element.tab, element.matches
        );
    }
    let room = LIMIT.saturating_sub(actions_and_selectors.len());
    let endpoint_count = endpoint_ends.partition_point(|&end| end <= room);
    text.truncate(
        endpoint_ends[..endpoint_count]
            .last()
            .copied()
            .unwrap_or(pages_end),
    );
    text.push_str(&actions_and_selectors);
    let missing_pages = brief.pages.len() - page_count;
    let missing_endpoints = brief.endpoints.len() - endpoint_count;
    if missing_pages != 0 || missing_endpoints != 0 {
        let _ = writeln!(
            text,
            "Text limit reached. Omitted {missing_pages} pages and {missing_endpoints} endpoints."
        );
    }
    if !brief.gaps.is_empty() {
        text.push_str("Gaps:");
        for (gap, count) in &brief.gaps {
            // Same labels as the JSON, without quotes or type names.
            if let Ok(serde_json::Value::String(label)) = serde_json::to_value(gap) {
                let _ = write!(text, " {label}={count}");
            }
        }
        text.push('\n');
    }
    Untrusted {
        origin: brief.origin.clone().unwrap_or_else(|| "unknown".into()),
        nonce: brief.nonce.clone(),
        text,
    }
    .marked()
}

fn describe_fields(fields: &[BriefField]) -> String {
    fields
        .iter()
        .map(|field| {
            let types: Vec<_> = field
                .types
                .iter()
                .map(|kind| format!("{kind:?}").to_ascii_lowercase())
                .collect();
            format!("{} ({})", field.field, types.join("|"))
        })
        .collect::<Vec<_>>()
        .join(", ")
}
