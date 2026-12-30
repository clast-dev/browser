//! Keeps what an input method composes in the field it began in, across the
//! pages and the address, which is another field for each tab. The input method
//! does not know when the person moves on, and may commit later. Inside a page
//! its [`Composition`] sees to that.
//!
//! [`Composition`]: crate::watched_input::Composition

use std::ops::Range;

use gpui::{
    App, Bounds, ClipboardItem, Context, ElementInputHandler, Entity, EntityId, InputHandler,
    Pixels, Point, TextInputConfiguration, UTF16Selection, Window, canvas, prelude::*,
};
use gpui_component::input::InputState;

use super::WatchWindow;
use super::browser_window::BrowserWindow;

/// Where typing goes.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) enum Place {
    Address,
    /// The address, with what it had before another took its place.
    PastAddress,
    /// This page, or a prompt over it.
    Page(EntityId),
}

impl Place {
    fn page(self) -> Option<EntityId> {
        match self {
            Self::Address | Self::PastAddress => None,
            Self::Page(page) => Some(page),
        }
    }
}

impl BrowserWindow {
    fn place(&self, window: &Window, cx: &App) -> Option<Place> {
        if self.address.read(cx).has_focus(window, cx) {
            return Some(Place::Address);
        }
        let page = self.typed_page()?;
        let focused = page.read(cx).focus.is_focused(window);
        focused.then(|| Place::Page(page.entity_id()))
    }

    pub(super) fn typed_page(&self) -> Option<&Entity<WatchWindow>> {
        self.agent().or(self.page.as_ref())
    }

    /// Notes where the input method began to compose, or that it is through.
    /// A page that gets the keys meanwhile learns that it was elsewhere.
    pub(super) fn follow_composition(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(place) = self.place(window, cx) else {
            return;
        };
        let page = self.typed_page().cloned();
        let (in_address, replaced) = (self.address).update(cx, |view, cx| {
            (view.composes(window, cx), view.take_replaced())
        });
        let in_page = page.as_ref().is_some_and(|page| page.read(cx).composes());
        if replaced && self.composing == Some(Place::Address) {
            self.composing = Some(Place::PastAddress);
        }
        // A press ends one in the address, which tells nobody, and can move the
        // keys at once. A page that is gone says nothing any more.
        let ended = match self.composing {
            Some(Place::Address) => !in_address,
            Some(Place::PastAddress) => false,
            Some(began) => !in_page && page.as_ref().map(Entity::entity_id) == began.page(),
            None => false,
        };
        if ended {
            self.composing = None;
        }
        let composes = match place {
            Place::Address | Place::PastAddress => in_address,
            Place::Page(_) => in_page,
        };
        match (self.composing, place) {
            (None, _) if composes => self.composing = Some(place),
            (Some(began), Place::Page(_)) if began != place => {
                if let Some(page) = page {
                    page.update(cx, |page, _| page.composes_elsewhere());
                }
                self.composing = Some(place);
            }
            _ => {}
        }
    }

    /// The same for each drawing. Without a field for text in it GPUI turns the
    /// input method off, which ends what that composed and tells nobody.
    pub(super) fn draw_composition(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let page = self.typed_page().map(|page| page.read(cx));
        let takes_text = match self.place(window, cx) {
            Some(Place::Address | Place::PastAddress) => true,
            Some(Place::Page(_)) => page.is_some_and(WatchWindow::takes_text),
            // Also a note or the form for a server: it goes on there.
            None => false,
        };
        match takes_text {
            true => self.follow_composition(window, cx),
            false => self.forget_composition(cx),
        }
    }

    /// Over the address, takes what is for a page or for an address before it
    /// until that ends. It is always there: the commit can come before the
    /// drawing after a switch.
    pub(super) fn guard_composition(&self, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let view = cx.entity();
        let address = self.address.read(cx);
        let (input, focus) = (address.input().clone(), address.focus_handle(cx));
        let register = move |bounds, (), window: &mut Window, cx: &mut App| {
            // The list of the input method opens at the text.
            let bounds = input.read(cx).text_bounds().unwrap_or(bounds);
            let address = ElementInputHandler::new(bounds, input);
            window.handle_input(&focus, ForAddress { view, address }, cx);
        };
        canvas(|_, _, _| {}, register).absolute().inset_0()
    }

