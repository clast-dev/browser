//! The address field and the edit that supplies its suggestions.

use std::path::Path;

use clast_browser_sdk::{HistoryEntry, Tab};
use gpui::{
    AnyView, App, Context, Entity, EntityInputHandler as _, EventEmitter, FocusHandle,
    Focusable as _, SharedString, Subscription, Task, Window, div, prelude::*,
};
use gpui_component::{
    Icon, Sizable as _,
    input::{Input, InputEvent, InputState},
    tooltip::Tooltip,
};
use gpui_kit_assets::IconName;

use super::theme;
use crate::TabRow;
use crate::address_prefix::{self, Prefix};
use crate::search::submission_url;
use crate::search_engines::Engines;
use crate::settings;
use crate::settings_search::Target;
use crate::suggest::{self, Remote, Suggestion};

#[derive(Default)]
pub(crate) struct AddressFacts {
    pub url: SharedString,
    /// A watched tab shows its address while the window's field keeps its own text.
    pub watched: bool,
    pub load_state: Option<&'static str>,
    pub has_room: bool,
    pub enabled: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum AddressEvent {
    Changed,
    Submit,
    Dismissed,
}

pub(crate) struct SuggestionFacts<'a> {
    pub tabs: &'a [TabRow],
    pub active: Option<&'a Tab>,
    pub preferences: Option<&'a Path>,
}

pub(crate) struct Requests {
    pub history: Option<String>,
    pub remote: Option<(String, String)>,
}

pub(crate) enum SuggestionUpdate {
    Refresh,
    History(Vec<HistoryEntry>),
    Queries(Vec<String>),
}

pub(crate) enum Destination {
    Pick(Suggestion),
    Prefixed {
        prefix: Prefix,
        text: String,
        chip: Option<Prefix>,
    },
    Url {
        url: String,
        text: SharedString,
    },
    Invalid(String),
}

type Hint = fn(&str, &mut Window, &mut App) -> AnyView;

pub(crate) struct AddressView {
    input: Entity<InputState>,
    synced: String,
    /// [`Self::sync`] replaced what an input method composed.
    replaced: bool,
    prefix: Option<Prefix>,
    edit: Option<Edit>,
    facts: AddressFacts,
    hint: Hint,
    /// What the window can do with a suggestion.
    offers: fn(&Suggestion) -> bool,
    _input: Subscription,
    _value: Subscription,
    _blur: Subscription,
}

struct Edit {
    text: String,
    engines: Engines,
    history: Vec<HistoryEntry>,
    queries: Vec<String>,
    rows: Vec<Suggestion>,
    selected: Option<usize>,
    // Dropping the edit cancels both receivers, even when the next edit
    // ends up with the same text. Remote also aborts the engine task.
    _history_task: Option<Task<()>>,
    _remote_task: Option<Task<()>>,
    _remote: Option<Remote>,
}

impl EventEmitter<AddressEvent> for AddressView {}

impl AddressView {
    pub fn new(hint: Option<Hint>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let input = cx.new(|cx| InputState::new(window, cx).placeholder("Enter a URL"));
        let events = cx.subscribe_in(&input, window, |view, _, event, _, cx| {
            if !view.facts.enabled || view.facts.watched {
                return;
            }
            match event {
                InputEvent::Change => cx.emit(AddressEvent::Changed),
                InputEvent::PressEnter {
                    shift: false,
                    secondary: false,
                } => cx.emit(AddressEvent::Submit),
                _ => {}
            }
        });
        // The input does not emit Change for IME preedit. Cancel the old
        // request as soon as that preedit changes what the person sees.
        let value = cx.observe_in(&input, window, |view, input, _, cx| {
            if view
                .edit
                .as_ref()
                .is_some_and(|edit| edit.text != input.read(cx).value().as_ref())
                && view.dismiss(cx)
            {
                cx.emit(AddressEvent::Dismissed);
            }
        });
        let blur = cx.on_focus_out(
            &input.read(cx).focus_handle(cx),
            window,
            |view, _, _, cx| {
                if view.reset(cx) {
                    cx.emit(AddressEvent::Dismissed);
                }
            },
        );
        Self {
            input,
            synced: String::new(),
            replaced: false,
            prefix: None,
            edit: None,
            facts: AddressFacts::default(),
            hint: hint
                .unwrap_or(|text, window, cx| Tooltip::new(text.to_owned()).build(window, cx)),
            offers: |_| true,
            _input: events,
            _value: value,
            _blur: blur,
        }
    }

