//! A mouse's back and forward buttons over the page (#408): they move the
//! tab on screen through its history, whichever engine draws it and whether
//! it is the person's or an agent's. The page does not see them.

use std::cell::RefCell;

use clast_browser_kit::tabs::{Load, TabCommand};
use gpui::{AsyncApp, Context, WeakEntity, Window};
use objc2::rc::Retained;
use objc2_app_kit::{NSEvent, NSEventMask, NSEventType, NSView};

use super::Shell;
use super::control::{Kind, OnScreen};
use super::page_slot::chrome_view;
use super::watch::InputMonitor;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Direction {
    Back,
    Forward,
}

impl Direction {
    /// The direction `event`'s button moves in, if it is a history button.
    pub(super) fn of(event: &NSEvent) -> Option<Self> {
        // AppKit raises on `buttonNumber` for any event but a mouse's.
        if !matches!(
            event.r#type(),
            NSEventType::OtherMouseDown
                | NSEventType::OtherMouseDragged
                | NSEventType::OtherMouseUp
        ) {
            return None;
        }
        match event.buttonNumber() {
            3 => Some(Self::Back),
            4 => Some(Self::Forward),
            _ => None,
        }
    }

    /// This direction's half of what is there `[back, forward]`.
    fn pick<T>(self, [back, forward]: [T; 2]) -> T {
        match self {
            Self::Back => back,
            Self::Forward => forward,
        }
    }
}

/// Navigates when a history button pressed over the page is released.
pub(super) fn monitor(
    window: &Window,
    shell: WeakEntity<Shell>,
    cx: AsyncApp,
) -> Option<InputMonitor> {
    let number = chrome_view(window)?.window()?.windowNumber();
    let handle = window.window_handle();
    let mask =
        NSEventMask::OtherMouseDown | NSEventMask::OtherMouseDragged | NSEventMask::OtherMouseUp;
    let pressed = RefCell::new(None::<(Direction, OnScreen)>);
    InputMonitor::new(mask, move |event| {
        let Some(direction) = Direction::of(event).filter(|_| event.windowNumber() == number)
        else {
            return false;
        };
        let mut cx = cx.clone();
        match event.r#type() {
            NSEventType::OtherMouseDown => {
                let tab = shell.update(&mut cx, |shell, _| {
                    shell.on_screen().filter(|_| shell.page_under(event))
                });
                let mut pressed = pressed.borrow_mut();
                *pressed = tab.ok().flatten().map(|tab| (direction, tab));
                pressed.is_some()
            }
            NSEventType::OtherMouseUp => {
                let Some((_, tab)) = pressed.borrow_mut().take_if(|(held, _)| *held == direction)
                else {
                    return false;
                };
                let _ = handle.update(&mut cx, |_, window, cx| {
                    shell.update(cx, |shell, cx| {
                        shell.move_in_history(direction, &tab, window, cx);
                    })
                });
                true
            }
            _ => matches!(&*pressed.borrow(), Some((held, _)) if *held == direction),
        }
    })
}

impl Shell {
    /// Whether the page on screen, not something over it, is under `event`.
    fn page_under(&self, event: &NSEvent) -> bool {
        let pages: [Option<Retained<NSView>>; 4] = [
            self.page.view(),
            self.guest.view(),
            self.watch_view.view(),
            self.private_webkit_view(),
        ];
        let hit = pages
            .iter()
            .flatten()
            .find_map(|page| page.window())
            .and_then(|window| window.contentView())
            .and_then(|content| {
                // SAFETY: AppKit owns the live view hierarchy on this thread.
                let frame = unsafe { content.superview() }?;
                content.hitTest(frame.convertPoint_fromView(event.locationInWindow(), None))
            });
        hit.is_some_and(|hit| pages.iter().flatten().any(|page| hit.isDescendantOf(page)))
    }

    /// Whether the window's own or a personal page on screen can go
    /// `[back, forward]`.
    pub(super) fn page_history(&self) -> [bool; 2] {
        self.page_row()
            .map_or([false; 2], |row| [row.can_go_back, row.can_go_forward])
    }

    /// Moves `pressed`, unless another tab has taken its place on screen
    /// since the press; nothing without history that way. An agent's tab
    /// becomes the person's first, as with any press in it.
    pub(super) fn move_in_history(
        &mut self,
        direction: Direction,
        pressed: &OnScreen,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.on_screen().as_ref() != Some(pressed) {
            return;
        }
        let (kind, tab) = pressed;
        let leads = match (kind, &self.showing) {
            (Kind::Agent(_), Some(showing)) => showing
                .page
                .as_ref()
                .is_some_and(|page| direction.pick([page.can_go_back, page.can_go_forward])),
            // The frames do not say, so the page finds out.
            (Kind::Agent(_), None) | (Kind::Server(..), _) => true,
            _ => self.can_act() && direction.pick(self.page_history()),
        };
        if leads {
            let load = direction.pick([Load::Back, Load::Forward]);
            self.control(kind, TabCommand::Load(tab.clone(), load), window, cx);
        }
    }
}
