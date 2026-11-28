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
use tokio::sync::mpsc;

use super::{Shell, open_shell};
use crate::instance::Request;
use crate::status::menu_lines;

enum Event {
    /// A later launch's request.
    Launch(Request),
    /// Open Browser in the menu.
    Open,
    /// Settings… in the menu.
    Settings,
    Quit,
    /// The menu is opening; read the sessions again.
    MenuOpening,
    Sessions(Option<Vec<SessionInfo>>),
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
            let _ = self.ivars().events.send(Event::MenuOpening);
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
        }
    })
    .detach();
    cx.set_global(Shared {
        runtime: runtime.clone(),
        endpoint: endpoint.clone(),
    });
    handle(cx, first);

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
                Event::MenuOpening => {
                    let events = events.clone();
                    let endpoint = endpoint();
                    runtime.spawn(async move {
                        let sessions = match endpoint {
                            Ok(endpoint) => endpoint.list_sessions().await.ok(),
                            Err(_) => None,
                        };
                        let _ = events.send(Event::Sessions(sessions));
                    });
                }
                Event::Sessions(sessions) => bar.fill(mtm, &menu_lines(sessions.as_deref())),
            }
        }
    })
    .detach();
}

/// What opening a window needs, kept for the app's lifetime.
struct Shared {
    runtime: Handle,
    endpoint: EndpointSource,
}

impl gpui::Global for Shared {}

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
    let Some(Shared { runtime, endpoint }) = cx.try_global::<Shared>() else {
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
            let _ = window.update(cx, |_, window, _| window.activate_window());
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
