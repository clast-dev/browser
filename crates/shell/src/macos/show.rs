//! Showing a tab this app hosts out of sight (#23): watching a tab of a
//! WebKit workspace in the backstage mounts its live view in the page
//! area, in place of the window's own tab, instead of streaming frames.
//! It is the same view, so the page does not reload and keeps its state.
//! Stopping, or the window closing, parks it in the backstage again, where
//! it keeps running.

use std::cell::RefCell;
use std::convert::Infallible;
use std::path::PathBuf;
use std::rc::Rc;

use clast_browser_kit::tabs::Load;
use clast_browser_sdk::{Client, Error, Event, LoadState, Tab};
use clast_browser_view::{AppKitHost, Bounds, ViewHost};
use gpui::{Context, Pixels, Task, Window};
use objc2::rc::Retained;
use objc2::{MainThreadMarker, Message as _};
use objc2_app_kit::{
    NSEvent, NSEventMask, NSEventModifierFlags, NSEventType, NSView, NSWindow, NSWindowOrderingMode,
};
use objc2_foundation::NSPointInRect;
use tokio::sync::{mpsc, watch};
use tokio::task::JoinSet;

use super::control::view_navigation;
use super::engine_host::{self, Backstage};
use super::history_buttons::Direction;
use super::page_slot::{self, FILL};
use super::watch::{InputMonitor, WatchedFiles, drive_failed};
use super::{Shell, theme};
use crate::{TabRow, Tabs};

/// The wait before asking again for the shown tab's address.
const FOLLOW_RETRY: std::time::Duration = std::time::Duration::from_secs(1);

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
    /// The tab's address and load state; `None` until the service told them.
    pub(super) page: Option<TabRow>,
    _follow: Task<()>,
    /// The window answers for the agent's session meanwhile.
    pub(super) files: Option<WatchedFiles>,
}

/// Keeps `page` at what the service says of `tab`, and at `None` while the
/// service does not answer, so an old address never stands for a new page.
async fn follow(
    socket: PathBuf,
    token: String,
    tab: Tab,
    page: watch::Sender<Option<TabRow>>,
) -> Infallible {
    let read = async || -> clast_browser_sdk::Result<()> {
        // Subscribed first, so no change falls between the list and the events.
        let mut events = Client::connect(&socket, &token).await?.subscribe().await?;
        let mut requests = Client::connect(&socket, &token).await?;
        let mut tabs = Tabs::default();
        tabs.replace(requests.list_tabs().await?);
        loop {
            let now = tabs.get(&tab);
            page.send_if_modified(|page| {
                let changed = page.as_ref() != now;
                if changed {
                    *page = now.cloned();
                }
                changed
            });
            match events.next().await? {
                Some(Event::Lagged { .. }) => tabs.replace(requests.list_tabs().await?),
                Some(event) => {
                    tabs.apply(&event);
                    // These events do not say where the history leads now.
                    if let Event::NavigationCommitted { tab: moved, .. }
                    | Event::UrlChanged { tab: moved, .. }
                    | Event::LoadState {
                        tab: moved,
                        state: LoadState::Complete,
                    } = &event
                        && *moved == tab.0
                    {
                        match requests.tab_info(&tab).await {
                            Ok(info) => {
                                if let Some(shown) = tabs.tab_mut(moved) {
                                    shown.can_go_back = info.can_go_back;
                                    shown.can_go_forward = info.can_go_forward;
                                }
                            }
                            // The page left meanwhile: its next event asks again.
                            Err(Error::Service(_)) => {}
                            Err(error) => return Err(error),
                        }
                    }
                }
                None => return Ok(()),
            }
        }
    };
    loop {
        let _ = read().await;
        page.send_replace(None);
        tokio::time::sleep(FOLLOW_RETRY).await;
    }
}

#[derive(Clone)]
enum Control {
    Take,
    /// Loads a page in the tab while the person has it.
    Navigate(Load),
    HandBack,
}

/// How long the person's first input waits for the tab.
const TAKE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);

enum Input {
    Watching,
    Taking(Pending),
    /// A take failed while a button or key was down: its drags and
    /// release are swallowed too.
    Draining(Held),
    Held,
}

