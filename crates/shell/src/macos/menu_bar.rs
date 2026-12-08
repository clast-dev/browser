//! The app around the shell's windows: the menu-bar item, background mode
//! and requests from later launches.
//!
//! Without a window the app is an accessory: no Dock icon, never active.
//! Opening a window makes it a regular app; closing the last one returns it
//! to the menu bar instead of quitting.

use std::rc::Rc;

use clast_browser_sdk::{Endpoint, Error, SessionInfo};
use gpui::{ActivationPolicy, App, QuitMode};
use gpui_component::Root;
use objc2::rc::Retained;
use objc2::runtime::{AnyObject, NSObject, NSObjectProtocol, ProtocolObject, Sel};
use objc2::{DefinedClass, MainThreadMarker, MainThreadOnly, define_class, msg_send, sel};
use objc2_app_kit::{
    NSImage, NSMenu, NSMenuDelegate, NSMenuItem, NSStatusBar, NSStatusItem,
    NSVariableStatusItemLength,
};
use objc2_foundation::NSString;
use tokio::runtime::Handle;
use tokio::signal::unix::{SignalKind, signal};
use tokio::sync::mpsc;

use super::notify::{Notifier, NotifyEvent};
use super::{Shell, open_shell, page_slot::chrome_view};
use crate::alerts::{self, Alert, Alerts, Permission, Step};
use crate::instance::Request;
use crate::sessions::POLL_EVERY;
use crate::status::menu_lines;

enum Event {
    /// A later launch's request.
    Launch(Request),
    /// Open Browser in the menu.
    Open,
    /// Settings… in the menu.
    Settings,
    Quit,
    /// The menu is opening, or it is time to look for requests for the
    /// person: read the sessions again.
    Poll,
    Sessions(Option<Vec<SessionInfo>>),
    Alert(Alert),
    Notify(NotifyEvent),
}

struct Ivars {
    events: mpsc::UnboundedSender<Event>,
}

define_class!(
    // SAFETY: NSObject permits subclassing. AppKit sends menu actions and
    // delegate calls on the main thread, where the target stays.
    #[unsafe(super(NSObject))]
    #[name = "ClastBrowserMenuBarTarget"]
    #[thread_kind = MainThreadOnly]
    #[ivars = Ivars]
    struct Target;

    unsafe impl NSObjectProtocol for Target {}

    unsafe impl NSMenuDelegate for Target {
        #[unsafe(method(menuWillOpen:))]
        fn menu_will_open(&self, _menu: &NSMenu) {
            let _ = self.ivars().events.send(Event::Poll);
        }
    }

    impl Target {
        #[unsafe(method(openBrowser:))]
        fn open_browser(&self, _sender: Option<&AnyObject>) {
            let _ = self.ivars().events.send(Event::Open);
        }

        #[unsafe(method(openSettings:))]
        fn open_settings(&self, _sender: Option<&AnyObject>) {
            let _ = self.ivars().events.send(Event::Settings);
        }

        #[unsafe(method(quit:))]
        fn quit(&self, _sender: Option<&AnyObject>) {
            let _ = self.ivars().events.send(Event::Quit);
        }
    }
);

impl Target {
    fn new(mtm: MainThreadMarker, events: mpsc::UnboundedSender<Event>) -> Retained<Self> {
        let this = Self::alloc(mtm).set_ivars(Ivars { events });
        // SAFETY: NSObject's designated initializer.
        unsafe { msg_send![super(this), init] }
    }
}

/// The status item and what it needs alive: AppKit holds menu targets and
/// delegates weakly.
struct MenuBar {
    _item: Retained<NSStatusItem>,
    menu: Retained<NSMenu>,
    target: Retained<Target>,
}

