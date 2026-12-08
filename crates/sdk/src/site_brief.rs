use std::fmt::Write as _;

use crate::{BriefField, BriefSource, SiteBrief, Untrusted};

/// Short agent-facing view of a site brief. The JSON retains additional
/// evidence if the text reaches its limit.
pub fn describe_site_brief(brief: &SiteBrief) -> String {
    const LIMIT: usize = 8 << 10;

    let mut text = String::new();
    if !brief.pages.is_empty() {
        let _ = writeln!(text, "Pages: {}", brief.pages.join(", "));
    }
    for (index, endpoint) in brief.endpoints.iter().enumerate() {
        let source = match endpoint.source {
            BriefSource::Traffic => "observed in traffic",
            BriefSource::Script => "only found in a script",
        };
        let method = endpoint.method.as_deref().unwrap_or("unknown method");
        let _ = write!(text, "[{index}] {method} {}", endpoint.path);
        if let Some(operation) = endpoint.operation {
            let _ = write!(text, " (GraphQL operation {operation})");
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
    }
    for action in &brief.actions {
        let _ = writeln!(
            text,
            "After action {}: endpoints {:?}",
            action.id, action.requests
        );
    }
    for element in &brief.elements {
        let word = if element.matches == 1 {
            "match"
        } else {
            "matches"
        };
        let _ = writeln!(
            text,
            "Selector {} on {}: {} {word}",
            element.selector, element.tab, element.matches
        );
    }
    if text.len() > LIMIT {
        let line = text
            .match_indices('\n')
            .map(|(at, _)| at + 1)
            .take_while(|&end| end <= LIMIT)
            .last()
            .unwrap_or(0);
        text.truncate(line);
        text.push_str("Text limit reached. See the JSON for the remaining evidence.\n");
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
        origin: "selected-tab-origin".into(),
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