    /// Leaves out the suggestions that `offers` refuses.
    pub fn offer_only(&mut self, offers: fn(&Suggestion) -> bool) {
        self.offers = offers;
    }

    pub fn show(&mut self, facts: AddressFacts) {
        self.facts = facts;
    }

    pub fn text(&self, cx: &App) -> SharedString {
        self.input.read(cx).value()
    }

    pub fn focus_handle(&self, cx: &App) -> FocusHandle {
        self.input.read(cx).focus_handle(cx)
    }

    pub fn has_focus(&self, window: &Window, cx: &App) -> bool {
        self.focus_handle(cx).is_focused(window)
    }

    pub fn focus(&mut self, select_all: bool, window: &mut Window, cx: &mut Context<Self>) {
        self.input.update(cx, |state, cx| {
            state.focus(window, cx);
            if select_all {
                state.select_all(window, cx);
            }
        });
    }

    pub fn sync(
        &mut self,
        address: &str,
        selected: bool,
        chrome_has_focus: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        let updated = self.input.update(cx, |state, cx| {
            let composes = state.marked_text_range(window, cx).is_some();
            let editing = chrome_has_focus
                && state.focus_handle(cx).is_focused(window)
                && (state.value().as_ref() != self.synced || self.prefix.is_some() || composes);
            if selected || !editing {
                self.replaced |= composes;
                state.set_value(address, window, cx);
                true
            } else {
                false
            }
        });
        if updated {
            self.reset(cx);
            self.synced = address.to_owned();
        }
        updated
    }

    /// Whether the person has typed something that went nowhere yet.
    pub fn is_edited(&self, cx: &App) -> bool {
        self.prefix.is_some() || self.text(cx).as_ref() != self.synced
    }

