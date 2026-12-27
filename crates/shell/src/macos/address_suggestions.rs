use std::cell::Cell;
use std::rc::Rc;

use clast_browser_sdk::HistoryEntry;
use gpui::{Bounds, Context, IntoElement, Pixels, Styled as _, Subscription, Task, Window, canvas};
use objc2::{
    AnyThread as _, DefinedClass, MainThreadMarker, MainThreadOnly, Message as _, define_class,
    msg_send, rc::Retained, runtime::AnyObject, sel,
};
use objc2_app_kit::{
    NSAccessibility, NSAccessibilityButtonRole, NSAccessibilityLayoutChangedNotification,
    NSAccessibilityListRole, NSAccessibilityPostNotification,
    NSAccessibilitySelectedChildrenChangedNotification, NSButton, NSEvent, NSFont, NSLineBreakMode,
    NSScrollView, NSTextField, NSTrackingArea, NSTrackingAreaOptions, NSView, NSWindowOrderingMode,
};
use objc2_foundation::{NSArray, NSObjectProtocol, NSPoint, NSRect, NSSize, NSString};
use tokio::sync::oneshot;

use super::history::HistoryReply;
use super::page_slot::{chrome_has_focus, chrome_view, round_corners, slot_frame};
use super::theme::{native_color, set_layer_color};
use super::{Command, Installed, Shell, sessions::unix_ms, submitted_address, theme};
use crate::address_prefix::{self, Prefix};
use crate::history::Change;
use crate::search_engines::{Engine, Engines};
use crate::settings;
use crate::settings_search::Target;
use crate::suggest::{self, Remote, Suggestion};
use crate::{Action, Frame, TabCommand};

