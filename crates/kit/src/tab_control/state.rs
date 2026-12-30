//! The watched tab as one state, for a window that draws from that and
//! not from every [`Update`].

use std::sync::Arc;

use clast_browser_sdk::{Popup, WatchedDialog, WatchedDialogState};

use super::Update;
use crate::watched_input::{BROWSER_AWAY, PageCursor};

/// What a step of the loop was, for [`State::settle`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Step {
    /// The loop asked what the tab shows, on its own.
    Poll,
    /// The person asked for the tab, gave it back or answered its dialog,
    /// and waits to see what came of it.
    Asked,
    Other,
}

/// What the window draws for the tab, kept from the loop's updates:
/// [`State::apply`] takes each, and [`State::settle`] closes the step they
/// came from.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct State {
    pub driving: bool,
    /// The service takes a right-click.
    pub right_click: bool,
    /// The tab takes a click of the middle button.
    pub middle_click: bool,
    /// The person right-clicked a tab whose service takes none.
    pub right_click_notice: bool,
    pub cursor: PageCursor,
    pub dialog: Option<WatchedDialog>,
    pub popup: Option<Arc<Popup>>,
    /// The tab waits for another page ([`Reach::Opening`](super::Reach)).
    pub opening: bool,
    /// The tab loads: as `opening`, or the page it shows has not finished.
    /// Stop shows meanwhile.
    pub loading: bool,
    /// The last load the browser answered.
    pub answered_load: u64,
    /// The load that failed last, and why.
    pub load_failure: Option<(u64, String)>,
    pub error: Option<String>,
    /// The error answers the person or says why control ended: only what the
    /// person asks for next clears it, or a poll that shows that a browser
    /// that was away is back. Input that was queued behind the one that failed
    /// does not.
    keep_error: bool,
    /// Counts the steps the person asked for ([`Step::Asked`]).
    pub transition: u64,
    /// What went wrong in the step not yet settled.
    failed: Option<String>,
    /// Whether the person drove when the last step settled.
    was_driving: bool,
}

impl State {
    pub fn apply(&mut self, update: &Update) {
        match update {
            Update::Driving => self.driving = true,
            Update::Cursor(cursor) => self.cursor = *cursor,
            Update::Popup(popup, _) => self.popup = Some(Arc::new(popup.clone())),
            Update::PopupClosed => self.popup = None,
            Update::Watched(watched) => self.update_dialog(watched.clone()),
            Update::LoadFailed(id, why) => self.load_failure = Some((*id, why.clone())),
            Update::Unsupported => self.right_click_notice = true,
            Update::DriveFailed(message) => {
                self.driving = false;
                self.dialog = None;
                self.failed = Some(message.clone());
            }
            Update::Dialog(_, notice) => self.failed = Some(notice.clone()),
            Update::Frame | Update::Clicked | Update::Ended(_) => {}
        }
    }

    /// The step is through, and `driving` says whether the person has the
    /// tab now.
    pub fn settle(&mut self, step: Step, driving: bool) {
        self.driving = driving;
        if !driving {
            self.cursor = PageCursor::Arrow;
            self.opening = false;
            self.loading = false;
        }
        let error = self.failed.take();
        let idle = step == Step::Other && !driving && error.is_none();
        self.update_error(error, step == Step::Poll || idle, self.was_driving);
        if step == Step::Asked {
            self.transition += 1;
        }
        self.was_driving = driving;
    }

    fn update_dialog(&mut self, next: WatchedDialogState) {
        if self.error.as_deref() == Some(BROWSER_AWAY) {
            self.keep_error = false;
        }
        self.driving = next.driving;
        self.right_click = next.right_click;
        self.middle_click = next.middle_click;
        // A page asking whether to leave is not left yet.
        self.opening = next.driving && next.opening && next.dialog.is_none();
        self.loading = next.driving && next.loading && next.dialog.is_none();
        self.dialog = next.dialog;
        if !self.driving || self.dialog.is_some() {
            self.cursor = PageCursor::Arrow;
        }
    }

    fn update_error(&mut self, error: Option<String>, refresh: bool, was_driving: bool) {
        if !refresh || !self.keep_error || self.driving {
            let lost = was_driving && !self.driving;
            self.keep_error = error.is_some() && (!refresh || lost);
            self.error = error;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn successful_dialog_polls_clear_only_the_errors_of_polls() {
        let mut control = State::default();
        control.update_error(Some("Transient failure".into()), true, false);
        control.update_error(None, true, false);
        assert_eq!(control.error, None);

        control.update_error(Some("Take control refused".into()), false, false);
        control.update_error(None, true, false);
        assert_eq!(control.error.as_deref(), Some("Take control refused"));
        control.update_error(None, false, false);

        control.update_error(Some("Control lost".into()), true, true);
        control.update_error(None, true, false);
        assert_eq!(control.error.as_deref(), Some("Control lost"));
        control.driving = true;
        control.update_error(None, false, false);
        assert_eq!(control.error, None);
    }

    #[test]
    fn a_browser_that_is_back_clears_the_notice_that_it_was_away() {
        let mut state = State::default();
        state.apply(&Update::Driving);
        state.settle(Step::Asked, true);
        for _ in 0..2 {
            state.apply(&Update::DriveFailed(BROWSER_AWAY.into()));
            state.settle(Step::Poll, false);
            assert_eq!(state.error.as_deref(), Some(BROWSER_AWAY));
        }
        state.apply(&Update::Watched(WatchedDialogState {
            dialog: None,
            driving: false,
            right_click: true,
            middle_click: false,
            opening: false,
            loading: false,
        }));
        state.settle(Step::Poll, false);
        assert_eq!(state.error, None);
    }
}