    fn forget_composition(&mut self, cx: &mut Context<Self>) {
        self.composing = None;
        if let Some(page) = self.typed_page().cloned() {
            page.update(cx, |page, _| page.composing_in = Default::default());
        }
    }
}

/// Stands in for the address. From the end of a composition for elsewhere on,
/// which is before the next drawing, all is the address's.
struct ForAddress {
    view: Entity<BrowserWindow>,
    address: ElementInputHandler<InputState>,
}

impl ForAddress {
    /// Whether the edit is for elsewhere. `ends`: it is the last one.
    fn swallows(&self, ends: bool, cx: &mut App) -> bool {
        let composing = self.view.read(cx).composing;
        let swallows = composing.is_some_and(|began| began != Place::Address);
        if swallows && ends {
            self.view.update(cx, |view, cx| {
                view.forget_composition(cx);
                cx.notify();
            });
        }
        swallows
    }
}

impl InputHandler for ForAddress {
    fn selected_text_range(
        &mut self,
        ignore_disabled_input: bool,
        window: &mut Window,
        cx: &mut App,
    ) -> Option<UTF16Selection> {
        self.address
            .selected_text_range(ignore_disabled_input, window, cx)
    }

    /// GPUI passes on the end of a composition only while there is a mark.
    fn marked_text_range(&mut self, window: &mut Window, cx: &mut App) -> Option<Range<usize>> {
        match self.swallows(false, cx) {
            true => Some(0..0),
            false => self.address.marked_text_range(window, cx),
        }
    }

    fn text_for_range(
        &mut self,
        range: Range<usize>,
        adjusted: &mut Option<Range<usize>>,
        window: &mut Window,
        cx: &mut App,
    ) -> Option<String> {
        self.address.text_for_range(range, adjusted, window, cx)
    }

    fn replace_text_in_range(
        &mut self,
        range: Option<Range<usize>>,
        text: &str,
        window: &mut Window,
        cx: &mut App,
    ) {
        if !self.swallows(true, cx) {
            self.address.replace_text_in_range(range, text, window, cx);
        }
    }

    fn replace_and_mark_text_in_range(
        &mut self,
        range: Option<Range<usize>>,
        text: &str,
        selected: Option<Range<usize>>,
        window: &mut Window,
        cx: &mut App,
    ) {
        if !self.swallows(text.is_empty(), cx) {
            self.address
                .replace_and_mark_text_in_range(range, text, selected, window, cx);
        }
    }

    fn unmark_text(&mut self, window: &mut Window, cx: &mut App) {
        if !self.swallows(true, cx) {
            self.address.unmark_text(window, cx);
        }
    }

    fn paste(&mut self, item: ClipboardItem, window: &mut Window, cx: &mut App) {
        self.address.paste(item, window, cx);
    }

    fn accepts_text_input(&mut self, window: &mut Window, cx: &mut App) -> bool {
        self.address.accepts_text_input(window, cx)
    }

    fn prefers_ime_for_printable_keys(&mut self, window: &mut Window, cx: &mut App) -> bool {
        self.address.prefers_ime_for_printable_keys(window, cx)
    }

    fn text_input_configuration(
        &mut self,
        window: &mut Window,
        cx: &mut App,
    ) -> TextInputConfiguration {
        self.address.text_input_configuration(window, cx)
    }

    fn bounds_for_range(
        &mut self,
        range: Range<usize>,
        window: &mut Window,
        cx: &mut App,
    ) -> Option<Bounds<Pixels>> {
        self.address.bounds_for_range(range, window, cx)
    }

    fn character_index_for_point(
        &mut self,
        point: Point<Pixels>,
        window: &mut Window,
        cx: &mut App,
    ) -> Option<usize> {
        self.address.character_index_for_point(point, window, cx)
    }
}
