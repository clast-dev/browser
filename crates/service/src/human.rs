//! Requests for the person (#911): an agent stuck on a login, CAPTCHA or
//! confirmation marks its tab "needs you" instead of guessing. One request
//! per tab; it lives until its agent resolves it, the person takes the tab
//! over, or the tab goes. Kept on the workspace's event stream, so a tab's
//! close or its browser's exit ends it where the stream records it.

use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};

use clast_browser_protocol::{
    ErrorBody, ErrorCode, Event, HUMAN_DETAIL_MAX, HumanReason, HumanRequestEnd, HumanRequestInfo,
};

#[derive(Default)]
pub(crate) struct Requests(Mutex<Inner>);

#[derive(Default)]
struct Inner {
    /// The last request id given out in this workspace.
    last: u64,
    /// Open requests, oldest first.
    open: Vec<HumanRequestInfo>,
}

impl Requests {
    fn inner(&self) -> std::sync::MutexGuard<'_, Inner> {
        self.0.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// The tab's open request, or a new one, which `announce` reports
    /// under the lock so no end of it reaches the stream before it.
    pub(crate) fn open(
        &self,
        tab: &str,
        reason: Option<HumanReason>,
        detail: Option<String>,
        announce: impl FnOnce(Event),
    ) -> Result<String, ErrorBody> {
        let reason = match reason {
            Some(HumanReason::Unknown) | None => {
                return Err(bad("a reason is login, captcha, confirm or other"));
            }
            Some(r) => r,
        };
        if detail
            .as_ref()
            .is_some_and(|d| d.chars().count() > HUMAN_DETAIL_MAX)
        {
            return Err(bad(&format!(
                "a detail is at most {HUMAN_DETAIL_MAX} characters"
            )));
        }
        let mut inner = self.inner();
        if let Some(open) = inner.open.iter().find(|r| r.tab == tab) {
            return Ok(open.request.clone());
        }
        inner.last += 1;
        let request = format!("h{}", inner.last);
        let info = HumanRequestInfo {
            tab: tab.to_owned(),
            request: request.clone(),
            reason,
            detail,
            since_ms: unix_ms(),
        };
        announce(Event::HumanRequested {
            tab: info.tab.clone(),
            request: request.clone(),
            reason,
            detail: info.detail.clone(),
        });
        inner.open.push(info);
        Ok(request)
    }

    /// Ends the tab's open request, if any, and has `announce` report why.
    pub(crate) fn end(&self, tab: &str, reason: HumanRequestEnd, announce: impl FnOnce(Event)) {
        let mut inner = self.inner();
        if let Some(i) = inner.open.iter().position(|r| r.tab == tab) {
            let request = inner.open.remove(i).request;
            announce(Event::HumanRequestEnded {
                tab: tab.to_owned(),
                request,
                reason,
            });
        }
    }

    /// The tab closed: its request ends with no event of its own.
    pub(crate) fn close_tab(&self, tab: &str) {
        self.inner().open.retain(|r| r.tab != tab);
    }

    /// The browser ended, and every tab with it.
    pub(crate) fn clear(&self) {
        self.inner().open.clear();
    }

    /// Whether a request is open on a tab `open` admits.
    pub(crate) fn any(&self, open: impl Fn(&str) -> bool) -> bool {
        self.inner().open.iter().any(|r| open(&r.tab))
    }

    /// The requests on tabs `open` admits. Others go: their tab's close
    /// may have been lost when the stream lagged, and the tab lifecycle,
    /// which loses nothing, no longer lists the tab.
    pub(crate) fn list(&self, open: impl Fn(&str) -> bool) -> Vec<HumanRequestInfo> {
        let mut inner = self.inner();
        inner.open.retain(|r| open(&r.tab));
        inner.open.clone()
    }
}

fn bad(message: &str) -> ErrorBody {
    ErrorBody {
        code: ErrorCode::BadRequest,
        message: message.to_owned(),
    }
}

fn unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn asking_again_answers_the_open_request() {
        let r = Requests::default();
        let events = std::cell::RefCell::new(Vec::<Event>::new());
        let first = r
            .open("t1", Some(HumanReason::Login), None, |e| {
                events.borrow_mut().push(e)
            })
            .unwrap();
        let again = r
            .open("t1", Some(HumanReason::Captcha), None, |e| {
                events.borrow_mut().push(e)
            })
            .unwrap();
        assert_eq!(first, again);
        assert_eq!(events.borrow().len(), 1, "a repeat announces nothing");
        assert_eq!(r.list(|_| true)[0].reason, HumanReason::Login);
        let other = r
            .open("t2", Some(HumanReason::Other), None, |_| {})
            .unwrap();
        assert_ne!(first, other);
    }

    #[test]
    fn each_way_to_end_it() {
        let r = Requests::default();
        let events = std::cell::RefCell::new(Vec::<Event>::new());
        let id = r
            .open("t1", Some(HumanReason::Confirm), None, |_| {})
            .unwrap();
        r.end("t1", HumanRequestEnd::TakenOver, |e| {
            events.borrow_mut().push(e)
        });
        assert_eq!(
            events.borrow().as_slice(),
            [Event::HumanRequestEnded {
                tab: "t1".into(),
                request: id,
                reason: HumanRequestEnd::TakenOver,
            }]
        );
        assert!(!r.any(|_| true));
        // Ending a tab with no request announces nothing.
        r.end("t1", HumanRequestEnd::Resolved, |e| {
            events.borrow_mut().push(e)
        });
        assert_eq!(events.borrow().len(), 1);

        r.open("t1", Some(HumanReason::Login), None, |_| {})
            .unwrap();
        r.open("t2", Some(HumanReason::Login), None, |_| {})
            .unwrap();
        r.close_tab("t1");
        assert_eq!(r.list(|_| true).len(), 1);
        // A tab the lifecycle no longer lists loses its request, even with
        // its close event lost.
        assert!(r.list(|t| t != "t2").is_empty());
        assert!(!r.any(|_| true));
        r.clear();
        assert!(!r.any(|_| true));
    }

    #[test]
    fn refuses_a_missing_reason_and_a_long_detail() {
        let r = Requests::default();
        let err = r.open("t1", None, None, |_| {}).unwrap_err();
        assert_eq!(err.code, ErrorCode::BadRequest);
        let long = "é".repeat(HUMAN_DETAIL_MAX + 1);
        let err = r
            .open("t1", Some(HumanReason::Other), Some(long), |_| {})
            .unwrap_err();
        assert_eq!(err.code, ErrorCode::BadRequest);
        let max = "é".repeat(HUMAN_DETAIL_MAX);
        r.open("t1", Some(HumanReason::Other), Some(max), |_| {})
            .unwrap();
        assert!(r.any(|_| true));
    }
}
