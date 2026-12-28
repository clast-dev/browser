//! What the menu-bar item says about the service's sessions.

use clast_browser_sdk::{HumanReason, SessionInfo, SessionState};

use crate::alerts::Servers;

/// The menu-bar item's text lines, top to bottom, above its actions.
pub fn menu_lines(sessions: Option<&[SessionInfo]>) -> Vec<String> {
    let Some(sessions) = sessions else {
        return vec!["Service not running".into()];
    };
    let count = |state| sessions.iter().filter(|s| s.state == state).count();
    let (active, settled) = (count(SessionState::Active), count(SessionState::Settled));
    let mut lines = vec![match (active, settled) {
        (0, 0) => "No sessions".to_owned(),
        _ => format!("{active} active, {settled} settled"),
    }];
    lines.extend(request_lines(sessions, ""));
    lines
}

/// A line for each request on the servers that answer.
pub fn server_lines(servers: &Servers) -> Vec<String> {
    let lines = |(name, sessions): &(String, Option<Vec<SessionInfo>>)| {
        request_lines(
            sessions.as_deref().unwrap_or_default(),
            &format!(" on {name}"),
        )
    };
    servers.iter().flat_map(lines).collect()
}

fn request_lines(sessions: &[SessionInfo], place: &str) -> Vec<String> {
    let mut lines = Vec::new();
    for session in sessions {
        let name = session
            .identity
            .as_ref()
            .map_or(session.id.as_str(), |identity| identity.glyph.as_str());
        for request in &session.human_requests {
            let reason = reason(request.reason);
            lines.push(format!("{name}{place} needs you: {reason}"));
        }
    }
    lines
}

pub(crate) fn reason(reason: HumanReason) -> &'static str {
    match reason {
        HumanReason::Login => "sign in",
        HumanReason::Captcha => "solve a CAPTCHA",
        HumanReason::Confirm => "confirm",
        HumanReason::Other | HumanReason::Unknown => "take a look",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn session(state: &str, glyph: &str, requests: &[&str]) -> SessionInfo {
        let requests: Vec<_> = requests
            .iter()
            .map(|reason| {
                serde_json::json!({"tab": "t1", "request": "r1", "reason": reason, "since_ms": 0})
            })
            .collect();
        serde_json::from_value(serde_json::json!({
            "id": format!("session-{glyph}"),
            "created_ms": 0,
            "agents": 0,
            "tabs": 1,
            "provenance": "explicit",
            "state": state,
            "identity": {"color": 0, "glyph": glyph, "silhouette": 0, "avatar_seed": "00", "recipe": 1},
            "human_requests": requests,
        }))
        .unwrap()
    }

    #[test]
    fn counts_active_and_settled_sessions() {
        let sessions = [
            session("active", "Ab", &[]),
            session("active", "Cd", &[]),
            session("settled", "Ef", &[]),
            session("ending", "Gh", &[]),
        ];
        assert_eq!(menu_lines(Some(&sessions)), ["2 active, 1 settled"]);
    }

    #[test]
    fn lists_each_request_for_the_person() {
        let sessions = [
            session("active", "Ab", &["login"]),
            session("active", "Cd", &["captcha", "something_new"]),
        ];
        assert_eq!(
            menu_lines(Some(&sessions)),
            [
                "2 active, 0 settled",
                "Ab needs you: sign in",
                "Cd needs you: solve a CAPTCHA",
                "Cd needs you: take a look",
            ]
        );
    }

    #[test]
    fn names_the_server_of_a_request() {
        let asks = || Some(vec![session("active", "Ab", &["login"])]);
        let servers = vec![
            ("one".to_owned(), asks()),
            ("two".to_owned(), None),
            ("three".to_owned(), asks()),
        ];
        assert_eq!(
            server_lines(&servers),
            [
                "Ab on one needs you: sign in",
                "Ab on three needs you: sign in"
            ]
        );
    }

    #[test]
    fn says_when_there_is_nothing_to_list() {
        assert_eq!(menu_lines(Some(&[])), ["No sessions"]);
        assert_eq!(menu_lines(None), ["Service not running"]);
    }
}