impl MenuBar {
    fn install(mtm: MainThreadMarker, events: mpsc::UnboundedSender<Event>) -> Self {
        let target = Target::new(mtm, events);
        let item = NSStatusBar::systemStatusBar().statusItemWithLength(NSVariableStatusItemLength);
        if let Some(button) = item.button(mtm) {
            let name = NSString::from_str("Clast Browser");
            let image = NSImage::imageWithSystemSymbolName_accessibilityDescription(
                &NSString::from_str("globe"),
                Some(&name),
            );
            match image {
                Some(image) => {
                    image.setTemplate(true);
                    button.setImage(Some(&image));
                }
                None => button.setTitle(&name),
            }
            button.setToolTip(Some(&name));
        }
        let menu = NSMenu::new(mtm);
        menu.setAutoenablesItems(false);
        menu.setDelegate(Some(ProtocolObject::from_ref(&*target)));
        item.setMenu(Some(&menu));
        let bar = Self {
            _item: item,
            menu,
            target,
        };
        bar.fill(mtm, &menu_lines(Some(&[])));
        bar
    }

    /// Replaces the menu's items: `lines` as plain text, then the actions.
    fn fill(&self, mtm: MainThreadMarker, lines: &[String]) {
        self.menu.removeAllItems();
        for line in lines {
            let item = self.item(mtm, line, None);
            item.setEnabled(false);
            self.menu.addItem(&item);
        }
        self.menu.addItem(&NSMenuItem::separatorItem(mtm));
        self.menu
            .addItem(&self.item(mtm, "Open Browser", Some(sel!(openBrowser:))));
        self.menu
            .addItem(&self.item(mtm, "Settings…", Some(sel!(openSettings:))));
        self.menu
            .addItem(&self.item(mtm, "Quit Clast Browser", Some(sel!(quit:))));
    }

    fn item(
        &self,
        mtm: MainThreadMarker,
        title: &str,
        action: Option<Sel>,
    ) -> Retained<NSMenuItem> {
        // SAFETY: the selectors are the target's own methods.
        unsafe {
            let item = NSMenuItem::initWithTitle_action_keyEquivalent(
                NSMenuItem::alloc(mtm),
                &NSString::from_str(title),
                action,
                &NSString::new(),
            );
            if action.is_some() {
                item.setTarget(Some(&self.target));
            }
            item
        }
    }
}

/// Where the app finds the service, read again for each window it opens.
pub type EndpointSource = Rc<dyn Fn() -> Result<Endpoint, Error>>;

