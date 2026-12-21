//! The watched tab's address bar: its address, the history buttons and
//! reload, for the person while they control the tab.

use clast_browser_sdk::{DriveInput, Error};
use gpui::{
    ClipboardItem, Context, CursorStyle, Keystroke, Pixels, Window, div, prelude::*, px, rgb,
};

use super::{Command, WatchWindow, line_field};
use crate::search::{search_engine, submission_url};
use crate::watched_input::Composer;
use crate::watched_input::dialogs::{LineEdit, visible_char};

pub(super) const BAR: Pixels = px(36.);
const BUTTON: Pixels = px(28.);
const GAP: Pixels = px(6.);
const PADDING: Pixels = px(12.);

/// An address longer than this shows cut off and starts an empty edit.
const MAX_ADDRESS: usize = 2048;

#[derive(Default)]
pub(super) struct AddressBar {
    edit: Option<LineEdit>,
    /// Why the tab did not go where the person sent it.
    error: Option<String>,
    /// How many loads the person asked for, to tell which of them failed.
    loads: u64,
    /// How many edits of the address the person began, to tell them apart.
    pub(super) edits: u64,
}

impl AddressBar {
    pub(super) fn edit(&self) -> Option<&LineEdit> {
        self.edit.as_ref()
    }

    /// The edit, for a change of its text.
    pub(super) fn edit_mut(&mut self) -> Option<&mut LineEdit> {
        self.error = None;
        self.edit.as_mut()
    }

    pub(super) fn error(&self) -> Option<&str> {
        self.error.as_deref()
    }

    /// The edit and the notice go; what the count says stays true.
    pub(super) fn reset(&mut self) {
        self.edit = None;
        self.error = None;
    }

    /// Load `id` failed: the notice says why, unless the person has asked
    /// for another one since.
    pub(super) fn failed(&mut self, (id, error): &(u64, String)) {
        if *id == self.loads {
            self.error = Some(error.clone());
        }
    }

    pub(super) fn clear_error(&mut self) {
        self.error = None;
    }
}

#[derive(Debug, PartialEq)]
pub(super) enum Shortcut {
    EditAddress,
    Go(DriveInput),
}

/// A browser's own shortcuts, which the page does not get.
pub(super) fn shortcut(stroke: &Keystroke) -> Option<Shortcut> {
    let modifiers = stroke.modifiers;
    if modifiers.shift || modifiers.platform {
        return None;
    }
    match (stroke.key.as_str(), modifiers.control, modifiers.alt) {
        ("l", true, false) => Some(Shortcut::EditAddress),
        ("r", true, false) | ("f5", false, false) => Some(Shortcut::Go(DriveInput::Reload)),
        ("left", false, true) => Some(Shortcut::Go(DriveInput::Back)),
        ("right", false, true) => Some(Shortcut::Go(DriveInput::Forward)),
        _ => None,
    }
}

/// Why `input` did not leave the page, for the person.
pub(super) fn failure(input: &DriveInput, error: &Error) -> String {
    let url = match input {
        DriveInput::Back => return "There is no earlier page.".into(),
        DriveInput::Forward => return "There is no later page.".into(),
        DriveInput::Navigate { url } => url,
        _ => return error.to_string(),
    };
    let host = host(url);
    let reason = match error {
        Error::Service(body) => body.message.rsplit(": ").next().unwrap_or_default(),
        _ => "",
    };
    match reason {
        "net::ERR_NAME_NOT_RESOLVED" => format!("Could not find {host}."),
        "net::ERR_CONNECTION_REFUSED" => format!("{host} refused the connection."),
        "net::ERR_INTERNET_DISCONNECTED" => "There is no internet connection.".into(),
        // A download, or an answer without a page.
        "net::ERR_ABORTED" => format!("{host} did not answer with a page."),
        reason => format!("Could not open {host}: {reason}"),
    }
}

fn host(url: &str) -> String {
    let parsed = url::Url::parse(url).ok();
    parsed
        .as_ref()
        .map(|url| &url[url::Position::BeforeHost..url::Position::AfterPort])
        .filter(|host| !host.is_empty())
        .unwrap_or("the page")
        .to_owned()
}

/// `url` as the bar shows it.
fn shown(url: &str) -> String {
    match url {
        "about:blank" => String::new(),
        url => url.chars().take(MAX_ADDRESS).map(visible_char).collect(),
    }
}

impl WatchWindow {
    fn address(&self) -> &str {
        self.frame.as_ref().map_or("", |frame| frame.url.as_str())
    }

