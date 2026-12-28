//! The app around the shell's windows: the menu-bar item, background mode
//! and requests from later launches.
//!
//! Without a window the app is an accessory: no Dock icon, never active.
//! Opening a window makes it a regular app; closing the last one returns it
//! to the menu bar instead of quitting.

use std::rc::Rc;

use clast_browser_sdk::{Endpoint, Error, SessionInfo};
use gpui::{ActivationPolicy, App, Context, QuitMode, Subscription};
use gpui_component::Root;
use objc2::rc::Retained;
use objc2::runtime::{AnyObject, NSObject, NSObjectProtocol, ProtocolObject, Sel};
use objc2::{DefinedClass, MainThreadMarker, MainThreadOnly, define_class, msg_send, sel};
use objc2_app_kit::{
    NSCellImagePosition, NSImage, NSMenu, NSMenuDelegate, NSMenuItem, NSStatusBar, NSStatusItem,
    NSVariableStatusItemLength,
};
use objc2_foundation::NSString;
use tokio::runtime::Handle;
use tokio::signal::unix::{SignalKind, signal};
use tokio::sync::mpsc;

use super::notify::{Notifier, NotifyEvent};
use super::{
    Shell, open_shell, open_shell_hidden, page_slot::chrome_view, show_inactive, window_visibility,
};
use crate::alerts::{
    self, About, AgentOpen, Alert, Alerts, Permission, SigninPrompt, Step, WindowVisibility,
};
use crate::instance::Request;
use crate::sessions::POLL_EVERY;
use crate::status::{menu_lines, server_lines};
use crate::ui::servers::{app_servers, try_failed_servers};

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
    /// The join requests that wait for an answer outside the window.
    Joins(Vec<Alert>),
    /// The sign-in requests that wait for the person's approval.
    Signins(Vec<Alert>),
    /// Allow or Deny in the menu, for the join with this [`Alert::id`].
    AnswerJoin {
        id: String,
        allow: bool,
    },
    Notify(NotifyEvent),
    /// What the servers in the list say, each time one of them answered.
    Servers(alerts::Servers),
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

        #[unsafe(method(allowJoin:))]
        fn allow_join(&self, sender: Option<&NSMenuItem>) {
            self.answer_join(sender, true);
        }

        #[unsafe(method(denyJoin:))]
        fn deny_join(&self, sender: Option<&NSMenuItem>) {
            self.answer_join(sender, false);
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

    fn answer_join(&self, sender: Option<&NSMenuItem>, allow: bool) {
        let id = sender
            .and_then(|item| item.representedObject())
            .and_then(|id| id.downcast::<NSString>().ok());
        if let Some(id) = id {
            let id = id.to_string();
            let _ = self.ivars().events.send(Event::AnswerJoin { id, allow });
        }
    }
}

