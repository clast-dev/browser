//! Where the window can go, and when an agent's tab lets go of the person.

use clast_browser_sdk::Tab;
use gpui::{Context, EventEmitter, ScrollHandle, SharedString, Window};

use super::session_tabs::SessionTab;
use super::{Link, WatchWindow};
use crate::sessions::canonical;
use crate::settings_search::Entry;
use crate::ui::servers::Chosen;
use crate::watched_input::dialogs::DialogInput;

/// Leaving the watched session drops its page, and the clip with it.
pub(super) const UNSAVED_CLIP: &str = "Save or discard the recording before you leave this tab.";

/// What the person, an alert or the status item asks the window to show.
#[derive(Clone)]
pub(super) enum Target {
    /// The start page, apart from any tab.
    Home,
    /// The person's own tabs, at the one shown last.
    OwnTabs,
    OwnTab(Tab),
    /// Another one, and the address it goes to.
    NewTab(Option<String>),
    /// A tab of an agent.
    Tab(Box<Link>, Tab),
    /// The list with this marked, for a request whose tab cannot be watched
    /// from here.
    Server(Chosen),
    /// Settings, at this one if there is one.
    Settings(Option<&'static Entry>),
    /// Keys opened it, or the pointer.
    History {
        by_keys: bool,
    },
    Usage,
}

/// The agent has the tab again that kept the person from going there.
pub(super) struct HandedBack(pub Target);

impl EventEmitter<HandedBack> for WatchWindow {}

#[derive(Debug, PartialEq)]
enum Leave {
    /// Go there.
    To,
    /// It is on show already.
    Stay,
    /// The person holds control of the watched tab and hands it back first.
    HandBackFirst,
    /// A control change or an answer is on its way.
    Wait,
}

/// What asking for another target does. That only changes what the person
/// sees, so it never takes control or hands it back by itself. A watch that
/// ended holds nothing and can go anywhere.
fn leave(here: bool, driving: bool, pending: bool, ended: bool) -> Leave {
    if ended {
        Leave::To
    } else if here {
        Leave::Stay
    } else if pending {
        Leave::Wait
    } else if driving {
        Leave::HandBackFirst
    } else {
        Leave::To
    }
}

impl WatchWindow {
    /// The tab, if `target` is one of the watched session.
    pub(super) fn of_session<'a>(&self, target: &'a Target) -> Option<&'a Tab> {
        match target {
            Target::Tab(link, tab) if self.link.same_session(link) => Some(tab),
            _ => None,
        }
    }

    /// Whether the person can go to `target` from here. If not, it is on show
    /// already or the notice says why. Neither a clip they have yet to save
    /// nor what they write in a note is dropped; another tab of the session
    /// keeps the clip.
    pub(super) fn lets_go(
        &mut self,
        target: &Target,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        let within = self.of_session(target);
        let here = within.is_some_and(|tab| canonical(&tab.0) == canonical(&self.tab.0));
        let (driving, pending) = (self.control.driving, self.pending.is_some());
        let leave = leave(here, driving, pending, self.ended.is_some());
        self.clear_stay_notice();
        self.stay_notice = match (&leave, within) {
            (Leave::Stay, _) => None,
            (Leave::HandBackFirst, Some(_)) => {
                Some("Hand back control before watching another tab.")
            }
            (Leave::HandBackFirst, None) => Some("Hand back control before you leave this tab."),
            (Leave::Wait, Some(_)) => {
                Some("Wait for the current action, then choose the tab again.")
            }
            (Leave::Wait, None) => Some("Wait for the current action, then try again."),
            (Leave::To, None) if self.recording.read(cx).is_unsaved() => Some(UNSAVED_CLIP),
            (Leave::To, _) => self.unsent_note(window, cx),
        };
        if leave == Leave::HandBackFirst {
            self.hand_back_offer = Some(target.clone());
        }
        // The press that asked for it can have taken the keys.
        if leave != Leave::To && !self.focus.contains_focused(window, cx) {
            self.focus.focus(window, cx);
        }
        cx.notify();
        leave == Leave::To && self.stay_notice.is_none()
    }

    /// What the button for the offer says.
    pub(super) fn offer_label(&self, target: &Target) -> SharedString {
        let what = match target {
            Target::Tab(..) => match self.of_session(target) {
                Some(tab) => {
                    let label = self.listed(tab).map(|tab| tab.label.as_str());
                    return format!("Hand back and watch {}", label.unwrap_or(&tab.0)).into();
                }
                None => "watch the other tab",
            },
            Target::Home => "go to the start page",
            Target::OwnTabs | Target::OwnTab(_) => "go to your tab",
            Target::NewTab(_) => "open a new tab",
            Target::Server(_) => "show the server",
            Target::Settings(_) => "open Settings",
            Target::History { .. } => "open History",
            Target::Usage => "open Usage",
        };
        format!("Hand back and {what}").into()
    }

    /// Goes to the target a hand back was for. A hand back that failed or a
    /// tab that closed meanwhile leaves the window where it is.
    pub(super) fn finish_hand_back(&mut self, cx: &mut Context<Self>) {
        let Some(target) = self.after_hand_back.take() else {
            return;
        };
        let there = (self.of_session(&target)).is_none_or(|tab| self.listed(tab).is_some());
        if there && !self.control.driving && self.control.error.is_none() {
            cx.emit(HandedBack(target));
        }
    }

    pub(super) fn listed(&self, tab: &Tab) -> Option<&SessionTab> {
        let id = canonical(&tab.0);
        self.tabs.as_deref()?.iter().find(|tab| tab.id == id)
    }

    /// Lets go of the tab and of its session.
    pub(super) fn depart(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.detach(window, cx);
        self.stop_files(cx);
        self.recording
            .update(cx, |recording, cx| recording.discard(window, cx));
    }

    /// Watches `tab` of the same session instead. Nothing of the old tab
    /// stays: not its frame, its dialog, popup, press or composition, and its
    /// tasks stop, so nothing more goes to it.
    pub(super) fn watch(&mut self, tab: Tab, window: &mut Window, cx: &mut Context<Self>) {
        self.detach(window, cx);
        self.tab = tab;
        let ended = self.ended.take().is_some();
        self.recording_error = None;
        self.pick_at = None;
        self.control = super::Control::default();
        match ended {
            true => self.start_files(window, cx),
            false => self.show_files(cx),
        }
        self.pending = None;
        self.press = None;
        self.composer.cancel();
        self.composing_in.switch_tab();
        self.prompt = None;
        self.dialog_input = DialogInput::default();
        self.message_scroll = ScrollHandle::new();
        self.popup = None;
        self.last_popup = None;
        self.loads.reset();
        self.input_revision.set(0);
        self.copies_pending = 0;
        self.clear_stay_notice();
        self.after_hand_back = None;
        let connection = self.link.open(&self.tab);
        self.attach(connection, window, cx);
        if self.notes.shown {
            self.start_notes(window, cx);
        }
        self.focus.focus(window, cx);
        cx.notify();
    }

    pub(super) fn clear_stay_notice(&mut self) {
        self.stay_notice = None;
        self.hand_back_offer = None;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn leaving_waits_for_a_hand_back_and_never_changes_control() {
        assert_eq!(leave(false, false, false, false), Leave::To);
        assert_eq!(leave(true, false, false, false), Leave::Stay);
        assert_eq!(leave(true, true, false, false), Leave::Stay);
        assert_eq!(leave(false, true, false, false), Leave::HandBackFirst);
        assert_eq!(leave(false, false, true, false), Leave::Wait);
        assert_eq!(leave(false, true, true, false), Leave::Wait);
    }

    #[test]
    fn an_ended_watch_can_go_anywhere_even_with_stale_control() {
        assert_eq!(leave(false, true, true, true), Leave::To);
        assert_eq!(leave(true, true, false, true), Leave::To);
    }
}
