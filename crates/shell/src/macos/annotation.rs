//! A native sibling of the page, so a site never receives the draft or its keys.
use clast_browser_sdk::{Bounds, Tab};
use gpui::{Context, Window};
use objc2::{
    DefinedClass, MainThreadMarker, MainThreadOnly, define_class, msg_send, rc::Retained, sel,
};
use objc2_app_kit::{
    NSButton, NSEvent, NSEventMask, NSEventModifierFlags, NSEventType, NSTextField, NSTextView,
    NSView, NSWindowOrderingMode,
};
use objc2_foundation::{NSObjectProtocol, NSPoint, NSRange, NSRect, NSSize, NSString};
use std::cell::{Cell, RefCell};
use std::rc::Rc;

use super::{
    Shell,
    page_slot::{chrome_view, focus_chrome, round_corners, slot_frame},
    theme,
    watch::InputMonitor,
};
use crate::drive::view_rect;
use crate::{
    NotesAction,
    notes::{TargetBox, composer_header},
};

const WIDTH: f64 = 280.;
const HEIGHT: f64 = 133.;

/// The card's size on screen; its contents are laid out in `WIDTH` by `HEIGHT`.
fn card_size() -> (f64, f64) {
    let scale = f64::from(theme::scale());
    (WIDTH * scale, HEIGHT * scale)
}

fn beside(b: Bounds, w: f64, h: f64, in_row: bool) -> Option<(f64, f64)> {
    let (width, height) = card_size();
    let (right, bottom) = (w - width - 8., h - height - 8.);
    if right < 8. || bottom < 8. {
        return None;
    }
    let x = b.x.clamp(8., right);
    let y = b.y.clamp(8., bottom);
    let mut positions = [
        (b.x + b.width + 10., y),
        (b.x - width - 10., y),
        (x, b.y + b.height + 10.),
        (x, b.y - height - 10.),
    ];
    if in_row {
        positions.rotate_left(2);
    }
    positions
        .into_iter()
        .find(|(x, y)| (8. ..=right).contains(x) && (8. ..=bottom).contains(y))
}

struct Editor {
    field: Retained<NSTextField>,
    send: Box<dyn Fn(NotesAction)>,
    tab: Tab,
    boundaries: RefCell<Vec<String>>,
}

impl Editor {
    fn text(&self) -> String {
        // The field editor owns uncommitted typing until focus leaves.
        if let Some(current) = self.field.currentEditor() {
            return current.string().to_string();
        }
        self.field.stringValue().to_string()
    }
    fn add(&self) {
        let text = self.text().trim().to_owned();
        if !text.is_empty() {
            (self.send)(NotesAction::Queue {
                tab: self.tab.clone(),
                text,
            });
        }
    }

    fn is_editable(&self) -> bool {
        match self.field.currentEditor() {
            Some(editor) => editor.isEditable(),
            None => self.field.isEditable(),
        }
    }

    /// While someone writes, only the field editor's flag counts. Setting the
    /// field's own then would scroll a long text back to its start.
    fn set_editable(&self, editable: bool) {
        match self.field.currentEditor() {
            Some(editor) => editor.setEditable(editable),
            None => self.field.setEditable(editable),
        }
    }

    fn focus(&self) -> bool {
        if !self
            .field
            .window()
            .is_some_and(|window| window.makeFirstResponder(Some(&self.field)))
        {
            return false;
        }
        // Continue typing at the end, in a separate undo group.
        if let Some(editor) = self.field.currentEditor() {
            editor.setSelectedRange(NSRange::new(editor.string().length(), 0));
            if let Some(view) = editor.downcast_ref::<NSTextView>() {
                view.setAllowsUndo(true);
                view.breakUndoCoalescing();
            }
        }
        true
    }
}

define_class!(
    // SAFETY: An AppKit view with main-thread-only controls and callbacks.
    #[unsafe(super(NSView))]
    #[name = "ClastAnnotationCard"]
    #[thread_kind = MainThreadOnly]
    #[ivars = Editor]
    struct Card;
    unsafe impl NSObjectProtocol for Card {}
    impl Card {
        #[unsafe(method(addNote:))]
        fn add(&self, _: &NSButton) { self.ivars().add(); }
        #[unsafe(method(cancelNote:))]
        fn cancel(&self, _: &NSButton) {
            (self.ivars().send)(NotesAction::Discard(self.ivars().tab.clone()));
        }
        #[unsafe(method(undoMove:))]
        fn undo(&self, _: &NSButton) {
            (self.ivars().send)(NotesAction::UndoMove(self.ivars().tab.clone()));
        }
        // A press no control takes, as on the greyed-out Undo, would go on to
        // the window behind, which takes the keys from the field.
        #[unsafe(method(mouseDown:))]
        fn mouse_down(&self, _: &NSEvent) {}
    }
);