/// The status item and what it needs alive: AppKit holds menu targets and
/// delegates weakly.
struct MenuBar {
    item: Retained<NSStatusItem>,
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
        let bar = Self { item, menu, target };
        bar.fill(mtm, &menu_lines(Some(&[])), &[]);
        bar
    }

    /// Replaces the menu's items: each of `joins` with Allow and Deny,
    /// `lines` as plain text, then the actions. The number of joins stands
    /// beside the icon while they wait: without notifications, only that
    /// tells the person.
    fn fill(&self, mtm: MainThreadMarker, lines: &[String], joins: &[Alert]) {
        if let Some(button) = self.item.button(mtm) {
            let waiting = match joins.len() {
                0 => String::new(),
                n => n.to_string(),
            };
            button.setTitle(&NSString::from_str(&waiting));
            button.setImagePosition(NSCellImagePosition::ImageLeft);
        }
        self.menu.removeAllItems();
        for join in joins {
            let title = match &join.about {
                About::Join {
                    project: Some(project),
                    ..
                } => format!("{} ({project})", join.text),
                _ => join.text.clone(),
            };
            let line = self.item(mtm, &title, None);
            line.setEnabled(false);
            self.menu.addItem(&line);
            for (label, action) in [("Allow", sel!(allowJoin:)), ("Deny", sel!(denyJoin:))] {
                let answer = self.item(mtm, label, Some(action));
                answer.setIndentationLevel(1);
                // SAFETY: the target reads it back as the string it is.
                unsafe { answer.setRepresentedObject(Some(&NSString::from_str(&join.id()))) };
                self.menu.addItem(&answer);
            }
            self.menu.addItem(&NSMenuItem::separatorItem(mtm));
        }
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
                .retain(|alert| !alert.one_off());
            // Its workspace went with it, and the joins that waited there.
            set_joins(cx, Vec::new());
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
    cx.set_global(StatusMenu(bar.menu.clone()));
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
    // Sign-in requests need a window's prompt, open or not.
    {
        let events = events.clone();
        let mut waiting = super::site_signin::requests();
        runtime.spawn(async move {
            loop {
                let alerts = waiting
                    .borrow_and_update()
                    .iter()
                    .map(signin_alert)
                    .collect();
                if events.send(Event::Signins(alerts)).is_err() || waiting.changed().await.is_err()
                {
                    break;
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
    let mut lines = menu_lines(Some(&[]));
    let mut there = Vec::new();
    // The servers of the list are asked with or without a window.
    let mut servers = watch_servers(cx, None);
    let mut joins: Vec<Alert> = Vec::new();
    let mut signins: Vec<Alert> = Vec::new();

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
                    servers = cx.update(|cx| watch_servers(cx, servers.take()));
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
                    lines = menu_lines(sessions.as_deref());
                    bar.fill(mtm, &[&lines[..], &there].concat(), &joins);
                    // A service that did not answer ends nothing.
                    if let Some(sessions) = sessions {
                        let steps = alerts.update(&sessions);
                        cx.update(|cx| apply(cx, steps, notifier.as_ref().ok()));
                    }
                }
                Event::Servers(heard) => {
                    let new = server_lines(&heard);
                    if new != there {
                        there = new;
                        bar.fill(mtm, &[&lines[..], &there].concat(), &joins);
                    }
                    let steps = alerts.update_servers(&heard);
                    cx.update(|cx| apply(cx, steps, notifier.as_ref().ok()));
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
                Event::Joins(waiting) => {
                    let ended = joins.iter().filter(|join| !waiting.contains(join));
                    let mut steps: Vec<_> = ended.map(|join| alerts.withdraw(join.id())).collect();
                    for join in waiting.iter().filter(|join| !joins.contains(join)) {
                        steps.extend(alerts.deliver(join.clone()));
                    }
                    joins = waiting;
                    bar.fill(mtm, &[&lines[..], &there].concat(), &joins);
                    cx.update(|cx| apply(cx, steps, notifier.as_ref().ok()));
                }
                Event::Signins(waiting) => {
                    let ended = signins.iter().filter(|alert| !waiting.contains(alert));
                    let mut steps: Vec<_> =
                        ended.map(|alert| alerts.withdraw(alert.id())).collect();
                    let state_dir = endpoint().ok().and_then(|e| e.state_dir);
                    let setting = AgentOpen::read(state_dir.as_deref());
                    for alert in waiting.iter().filter(|alert| !signins.contains(alert)) {
                        let prompt = alerts::signin_prompt(setting, cx.update(window_state));
                        if prompt != SigninPrompt::Nothing {
                            steps.extend(alerts.deliver(alert.clone()));
                        }
                        if prompt == SigninPrompt::ShowAndNotify {
                            cx.update(show_for_signin);
                        }
                    }
                    signins = waiting;
                    cx.update(|cx| apply(cx, steps, notifier.as_ref().ok()));
                }
                Event::AnswerJoin { id, allow }
                | Event::Notify(NotifyEvent::Answered { id, allow }) => {
                    if let Some((session, alerts::Target::Join { id, own_space })) =
                        alerts::notification_target(&id)
                    {
                        cx.update(|cx| {
                            with_shell(cx, |shell, cx| {
                                shell.answer_join_outside(session, (id, own_space), allow, cx);
                            });
                        });
                    }
                }
                Event::Notify(NotifyEvent::Clicked(id)) => {
                    cx.update(|cx| open_alert(cx, &id));
                }
            }
        }
    })
    .detach();
}

/// Reports what the app's servers say, unless `watched` already does. The
/// list is known once this computer's service is.
fn watch_servers(cx: &mut App, watched: Option<Subscription>) -> Option<Subscription> {
    if watched.is_some() {
        return watched;
    }
    let Shared {
        runtime,
        endpoint,
        events,
    } = cx.global::<Shared>();
    let (runtime, events) = (runtime.clone(), events.clone());
    let dir = endpoint().ok()?.state_dir;
    let servers = app_servers(dir, runtime, cx);
    let report = move |heard| events.send(Event::Servers(heard)).ok();
    report(servers.read(cx).heard());
    Some(cx.observe(&servers, move |servers, cx| {
        report(servers.read(cx).heard());
    }))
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
            // The menu and the window's own prompt show a join.
            Step::Banner(Alert {
                about: About::Join { .. },
                ..
            }) => {}
            // Only the window's prompt shows a sign-in: without a
            // notification, put it on screen, or the request times out.
            Step::Banner(Alert {
                about: About::Signin(_),
                ..
            }) => show_for_signin(cx),
            Step::Banner(alert) => {
                if alert.one_off() && cx.windows().is_empty() {
                    continue;
                }
                let banners = &mut cx.global_mut::<Banners>().0;
                if alert.one_off() {
                    // A one-off tab alert stays until Show or the next one
                    // in this workspace.
                    banners.retain(|old| !old.one_off() || old.session != alert.session);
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
fn open_alert(cx: &mut App, id: &str) {
    handle(cx, Request::Open { activate: true });
    // The window that just came forward shows the join or sign-in prompt.
    if let Some((_, alerts::Target::Join { .. } | alerts::Target::Signin)) =
        alerts::notification_target(id)
    {
        return;
    }
    with_shell(cx, |shell, cx| shell.reveal_alert(id, cx));
}

/// The alert asking the person to approve `request`.
fn signin_alert(request: &crate::ui::pairing::SigninRequest) -> Alert {
    let who = match (&request.fill, &request.project) {
        (Some(fill), _) => fill.name.clone(),
        (None, Some(project)) => format!("An agent ({project})"),
        (None, None) => "An agent".to_owned(),
    };
    let what = if request.fill.is_some() {
        "fill a saved login"
    } else {
        "sign in"
    };
    let text = format!("{who} needs your approval to {what} on {}", request.site);
    Alert::signin(request.workspace.clone(), request.request, text)
}

/// Puts a window with the sign-in prompt on screen without activating the
/// app: an existing one even when minimized or hidden, which the inactive
/// [`Request::Open`] leaves alone.
fn show_for_signin(cx: &mut App) {
    let Some(window) = cx.windows().into_iter().next() else {
        return handle(cx, Request::Open { activate: false });
    };
    cx.set_activation_policy(ActivationPolicy::Regular);
    let _ = window.update(cx, |_, window, _| {
        if let Some(native) = chrome_view(window).and_then(|view| view.window()) {
            show_inactive(&native);
        }
    });
}

/// How the window shows, or none when no window is open.
fn window_state(cx: &mut App) -> Option<WindowVisibility> {
    let window = cx.windows().into_iter().next()?;
    let state = window.update(cx, |_, window, _| {
        chrome_view(window)
            .and_then(|view| view.window())
            .as_deref()
            .map_or(WindowVisibility::Unavailable, window_visibility)
    });
    Some(state.unwrap_or(WindowVisibility::Unavailable))
}

/// Runs `act` on the open window's shell, if there is one.
fn with_shell(cx: &mut App, act: impl FnOnce(&mut Shell, &mut Context<Shell>)) {
    let window = cx.windows().into_iter().next();
    let Some(window) = window.and_then(|window| window.downcast::<Root>()) else {
        return;
    };
    let _ = window.update(cx, |root, _, cx| {
        if let Ok(shell) = root.view().clone().downcast::<Shell>() {
            shell.update(cx, act);
        }
    });
}

/// The menu-bar item's menu, for native checks.
#[doc(hidden)]
pub struct StatusMenu(pub Retained<NSMenu>);

impl gpui::Global for StatusMenu {}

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

/// The join requests that wait for an answer outside the window, all of
/// them: one left out has ended.
pub(super) fn set_joins(cx: &App, joins: Vec<Alert>) {
    if let Some(shared) = cx.try_global::<Shared>() {
        let _ = shared.events.send(Event::Joins(joins));
    }
}

/// Opens the window an agent asked for. Unless `view.agent_open` shows it,
/// the window stays off screen and the app in the menu bar, until the
/// person opens the browser.
fn open_for_agent(cx: &mut App) {
    let Some(shared) = cx.try_global::<Shared>() else {
        return;
    };
    if !cx.windows().is_empty() {
        return;
    }
    let (runtime, endpoint) = (shared.runtime.clone(), (shared.endpoint)());
    let state_dir = endpoint.as_ref().ok().and_then(|e| e.state_dir.as_deref());
    if AgentOpen::read(state_dir) == AgentOpen::ShowInactive {
        handle(cx, Request::Open { activate: false });
    } else {
        open_shell_hidden(cx, &runtime, endpoint);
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
        Request::OpenForAgent => return open_for_agent(cx),
        Request::Background => return,
        Request::Host { token, store } => {
            return super::engine_host::host(cx, &runtime, endpoint(), &token, store.as_deref());
        }
        Request::Forget { store, removal } => {
            return super::engine_host::forget(cx, &runtime, &store, removal);
        }
    };
    if activate {
        try_failed_servers(cx);
    }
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
        // A window opened for an agent may still be off screen.
        Some(window) => {
            let _ = window.update(cx, |_, window, _| {
                if let Some(native) = chrome_view(window).and_then(|view| view.window())
                    && !native.isVisible()
                    && !native.isMiniaturized()
                {
                    show_inactive(&native);
                }
            });
        }
        None => {
            open_shell(cx, &runtime, endpoint(), activate);
        }
    }
    if activate {
        cx.activate(true);
    }
}