/// Runs the shell app until it quits: handles `first`, then each request
/// `launches` delivers and the menu-bar item's actions. The app keeps
/// running when its last window closes.
pub fn run_app(
    cx: &mut App,
    runtime: &Handle,
    endpoint: EndpointSource,
    first: Request,
    launches: Option<mpsc::UnboundedReceiver<Request>>,
) {
    let mtm = MainThreadMarker::new().expect("the shell app runs on the main thread");
    cx.set_quit_mode(QuitMode::Explicit);
    let (events, mut received) = mpsc::unbounded_channel();
    let bar = MenuBar::install(mtm, events.clone());
    if let Some(mut launches) = launches {
        let events = events.clone();
        runtime.spawn(async move {
            while let Some(request) = launches.recv().await {
                if events.send(Event::Launch(request)).is_err() {
                    break;
                }
            }
        });
    }
    cx.on_window_closed(|cx, _| {
        if cx.windows().is_empty() {
            cx.set_activation_policy(ActivationPolicy::Accessory);
            cx.global_mut::<Banners>()
                .0
                .retain(|alert| alert.request.is_some());
        }
    })
    .detach();
    // The service this app started outlives it, and macOS then keeps the
    // Dock icon of an app that was regular when it ended, until it is clicked.
    cx.on_app_quit(|cx| {
        cx.set_activation_policy(ActivationPolicy::Accessory);
        async {}
    })
    .detach();
    // A plain `kill` quits the same way instead of ending the app at once.
    {
        let events = events.clone();
        let _entered = runtime.enter();
        match signal(SignalKind::terminate()) {
            Ok(mut term) => {
                runtime.spawn(async move {
                    term.recv().await;
                    let _ = events.send(Event::Quit);
                });
            }
            Err(error) => eprintln!("could not handle SIGTERM: {error}"),
        }
    }
    cx.set_global(Shared {
        runtime: runtime.clone(),
        endpoint: endpoint.clone(),
        events: events.clone(),
    });
    cx.set_global(Banners::default());
    let (notify_events, mut notified) = mpsc::unbounded_channel();
    let notifier = Notifier::new(notify_events);
    let mut alerts = Alerts::new(match &notifier {
        Ok(_) => Permission::Unasked,
        Err(why) => {
            eprintln!("notifications are off, showing banners instead: {why}");
            Permission::Unavailable(why.clone())
        }
    });
    // Requests for the person are looked for with or without a window.
    {
        let events = events.clone();
        runtime.spawn(async move {
            let mut ticks = tokio::time::interval(POLL_EVERY);
            // After sleep, one poll rather than a burst of them.
            ticks.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            loop {
                tokio::select! {
                    _ = ticks.tick() => {
                        if events.send(Event::Poll).is_err() {
                            break;
                        }
                    }
                    Some(event) = notified.recv() => {
                        if events.send(Event::Notify(event)).is_err() {
                            break;
                        }
                    }
                }
            }
        });
    }
    handle(cx, first);
    // The profile host role lasts as long as the app runs, windows or not.
    super::profile::keep(runtime, endpoint());
    // One read at a time, so an older list never answers after a newer
    // one and brings back a request that ended.
    let mut polling = false;

    let runtime = runtime.clone();
    cx.spawn(async move |cx| {
        while let Some(event) = received.recv().await {
            match event {
                Event::Launch(request) => cx.update(|cx| handle(cx, request)),
                Event::Open => cx.update(open_browser),
                Event::Settings => cx.update(|cx| {
                    open_settings(cx, true);
                }),
                Event::Quit => cx.update(|cx| cx.quit()),
                Event::Poll if polling => {}
                Event::Poll => {
                    super::profile::keep(&runtime, endpoint());
                    polling = true;
                    let events = events.clone();
                    let endpoint = endpoint();
                    runtime.spawn(async move {
                        // A service that hangs ends the read, so polling resumes.
                        let sessions = match endpoint {
                            Ok(endpoint) => {
                                tokio::time::timeout(POLL_EVERY, endpoint.list_sessions())
                                    .await
                                    .ok()
                                    .and_then(Result::ok)
                            }
                            Err(_) => None,
                        };
                        let _ = events.send(Event::Sessions(sessions));
                    });
                }
                Event::Sessions(sessions) => {
                    polling = false;
                    bar.fill(mtm, &menu_lines(sessions.as_deref()));
                    // A service that did not answer ends nothing.
                    if let Some(sessions) = sessions {
                        let steps = alerts.update(&sessions);
                        cx.update(|cx| apply(cx, steps, notifier.as_ref().ok()));
                    }
                }
                Event::Notify(NotifyEvent::Permission(permission)) => {
                    if let Permission::Unavailable(why) = &permission {
                        eprintln!("notifications are off, showing banners instead: {why}");
                    }
                    let steps = alerts.set_permission(permission);
                    cx.update(|cx| apply(cx, steps, notifier.as_ref().ok()));
                }
                Event::Alert(alert) => {
                    let steps = alerts.deliver(alert);
                    cx.update(|cx| apply(cx, steps, notifier.as_ref().ok()));
                }
                Event::Notify(NotifyEvent::Clicked(id)) => {
                    if let Some((session, target)) = alerts::notification_target(&id) {
                        cx.update(|cx| open_request(cx, session.to_owned(), target));
                    }
                }
            }
        }
    })
    .detach();
}

/// Alerts shown in the window when notifications are unavailable.
#[derive(Default)]
pub(super) struct Banners(pub(super) Vec<Alert>);

impl gpui::Global for Banners {}