pub(super) struct Composer {
    card: Retained<Card>,
    header: Retained<NSTextField>,
    undo: Retained<NSButton>,
    add: Retained<NSButton>,
    target: Option<TargetBox>,
    picks: u64,
    docked: bool,
    /// The person chose Add or Cancel for its words.
    settled: bool,
    outline: Rc<Cell<Option<Bounds>>>,
    observer: Rc<dyn Fn([f64; 4])>,
    _keys: Option<InputMonitor>,
}

impl Drop for Composer {
    fn drop(&mut self) {
        self.card.removeFromSuperview();
    }
}

impl Composer {
    /// The person chose Add or Cancel, or an Add did not go through. Nothing
    /// typed in between would be in the note, so the field takes nothing.
    pub(super) fn settle(&mut self, settled: bool) {
        self.settled = settled;
        // The next layout gives a field back.
        if settled {
            self.card.ivars().set_editable(false);
        }
    }

    /// The words of a note not added yet.
    pub(super) fn unfinished(&self) -> Option<String> {
        if self.settled {
            return None;
        }
        Some(self.card.ivars().text().trim().to_owned()).filter(|text| !text.is_empty())
    }

    fn new(chrome: &NSView, tab: Tab, window: &Window, cx: &mut Context<Shell>) -> Self {
        let mtm = MainThreadMarker::new().expect("AppKit layout");
        let shell = cx.weak_entity();
        let app = cx.to_async();
        let send = Box::new(move |action| {
            let _ = shell.update(&mut app.clone(), |shell, cx| {
                shell.act_on_notes(action, cx);
            });
        });
        let field = NSTextField::textFieldWithString(&NSString::from_str(""), mtm);
        field.setFrame(NSRect::new(
            NSPoint::new(10., 44.),
            NSSize::new(WIDTH - 20., 60.),
        ));
        field.setUsesSingleLineMode(false);
        field.setPlaceholderString(Some(&NSString::from_str("Write a note…")));
        field.setToolTip(Some(&NSString::from_str(
            "Shift-click to add or remove elements. ⌥⌘P picks with the keyboard.",
        )));
        let header = NSTextField::labelWithString(&NSString::from_str(""), mtm);
        header.setFrame(NSRect::new(
            NSPoint::new(10., 107.),
            NSSize::new(WIDTH - 20., 19.),
        ));
        let card = Card::alloc(mtm).set_ivars(Editor {
            field,
            send,
            tab,
            boundaries: RefCell::default(),
        });
        // SAFETY: NSView's designated initializer, on the main thread.
        let card: Retained<Card> = unsafe { msg_send![super(card), initWithFrame: NSRect::ZERO] };
        round_corners(&card, 10.);
        theme::set_layer_color(&card, theme::SURFACE_2, false);
        theme::set_layer_color(&card, theme::LINE_STRONG, true);
        card.addSubview(&card.ivars().field);
        card.addSubview(&header);
        let button = |label: &str, action, x| {
            // SAFETY: Each selector is a one-button action on Card above.
            let button = unsafe {
                NSButton::buttonWithTitle_target_action(
                    &NSString::from_str(label),
                    Some(&card),
                    Some(action),
                    mtm,
                )
            };
            button.setFrame(NSRect::new(NSPoint::new(x, 7.), NSSize::new(84., 30.)));
            card.addSubview(&button);
            button
        };
        let undo = button("Undo", sel!(undoMove:), 6.);
        button("Cancel", sel!(cancelNote:), 99.);
        let add = button("Add", sel!(addNote:), 190.);
        chrome.addSubview_positioned_relativeTo(&card, NSWindowOrderingMode::Above, None);
        let view = card.clone();
        let shell = cx.weak_entity();
        let window = window.window_handle();
        let app = cx.to_async();
        let enter_started_here = Cell::new(false);
        let keys = InputMonitor::new(NSEventMask::KeyDown | NSEventMask::KeyUp, move |event| {
            if view.isHidden()
                || view.window().map(|w| w.windowNumber()) != Some(event.windowNumber())
            {
                return false;
            }
            let editor = view.ivars();
            let editing = editor.field.currentEditor();
            if matches!(event.keyCode(), 36 | 76) {
                if event.r#type() == NSEventType::KeyUp {
                    enter_started_here.set(false);
                } else if event.isARepeat() {
                    if editing.is_some() && !enter_started_here.get() {
                        return true;
                    }
                } else {
                    enter_started_here.set(editing.is_some());
                }
            }
            if event.r#type() == NSEventType::KeyUp {
                return false;
            }
            let flags = event.modifierFlags();
            if flags.contains(NSEventModifierFlags::Command | NSEventModifierFlags::Option)
                && !flags.intersects(NSEventModifierFlags::Shift | NSEventModifierFlags::Control)
                && event
                    .charactersIgnoringModifiers()
                    .is_some_and(|s| s.to_string().eq_ignore_ascii_case("p"))
            {
                return window
                    .update(&mut app.clone(), |_, window, cx| {
                        shell
                            .update(cx, |shell, cx| {
                                let watched = shell.watched_notes().is_some();
                                if editing.is_some() {
                                    if !event.isARepeat() {
                                        if watched {
                                            focus_chrome(window);
                                            shell.focus.focus(window, cx);
                                        } else {
                                            shell.focus_page(window, cx);
                                        }
                                    }
                                    true
                                } else if (watched && shell.focus.is_focused(window))
                                    || shell.page.has_focus(window)
                                {
                                    if !event.isARepeat() && editor.focus() {
                                        shell.page_should_have_focus = false;
                                        shell.focus_page_on_mount = false;
                                    }
                                    true
                                } else {
                                    false
                                }
                            })
                            .unwrap_or(false)
                    })
                    .unwrap_or(false);
            }
            let Some(editing) = editing else {
                return false;
            };
            if event.keyCode() == 53 {
                (editor.send)(NotesAction::Discard(editor.tab.clone()));
                return true;
            }
            if !flags.contains(NSEventModifierFlags::Command)
                || flags.contains(NSEventModifierFlags::Shift)
            {
                return false;
            }
            if event.keyCode() == 36 {
                editor.add();
                return true;
            }
            // Physical key 6 is Y on QWERTZ. Follow the active layout.
            if !event
                .charactersIgnoringModifiers()
                .is_some_and(|s| s.to_string().eq_ignore_ascii_case("z"))
            {
                return false;
            }
            let current = editor.text();
            if editor.boundaries.borrow().last() == Some(&current) {
                (editor.send)(NotesAction::UndoMove(editor.tab.clone()));
                return true;
            }
            if let Some(manager) = editing.undoManager().filter(|m| m.canUndo()) {
                manager.undo();
                if editor.text() != current {
                    return true;
                }
            }
            if let Some(before) = editor.boundaries.borrow().last() {
                // After WebKit takes focus during a pick, the field editor
                // can still report an undo group that leaves its text intact.
                // Restore this move's text before undoing the move itself.
                let text = NSString::from_str(before);
                editing.setString(&text);
                editing.setSelectedRange(NSRange::new(text.length(), 0));
            }
            true
        });
        let outline = Rc::new(Cell::new(None));
        let latest = outline.clone();
        let shell = cx.weak_entity();
        let app = cx.to_async();
        let observer = Rc::new(move |[x, y, width, height]: [f64; 4]| {
            let rect = Some(Bounds {
                x,
                y,
                width,
                height,
            });
            if latest.replace(rect) != rect {
                let _ = shell.update(&mut app.clone(), |_, cx| cx.notify());
            }
        });
        Self {
            outline,
            observer,
            card,
            header,
            undo,
            add,
            target: None,
            picks: 0,
            docked: false,
            settled: false,
            _keys: keys,
        }
    }
}