    pub fn submitted_text(
        &self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<SharedString> {
        self.input
            .update(cx, |state, cx| submitted_address(state, window, cx))
    }

    pub fn submitted(&mut self, text: &str) {
        // A navigation may replace the submitted text until the next edit.
        self.synced = text.to_owned();
    }

    pub fn destination(
        &mut self,
        text: SharedString,
        preferences: Option<&Path>,
        cx: &mut Context<Self>,
    ) -> Destination {
        if let Some(row) = self.selected(&text) {
            return Destination::Pick(row.clone());
        }
        let engines = Engines::read(preferences);
        let chip = self.prefix.clone();
        // An open edit keeps the engines it offered, even if a keyword was removed.
        let offered = self
            .edit
            .as_ref()
            .filter(|edit| edit.text == text.as_ref())
            .map_or(engines.active.as_slice(), |edit| {
                edit.engines.active.as_slice()
            });
        let prefixed = chip
            .clone()
            .map(|prefix| (prefix, text.as_ref()))
            .or_else(|| address_prefix::parse(&text, offered));
        self.reset(cx);
        if let Some((prefix, text)) = prefixed {
            return Destination::Prefixed {
                prefix,
                text: text.to_owned(),
                chip,
            };
        }
        match submission_url(&text, &engines.default) {
            Ok(url) => Destination::Url { url, text },
            Err(error) => Destination::Invalid(error.to_string()),
        }
    }

    pub fn refused(&mut self, chip: Option<Prefix>, cx: &mut Context<Self>) {
        // The text stays too, so the next Enter means the same.
        self.prefix = chip;
        cx.notify();
    }

    pub fn begin_edit(
        &mut self,
        preferences: Option<&Path>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<Requests> {
        let text = self.submitted_text(window, cx)?;
        if text.trim().is_empty() {
            return None;
        }
        let engines = Engines::read(preferences);
        // A prefixed edit does not ask history or the default engine.
        let (prefix, query) = match &self.prefix {
            Some(prefix) => (Some(prefix.clone()), text.as_ref()),
            None => address_prefix::parse(&text, &engines.active)
                .map_or((None, text.as_ref()), |(prefix, rest)| (Some(prefix), rest)),
        };
        let requests = Requests {
            history: prefix.is_none().then(|| text.trim().to_owned()),
            remote: suggest::suggestions_template(
                &engines,
                prefix.as_ref(),
                suggest::suggestions_on(preferences),
            )
            .map(|endpoint| (endpoint, query.to_owned())),
        };
        self.edit = Some(Edit {
            text: text.to_string(),
            engines,
            history: Vec::new(),
            queries: Vec::new(),
            rows: Vec::new(),
            selected: None,
            _history_task: None,
            _remote_task: None,
            _remote: None,
        });
        Some(requests)
    }

    pub fn show_edit(
        &mut self,
        facts: SuggestionFacts<'_>,
        history: Option<Task<()>>,
        remote_task: Option<Task<()>>,
        remote: Option<Remote>,
        cx: &mut Context<Self>,
    ) {
        if let Some(edit) = &mut self.edit {
            edit._history_task = history;
            edit._remote_task = remote_task;
            edit._remote = remote;
            edit.merge(facts, self.prefix.as_ref(), self.offers);
            cx.notify();
        }
    }

    pub fn has_edit(&self) -> bool {
        self.edit.is_some()
    }

    pub fn rows(&self) -> (&[Suggestion], Option<usize>) {
        self.edit
            .as_ref()
            .map_or((&[], None), |edit| (&edit.rows, edit.selected))
    }

    pub fn selected(&self, text: &str) -> Option<&Suggestion> {
        let edit = self.edit.as_ref().filter(|edit| edit.text == text)?;
        edit.rows.get(edit.selected?)
    }

    pub fn refresh(
        &mut self,
        facts: SuggestionFacts<'_>,
        update: SuggestionUpdate,
        cx: &mut Context<Self>,
    ) -> bool {
        let value = self.text(cx);
        if let Some(edit) = &mut self.edit
            && value.as_ref() == edit.text
        {
            match update {
                SuggestionUpdate::Refresh => {}
                SuggestionUpdate::History(history) => edit.history = history,
                SuggestionUpdate::Queries(queries) => edit.queries = queries,
            }
            edit.merge(facts, self.prefix.as_ref(), self.offers);
            cx.notify();
            return true;
        }
        false
    }

    pub fn dismiss(&mut self, cx: &mut Context<Self>) -> bool {
        if self.edit.take().is_some() {
            cx.notify();
            return true;
        }
        false
    }

    pub fn clear_prefix(&mut self, cx: &mut Context<Self>) -> bool {
        if self.prefix.take().is_some() {
            cx.notify();
            return true;
        }
        false
    }

    pub fn reset(&mut self, cx: &mut Context<Self>) -> bool {
        let prefix = self.clear_prefix(cx);
        self.dismiss(cx) || prefix
    }

    pub fn prefix_to_accept(&self, on_tab: bool, cx: &App) -> Option<Prefix> {
        let edit = self
            .edit
            .as_ref()
            .filter(|edit| edit.text == self.text(cx).as_ref())?;
        let row = edit.rows.get(edit.selected.or(on_tab.then_some(0))?)?;
        if let Suggestion::Prefix(prefix) = row {
            return Some(prefix.clone());
        }
        None
    }

    pub fn prefix_clears_on(&self, key: &str, cx: &App) -> bool {
        self.prefix.is_some()
            && (key == "escape" || (key == "backspace" && self.text(cx).is_empty()))
    }

    pub fn is_prefixed(&self, cx: &App) -> bool {
        self.prefix.is_some()
            || address_prefix::parse(
                &self.text(cx),
                self.edit
                    .as_ref()
                    .map_or(&[], |edit| edit.engines.active.as_slice()),
            )
            .is_some()
    }

    pub fn accept_prefix(&mut self, prefix: Prefix, window: &mut Window, cx: &mut Context<Self>) {
        self.prefix = Some(prefix);
        self.input
            .update(cx, |state, cx| state.set_value("", window, cx));
        cx.notify();
    }

    pub fn step(&mut self, down: bool, cx: &mut Context<Self>) -> bool {
        let Some(edit) = &mut self.edit else {
            return false;
        };
        let Some(last) = edit.rows.len().checked_sub(1) else {
            return false;
        };
        edit.selected = Some(if down {
            edit.selected.map_or(0, |index| (index + 1).min(last))
        } else {
            edit.selected.map_or(last, |index| index.saturating_sub(1))
        });
        cx.notify();
        true
    }

    pub fn contains(&self, row: &Suggestion, cx: &App) -> bool {
        self.edit
            .as_ref()
            .is_some_and(|edit| self.text(cx).as_ref() == edit.text && edit.rows.contains(row))
    }

    pub fn input(&self) -> &Entity<InputState> {
        &self.input
    }

    /// Whether an input method has text here that it can still change.
    pub fn composes(&self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        (self.input).update(cx, |state, cx| {
            state.marked_text_range(window, cx).is_some()
        })
    }

    /// Whether the text it composed went from here since the last call. It does
    /// not know, and can still commit it.
    pub fn take_replaced(&mut self) -> bool {
        std::mem::take(&mut self.replaced)
    }

    /// Keeps the text of an input method as it is once the keys are elsewhere.
    pub fn settle(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.composes(window, cx) {
            // Setting the text again would forget what Undo takes back.
            (self.input).update(cx, |state, cx| state.unmark_text(window, cx));
        }
    }

    /// The one the person accepted.
    pub fn prefix(&self) -> Option<&Prefix> {
        self.prefix.as_ref()
    }
}

impl Edit {
    fn merge(
        &mut self,
        facts: SuggestionFacts<'_>,
        prefix: Option<&Prefix>,
        offers: fn(&Suggestion) -> bool,
    ) {
        let selected = self.selected.map(|index| &self.rows[index]);
        let mut rows = if let Some(prefix) = prefix {
            suggest::prefixed(prefix, &self.text, &self.queries)
        } else {
            suggest::merge(
                &self.text,
                facts.tabs,
                facts.active,
                &self.history,
                &self.queries,
                &self.engines,
                crate::sessions::unix_ms(),
            )
        };
        rows.retain(offers);
        let switches = rows.iter_mut().filter_map(|row| match row {
            Suggestion::Setting { entry, checked } => {
                let Target::Key(key) = entry.target else {
                    return None;
                };
                // A button that says Off while the service still runs with On
                // misleads; the Settings row shows what waits for a restart
                // and which flag or variable overrides the file.
                let (on, _) = settings::switch_values(key)
                    .filter(|_| settings::applies_live(key) && key.env().is_none())?;
                Some((key, on, checked))
            }
            _ => None,
        });
        let mut switches = switches.peekable();
        if switches.peek().is_some()
            && let Some(rows) = facts
                .preferences
                .and_then(|dir| settings::service_rows(dir, None).ok())
        {
            for (key, on, checked) in switches {
                *checked = rows
                    .iter()
                    .find(|row| row.key == key)
                    .map(|row| row.value == on);
            }
        }
        self.selected = selected.and_then(|selected| {
            rows.iter().position(|row| match (row, selected) {
                (Suggestion::Setting { entry: a, .. }, Suggestion::Setting { entry: b, .. }) => {
                    a == b
                }
                _ => row == selected,
            })
        });
        self.rows = rows;
    }
}

pub(crate) fn submitted_address(
    state: &InputState,
    window: &mut Window,
    cx: &mut Context<InputState>,
) -> Option<SharedString> {
    let value = state.value();
    state
        .marked_text_range(window, cx)
        .is_none()
        .then_some(value)
}

fn address_icon(url: &str) -> Icon {
    Icon::new(if url.starts_with("https://") {
        IconName::Lock
    } else {
        IconName::Globe
    })
    .xsmall()
    .text_color(theme::FG_3)
}

pub(crate) fn address_input(input: &Entity<InputState>, url: &str) -> Input {
    Input::new(input)
        .bg(theme::SURFACE)
        .border_color(theme::LINE)
        .rounded(theme::RADIUS_SM)
        .prefix(address_icon(url))
}

impl Render for AddressView {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        let state = self.facts.load_state.map(|state| {
            let color = match state {
                "Loading" => theme::INFO,
                "Failed" => theme::NEGATIVE,
                _ => theme::POSITIVE,
            };
            div()
                .flex()
                .items_center()
                .gap_1()
                .text_size(theme::ui(theme::TEXT_XS))
                .text_color(color)
                .whitespace_nowrap()
                .child(div().size(theme::ui(6.)).rounded_full().bg(color))
                // The dot alone, where the word would leave the field.
                .when(self.facts.has_room, |label| label.child(state))
        });
        if self.facts.watched {
            let address = self.facts.url.clone();
            let hint = self.hint;
            // The size and padding of the field it stands in for.
            return div()
                .id("watched-address")
                .h_8()
                .px(theme::ui(10.))
                .flex()
                .items_center()
                .gap(theme::ui(6.))
                .border_1()
                .border_color(theme::LINE)
                .rounded(theme::RADIUS_SM)
                .text_color(theme::FG_2)
                .child(address_icon(&address))
                .child(div().flex_1().min_w_0().truncate().child(address.clone()))
                .children(state)
                .when(!address.is_empty(), |field| {
                    field.tooltip(move |window, cx| hint(&address, window, cx))
                })
                .into_any_element();
        }
        address_input(&self.input, &self.facts.url)
            .when_some(self.prefix.as_ref(), |field, prefix| {
                field.prefix(
                    div()
                        .rounded(theme::RADIUS_XS)
                        .bg(theme::SURFACE_3)
                        .px(theme::ui(5.))
                        .text_size(theme::ui(theme::TEXT_XS))
                        .text_color(theme::FG)
                        .child(prefix.chip().to_owned()),
                )
            })
            .when_some(state, |field, state| field.suffix(state))
            .disabled(!self.facts.enabled)
            .into_any_element()
    }
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;
    use std::rc::Rc;

    use gpui::{TestAppContext, VisualTestContext};

    use super::*;

    type Events = Rc<RefCell<Vec<AddressEvent>>>;

    fn field(cx: &mut TestAppContext) -> (Entity<AddressView>, Events, &mut VisualTestContext) {
        cx.update(crate::ui::init);
        let (view, cx) = cx.add_window_view(|window, cx| {
            let mut view = AddressView::new(None, window, cx);
            view.show(AddressFacts {
                enabled: true,
                ..Default::default()
            });
            view.focus(false, window, cx);
            view
        });
        let events = Events::default();
        let recorded = events.clone();
        cx.update(|_, cx| {
            cx.subscribe(&view, move |_, event, _| recorded.borrow_mut().push(*event))
                .detach();
        });
        cx.run_until_parked();
        (view, events, cx)
    }

    fn tabs(ids: &[&str]) -> Vec<TabRow> {
        ids.iter()
            .map(|&id| {
                let mut tab = TabRow::new(Tab(id.into()));
                tab.url = format!("https://example.test/atlas/{id}");
                tab
            })
            .collect()
    }

    fn facts(tabs: &[TabRow]) -> SuggestionFacts<'_> {
        SuggestionFacts {
            tabs,
            active: None,
            preferences: None,
        }
    }