/// Buttons (one bit per AppKit button number) and key codes swallowed
/// down and not yet released.
#[derive(Default)]
struct Held {
    buttons: u32,
    keys: Vec<u16>,
}

impl Held {
    fn is_empty(&self) -> bool {
        self.buttons == 0 && self.keys.is_empty()
    }

    fn merge(&mut self, other: Held) {
        self.buttons |= other.buttons;
        for key in other.keys {
            if !self.keys.contains(&key) {
                self.keys.push(key);
            }
        }
    }

    /// Records a swallowed press of `event`, or forgets a released one;
    /// true when `event` continues or releases one held here.
    fn track(&mut self, event: &NSEvent) -> bool {
        match press(event) {
            Some((bit, Phase::Down)) => {
                self.buttons |= bit;
                false
            }
            Some((bit, Phase::Drag)) => self.buttons & bit != 0,
            Some((bit, Phase::Up)) => {
                let held = self.buttons & bit != 0;
                self.buttons &= !bit;
                held
            }
            None => track_key(&mut self.keys, event),
        }
    }
}

enum Phase {
    Down,
    Drag,
    Up,
}

/// The button bit and phase of a mouse button event.
fn press(event: &NSEvent) -> Option<(u32, Phase)> {
    use NSEventType as T;
    let phase = match event.r#type() {
        T::LeftMouseDown | T::RightMouseDown | T::OtherMouseDown => Phase::Down,
        T::LeftMouseDragged | T::RightMouseDragged | T::OtherMouseDragged => Phase::Drag,
        T::LeftMouseUp | T::RightMouseUp | T::OtherMouseUp => Phase::Up,
        _ => return None,
    };
    let number = u32::try_from(event.buttonNumber()).unwrap_or(0).min(31);
    Some((1 << number, phase))
}