    pub(super) fn edit_address(&mut self, cx: &mut Context<Self>) {
        if !self.can_drive() || self.press.is_some() {
            return;
        }
        if self.address_bar.edit.is_none() {
            // As a click elsewhere does: the page keeps what was composed.
            self.compose(Composer::unmark, cx);
            self.close_popup(cx);
            let url = self.address();
            let mut edit = LineEdit::new(&if url.len() > MAX_ADDRESS {
                String::new()
            } else {
                shown(url)
            });
            edit.select_all();
            self.address_bar.edit = Some(edit);
            self.address_bar.edits += 1;
        } else if let Some(edit) = &mut self.address_bar.edit {
            edit.select_all();
        }
        cx.notify();
    }

    /// Keys go to the page again; unsent text is dropped.
    pub(super) fn stop_editing_address(&mut self, cx: &mut Context<Self>) {
        if self.address_bar.edit.take().is_some() {
            self.composer.cancel();
            cx.notify();
        }
    }

    /// Sends the tab to another page.
    pub(super) fn go(&mut self, input: DriveInput, cx: &mut Context<Self>) {
        if !self.can_drive() || self.press.is_some() {
            return;
        }
        self.stop_editing_address(cx);
        self.compose(Composer::unmark, cx);
        self.close_popup(cx);
        self.address_bar.error = None;
        self.address_bar.loads += 1;
        self.send_load(input);
        cx.notify();
    }

    pub(super) fn stop_loading(&mut self) {
        if self.can_drive() && self.control.loading {
            self.send_load(DriveInput::Stop);
        }
    }

    fn send_load(&self, input: DriveInput) {
        let id = self.address_bar.loads;
        self.send.send(Command::Load { id, input }).ok();
    }

    fn submit_address(&mut self, cx: &mut Context<Self>) {
        self.compose(Composer::unmark, cx);
        let Some(edit) = &self.address_bar.edit else {
            return;
        };
        if edit.text().trim().is_empty() {
            return;
        }
        match submission_url(edit.text(), &search_engine(self.state_dir.as_deref())) {
            Ok(url) => self.go(DriveInput::Navigate { url }, cx),
            Err(error) => {
                self.address_bar.error = Some(error.to_string());
                cx.notify();
            }
        }
    }

    /// Every key belongs to the address while it is edited, also one it has
    /// no use for. A key still held from the page does nothing.
    pub(super) fn address_key_down(&mut self, event: &gpui::KeyDownEvent, cx: &mut Context<Self>) {
        let stroke = &event.keystroke;
        let modifiers = stroke.modifiers;
        let key = stroke.key.as_str();
        let allowed = self.dialog_input.key_down(key, event.is_held, true);
        let named = matches!(key, "enter" | "escape" | "tab" | "backspace" | "delete");
        // Printable keys go on to the input handler, which composes too.
        // AltGr counts as Ctrl and Alt on Windows.
        if allowed
            && !named
            && (!modifiers.control || event.prefer_character_input)
            && !modifiers.platform
            && stroke.key_char.is_some()
        {
            return;
        }
        cx.stop_propagation();
        let composing = !self.composer.marked().is_empty();
        let Some(edit) = self.address_bar.edit.as_mut().filter(|_| allowed) else {
            return;
        };
        if modifiers.alt || modifiers.platform {
            return;
        }
        match (key, modifiers.control) {
            ("enter", false) if !event.is_held => self.submit_address(cx),
            ("escape", false) => {
                self.address_bar.error = None;
                self.stop_editing_address(cx);
            }
            _ if composing => {}
            ("a", true) => edit.select_all(),
            ("c" | "x", true) => {
                let selected = edit.parts().1.to_owned();
                if !selected.is_empty() {
                    cx.write_to_clipboard(ClipboardItem::new_string(selected));
                    if key == "x" {
                        edit.insert("");
                    }
                }
            }
            ("v", true) => {
                if let Some(text) = cx.read_from_clipboard().and_then(|item| item.text()) {
                    self.compose(|composer| composer.commit(&text), cx);
                }
            }
            ("left" | "right" | "home" | "end" | "backspace" | "delete", false) => edit.edit(key),
            _ => {}
        }
        cx.notify();
    }