    fn type_text(view: &Entity<AddressView>, text: &str, cx: &mut VisualTestContext) {
        view.update_in(cx, |view, window, cx| {
            view.input.update(cx, |input, cx| {
                input.select_all(window, cx);
                input.replace_text_in_range(None, text, window, cx);
            });
        });
    }

    fn open_edit(
        view: &mut AddressView,
        tabs: &[TabRow],
        window: &mut Window,
        cx: &mut Context<AddressView>,
    ) {
        assert!(view.begin_edit(None, window, cx).is_some());
        view.show_edit(facts(tabs), None, None, None, cx);
    }

    #[gpui::test]
    fn the_selection_follows_its_row_through_a_merge(cx: &mut TestAppContext) {
        let (view, _, cx) = field(cx);
        type_text(&view, "atlas", cx);
        view.update_in(cx, |view, window, cx| {
            open_edit(view, &tabs(&["one", "two"]), window, cx);
            assert!(view.step(true, cx));
            let picked = view.selected("atlas").cloned().unwrap();
            assert!(view.refresh(
                facts(&tabs(&["new", "one", "two"])),
                SuggestionUpdate::Refresh,
                cx,
            ));
            assert_eq!(view.rows().1, Some(1));
            assert_eq!(view.selected("atlas"), Some(&picked));
        });
    }