fn apply(cx: &mut App, steps: Vec<Step>, notifier: Option<&Notifier>) {
    let mut banners_changed = false;
    for step in steps {
        match step {
            Step::Ask => {
                if let Some(notifier) = notifier {
                    notifier.ask();
                }
            }
            Step::Notify(alert) => {
                if let Some(notifier) = notifier {
                    notifier.post(&alert);
                }
            }
            Step::Banner(alert) => {
                if alert.request.is_none() && cx.windows().is_empty() {
                    continue;
                }
                let banners = &mut cx.global_mut::<Banners>().0;
                if alert.request.is_none() {
                    // A one-off tab alert stays until Show or the next one
                    // in this workspace.
                    banners.retain(|old| old.request.is_some() || old.session != alert.session);
                }
                banners.push(alert);
                banners_changed = true;
            }
            Step::Withdraw(id) => {
                // Withdrawing an id the center never had does nothing.
                if let Some(notifier) = notifier {
                    notifier.withdraw(&id);
                }
                let banners = &mut cx.global_mut::<Banners>().0;
                let before = banners.len();
                banners.retain(|alert| alert.id() != id);
                banners_changed |= banners.len() != before;
            }
        }
    }
    if banners_changed {
        cx.refresh_windows();
    }
}

/// The person clicked a notification: bring a window forward, which the
/// click allows, and show what the request is about.
fn open_request(cx: &mut App, session: String, target: alerts::Target) {
    handle(cx, Request::Open { activate: true });
    let Some(window) = cx
        .windows()
        .into_iter()
        .next()
        .and_then(|window| window.downcast::<Root>())
    else {
        return;
    };
    let _ = window.update(cx, |root, _, cx| {
        if let Ok(shell) = root.view().clone().downcast::<Shell>() {
            shell.update(cx, |shell, cx| shell.reveal_request(session, target, cx));
        }
    });
}

/// What opening a window needs, kept for the app's lifetime.
struct Shared {
    runtime: Handle,
    endpoint: EndpointSource,
    events: mpsc::UnboundedSender<Event>,
}

impl gpui::Global for Shared {}

pub(super) fn post_alert(cx: &App, alert: Alert) {
    if let Some(shared) = cx.try_global::<Shared>() {
        let _ = shared.events.send(Event::Alert(alert));
    }
}

/// Shows a browser window and brings the app forward, as Open Browser does.
/// For the app's reopen event: opening the running app again.
pub fn open_browser(cx: &mut App) {
    handle(cx, Request::Open { activate: true });
}

/// Shows a browser window on its settings view, opening one when none is
/// open; `activate` brings the app forward, as Settings… in the menu does.
/// Returns whether a window shows the settings view.
pub fn open_settings(cx: &mut App, activate: bool) -> bool {
    handle(cx, Request::Open { activate });
    let Some(window) = cx
        .windows()
        .into_iter()
        .next()
        .and_then(|window| window.downcast::<Root>())
    else {
        return false;
    };
    window
        .update(cx, |root, window, cx| {
            root.view()
                .clone()
                .downcast::<Shell>()
                .is_ok_and(|shell| shell.update(cx, |shell, cx| shell.show_settings(window, cx)))
        })
        .unwrap_or(false)
}

fn handle(cx: &mut App, request: Request) {
    let Some(Shared {
        runtime, endpoint, ..
    }) = cx.try_global::<Shared>()
    else {
        return;
    };
    let (runtime, endpoint) = (runtime.clone(), endpoint.clone());
    let activate = match request {
        Request::Open { activate } => activate,
        Request::Background => return,
        Request::Host { token, store } => {
            return super::engine_host::host(cx, &runtime, endpoint(), &token, store.as_deref());
        }
        Request::Forget { store } => return super::engine_host::forget(cx, &runtime, &store),
    };
    cx.set_activation_policy(ActivationPolicy::Regular);
    match cx.windows().into_iter().next() {
        Some(window) if activate => {
            let _ = window.update(cx, |_, window, _| {
                if let Some(native) = chrome_view(window).and_then(|view| view.window())
                    && native.isMiniaturized()
                {
                    native.deminiaturize(None);
                }
                window.activate_window();
            });
        }
        Some(_) => {}
        None => {
            open_shell(cx, &runtime, endpoint(), activate);
        }
    }
    if activate {
        cx.activate(true);
    }
}