struct Pending {
    page: Retained<NSView>,
    events: Vec<Retained<NSEvent>>,
    /// The presses whose events wait in `events`.
    held: Held,
    /// Presses of an earlier failed take, swallowed and never replayed.
    drain: Held,
    clicked: bool,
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
            // One load at a time. Each starts only in
            // the hold it was asked for: after a hand back the tab may be
            // an agent's. One that has started finishes.
            let turn = Rc::new(tokio::sync::Mutex::new(()));
            let mut hold = Rc::new(());
            // Dropping the show aborts a pending RPC and closes its connection.
            let mut rpc = JoinSet::new();
            while let Some(command) = received.recv().await {
                let tab = target.clone();
                if let Control::Navigate(load) = command {
                    if lease.is_some() {
                        let (host, turn) = (host.clone(), turn.clone());
                        let asked = Rc::downgrade(&hold);
                        // Not waited for here, so a hand back never waits
                        // for the page.
                        cx.spawn(async move |_| {
                            let _turn = turn.lock().await;
                            if asked.strong_count() > 0 {
                                let _ = host.host.navigate_view(&tab, view_navigation(load)).await;
                            }
                        })
                        .detach();
                    }
                    continue;
                }
                if let Control::HandBack = command {
                    hold = Rc::new(());
                }
                let connection = lease.take();
                let (socket, token) = (host.socket.clone(), host.token.clone());
                let asked = command.clone();
                rpc.spawn_on(
                    async move {
                        match asked {
                            // An agent's call running in the tab finishes
                            // first; the person's input waits at most this long.
                            Control::Take => tokio::time::timeout(TAKE_TIMEOUT, async {
                                let mut client = Client::connect(socket, &token).await?;
                                client.browser().take_over(&tab).await?;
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
                                    client.browser().hand_back(&tab).await?;
                                }
                                Ok(None)
                            }
                            Control::Navigate(_) => unreachable!("handled above"),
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
                                        held, mut drain, ..
                                    }) => {
                                        drain.merge(held);
                                        if drain.is_empty() {
                                            Input::Watching
                                        } else {
                                            Input::Draining(drain)
                                        }
                                    }
                                    _ => Input::Watching,
                                };
                                state.replace(next);
                                drive_failed(&error)
                            }
                            Control::HandBack => format!("Could not hand back the tab: {error}"),
                            Control::Navigate(_) => unreachable!("handled above"),
                        };
                        let _ = shell.update(cx, |shell, cx| {
                            shell.error = Some(message);
                            cx.notify();
                        });
                    }
                }
            }
        });
        let (page, mut pages) = watch::channel(None);
        let (runtime, reading) = (
            backstage.runtime.clone(),
            follow(
                backstage.socket.clone(),
                backstage.token.clone(),
                tab.clone(),
                page,
            ),
        );
        let follow = cx.spawn(async move |shell, cx| {
            // Dropping the show ends the reading with its connections.
            let mut reader = JoinSet::new();
            reader.spawn_on(reading, &runtime);
            while pages.changed().await.is_ok() {
                let page = pages.borrow_and_update().clone();
                let _ = shell.update(cx, |shell, cx| {
                    if let Some(showing) = &mut shell.showing {
                        showing.page = page;
                        cx.notify();
                    }
                });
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
            page: None,
            _follow: follow,
            files: None,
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

    /// Moves the tab, shown in `page`, taking it from the agents first.
    pub(super) fn navigate(&self, page: Retained<NSView>, load: Load) {
        let mut input = self.input.borrow_mut();
        if matches!(*input, Input::Watching | Input::Draining(_)) {
            let drain = match std::mem::replace(&mut *input, Input::Watching) {
                Input::Draining(drain) => drain,
                _ => Held::default(),
            };
            // The person's input from here on waits for the tab.
            *input = Input::Taking(Pending {
                page,
                events: Vec::new(),
                held: Held::default(),
                drain,
                clicked: false,
            });
            let _ = self.commands.send(Control::Take);
        }
        let _ = self.commands.send(Control::Navigate(load));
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
            | NSEventMask::OtherMouseDown
            | NSEventMask::OtherMouseUp
            | NSEventMask::OtherMouseDragged
            | NSEventMask::ScrollWheel
            | NSEventMask::KeyDown
            | NSEventMask::KeyUp
            | NSEventMask::FlagsChanged;
        self.monitor = InputMonitor::new(mask, move |event| {
            if Direction::of(event).is_some() {
                return false;
            }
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
                // A shortcut such as ⌘L may move the focus off the page:
                // only keys the page still has focus for wait for it.
                if let Input::Taking(pending) = &mut *input {
                    pending.clicked = false;
                }
                return false;
            }
            // The rest of a failed take's presses never reach the page,
            // also while another take waits.
            let releases = matches!(press(event), Some((_, Phase::Drag | Phase::Up)))
                || kind == NSEventType::KeyUp;
            if releases {
                let drain = match &mut *input {
                    Input::Draining(drain) => Some(drain),
                    Input::Taking(pending) => Some(&mut pending.drain),
                    _ => None,
                };
                if let Some(drain) = drain
                    && drain.track(event)
                {
                    if matches!(&*input, Input::Draining(drain) if drain.is_empty()) {
                        *input = Input::Watching;
                    }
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
                Input::Watching | Input::Draining(_) => {
                    let pressed = matches!(press(event), Some((_, Phase::Down)));
                    let takes = if pressed {
                        inside()
                    } else {
                        kind == NSEventType::KeyDown && focused(&window, &page)
                    };
                    if !takes || commands.send(Control::Take).is_err() {
                        return false;
                    }
                    let drain = match std::mem::replace(&mut *input, Input::Watching) {
                        Input::Draining(drain) => drain,
                        _ => Held::default(),
                    };
                    let mut held = Held::default();
                    held.track(event);
                    *input = Input::Taking(Pending {
                        page,
                        events: vec![event.retain()],
                        held,
                        drain,
                        clicked: pressed,
                    });
                    true
                }
                Input::Taking(pending) => {
                    let belongs = match press(event) {
                        Some((bit, Phase::Down)) => {
                            let inside = inside();
                            pending.clicked = inside;
                            if !inside {
                                pending.held.buttons &= !bit;
                            }
                            inside
                        }
                        Some((bit, _)) => pending.held.buttons & bit != 0,
                        None => pending.clicked || focused(&window, &page),
                    };
                    if belongs {
                        pending.held.track(event);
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

    /// The view shown tabs are in.
    pub(super) fn view(&self) -> Option<Retained<NSView>> {
        self.parent.clone()
    }

    /// The shown tab's page.
    pub(super) fn page(&self) -> Option<Retained<NSView>> {
        self.mounted.as_ref()?;
        self.parent.as_ref()?.subviews().firstObject()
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
