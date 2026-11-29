//! Showing a tab this app hosts out of sight (#23): watching a tab of a
//! WebKit workspace in the backstage mounts its live view in the page
//! area, in place of the window's own tab, instead of streaming frames.
//! It is the same view, so the page does not reload and keeps its state.
//! Stopping, or the window closing, parks it in the backstage again, where
//! it keeps running.

use std::cell::RefCell;
use std::path::PathBuf;
use std::rc::Rc;

use clast_browser_sdk::{Client, Tab};
use clast_browser_view::{AppKitHost, Bounds, ViewHost};
use gpui::{Context, Pixels, Task, Window};
use objc2::rc::Retained;
use objc2::{MainThreadMarker, Message as _};
use objc2_app_kit::{
    NSEvent, NSEventMask, NSEventModifierFlags, NSEventType, NSView, NSWindow, NSWindowOrderingMode,
};
use objc2_foundation::NSPointInRect;
use tokio::{sync::mpsc, task::JoinSet};

use super::engine_host::{self, Backstage};
use super::page_slot::{self, FILL};
use super::watch::{InputMonitor, drive_failed};
use super::{Shell, theme};

/// What the person watches live in the window from the backstage.
pub(super) struct Showing {
    pub(super) session: String,
    pub(super) tab: Tab,
    pub(super) banner: String,
    backstage: Rc<Backstage>,
    input: Rc<RefCell<Input>>,
    commands: mpsc::UnboundedSender<Control>,
    monitor: Option<InputMonitor>,
    _control: Task<()>,
}

#[derive(Clone, Copy)]
enum Control {
    Take,
    HandBack,
}

/// How long the person's first input waits for the tab.
const TAKE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);

enum Input {
    Watching,
    Taking(Pending),
    /// A take failed while a button or key was down: its drags and
    /// release are swallowed too.
    Draining {
        left: bool,
        right: bool,
        keys: Vec<u16>,
    },
    Held,
}

struct Pending {
    page: Retained<NSView>,
    events: Vec<Retained<NSEvent>>,
    left: bool,
    right: bool,
    clicked: bool,
    /// Key codes swallowed down and not yet released.
    keys: Vec<u16>,
}

/// Records a swallowed key-down in `keys`, or forgets a released key;
/// true when `event` releases one of them.
fn track_key(keys: &mut Vec<u16>, event: &NSEvent) -> bool {
    let kind = event.r#type();
    // AppKit raises on `keyCode` for any event but a key's.
    if !matches!(kind, NSEventType::KeyDown | NSEventType::KeyUp) {
        return false;
    }
    let code = event.keyCode();
    match kind {
        NSEventType::KeyDown => {
            if !keys.contains(&code) {
                keys.push(code);
            }
            false
        }
        NSEventType::KeyUp => {
            let held = keys.contains(&code);
            keys.retain(|&k| k != code);
            held
        }
        _ => false,
    }
}

impl Showing {
    pub(super) fn new(
        session: String,
        tab: Tab,
        banner: String,
        backstage: Rc<Backstage>,
        cx: &mut Context<Shell>,
    ) -> Self {
        let input = Rc::new(RefCell::new(Input::Watching));
        let (commands, mut received) = mpsc::unbounded_channel();
        let (state, host, target) = (input.clone(), backstage.clone(), tab.clone());
        let control = cx.spawn(async move |shell, cx| {
            let mut lease: Option<Client> = None;
            // Dropping the show aborts a pending RPC and closes its connection.
            let mut rpc = JoinSet::new();
            while let Some(command) = received.recv().await {
                let tab = target.clone();
                let connection = lease.take();
                let (socket, token) = (host.socket.clone(), host.token.clone());
                rpc.spawn_on(
                    async move {
                        match command {
                            // An agent's call running in the tab finishes
                            // first; the person's input waits at most this long.
                            Control::Take => tokio::time::timeout(TAKE_TIMEOUT, async {
                                let mut client = Client::connect(socket, &token).await?;
                                client.take_over(&tab).await?;
                                Ok(Some(client))
                            })
                            .await
                            .unwrap_or_else(|_| {
                                Err(std::io::Error::new(
                                    std::io::ErrorKind::TimedOut,
                                    "an agent's call is still running in the tab; try again",
                                )
                                .into())
                            }),
                            Control::HandBack => {
                                if let Some(mut client) = connection {
                                    client.hand_back(&tab).await?;
                                }
                                Ok(None)
                            }
                        }
                    },
                    &host.runtime,
                );
                let result = rpc
                    .join_next()
                    .await
                    .expect("a control RPC was spawned")
                    .unwrap_or_else(|error| Err(std::io::Error::other(error).into()));
                match result {
                    Ok(Some(client)) => {
                        lease = Some(client);
                        host.host.clear_agent_cursor(&target);
                        let taken = state.replace(Input::Held);
                        // Native dispatch may reenter GPUI. Release its app
                        // borrow and the input state borrow before replaying.
                        if shell.update(cx, |_, cx| cx.notify()).is_ok()
                            && let Input::Taking(pending) = taken
                        {
                            pending.replay();
                        }
                    }
                    Ok(None) => {}
                    Err(error) => {
                        let message = match command {
                            Control::Take => {
                                // The rest of a swallowed press stays away
                                // from the page, which never saw it go down.
                                let next = match state.replace(Input::Watching) {
                                    Input::Taking(Pending {
                                        left, right, keys, ..
                                    }) if left || right || !keys.is_empty() => {
                                        Input::Draining { left, right, keys }
                                    }
                                    _ => Input::Watching,
                                };
                                state.replace(next);
                                drive_failed(&error)
                            }
                            Control::HandBack => format!("Could not hand back the tab: {error}"),
                        };
                        let _ = shell.update(cx, |shell, cx| {
                            shell.error = Some(message);
                            cx.notify();
                        });
                    }
                }
            }
        });
        Self {
            session,
            tab,
            banner,
            backstage,
            input,
            commands,
            monitor: None,
            _control: control,
        }
    }