    pub(super) fn address_row(&self, window: &Window, cx: &mut Context<Self>) -> impl IntoElement {
        let enabled = self.can_drive();
        let buttons = [
            ("back", "←", DriveInput::Back),
            ("forward", "→", DriveInput::Forward),
            if self.control.loading {
                ("stop", "✕", DriveInput::Stop)
            } else {
                ("reload", "↻", DriveInput::Reload)
            },
        ]
        .map(|(id, label, input)| {
            div()
                .id(id)
                .flex_none()
                .size(BUTTON)
                .flex()
                .items_center()
                .justify_center()
                .rounded_sm()
                .child(label)
                .when(!enabled, |button| button.opacity(0.5))
                .when(enabled, |button| {
                    button
                        .cursor_pointer()
                        .hover(|style| style.bg(rgb(0x375d8c)))
                        .on_click(cx.listener(move |view, _, _, cx| match &input {
                            DriveInput::Stop => view.stop_loading(),
                            input => view.go(input.clone(), cx),
                        }))
                })
        });
        let width = window.viewport_size().width - PADDING * 2. - (BUTTON + GAP) * 3.;
        let field = match self.address_bar.edit().filter(|_| enabled) {
            Some(edit) => line_field(self, edit, width, window, cx).into_any_element(),
            None => {
                let address = shown(self.address());
                let hint = address.is_empty() && enabled;
                div()
                    .id("address")
                    .flex()
                    .items_center()
                    .h(px(30.))
                    .px(px(8.))
                    .border_1()
                    .border_color(rgb(0x465269))
                    .rounded_sm()
                    .bg(rgb(0x1c2738))
                    .text_color(rgb(if hint || !enabled { 0x9bb0c9 } else { 0xf1f5f9 }))
                    .when(enabled, |field| {
                        field
                            .cursor(CursorStyle::IBeam)
                            .on_click(cx.listener(|view, _, _, cx| view.edit_address(cx)))
                    })
                    .child(div().min_w_0().truncate().child(if hint {
                        "Search or enter an address".into()
                    } else {
                        address
                    }))
                    .into_any_element()
            }
        };
        div()
            .h(BAR)
            .flex_none()
            .px(PADDING)
            .pb(px(6.))
            .gap(GAP)
            .flex()
            .items_center()
            .text_sm()
            .children(buttons)
            .child(div().flex_1().min_w_0().child(field))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use clast_browser_sdk::{ErrorBody, ErrorCode};

    fn stroke(keys: &'static str) -> Keystroke {
        Keystroke::parse(keys).unwrap()
    }

    #[test]
    fn only_a_browsers_own_shortcuts_are_kept_from_the_page() {
        let go = |input| Some(Shortcut::Go(input));
        assert_eq!(shortcut(&stroke("ctrl-l")), Some(Shortcut::EditAddress));
        assert_eq!(shortcut(&stroke("ctrl-r")), go(DriveInput::Reload));
        assert_eq!(shortcut(&stroke("f5")), go(DriveInput::Reload));
        assert_eq!(shortcut(&stroke("alt-left")), go(DriveInput::Back));
        assert_eq!(shortcut(&stroke("alt-right")), go(DriveInput::Forward));
        for page in [
            "l",
            "r",
            "left",
            "ctrl-left",
            "ctrl-shift-r",
            "alt-shift-left",
            "ctrl-alt-l",
            "ctrl-a",
        ] {
            assert_eq!(shortcut(&stroke(page)), None, "{page}");
        }
    }

    #[test]
    fn a_failed_load_names_the_host_and_the_reason() {
        let failed = |url: &str, error: &str| {
            let error = Error::Service(ErrorBody {
                code: ErrorCode::NavigationFailed,
                message: format!("navigation failed: {url}: {error}"),
            });
            failure(&DriveInput::Navigate { url: url.into() }, &error)
        };
        assert_eq!(
            failed("http://nowhere.test/a?b", "net::ERR_NAME_NOT_RESOLVED"),
            "Could not find nowhere.test."
        );
        assert_eq!(
            failed("http://localhost:3000/", "net::ERR_CONNECTION_REFUSED"),
            "localhost:3000 refused the connection."
        );
        assert_eq!(
            failed("https://old.test/", "net::ERR_SSL_PROTOCOL_ERROR"),
            "Could not open old.test: net::ERR_SSL_PROTOCOL_ERROR"
        );
    }

    #[test]
    fn only_the_newest_loads_failure_shows() {
        let mut bar = AddressBar {
            loads: 2,
            ..Default::default()
        };
        bar.failed(&(1, "Could not find a.test.".into()));
        assert_eq!(bar.error(), None);
        bar.failed(&(2, "Could not find b.test.".into()));
        assert_eq!(bar.error(), Some("Could not find b.test."));
        bar.reset();
        assert_eq!((bar.error(), bar.loads), (None, 2));
    }

    #[test]
    fn an_address_shows_without_text_that_could_rearrange_the_bar() {
        assert_eq!(shown("about:blank"), "");
        assert_eq!(shown("http://a/\u{202e}gpj.exe\n"), "http://a/ gpj.exe ");
        assert_eq!(shown(&"a".repeat(5000)).len(), MAX_ADDRESS);
    }
}