    #[gpui::test]
    fn a_window_shows_only_the_suggestions_it_can_follow(cx: &mut TestAppContext) {
        let (view, _, cx) = field(cx);
        let webkit = |row: &Suggestion| matches!(row, Suggestion::Prefix(Prefix::WebKit));
        type_text(&view, "webk", cx);
        view.update_in(cx, |view, window, cx| {
            open_edit(view, &[], window, cx);
            assert!(view.rows().0.iter().any(webkit));
            view.offer_only(|row| !matches!(row, Suggestion::Prefix(Prefix::WebKit)));
            open_edit(view, &[], window, cx);
            assert!(!view.rows().0.iter().any(webkit));
        });
    }

    #[gpui::test]
    fn the_arrows_stop_at_the_ends_of_the_list(cx: &mut TestAppContext) {
        let (view, _, cx) = field(cx);
        type_text(&view, "atlas", cx);
        view.update_in(cx, |view, window, cx| {
            let tabs = tabs(&["one", "two"]);
            open_edit(view, &tabs, window, cx);
            for (down, index) in [(true, 0), (true, 1), (true, 1), (false, 0), (false, 0)] {
                assert!(view.step(down, cx));
                assert_eq!(view.rows().1, Some(index));
            }
            open_edit(view, &tabs, window, cx);
            assert!(view.step(false, cx));
            assert_eq!(view.rows().1, Some(1));
        });
    }