    pub(super) fn live(&self, cx: &gpui::App) -> bool {
        engine_host::backstaged(cx, &self.session)
            .is_some_and(|host| Rc::ptr_eq(&host, &self.backstage))
    }

    pub(super) fn host(&self) -> Rc<AppKitHost> {
        self.backstage.host.clone()
    }

    pub(super) fn driving(&self) -> bool {
        matches!(*self.input.borrow(), Input::Held)
    }

    pub(super) fn hand_back(&self) {
        if self.driving() {
            self.input.replace(Input::Watching);
            let _ = self.commands.send(Control::HandBack);
        }
    }

    fn monitor(&mut self, parent: &Retained<NSView>) -> bool {
        if self.monitor.is_some() {
            return true;
        }
        let (parent, input, commands) = (parent.clone(), self.input.clone(), self.commands.clone());
        let mask = NSEventMask::LeftMouseDown
            | NSEventMask::LeftMouseUp
            | NSEventMask::LeftMouseDragged
            | NSEventMask::RightMouseDown
            | NSEventMask::RightMouseUp
            | NSEventMask::RightMouseDragged
            | NSEventMask::ScrollWheel
            | NSEventMask::KeyDown
            | NSEventMask::KeyUp
            | NSEventMask::FlagsChanged;
        self.monitor = InputMonitor::new(mask, move |event| {
            let mut input = input.borrow_mut();
            if matches!(*input, Input::Held) || parent.isHiddenOrHasHiddenAncestor() {
                return false;
            }
            let Some(window) = parent
                .window()
                .filter(|w| w.windowNumber() == event.windowNumber())
            else {
                return false;
            };
            let Some(page) = parent.subviews().firstObject() else {
                return false;
            };
            let kind = event.r#type();
            let inside = || {
                let point = page.convertPoint_fromView(event.locationInWindow(), None);
                NSPointInRect(point, page.bounds())
            };
            // ⌘ shortcuts go to the app's menu and never take the tab: a
            // replay through the window would skip key equivalents.
            let shortcut = kind == NSEventType::KeyDown
                && event
                    .modifierFlags()
                    .contains(NSEventModifierFlags::Command);
            if shortcut {
                return false;
            }
            if let Input::Draining { left, right, keys } = &mut *input {
                let swallowed = match kind {
                    NSEventType::LeftMouseDragged => *left,
                    NSEventType::RightMouseDragged => *right,
                    NSEventType::LeftMouseUp => std::mem::take(left),
                    NSEventType::RightMouseUp => std::mem::take(right),
                    NSEventType::KeyUp => track_key(keys, event),
                    _ => false,
                };
                if !*left && !*right && keys.is_empty() {
                    *input = Input::Watching;
                }
                if swallowed {
                    return true;
                }
            }
            if kind == NSEventType::ScrollWheel {
                // Scrolling waits with the rest of the input for the tab.
                let inside = inside();
                if let (true, Input::Taking(pending)) = (inside, &mut *input) {
                    pending.events.push(event.retain());
                }
                return inside;
            }
            match &mut *input {
                Input::Watching | Input::Draining { .. } => {
                    let takes = match kind {
                        NSEventType::LeftMouseDown | NSEventType::RightMouseDown => inside(),
                        NSEventType::KeyDown => focused(&window, &page),
                        _ => false,
                    };
                    if !takes || commands.send(Control::Take).is_err() {
                        return false;
                    }
                    let mut keys = Vec::new();
                    track_key(&mut keys, event);
                    let pending = Pending {
                        keys,
                        page,
                        events: vec![event.retain()],
                        left: kind == NSEventType::LeftMouseDown,
                        right: kind == NSEventType::RightMouseDown,
                        clicked: matches!(
                            kind,
                            NSEventType::LeftMouseDown | NSEventType::RightMouseDown
                        ),
                    };
                    *input = Input::Taking(pending);
                    true
                }
                Input::Taking(pending) => {
                    let belongs = match kind {
                        NSEventType::LeftMouseDown | NSEventType::RightMouseDown => {
                            let inside = inside();
                            pending.clicked = inside;
                            if kind == NSEventType::LeftMouseDown {
                                pending.left = inside;
                            } else {
                                pending.right = inside;
                            }
                            inside
                        }
                        NSEventType::LeftMouseDragged => pending.left,
                        NSEventType::RightMouseDragged => pending.right,
                        NSEventType::LeftMouseUp => std::mem::take(&mut pending.left),
                        NSEventType::RightMouseUp => std::mem::take(&mut pending.right),
                        _ => pending.clicked || focused(&window, &page),
                    };
                    if belongs {
                        track_key(&mut pending.keys, event);
                        pending.events.push(event.retain());
                    }
                    belongs
                }
                Input::Held => false,
            }
        });
        self.monitor.is_some()
    }
}