#[derive(Default)]
pub(super) struct AddressSuggestions {
    pub(super) prefix: Option<Prefix>,
    edit: Option<Edit>,
    overlay: Option<Overlay>,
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

impl Edit {
    fn merge(
        &mut self,
        frame: &Frame,
        home: bool,
        preferences: Option<&std::path::Path>,
        prefix: Option<&Prefix>,
    ) {
        let selected = self.selected.map(|index| &self.rows[index]);
        let mut rows = if let Some(prefix) = prefix {
            suggest::prefixed(prefix, &self.text, &self.queries)
        } else {
            suggest::merge(
                &self.text,
                frame.tabs(),
                frame.active().filter(|_| !home).map(|tab| &tab.tab),
                &self.history,
                &self.queries,
                &self.engines,
                unix_ms(),
            )
        };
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
            && let Some(rows) = preferences.and_then(|dir| settings::service_rows(dir, None).ok())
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

impl AddressSuggestions {
    pub(super) fn has_different_text(&self, value: &str) -> bool {
        self.edit.as_ref().is_some_and(|edit| edit.text != value)
    }

    /// The engines the open edit of `text` offered: what it searches must
    /// not change under it, as when another window removes a keyword.
    pub(super) fn engines(&self, text: &str) -> Option<&[Engine]> {
        let edit = self.edit.as_ref().filter(|edit| edit.text == text)?;
        Some(&edit.engines.active)
    }

    pub(super) fn clear(&mut self) -> bool {
        if let Some(overlay) = &self.overlay {
            overlay.view.setHidden(true);
        }
        self.edit.take().is_some()
    }

    pub(super) fn is_visible(&self) -> bool {
        self.edit.as_ref().is_some_and(|edit| !edit.rows.is_empty())
    }

    pub(super) fn selected(&self, text: &str) -> Option<&Suggestion> {
        let edit = self.edit.as_ref().filter(|edit| edit.text == text)?;
        edit.rows.get(edit.selected?)
    }

    pub(super) fn intercept_keys(window: &Window, cx: &mut Context<Shell>) -> Subscription {
        let window_id = window.window_handle().window_id();
        let shell = cx.weak_entity();
        cx.intercept_keystrokes(move |event, window, cx| {
            if window.window_handle().window_id() != window_id {
                return;
            }
            let key = event.keystroke.key.as_str();
            let handled = shell.update(cx, |shell, cx| {
                if shell.settings_open() {
                    shell.clear_settings_mark(cx);
                    return false;
                }
                !event.keystroke.modifiers.modified()
                    && matches!(
                        key,
                        "up" | "down" | "escape" | "tab" | "space" | "backspace"
                    )
                    && shell.suggestion_key(key, window, cx)
            });
            if matches!(handled, Ok(true)) {
                cx.stop_propagation();
            }
        })
    }

    pub(super) fn anchor(cx: &Context<Shell>) -> impl IntoElement + use<> {
        let shell = cx.weak_entity();
        canvas(
            |_, _, _| (),
            move |bounds, (), window, cx| {
                window.defer(cx, move |window, cx| {
                    let _ = shell.update(cx, |shell, cx| {
                        shell.layout_suggestions(bounds, window, cx);
                    });
                });
            },
        )
        .absolute()
        .top_0()
        .left_0()
        .size_full()
    }
}

impl Shell {
    pub(super) fn dismiss_address_suggestions(&mut self, cx: &mut Context<Self>) {
        if self.address_suggestions.clear() {
            cx.notify();
        }
    }

    pub(super) fn reset_address_edit(&mut self, cx: &mut Context<Self>) {
        if self.address_suggestions.prefix.take().is_some() {
            cx.notify();
        }
        self.dismiss_address_suggestions(cx);
    }

    pub(super) fn suggest_address(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.dismiss_address_suggestions(cx);
        if self.personal_tab().is_some() {
            return;
        }
        if self.home.is_some() {
            self.home_ui
                .view
                .update(cx, |view, cx| view.clear_selected(cx));
            // The text filters the sites.
            cx.notify();
        }
        if !self.can_act() || !self.address_has_focus(window, cx) || !chrome_has_focus(window) {
            return;
        }
        let Some(text) = self
            .address
            .update(cx, |state, cx| submitted_address(state, window, cx))
            .filter(|text| !text.trim().is_empty())
        else {
            return;
        };

        let preferences = self.preferences.as_deref();
        let engines = Engines::read(preferences);
        let chip = self.address_suggestions.prefix.clone();
        // A prefixed edit has its own destination and does not ask history or the default engine.
        let (prefix, query) = match &chip {
            Some(prefix) => (Some(prefix.clone()), text.as_ref()),
            None => address_prefix::parse(&text, &engines.active)
                .map_or((None, text.as_ref()), |(prefix, rest)| (Some(prefix), rest)),
        };
        let endpoint = suggest::suggestions_template(
            &engines,
            prefix.as_ref(),
            suggest::suggestions_on(preferences),
        );
        let mut remote = endpoint
            .zip(cx.try_global::<Installed>())
            .map(|(url, runtime)| Remote::new(Some(url), runtime.0.clone()));
        let remote_task = remote
            .as_mut()
            .and_then(|remote| remote.request(query))
            .map(|task| {
                cx.spawn_in(window, async move |shell, cx| {
                    if let Ok(queries) = task.await {
                        let _ = cx.update(|window, cx| {
                            let _ = shell.update(cx, |shell, cx| {
                                shell.update_suggestions(window, cx, |edit| edit.queries = queries);
                            });
                        });
                    }
                })
            });

        let history_task = prefix.is_none().then(|| {
            let actions = self.actions.clone();
            let query = text.trim().to_owned();
            cx.spawn_in(window, async move |shell, cx| {
                cx.background_executor().timer(suggest::DEBOUNCE).await;
                let (reply, entries) = oneshot::channel();
                if actions
                    .send(Command::History {
                        change: Change::None,
                        text: Some(query),
                        reply: HistoryReply::Suggestions(reply),
                    })
                    .await
                    .is_ok()
                    && let Ok(entries) = entries.await
                {
                    let _ = cx.update(|window, cx| {
                        let _ = shell.update(cx, |shell, cx| {
                            shell.update_suggestions(window, cx, |edit| edit.history = entries);
                        });
                    });
                }
            })
        });
        let mut edit = Edit {
            text: text.to_string(),
            engines,
            history: Vec::new(),
            queries: Vec::new(),
            rows: Vec::new(),
            selected: None,
            _history_task: history_task,
            _remote_task: remote_task,
            _remote: remote,
        };
        edit.merge(&self.frame, self.home.is_some(), preferences, chip.as_ref());
        self.address_suggestions.edit = Some(edit);
        cx.notify();
    }

    /// Merges the open edit again with the current tabs, even with no rows,
    /// so a tab closed or navigated elsewhere goes and a newly matching one
    /// appears.
    pub(super) fn refresh_address_suggestions(&mut self, window: &Window, cx: &mut Context<Self>) {
        if self.address_suggestions.edit.is_some() {
            self.update_suggestions(window, cx, |_| {});
        }
    }

    fn update_suggestions(
        &mut self,
        window: &Window,
        cx: &mut Context<Self>,
        update: impl FnOnce(&mut Edit),
    ) {
        if !self.address_has_focus(window, cx) || !chrome_has_focus(window) {
            self.dismiss_address_suggestions(cx);
            return;
        }
        if let Some(edit) = &mut self.address_suggestions.edit
            && self.address.read(cx).value().as_ref() == edit.text
        {
            update(edit);
            edit.merge(
                &self.frame,
                self.home.is_some(),
                self.preferences.as_deref(),
                self.address_suggestions.prefix.as_ref(),
            );
            if edit.rows.is_empty()
                && let Some(overlay) = &self.address_suggestions.overlay
            {
                overlay.view.setHidden(true);
            }
            cx.notify();
        }
    }

    fn suggestion_key(&mut self, key: &str, window: &mut Window, cx: &mut Context<Self>) -> bool {
        if self.personal_tab().is_some()
            || !self.address_has_focus(window, cx)
            || !chrome_has_focus(window)
        {
            return false;
        }
        let value = self.address.read(cx).value();
        if matches!(key, "tab" | "space") {
            let edit = self
                .address_suggestions
                .edit
                .as_ref()
                .filter(|edit| edit.text == value.as_ref());
            let row = edit.and_then(|edit| {
                let index = edit.selected.or((key == "tab").then_some(0))?;
                edit.rows.get(index)
            });
            if let Some(Suggestion::Prefix(prefix)) = row {
                self.accept_address_prefix(prefix.clone(), window, cx);
                return true;
            }
            return false;
        }
        let chip = self.address_suggestions.prefix.is_some();
        if chip && (key == "escape" || (key == "backspace" && value.is_empty())) {
            self.reset_address_edit(cx);
            return true;
        }
        if key == "backspace" {
            return false;
        }
        let prefixed = chip || {
            let edit = self.address_suggestions.edit.as_ref();
            let engines = edit.map_or(&[][..], |edit| &edit.engines.active);
            address_prefix::parse(&value, engines).is_some()
        };
        if !prefixed && self.home_key(key, window, cx) {
            return true;
        }
        let Some(edit) = &mut self.address_suggestions.edit else {
            return false;
        };
        let Some(last) = edit.rows.len().checked_sub(1) else {
            return false;
        };
        if key == "escape" {
            self.dismiss_address_suggestions(cx);
            return true;
        }
        edit.selected = Some(if key == "down" {
            edit.selected.map_or(0, |index| (index + 1).min(last))
        } else {
            edit.selected.map_or(last, |index| index.saturating_sub(1))
        });
        cx.notify();
        true
    }

    fn accept_address_prefix(
        &mut self,
        prefix: Prefix,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.address_suggestions.prefix = Some(prefix);
        self.address
            .update(cx, |state, cx| state.set_value("", window, cx));
        self.suggest_address(window, cx);
        cx.notify();
    }

    pub(super) fn pick_address_suggestion(
        &mut self,
        suggestion: &Suggestion,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.act_on_suggestion(suggestion, false, window, cx);
    }

    fn act_on_suggestion(
        &mut self,
        suggestion: &Suggestion,
        toggle: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let value = self.address.read(cx).value();
        if !self.address_has_focus(window, cx)
            || !chrome_has_focus(window)
            || !self
                .address_suggestions
                .edit
                .as_ref()
                .is_some_and(|edit| value.as_ref() == edit.text && edit.rows.contains(suggestion))
        {
            return;
        }
        if toggle {
            if let Suggestion::Setting {
                entry,
                checked: Some(checked),
            } = suggestion
                && let Target::Key(key) = entry.target
                && let Some((on, off)) = settings::switch_values(key)
                && let Some(dir) = self.preferences.as_deref()
            {
                self.error = settings::set_service(dir, key, if *checked { off } else { on }).err();
                self.refresh_address_suggestions(window, cx);
            }
            return;
        }
        self.dismiss_address_suggestions(cx);
        match suggestion {
            Suggestion::Tab { tab, .. } => {
                if self.send(Action::Tab(TabCommand::Select(tab.clone())), cx) {
                    self.focus_page(window, cx);
                }
            }
            Suggestion::History { url, .. } | Suggestion::Search { url, .. } => {
                self.address_suggestions.prefix = None;
                self.submit_address_url(url.clone(), &value, window, cx);
            }
            Suggestion::Setting { entry, .. } => {
                self.restore_address(window, cx);
                self.jump_to_setting(entry, window, cx);
            }
            Suggestion::Prefix(prefix) => self.accept_address_prefix(prefix.clone(), window, cx),
        }
    }

    fn layout_suggestions(
        &mut self,
        bounds: Bounds<Pixels>,
        window: &Window,
        cx: &mut Context<Self>,
    ) {
        if !self.address_has_focus(window, cx) || !chrome_has_focus(window) {
            self.dismiss_address_suggestions(cx);
            return;
        }
        let Some(edit) = &self.address_suggestions.edit else {
            return;
        };
        let Some(chrome) = chrome_view(window) else {
            return;
        };
        if edit.rows.is_empty() {
            return;
        }
        let height = row_height() * edit.rows.len() as f64 + 2. * INSET;
        let available = chrome.bounds().size.height - f64::from(f32::from(bounds.bottom())) - 12.;
        let height = height.min(available);
        if height < row_height() {
            self.dismiss_address_suggestions(cx);
            return;
        }
        let mut slot = bounds;
        slot.origin.y = bounds.bottom() + gpui::px(4.);
        slot.size.height = gpui::px(height as f32);
        // A short address field still gets a readable list.
        let room = gpui::px(chrome.bounds().size.width as f32 - 16.);
        slot.size.width = bounds.size.width.max(theme::ui(320.)).min(room);
        slot.origin.x = bounds.origin.x.min(room + gpui::px(8.) - slot.size.width);
        let frame = slot_frame(slot, chrome.bounds(), chrome.isFlipped());
        let overlay = self.address_suggestions.overlay.get_or_insert_with(|| {
            let shell = cx.weak_entity();
            let handle = window.window_handle();
            let async_cx = cx.to_async();
            Overlay::new(
                chrome,
                Rc::new(move |suggestion, toggle| {
                    let _ = handle.update(&mut async_cx.clone(), |_, window, cx| {
                        let _ = shell.update(cx, |shell, cx| {
                            shell.act_on_suggestion(suggestion, toggle, window, cx);
                        });
                    });
                }),
            )
        });
        overlay.layout(frame, &edit.rows, edit.selected);
    }
}

const INSET: f64 = 4.;

fn row_height() -> f64 {
    40. * f64::from(theme::scale())
}

type Pick = Rc<dyn Fn(&Suggestion, bool)>;

struct RowIvars {
    suggestion: Suggestion,
    pick: Pick,
    hovered: Cell<bool>,
}

define_class!(
    // SAFETY: NSView is subclassable. Rows are created and clicked on AppKit's main thread.
    #[unsafe(super(NSView))]
    #[name = "ClastBrowserSuggestionRow"]
    #[thread_kind = MainThreadOnly]
    #[ivars = RowIvars]
    struct Row;

    unsafe impl NSObjectProtocol for Row {}

    impl Row {
        #[unsafe(method_id(hitTest:))]
        fn hit_test(&self, point: NSPoint) -> Option<Retained<NSView>> {
            // SAFETY: Forwarding AppKit's point to the superclass method.
            let hit: Option<Retained<NSView>> = unsafe { msg_send![super(self), hitTest: point] };
            hit.map(|_| self.retain().into_super())
        }

        #[unsafe(method(mouseDown:))]
        fn mouse_down(&self, _: &NSEvent) {
            self.pick();
        }

        #[unsafe(method(acceptsFirstMouse:))]
        fn accepts_first_mouse(&self, _: Option<&NSEvent>) -> bool {
            true
        }

        #[unsafe(method(mouseEntered:))]
        fn mouse_entered(&self, _: &NSEvent) {
            self.ivars().hovered.set(true);
            self.update_fill();
        }

        #[unsafe(method(mouseExited:))]
        fn mouse_exited(&self, _: &NSEvent) {
            self.ivars().hovered.set(false);
            self.update_fill();
        }

        #[unsafe(method(accessibilityPerformPress))]
        fn accessibility_perform_press(&self) -> bool {
            self.pick();
            true
        }

        #[unsafe(method(toggleSetting:))]
        fn toggle_setting(&self, _: &NSButton) {
            let ivars = self.ivars();
            (ivars.pick)(&ivars.suggestion, true);
        }
    }
);

impl Row {
    fn pick(&self) {
        let ivars = self.ivars();
        (ivars.pick)(&ivars.suggestion, false);
    }

    fn update_fill(&self) {
        let fill = if self.isAccessibilitySelected() {
            theme::SURFACE_3
        } else if self.ivars().hovered.get() {
            theme::SURFACE_2
        } else {
            theme::SURFACE
        };
        set_layer_color(self, fill, false);
    }

    fn track_hover(&self) {
        let options = NSTrackingAreaOptions::MouseEnteredAndExited
            | NSTrackingAreaOptions::ActiveInActiveApp
            | NSTrackingAreaOptions::InVisibleRect;
        // SAFETY: The row implements the owner callbacks and owns the tracking area as a view.
        let tracking = unsafe {
            NSTrackingArea::initWithRect_options_owner_userInfo(
                NSTrackingArea::alloc(),
                NSRect::ZERO,
                options,
                Some(self),
                None,
            )
        };
        self.addTrackingArea(&tracking);
    }
}

struct Overlay {
    view: Retained<NSView>,
    scroll: Retained<NSScrollView>,
    document: Retained<NSView>,
    pick: Pick,
    rows: Vec<Retained<Row>>,
    selected: Option<usize>,
}

impl Overlay {
    fn new(chrome: &NSView, pick: Pick) -> Self {
        let mtm = MainThreadMarker::new().expect("AppKit layout runs on the main thread");
        let view = NSView::initWithFrame(mtm.alloc(), NSRect::ZERO);
        round_corners(&view, f64::from(f32::from(theme::RADIUS_SM)));
        let scroll = NSScrollView::initWithFrame(mtm.alloc(), NSRect::ZERO);
        scroll.setDrawsBackground(false);
        scroll.setAutohidesScrollers(true);
        scroll.setHasVerticalScroller(true);
        view.addSubview(&scroll);
        let document = NSView::initWithFrame(mtm.alloc(), NSRect::ZERO);
        document.setAccessibilityElement(true);
        // SAFETY: AppKit's accessibility roles have process lifetime.
        document.setAccessibilityRole(Some(unsafe { NSAccessibilityListRole }));
        document.setAccessibilityLabel(Some(&NSString::from_str("Suggestions")));
        scroll.setDocumentView(Some(&document));
        chrome.addSubview_positioned_relativeTo(&view, NSWindowOrderingMode::Above, None);
        Self {
            view,
            scroll,
            document,
            pick,
            rows: Vec::new(),
            selected: None,
        }
    }

    fn layout(&mut self, frame: NSRect, rows: &[Suggestion], selected: Option<usize>) {
        if self.view.frame() != frame {
            self.view.setFrame(frame);
            self.scroll.setFrame(self.view.bounds());
        }
        let height = (row_height() * rows.len() as f64 + 2. * INSET).max(frame.size.height);
        let width = self.scroll.contentSize().width;
        let rebuild = self.document.frame().size != NSSize::new(width, height)
            || !self.rows.iter().map(|row| &row.ivars().suggestion).eq(rows);
        let selection_changed = self.selected != selected;
        if rebuild {
            self.rebuild(rows, width, height);
        }
        if rebuild || selection_changed {
            for (index, row) in self.rows.iter().enumerate() {
                row.setAccessibilitySelected(selected == Some(index));
                row.update_fill();
            }
            let children = selected.map(|index| {
                let row: &AnyObject = &self.rows[index];
                NSArray::from_slice(&[row])
            });
            // SAFETY: The array, when present, contains an accessible row of this list.
            unsafe {
                self.document
                    .setAccessibilitySelectedChildren(children.as_deref())
            };
            if let Some(index) = selected {
                self.document.scrollRectToVisible(self.rows[index].frame());
            } else if rebuild {
                self.document.scrollRectToVisible(NSRect::new(
                    NSPoint::new(0., height - 1.),
                    NSSize::new(1., 1.),
                ));
            }
            self.selected = selected;
        }
        let was_hidden = self.view.isHidden();
        // A page that mounted since the list last closed lies above it.
        // SAFETY: The shell owns this view hierarchy on the main thread.
        if was_hidden && let Some(chrome) = unsafe { self.view.superview() } {
            chrome.addSubview_positioned_relativeTo(&self.view, NSWindowOrderingMode::Above, None);
        }
        self.view.setHidden(false);
        // SAFETY: The document is the live AppKit accessibility list, on the main thread.
        unsafe {
            if rebuild || was_hidden {
                NSAccessibilityPostNotification(
                    &self.document,
                    NSAccessibilityLayoutChangedNotification,
                );
            }
            if selection_changed {
                NSAccessibilityPostNotification(
                    &self.document,
                    NSAccessibilitySelectedChildrenChangedNotification,
                );
            }
        }
    }

    /// The shell's chrome is dark in every system appearance, and so is
    /// the list.
    fn rebuild(&mut self, rows: &[Suggestion], width: f64, height: f64) {
        set_layer_color(&self.view, theme::SURFACE, false);
        set_layer_color(&self.view, theme::LINE_STRONG, true);
        self.document.setFrameSize(NSSize::new(width, height));
        for row in self.document.subviews().iter() {
            row.removeFromSuperview();
        }
        self.rows.clear();
        let mtm = MainThreadMarker::new().expect("AppKit layout runs on the main thread");
        let scale = f64::from(theme::scale());
        for (index, suggestion) in rows.iter().enumerate() {
            let y = height - INSET - row_height() * (index + 1) as f64;
            let frame = NSRect::new(
                NSPoint::new(INSET, y),
                NSSize::new(width - 2. * INSET, row_height()),
            );
            let row = Row::alloc(mtm).set_ivars(RowIvars {
                suggestion: suggestion.clone(),
                pick: self.pick.clone(),
                hovered: Cell::new(false),
            });
            // SAFETY: NSView's designated initializer with a valid frame.
            let row: Retained<Row> = unsafe { msg_send![super(row), initWithFrame: frame] };
            round_corners(&row, f64::from(f32::from(theme::RADIUS_XS)));
            let description = match suggestion {
                Suggestion::Prefix(prefix) => prefix.description(),
                _ => String::new(),
            };
            let (kind, title, detail, checked) = match suggestion {
                Suggestion::Tab { title, url, .. } => ("Tab", title.as_str(), url.as_str(), None),
                Suggestion::History { title, url } => {
                    ("History", title.as_str(), url.as_str(), None)
                }
                Suggestion::Search { query, url } => ("Search", query.as_str(), url.as_str(), None),
                Suggestion::Setting { entry, checked } => {
                    ("Settings", entry.title.as_str(), entry.hint, *checked)
                }
                Suggestion::Prefix(prefix) => {
                    ("Prefix", prefix.label(), description.as_str(), None)
                }
            };
            let title = if title.is_empty() { detail } else { title };
            row.setAccessibilityElement(true);
            // SAFETY: AppKit's accessibility roles have process lifetime.
            row.setAccessibilityRole(Some(unsafe { NSAccessibilityButtonRole }));
            row.setAccessibilityLabel(Some(&NSString::from_str(&format!(
                "{kind}, {title}, {detail}"
            ))));
            row.track_hover();
            label(&row, kind, [9., 12., 49.], 11., theme::FG_2, mtm);
            let body = frame.size.width / scale - 70. - if checked.is_some() { 54. } else { 0. };
            label(&row, title, [60., 20., body], 13., theme::FG, mtm);
            label(&row, detail, [60., 4., body], 11., theme::FG_2, mtm);
            self.document.addSubview(&row);
            if let Some(checked) = checked {
                let state = if checked { "On" } else { "Off" };
                // SAFETY: The row outlives the button and implements the action.
                let button = unsafe {
                    NSButton::buttonWithTitle_target_action(
                        &NSString::from_str(state),
                        Some(&row),
                        Some(sel!(toggleSetting:)),
                        mtm,
                    )
                };
                button.setFont(Some(&NSFont::systemFontOfSize(13. * scale)));
                button.setRefusesFirstResponder(true);
                button.setAccessibilityElement(true);
                button.setAccessibilityLabel(Some(&NSString::from_str(&format!(
                    "{title}, {state}, toggle"
                ))));
                button.setFrame(NSRect::new(
                    NSPoint::new(width - INSET - 52. * scale, y + 6. * scale),
                    NSSize::new(48. * scale, 28. * scale),
                ));
                self.document.addSubview(&button);
            }
            self.rows.push(row);
        }
    }
}

impl Drop for Overlay {
    fn drop(&mut self) {
        self.view.removeFromSuperview();
    }
}

/// `x`, `y`, `width` and `size` are for an interface size of 100%.
fn label(
    view: &NSView,
    text: &str,
    [x, y, width]: [f64; 3],
    size: f64,
    color: theme::Oklch,
    mtm: MainThreadMarker,
) {
    let label = NSTextField::labelWithString(&NSString::from_str(text), mtm);
    label.setAccessibilityElement(false);
    let scale = f64::from(theme::scale());
    label.setFont(Some(&NSFont::systemFontOfSize(size * scale)));
    label.setTextColor(Some(&native_color(color)));
    label.setMaximumNumberOfLines(1);
    label.setLineBreakMode(NSLineBreakMode::ByTruncatingTail);
    label.setFrame(NSRect::new(
        NSPoint::new(x * scale, y * scale),
        // The field's 4 points of inset do not scale with its text.
        NSSize::new((width * scale + 4. * (1. - scale)).ceil(), 16. * scale),
    ));
    view.addSubview(&label);
}

#[cfg(test)]
mod tests {
    use clast_browser_sdk::{Event, Tab};
    use gpui::{EntityInputHandler as _, TestAppContext, WindowHandle};
    use tokio::sync::mpsc;

    use super::super::{Update, personal};
    use super::*;
    use crate::Load;
    use clast_browser_kit::tabs::TabChange;

    #[gpui::test]
    fn choosing_a_setting_opens_its_section_and_marks_the_row(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let (window, _commands) = address_window(cx, dir.path());
        type_address(window, cx, "frames");
        window
            .update(cx, |shell, window, cx| {
                assert!(shell.address_suggestions.selected("frames").is_none());
                assert!(shell.suggestion_key("down", window, cx));
                shell.submit_address(window, cx);
                assert_eq!(
                    shell.marked_setting(cx),
                    Some((
                        settings::Section::Agents,
                        Target::Key(clast_browser_sdk::settings::Key::WatchFps),
                    ))
                );
                assert_eq!(shell.address.read(cx).value(), "", "the tab's own address");
            })
            .unwrap();
    }

    fn address_window(
        cx: &mut TestAppContext,
        preferences: &std::path::Path,
    ) -> (WindowHandle<Shell>, mpsc::Receiver<Command>) {
        cx.update(gpui_component::init);
        let (actions, commands) = mpsc::channel(16);
        let window = cx.add_window(|window, cx| {
            let (_, updates) = mpsc::channel(1);
            Shell::new(window, cx, actions, updates, Some(preferences.into()))
        });
        let mut frame = Frame::default();
        frame.apply(&Event::TabOpened {
            tab: "t1".into(),
            identity: None,
        });
        window
            .update(cx, |shell, window, cx| {
                shell.connected = true;
                shell.update(Update::Changed(frame), window, cx);
            })
            .unwrap();
        cx.run_until_parked();
        (window, commands)
    }

    fn type_address(window: WindowHandle<Shell>, cx: &mut TestAppContext, text: &str) {
        window
            .update(cx, |shell, window, cx| shell.focus_address(window, cx))
            .unwrap();
        cx.run_until_parked();
        window
            .update(cx, |shell, window, cx| {
                let address = if shell.personal_tab().is_some() {
                    &shell.personal.address
                } else {
                    &shell.address
                };
                address.update(cx, |state, cx| {
                    state.replace_text_in_range(None, text, window, cx);
                });
            })
            .unwrap();
        cx.run_until_parked();
    }

    #[gpui::test]
    fn the_prefix_chip_follows_the_address_edit(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let (window, _commands) = address_window(cx, dir.path());
        // GPUI only delivers focus-out events for an active window.
        window
            .update(cx, |_, window, _| window.activate_window())
            .unwrap();
        cx.run_until_parked();
        let chip = |cx: &mut TestAppContext| {
            window
                .update(cx, |shell, _, _| shell.address_suggestions.prefix.clone())
                .unwrap()
        };
        let keys = |cx: &mut TestAppContext, keys: &str| {
            cx.simulate_keystrokes(window.into(), keys);
            cx.run_until_parked();
        };
        type_address(window, cx, "ch");
        keys(cx, "tab");
        assert_eq!(chip(cx), Some(Prefix::Chromium));
        window
            .update(cx, |shell, _, cx| {
                assert!(shell.address.read(cx).value().is_empty())
            })
            .unwrap();
        keys(cx, "backspace");
        assert_eq!(chip(cx), None);

        type_address(window, cx, "set");
        keys(cx, "space");
        assert_eq!(chip(cx), None);
        window
            .update(cx, |shell, _, cx| {
                assert_eq!(shell.address.read(cx).value(), "set ")
            })
            .unwrap();

        type_address(window, cx, "set");
        keys(cx, "down space");
        assert_eq!(chip(cx), Some(Prefix::Settings));
        keys(cx, "escape");
        assert_eq!(chip(cx), None);

        type_address(window, cx, "wk");
        keys(cx, "tab");
        assert_eq!(chip(cx), Some(Prefix::WebKit));
        window
            .update(cx, |shell, window, cx| shell.focus.focus(window, cx))
            .unwrap();
        cx.run_until_parked();
        assert_eq!(chip(cx), None);

        type_address(window, cx, "wk");
        keys(cx, "tab");
        assert_eq!(chip(cx), Some(Prefix::WebKit));
        window
            .update(cx, |shell, window, cx| {
                let mut frame = shell.frame.clone();
                frame.apply(&Event::TabOpened {
                    tab: "t2".into(),
                    identity: None,
                });
                frame.tabs.select(&Tab("t2".into()));
                shell.update(Update::Selected(frame), window, cx);
            })
            .unwrap();
        assert_eq!(chip(cx), None);

        type_address(window, cx, "set");
        keys(cx, "tab");
        type_address(window, cx, "zzzz");
        keys(cx, "enter");
        assert_eq!(chip(cx), Some(Prefix::Settings), "ready to try again");
        window
            .update(cx, |shell, _, cx| {
                assert!(shell.error.is_some() && !shell.settings_are_open());
                assert_eq!(shell.address.read(cx).value(), "zzzz");
            })
            .unwrap();
        keys(cx, "escape");

        type_address(window, cx, "set");
        keys(cx, "tab enter");
        assert_eq!(chip(cx), None);
        window
            .update(cx, |shell, _, cx| {
                assert!(shell.settings_are_open());
                assert_eq!(shell.marked_setting(cx), None);
            })
            .unwrap();
    }

    #[gpui::test]
    fn engine_prefixes_open_new_tabs_from_both_address_fields(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let (window, mut commands) = address_window(cx, dir.path());
        let (tx, mut requests) = mpsc::channel(8);
        let runtime = tokio::runtime::Runtime::new().unwrap();
        window
            .update(cx, |shell, _, cx| {
                shell.personal.connect((tx, runtime.spawn(async {})), cx);
            })
            .unwrap();
        let submit = |cx: &mut TestAppContext, text| {
            type_address(window, cx, text);
            cx.simulate_keystrokes(window.into(), "enter");
            cx.run_until_parked();
        };
        let next_browser = |commands: &mut mpsc::Receiver<Command>| {
            std::iter::from_fn(|| commands.try_recv().ok()).find_map(|command| match command {
                Command::Browser(action) => Some(action),
                _ => None,
            })
        };
        submit(cx, "wk: example.com");
        assert!(
            matches!(next_browser(&mut commands), Some(Action::Tab(TabCommand::Open(Some(url)))) if url == "https://example.com/")
        );
        submit(cx, "wk:");
        assert!(matches!(
            next_browser(&mut commands),
            Some(Action::Tab(TabCommand::Open(None)))
        ));
        submit(cx, "ch: example.com");
        window
            .update(cx, |shell, _, cx| {
                assert_eq!(shell.address.read(cx).value(), "", "the tab's own address");
            })
            .unwrap();
        assert!(
            matches!(requests.try_recv(), Ok(personal::Request::Tab(TabCommand::Open(Some(url)))) if url == "https://example.com/")
        );
        submit(cx, "ch: example.com");
        assert!(
            requests.try_recv().is_err(),
            "wait for Chromium to finish opening"
        );

        window
            .update(cx, |shell, window, cx| {
                assert!(shell.personal.opening);
                shell.personal_reply(
                    personal::Reply::Tab(TabChange::Opened(Tab("personal".into()))),
                    window,
                    cx,
                );
            })
            .unwrap();
        assert!(matches!(
            requests.try_recv(),
            Ok(personal::Request::Show(_))
        ));
        submit(cx, "ch:");
        assert!(matches!(
            requests.try_recv(),
            Ok(personal::Request::Tab(TabCommand::Open(None)))
        ));
        submit(cx, "wk: two words");
        assert!(
            matches!(next_browser(&mut commands), Some(Action::Tab(TabCommand::Open(Some(url)))) if url == "https://www.google.com/search?q=two%20words")
        );
    }

    #[gpui::test]
    fn a_keyword_searches_its_engine_in_the_tab_shown(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let videos = crate::search_engines::Fields {
            name: "Videos".into(),
            url: "https://videos.example/find?q=%s".into(),
            keyword: "yt".into(),
            suggest: String::new(),
        };
        crate::search_engines::save(dir.path(), None, &videos).unwrap();
        let (window, mut commands) = address_window(cx, dir.path());
        let (tx, mut requests) = mpsc::channel(8);
        let runtime = tokio::runtime::Runtime::new().unwrap();
        window
            .update(cx, |shell, _, cx| {
                shell.personal.connect((tx, runtime.spawn(async {})), cx);
            })
            .unwrap();
        let submitted = |commands: &mut mpsc::Receiver<Command>| {
            std::iter::from_fn(|| commands.try_recv().ok()).find_map(|command| match command {
                Command::Browser(Action::Tab(TabCommand::Load(_, Load::Address(url)))) => Some(url),
                _ => None,
            })
        };
        let chip = |cx: &mut TestAppContext| {
            window
                .update(cx, |shell, _, _| {
                    let prefix = shell.address_suggestions.prefix.as_ref()?;
                    Some(prefix.chip().to_owned())
                })
                .unwrap()
        };
        let found = Some("https://videos.example/find?q=big%20cats".to_owned());
        type_address(window, cx, "YT big cats");
        cx.simulate_keystrokes(window.into(), "enter");
        cx.run_until_parked();
        assert_eq!(submitted(&mut commands), found);

        // Another window removes the engine before Return: the text must
        // not go to the default instead.
        type_address(window, cx, "yt big cats");
        crate::search_engines::remove(dir.path(), &videos.url, 1).unwrap();
        cx.simulate_keystrokes(window.into(), "enter");
        cx.run_until_parked();
        assert_eq!(submitted(&mut commands), found);
        crate::search_engines::save(dir.path(), None, &videos).unwrap();

        type_address(window, cx, "yt");
        cx.simulate_keystrokes(window.into(), "tab");
        cx.run_until_parked();
        assert_eq!(chip(cx).as_deref(), Some("Videos"));
        cx.simulate_keystrokes(window.into(), "enter");
        cx.run_until_parked();
        assert_eq!(submitted(&mut commands), None, "no query yet");
        assert_eq!(chip(cx).as_deref(), Some("Videos"));
        type_address(window, cx, "big cats");
        cx.simulate_keystrokes(window.into(), "enter");
        cx.run_until_parked();
        assert_eq!(submitted(&mut commands), found);
        assert_eq!(chip(cx), None);

        window
            .update(cx, |shell, window, cx| {
                shell.personal_reply(
                    personal::Reply::Tab(TabChange::Opened(Tab("personal".into()))),
                    window,
                    cx,
                );
            })
            .unwrap();
        assert!(matches!(
            requests.try_recv(),
            Ok(personal::Request::Show(_))
        ));
        type_address(window, cx, "yt big cats");
        cx.simulate_keystrokes(window.into(), "enter");
        cx.run_until_parked();
        assert!(
            matches!(requests.try_recv(), Ok(personal::Request::Tab(TabCommand::Load(_, Load::Address(url)))) if Some(&url) == found.as_ref())
        );
    }

    /// #99: another client moves a background tab while the list is open: its
    /// Tab row gives way to the History row, and comes back with the page.
    #[gpui::test]
    fn an_open_edit_follows_a_background_tab_between_tab_and_history_rows(cx: &mut TestAppContext) {
        cx.update(gpui_component::init);
        let (actions, mut commands) = mpsc::channel(8);
        let window = cx.add_window(|window, cx| {
            let (_, updates) = mpsc::channel(1);
            Shell::new(window, cx, actions, updates, None)
        });
        let atlas = "http://notes.test/atlas";
        let mut frame = Frame::default();
        for tab in ["t1", "t2"] {
            frame.apply(&Event::TabOpened {
                tab: tab.into(),
                identity: None,
            });
        }
        let mut navigate = |url: &str, cx: &mut TestAppContext| {
            frame.apply(&Event::UrlChanged {
                tab: "t2".into(),
                url: url.into(),
            });
            window
                .update(cx, |shell, window, cx| {
                    shell.update(Update::Changed(frame.clone()), window, cx);
                })
                .unwrap();
            cx.run_until_parked();
        };
        window
            .update(cx, |shell, _, _| shell.connected = true)
            .unwrap();
        navigate(atlas, cx);
        window
            .update(cx, |shell, window, cx| shell.focus_address(window, cx))
            .unwrap();
        cx.run_until_parked();
        window
            .update(cx, |shell, window, cx| {
                shell.address.update(cx, |state, cx| {
                    state.select_all(window, cx);
                    state.replace_text_in_range(None, "atlas", window, cx);
                });
            })
            .unwrap();
        cx.run_until_parked();
        cx.executor().advance_clock(suggest::DEBOUNCE);
        cx.run_until_parked();
        let reply = std::iter::from_fn(|| commands.try_recv().ok())
            .find_map(|command| match command {
                Command::History {
                    reply: HistoryReply::Suggestions(reply),
                    ..
                } => Some(reply),
                _ => None,
            })
            .expect("the edit reads history");
        let visited = HistoryEntry {
            id: "1".into(),
            url: atlas.into(),
            title: "Atlas field notes".into(),
            at: 0,
            agent: None,
            app_grant: None,
        };
        assert!(reply.send(vec![visited]).is_ok(), "the edit still waits");
        cx.run_until_parked();

        let rows = |cx: &mut TestAppContext| {
            window
                .update(cx, |shell, _, _| {
                    let edit = shell.address_suggestions.edit.as_ref().unwrap();
                    edit.rows.clone()
                })
                .unwrap()
        };
        let tab_row = [Suggestion::Tab {
            tab: Tab("t2".into()),
            title: String::new(),
            url: atlas.into(),
        }];
        let history_row = [Suggestion::History {
            title: "Atlas field notes".into(),
            url: atlas.into(),
        }];
        assert_eq!(rows(cx), tab_row, "an open page is offered as its tab");
        navigate("http://notes.test/guide", cx);
        assert_eq!(rows(cx), history_row);
        navigate(atlas, cx);
        assert_eq!(rows(cx), tab_row);
    }
}