    #[gpui::test]
    fn a_navigation_replaces_the_address_until_the_person_edits_it(cx: &mut TestAppContext) {
        let (view, _, cx) = field(cx);
        view.update_in(cx, |view, window, cx| {
            assert!(view.sync("https://example.test/one", false, true, window, cx));
            assert_eq!(view.text(cx), "https://example.test/one");
            assert!(view.sync("https://example.test/two", false, true, window, cx));
            assert_eq!(view.text(cx), "https://example.test/two");
        });
        type_text(&view, "atlas", cx);
        view.update_in(cx, |view, window, cx| {
            assert!(!view.sync("https://example.test/three", false, true, window, cx));
            assert_eq!(view.text(cx), "atlas");
            view.submitted("atlas");
            assert!(view.sync("https://example.test/atlas", false, true, window, cx));
            assert_eq!(view.text(cx), "https://example.test/atlas");
        });
    }

    #[gpui::test]
    fn ime_preedit_drops_the_old_edit_without_a_change(cx: &mut TestAppContext) {
        let (view, events, cx) = field(cx);
        type_text(&view, "atlas", cx);
        view.update_in(cx, |view, window, cx| {
            open_edit(view, &tabs(&["one"]), window, cx);
        });
        cx.run_until_parked();
        events.borrow_mut().clear();
        view.update_in(cx, |view, window, cx| {
            view.input.update(cx, |state, cx| {
                state.replace_and_mark_text_in_range(None, "にほん", None, window, cx);
            });
        });
        cx.run_until_parked();
        assert!(!view.read_with(cx, |view, _| view.has_edit()));
        assert_eq!(*events.borrow(), [AddressEvent::Dismissed]);
        view.update_in(cx, |view, window, cx| {
            assert!(view.submitted_text(window, cx).is_none())
        });
    }

    #[gpui::test]
    fn a_refused_destination_keeps_the_chip_and_its_text(cx: &mut TestAppContext) {
        let (view, _, cx) = field(cx);
        view.update_in(cx, |view, window, cx| {
            view.accept_prefix(Prefix::Settings, window, cx)
        });
        type_text(&view, "zzzz", cx);
        view.update_in(cx, |view, window, cx| {
            let text = view.submitted_text(window, cx).unwrap();
            let Destination::Prefixed { prefix, text, chip } = view.destination(text, None, cx)
            else {
                panic!("expected a prefixed destination");
            };
            assert_eq!(prefix, Prefix::Settings);
            assert_eq!(text, "zzzz");
            view.refused(chip, cx);
            assert_eq!(view.prefix(), Some(&Prefix::Settings));
            assert_eq!(view.text(cx), text.as_str());
        });
    }

    #[gpui::test]
    fn a_disabled_field_emits_nothing(cx: &mut TestAppContext) {
        let (view, events, cx) = field(cx);
        type_text(&view, "atlas", cx);
        assert!(events.borrow().contains(&AddressEvent::Changed));
        cx.simulate_keystrokes("enter");
        assert!(events.borrow().contains(&AddressEvent::Submit));
        events.borrow_mut().clear();
        view.update(cx, |view, cx| {
            view.show(AddressFacts::default());
            // A key action may still arrive from the previously focused input.
            view.input.update(cx, |_, cx| {
                cx.emit(InputEvent::Change);
                cx.emit(InputEvent::PressEnter {
                    shift: false,
                    secondary: false,
                });
            });
            cx.notify();
        });
        cx.simulate_keystrokes("b enter");
        cx.run_until_parked();
        assert!(events.borrow().is_empty());
        assert_eq!(view.read_with(cx, |view, cx| view.text(cx)), "atlas");
    }
}