fn focused(window: &NSWindow, page: &NSView) -> bool {
    window
        .firstResponder()
        .and_then(|responder| responder.downcast::<NSView>().ok())
        .is_some_and(|view| view.isDescendantOf(page))
}

impl Pending {
    fn replay(self) {
        for event in self.events {
            let Some(window) = self
                .page
                .window()
                .filter(|w| w.windowNumber() == event.windowNumber())
            else {
                break;
            };
            if matches!(
                event.r#type(),
                NSEventType::KeyDown | NSEventType::KeyUp | NSEventType::FlagsChanged
            ) && !focused(&window, &self.page)
            {
                continue;
            }
            // Window dispatch bypasses the app's local event monitors.
            window.sendEvent(&event);
        }
    }
}

/// The page area's place for a shown backstage tab, over the window's
/// own page.
pub(super) struct GuestSlot {
    parent: Option<Retained<NSView>>,
    mounted: Option<(Rc<AppKitHost>, Tab)>,
    /// The agent cursor's settings file.
    cursor_settings: Option<PathBuf>,
}

impl GuestSlot {
    pub(super) fn new(cursor_settings: Option<PathBuf>) -> Self {
        Self {
            parent: None,
            mounted: None,
            cursor_settings,
        }
    }

    /// Mounts `tab` of `host` in the page area `slot`, with the agents'
    /// cursor over it; with no guest, parks the tab it showed. A sleeping
    /// tab has no view: it mounts once the service wakes it.
    /// Returns false if AppKit cannot install the input monitor.
    pub(super) fn layout(
        &mut self,
        window: &Window,
        slot: gpui::Bounds<Pixels>,
        guest: Option<&mut Showing>,
    ) -> bool {
        let Some(showing) = guest else {
            self.park();
            return true;
        };
        let (host, tab) = (showing.host(), showing.tab.clone());
        if self
            .mounted
            .as_ref()
            .is_some_and(|(known, shown)| !Rc::ptr_eq(known, &host) || *shown != tab)
        {
            self.park();
        }
        let Some(chrome) = page_slot::chrome_view(window) else {
            return true;
        };
        let frame = page_slot::slot_frame(slot, chrome.bounds(), chrome.isFlipped());
        let parent = self
            .parent
            .get_or_insert_with(|| {
                let mtm = MainThreadMarker::new().expect("AppKit layout runs on the main thread");
                let parent = NSView::initWithFrame(mtm.alloc(), frame);
                parent.setAutoresizingMask(FILL);
                page_slot::round_corners(&parent, f64::from(f32::from(theme::RADIUS_MD)));
                chrome.addSubview(&parent);
                parent
            })
            .clone();
        if !showing.monitor(&parent) {
            return false;
        }
        if parent.frame() != frame {
            parent.setFrame(frame);
        }
        parent.setHidden(false);
        if let Ok(cursor) = host.agent_cursor_view(self.cursor_settings.as_deref()) {
            // SAFETY: AppKit owns the superview on the main thread.
            if unsafe { cursor.superview() }.as_deref() != Some(chrome) {
                cursor.setAutoresizingMask(FILL);
                page_slot::round_corners(&cursor, f64::from(f32::from(theme::RADIUS_MD)));
                chrome.addSubview_positioned_relativeTo(
                    &cursor,
                    NSWindowOrderingMode::Above,
                    Some(&parent),
                );
            }
            if cursor.frame() != frame {
                cursor.setFrame(frame);
            }
        }
        let bounds = Bounds {
            x: 0.,
            y: 0.,
            width: frame.size.width,
            height: frame.size.height,
        };
        // Mount is idempotent; a view rebuilt after sleep comes back here.
        if host.mount(&tab, &parent, bounds).is_ok()
            && let Some(page) = parent.subviews().lastObject()
        {
            page.setAutoresizingMask(FILL);
        }
        self.mounted = Some((host, tab));
        true
    }

    /// Returns the shown tab to the backstage, where it keeps running.
    pub(super) fn park(&mut self) {
        if let Some(parent) = &self.parent {
            parent.setHidden(true);
        }
        let Some((host, tab)) = self.mounted.take() else {
            return;
        };
        if let Ok(cursor) = host.agent_cursor_view(self.cursor_settings.as_deref()) {
            cursor.removeFromSuperview();
        }
        // A closed or sleeping tab has no view to park.
        let _ = host.park(&tab);
    }
}

impl Drop for GuestSlot {
    fn drop(&mut self) {
        self.park();
    }
}