impl Shell {
    // Reserve a strip for a page-sized target. Keep it until the next
    // pick so resizing the page cannot cause an endless reflow loop.
    pub(super) fn annotation_page(
        &self,
        mut slot: gpui::Bounds<gpui::Pixels>,
    ) -> gpui::Bounds<gpui::Pixels> {
        if self
            .notes_tab()
            .and_then(|tab| self.note_editors().get(&tab.0))
            .is_some_and(|editor| editor.docked)
        {
            let strip = gpui::px((card_size().1 + 16.) as f32);
            slot.origin.y += strip;
            slot.size.height = (slot.size.height - strip).max(gpui::px(1.));
        }
        slot
    }

    pub(super) fn layout_annotation(
        &mut self,
        window: &Window,
        slot: gpui::Bounds<gpui::Pixels>,
        covered: bool,
        cx: &mut Context<Self>,
    ) {
        let watched = self.watched_notes().is_some();
        let active = self
            .notes_tab()
            .filter(|_| !covered && !self.recording.recording_local(cx));
        for (id, editor) in self.note_editors() {
            if active.as_ref().is_none_or(|t| t.0 != *id) {
                editor.card.setHidden(true);
            }
        }
        if watched {
            // Tab ids repeat between workspaces.
            for editor in self.note_editors.values() {
                editor.card.setHidden(true);
            }
        }
        let (Some(tab), Some(chrome)) = (&active, chrome_view(window)) else {
            return;
        };
        let notes = self.notes_frame().notes();
        let Some(annotation) = notes.annotations.get(&tab.0) else {
            return;
        };
        let (picks, moves, selected, partly_added) = (
            annotation.picks,
            annotation.moves(),
            annotation.selected(),
            annotation.partly_added(),
        );
        let target = notes.target(tab).cloned();
        if target.is_none() && !self.note_editors().contains_key(&tab.0) {
            return;
        }
        let moved = notes.target_moved(tab);
        let css = self.shown_frame().and_then(|frame| frame.css_size);
        let host = self.page.host.clone().filter(|_| !watched);
        let editor = self
            .note_editors_mut()
            .entry(tab.0.clone())
            .or_insert_with(|| Composer::new(chrome, tab.clone(), window, cx));
        let changed = editor.target != target;
        let controls = editor.card.ivars();
        let history_changed = controls.boundaries.borrow().len() != moves;
        let focus = changed || history_changed || editor.picks != picks || editor.card.isHidden();
        editor.picks = picks;
        controls
            .boundaries
            .borrow_mut()
            .resize_with(moves, || controls.text());
        if changed {
            editor.outline.set(None);
            editor.target.clone_from(&target);
        }
        let editable = !partly_added && !editor.settled;
        if controls.is_editable() != editable {
            controls.set_editable(editable);
        }
        editor
            .header
            .setStringValue(&NSString::from_str(&composer_header(selected)));
        editor.undo.setEnabled(moves > 0);
        editor.add.setEnabled(target.is_some());
        editor
            .undo
            .setTitle(&NSString::from_str(if target.is_none() {
                "Pick again"
            } else {
                "Undo"
            }));
        let w = f64::from(f32::from(slot.size.width));
        let h = f64::from(f32::from(slot.size.height));
        if let Some(host) = &host {
            let _ = host.observe_outline(tab, Rc::downgrade(&editor.observer));
        }
        let placement = target.and_then(|t| {
            if !watched {
                return beside(editor.outline.get().unwrap_or(t.bounds), w, h, t.in_row);
            }
            // A watched page does not report where a scroll moved the target.
            if moved {
                return None;
            }
            let Bounds {
                x,
                y,
                width,
                height,
            } = t.bounds;
            let [x, y, width, height] = view_rect([x, y, width, height], [w, h], css?)?;
            beside(
                Bounds {
                    x,
                    y,
                    width,
                    height,
                },
                w,
                h,
                t.in_row,
            )
        });
        let docked = placement.is_none() || (editor.docked && !changed);
        if editor.docked != docked {
            editor.docked = docked;
            cx.notify();
        }
        let (width, height) = card_size();
        let (x, y) = placement
            .filter(|_| !docked)
            .unwrap_or(((w - width - 8.).max(0.), 8.));
        let mut rect = slot;
        rect.origin.x += gpui::px(x as f32);
        rect.origin.y += gpui::px(y as f32);
        rect.size = gpui::size(gpui::px(width as f32), gpui::px(height as f32));
        editor
            .card
            .setFrame(slot_frame(rect, chrome.bounds(), chrome.isFlipped()));
        // AppKit scales the field and buttons to the frame.
        editor.card.setBoundsSize(NSSize::new(WIDTH, HEIGHT));
        if watched && editor.card.isHidden() {
            // The frame's view may have been made again since, on top.
            chrome.addSubview_positioned_relativeTo(
                &editor.card,
                NSWindowOrderingMode::Above,
                None,
            );
        }
        editor.card.setHidden(false);
        if focus && controls.focus() {
            self.page_should_have_focus = false;
            self.focus_page_on_mount = false;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn editor_flips_at_edges_without_crossing_the_target() {
        let b = Bounds {
            x: 760.,
            y: 570.,
            width: 40.,
            height: 30.,
        };
        let (x, y) = beside(b, 800., 600., false).unwrap();
        assert!(x + WIDTH < b.x && y + HEIGHT <= 600.);
        let wide = Bounds {
            x: 0.,
            width: 800.,
            ..b
        };
        assert!(beside(wide, 800., 600., false).unwrap().1 + HEIGHT < wide.y);
        assert!(beside(wide, 200., 100., false).is_none());
    }

    #[test]
    fn editor_leaves_the_row_free_when_it_can() {
        let row = Bounds {
            x: 100.,
            y: 200.,
            width: 80.,
            height: 30.,
        };
        assert_eq!(beside(row, 800., 600., true), Some((100., 240.)));
        assert_eq!(beside(row, 800., 300., true), Some((100., 57.)));
        assert_eq!(beside(row, 800., 600., false), Some((190., 200.)));
    }
}
