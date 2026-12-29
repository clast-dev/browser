//! The servers the person added, each with its agents' sessions, and the form
//! that adds one (#893).
//!
//! Session and tab ids are unique within one service only. Each server
//! therefore has a [`SessionsView`] of its own, and everything the views ask
//! for names the server it is for.

use std::path::PathBuf;
use std::rc::Rc;
use std::sync::Arc;

use clast_browser_sdk::{RemoteEndpoint, Tab};
use gpui::{
    AnyElement, App, ClickEvent, Context, Entity, EventEmitter, FocusHandle, KeyDownEvent, Pixels,
    ScrollHandle, SharedString, Subscription, Task, Window, div, prelude::*,
};
use gpui_component::{
    Icon, Sizable as _,
    button::{Button, ButtonVariants as _},
    input::{Input, InputEvent, InputState},
};
use gpui_kit_assets::IconName;
use tokio::runtime::Handle;
use tokio::sync::{Notify, mpsc, oneshot, watch};

use super::sessions::{
    GIVES_WAY, Hint, Layout, NamedTab, SECTION_HEIGHT, SessionsEvent, SessionsView, neighbor,
};
use super::{InView, reveal, theme};
use crate::alerts;
use crate::servers::{self, Answer, Asked, Device, Failure, Server};
use crate::sessions::{self, Change, SessionKey, canonical};

/// The servers of the app, which every window shows: one connection to each,
/// however many windows there are.
pub(crate) struct Servers {
    /// Where the list is kept.
    dir: Option<PathBuf>,
    tasks: Handle,
    entries: Vec<Entry>,
    /// Why the kept list, or a server in it, could not be read.
    unread: Option<String>,
    next: u64,
    /// [`Server::endpoint`], but for tests.
    connect: fn(&Server) -> Result<RemoteEndpoint, String>,
}

struct Entry {
    /// A server that was added again, or got another path, is a new one.
    id: u64,
    server: Server,
    endpoint: RemoteEndpoint,
    /// `None` until it answered.
    answer: Option<Answer>,
    again: Arc<Notify>,
    /// Its sessions' changes, from every window in the order they were made.
    /// Those asked for before the server left the list still reach it.
    changes: mpsc::UnboundedSender<Asked>,
    _answers: Task<()>,
}

impl Entry {
    fn tab(&self, session: SessionKey, tab: Tab, banner: &str) -> ServerTab {
        let (name, endpoint) = (self.server.name.clone(), self.endpoint.clone());
        ServerTab {
            server: ServerId(self.id),
            banner: format!("{banner} on {name}"),
            name,
            endpoint: endpoint.for_session(&session.id, session.created_ms),
            session,
            tab,
        }
    }
}

/// The height of a server's name on a page.
const PAGE_HEADER: f32 = 36.;

struct AppServers(Entity<Servers>);

impl gpui::Global for AppServers {}

/// The app's servers, those kept in `dir` when the first window asks. They
/// are connected to on `tasks`.
pub(crate) fn app_servers(dir: Option<PathBuf>, tasks: Handle, cx: &mut App) -> Entity<Servers> {
    if let Some(servers) = cx.try_global::<AppServers>() {
        return servers.0.clone();
    }
    let servers = cx.new(|cx| Servers::new(dir, tasks, Server::endpoint, cx));
    cx.set_global(AppServers(servers.clone()));
    servers
}

/// Takes these for the app's, for the windows' tests.
#[cfg(test)]
pub(crate) fn set_app_servers(servers: Entity<Servers>, cx: &mut App) {
    cx.set_global(AppServers(servers));
}

impl Servers {
    /// Has the server at `place` answer this, for the windows' tests.
    #[cfg(test)]
    pub(crate) fn answer(&mut self, place: usize, answer: Answer, cx: &mut Context<Self>) {
        self.entries[place].answer = Some(answer);
        cx.notify();
    }

    /// Which of them were to be asked at once since the last call.
    #[cfg(test)]
    pub(crate) fn asked_at_once(&self) -> Vec<bool> {
        let mut waker = std::task::Context::from_waker(std::task::Waker::noop());
        let asked = |entry: &Entry| {
            let asked = std::pin::pin!(entry.again.notified());
            asked.poll(&mut waker).is_ready()
        };
        self.entries.iter().map(asked).collect()
    }

    #[cfg(test)]
    pub(crate) fn id_of(&self, name: &str) -> Option<ServerId> {
        let entry = self.entries.iter().find(|e| e.server.name == name)?;
        Some(ServerId(entry.id))
    }

    #[cfg(test)]
    pub(crate) fn answers(&self) -> String {
        let answers = self.entries.iter().map(|e| (&e.server.name, &e.answer));
        format!("{:?}", answers.collect::<Vec<_>>())
    }

    #[cfg(test)]
    pub(crate) fn ask_again(&mut self, server: ServerId, cx: &mut Context<Self>) {
        self.try_again(server.0, cx);
    }

    #[cfg(test)]
    pub(crate) fn take_off(&mut self, server: ServerId, cx: &mut Context<Self>) {
        self.remove(server.0, cx).unwrap();
    }

    /// Whether the server is still in the list.
    pub(crate) fn has(&self, server: ServerId) -> bool {
        self.entry(server.0).is_some()
    }

    /// What each server says now, for the alerts.
    pub(crate) fn heard(&self) -> alerts::Servers {
        let heard = |entry: &Entry| {
            let sessions = match &entry.answer {
                Some(Answer::Sessions { list, .. }) => Some(list.clone()),
                _ => None,
            };
            (entry.server.name.clone(), sessions)
        };
        self.entries.iter().map(heard).collect()
    }

    /// Where the request with this [`alerts::Alert::id`] is. `None` once its
    /// server left the list.
    pub(crate) fn asked(&self, alert: &str) -> Option<AskedOn> {
        let name = alerts::server_of(alert)?;
        let entry = self.entries.iter().find(|e| e.server.name == name)?;
        let chosen = |session| Chosen {
            server: ServerId(entry.id),
            session,
        };
        let list = match &entry.answer {
            None => return Some(AskedOn::Unknown(chosen(None))),
            Some(Answer::Sessions { list, .. }) => list.as_slice(),
            Some(Answer::Failed(_)) => &[],
        };
        let place = list.iter().find_map(|session| {
            let mut open = alerts::requests(Some(name), std::slice::from_ref(session));
            let asked = open.find(|request| request.id() == alert)?;
            let alerts::About::Request { tab, .. } = asked.about else {
                return None;
            };
            let row = sessions::row(session, 0);
            let tab = (row.watchable.iter()).find(|shown| canonical(shown) == canonical(&tab));
            Some(match tab {
                // A space shows in the app that hosts it.
                Some(tab) if !row.space => {
                    let banner = sessions::watch_banner(&row);
                    let tab = entry.tab(row.key(), Tab(tab.clone()), &banner);
                    AskedOn::Tab(tab.into())
                }
                _ => AskedOn::Row(chosen(Some(row.key()))),
            })
        });
        Some(place.unwrap_or_else(|| AskedOn::Row(chosen(None))))
    }

    /// Shows the server's sessions.
    pub(crate) fn unfold(&mut self, server: ServerId, cx: &mut Context<Self>) {
        if self.has(server) && !self.is_open(server.0) {
            // They show even if the file cannot keep that.
            self.toggle(server.0, cx).ok();
        }
    }

    pub(crate) fn new(
        dir: Option<PathBuf>,
        tasks: Handle,
        connect: fn(&Server) -> Result<RemoteEndpoint, String>,
        cx: &mut Context<Self>,
    ) -> Self {
        let kept = dir.as_deref().map_or(Ok(Vec::new()), servers::load);
        let mut this = Self {
            dir,
            tasks,
            entries: Vec::new(),
            unread: None,
            next: 0,
            connect,
        };
        match kept {
            Ok(kept) => {
                for server in kept {
                    match connect(&server) {
                        Ok(endpoint) => this.follow(this.entries.len(), server, endpoint, cx),
                        // One that `ssh` cannot take was written by hand.
                        Err(why) => this.unread = Some(why),
                    }
                }
            }
            Err(why) => this.unread = Some(why),
        }
        this
    }

    /// Puts `server` at `place` and asks it for its sessions from now on.
    fn follow(
        &mut self,
        place: usize,
        server: Server,
        endpoint: RemoteEndpoint,
        cx: &mut Context<Self>,
    ) {
        let again = Arc::new(Notify::new());
        let (answers, mut answered) = watch::channel(None);
        self.tasks
            .spawn(servers::follow(endpoint.clone(), again.clone(), answers));
        let (changes, asked) = mpsc::unbounded_channel();
        self.tasks.spawn(servers::change_sessions(
            endpoint.clone(),
            again.clone(),
            asked,
        ));
        self.next += 1;
        let id = self.next;
        let reading = cx.spawn(async move |this, cx| {
            while answered.changed().await.is_ok() {
                let answer = answered.borrow_and_update().clone();
                let taken = this.update(cx, |this, cx| {
                    if let Some(entry) = this.entry_mut(id) {
                        entry.answer = answer;
                        cx.notify();
                    }
                });
                if taken.is_err() {
                    return;
                }
            }
        });
        let entry = Entry {
            id,
            server,
            endpoint,
            answer: None,
            again,
            changes,
            _answers: reading,
        };
        self.entries.insert(place, entry);
        cx.notify();
    }

    fn entry(&self, id: u64) -> Option<&Entry> {
        self.entries.iter().find(|entry| entry.id == id)
    }

    /// Whether the server is in the list and what it says shows.
    fn is_open(&self, id: u64) -> bool {
        self.entry(id).is_some_and(|entry| entry.server.open)
    }

    fn entry_mut(&mut self, id: u64) -> Option<&mut Entry> {
        self.entries.iter_mut().find(|entry| entry.id == id)
    }

    /// Makes `edit` to the kept list. What the app shows changes only after
    /// that: a server that could not be kept would be gone at the next start.
    fn keep<T>(
        &self,
        edit: impl FnOnce(&mut Vec<Server>) -> Result<T, String>,
    ) -> Result<T, String> {
        match &self.dir {
            Some(dir) => servers::change(dir, edit),
            None => edit(&mut self.entries.iter().map(|e| e.server.clone()).collect()),
        }
    }

    fn add(&mut self, name: &str, cx: &mut Context<Self>) -> Result<(), String> {
        let name = name.trim();
        if name.is_empty() {
            return Err("Type the name that ssh connects to.".into());
        }
        if self.entries.iter().any(|entry| entry.server.name == name) {
            return Err(format!("{name} is in the list already."));
        }
        let (server, endpoint) = self.keep(|kept| {
            // Another app can have it already, with its path.
            let server = match kept.iter().find(|kept| kept.name == name) {
                Some(server) => server.clone(),
                None => {
                    kept.push(Server::new(name));
                    Server::new(name)
                }
            };
            let endpoint = (self.connect)(&server)?;
            Ok((server, endpoint))
        })?;
        self.follow(self.entries.len(), server, endpoint, cx);
        Ok(())
    }

    /// Looks for `clast-browser` at `path` on the server from now on.
    fn set_path(&mut self, id: u64, path: &str, cx: &mut Context<Self>) -> Result<(), String> {
        let Some(place) = self.entries.iter().position(|entry| entry.id == id) else {
            return Ok(());
        };
        let path = path.trim();
        let server = Server {
            browser: (!path.is_empty()).then(|| path.to_owned()),
            ..self.entries[place].server.clone()
        };
        let endpoint = (self.connect)(&server)?;
        self.keep(|kept| {
            let kept = kept.iter_mut().find(|kept| kept.name == server.name);
            let kept = kept.ok_or_else(|| {
                format!(
                    "Another app removed {} from the list. Remove it here too, then add it again.",
                    server.name
                )
            })?;
            kept.browser.clone_from(&server.browser);
            Ok(())
        })?;
        self.entries.remove(place);
        self.follow(place, server, endpoint, cx);
        Ok(())
    }

    fn remove(&mut self, id: u64, cx: &mut Context<Self>) -> Result<(), String> {
        let Some(name) = self.entry(id).map(|entry| entry.server.name.clone()) else {
            return Ok(());
        };
        self.keep(|kept| {
            kept.retain(|kept| kept.name != name);
            Ok(())
        })?;
        self.entries.retain(|entry| entry.id != id);
        cx.notify();
        Ok(())
    }

    /// Shows or folds the server's sessions, also when that cannot be kept.
    fn toggle(&mut self, id: u64, cx: &mut Context<Self>) -> Result<(), String> {
        let Some(entry) = self.entry_mut(id) else {
            return Ok(());
        };
        entry.server.open = !entry.server.open;
        let Server { name, open, .. } = entry.server.clone();
        cx.notify();
        self.keep(|kept| {
            for kept in kept.iter_mut().filter(|kept| kept.name == name) {
                kept.open = open;
            }
            Ok(())
        })
    }

    /// Asks each server that failed now: the person opens the list.
    pub(crate) fn try_failed(&self) {
        for entry in &self.entries {
            if matches!(entry.answer, Some(Answer::Failed(_))) {
                entry.again.notify_one();
            }
        }
    }

    /// Asks a server that failed now, not when its turn comes.
    fn try_again(&mut self, id: u64, cx: &mut Context<Self>) {
        if let Some(entry) = self.entry_mut(id) {
            entry.answer = None;
            entry.again.notify_one();
            cx.notify();
        }
    }

    /// Has the server do `change` to `session` after what it was asked for
    /// before, and says why it did not.
    fn ask(
        &self,
        id: u64,
        session: SessionKey,
        change: Change,
    ) -> Option<impl Future<Output = Result<(), String>> + use<>> {
        let (done, answer) = oneshot::channel();
        let asked = Asked {
            session,
            change,
            done,
        };
        self.entry(id)?.changes.send(asked).ok()?;
        Some(async move {
            let gone = |_| Err("The connection to the server ended.".to_owned());
            answer.await.unwrap_or_else(gone)
        })
    }
}

/// What the person asked the view's window for.
#[derive(Debug)]
pub(crate) enum ServersEvent {
    /// Show this tab of a server live, with the line that names it.
    Watch(Box<ServerTab>),
    /// The server is gone from the list: nothing of it shows any longer.
    Removed(ServerId),
    /// Something did not work, in words for the person. A page says it itself
    /// ([`ServersView::waiting`]).
    Failed(String),
    /// The person asks a server that failed again: what went wrong on it is
    /// over.
    TryAgain(ServerId),
    /// The form opened. The handle is that of all in it.
    Opened(FocusHandle),
    /// The form closed and has no use for the keys any more.
    Closed,
}

/// One entry of the list of servers.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct ServerId(u64);

/// A tab of an agent on a server, and the way there.
#[derive(Clone, Debug)]
pub(crate) struct ServerTab {
    pub server: ServerId,
    pub name: String,
    /// To `session` alone ([`RemoteEndpoint::for_session`]).
    pub endpoint: RemoteEndpoint,
    pub session: SessionKey,
    pub tab: Tab,
    pub banner: String,
}

/// Where an agent on a server asks for the person.
pub(crate) enum AskedOn {
    Tab(Box<ServerTab>),
    /// The tab cannot be watched from here, or the request ended: its session
    /// or the server.
    Row(Chosen),
    /// The server has yet to say.
    Unknown(Chosen),
}

/// What the keys chose on a page: a server, or one of its sessions.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Chosen {
    pub server: ServerId,
    pub session: Option<SessionKey>,
}

pub(crate) struct ServersView {
    layout: Layout,
    servers: Entity<Servers>,
    sections: Vec<Section>,
    form: Option<Form>,
    /// What scrolls the servers: on a page the window's own.
    scroll: ScrollHandle,
    /// On a page.
    chosen: Option<Chosen>,
    /// Keeps the chosen server or the form in view.
    reveal: Rc<InView>,
    _servers: Subscription,

    // The window sets these before it draws the view.
    /// The server, session and tab the window shows live.
    pub watched: Option<(ServerId, String, Tab)>,
    /// As [`SessionsView::watched_made`].
    pub watched_made: Option<u64>,
    /// The tabs of that session, as [`SessionsView::watched_tabs`].
    pub watched_tabs: Vec<NamedTab>,
    /// The most the servers take, form included.
    pub max_height: Pixels,
    pub hint: Hint,
}

/// A server's sessions, as this window shows them.
struct Section {
    id: u64,
    sessions: Entity<SessionsView>,
    /// Whether the server answered since it was added or asked again.
    answered: bool,
    /// Why the last change on this server did not happen, for a page.
    refused: Option<Refused>,
    _events: Subscription,
}

struct Refused {
    why: SharedString,
    /// The list of servers could not be kept.
    of_list: bool,
}

/// The open form: a new server's, or that of the path on the server `of`.
struct Form {
    of: Option<u64>,
    /// Of all in it, not of the field alone.
    focus: FocusHandle,
    input: Entity<InputState>,
    devices: Vec<Device>,
    /// The text that was refused, and why.
    error: Option<(SharedString, String)>,
    _events: Subscription,
    _devices: Option<Task<()>>,
}

impl EventEmitter<ServersEvent> for ServersView {}

impl ServersView {
    /// It asks no server that failed: an agent can open this window too, out
    /// of the person's sight. [`Servers::try_failed`] does once they look.
    pub fn new(servers: Entity<Servers>, hint: Hint, cx: &mut Context<Self>) -> Self {
        let scroll = ScrollHandle::new();
        Self::laid_out(Layout::Section, servers, hint, scroll, None, cx)
    }

    /// The same for a page that `scroll` scrolls, with `chosen` marked.
    pub fn for_page(
        servers: Entity<Servers>,
        hint: Hint,
        scroll: ScrollHandle,
        chosen: Option<Chosen>,
        cx: &mut Context<Self>,
    ) -> Self {
        Self::laid_out(Layout::Page, servers, hint, scroll, chosen, cx)
    }

    fn laid_out(
        layout: Layout,
        servers: Entity<Servers>,
        hint: Hint,
        scroll: ScrollHandle,
        chosen: Option<Chosen>,
        cx: &mut Context<Self>,
    ) -> Self {
        let changed = cx.observe(&servers, |view, _, cx| view.sync(cx));
        let mut view = Self {
            layout,
            servers,
            sections: Vec::new(),
            form: None,
            scroll,
            chosen,
            reveal: Rc::default(),
            _servers: changed,
            watched: None,
            watched_made: None,
            watched_tabs: Vec::new(),
            max_height: theme::ui(SECTION_HEIGHT),
            hint,
        };
        view.sync(cx);
        view
    }

    /// Takes over what the servers answered.
    fn sync(&mut self, cx: &mut Context<Self>) {
        let servers = self.servers.clone();
        self.sections.retain(|section| {
            let stays = servers.read(cx).entry(section.id).is_some();
            if !stays {
                cx.emit(ServersEvent::Removed(ServerId(section.id)));
            }
            stays
        });
        let of = self.form.as_ref().and_then(|form| form.of);
        if of.is_some_and(|id| !servers.read(cx).is_open(id)) {
            self.close_form(cx);
        }
        let known: Vec<_> = servers.read(cx).entries.iter().map(|e| e.id).collect();
        for (place, id) in known.into_iter().enumerate() {
            if self.sections.get(place).is_none_or(|s| s.id != id) {
                let section = self.section(id, cx);
                self.sections.insert(place, section);
            }
            let Some(entry) = servers.read(cx).entry(id) else {
                continue;
            };
            let list = match &entry.answer {
                Some(Answer::Sessions { list, login }) => {
                    let nothing = match login {
                        Some(login) => format!("No sessions of the login {login}"),
                        None => "No sessions".to_owned(),
                    };
                    Some((list.clone(), nothing))
                }
                _ => None,
            };
            let answered = entry.answer.is_some();
            let before = std::mem::replace(&mut self.sections[place].answered, answered);
            if answered && !before && self.has_chosen(id) {
                // The keys are at its name: what it says shows under that.
                self.reveal.want(true);
            }
            if matches!(entry.answer, Some(Answer::Failed(_))) {
                // That says why nothing works there now.
                let refused = &mut self.sections[place].refused;
                refused.take_if(|refused| !refused.of_list);
            }
            let sessions = self.sections[place].sessions.clone();
            sessions.update(cx, |view, cx| match list {
                Some((list, nothing)) => {
                    view.nothing = nothing.into();
                    view.set_list(Some(list), cx);
                }
                None => view.disconnect(cx),
            });
        }
        cx.notify();
    }

    fn section(&self, id: u64, cx: &mut Context<Self>) -> Section {
        let name = (self.servers.read(cx).entry(id)).map(|entry| entry.server.name.clone());
        let chosen = self.chosen.as_ref().filter(|chosen| chosen.server.0 == id);
        let sessions = cx.new(|_| {
            let mut view = SessionsView::new(self.layout);
            view.selected = chosen.and_then(|chosen| chosen.session.clone());
            view.above = theme::ui(PAGE_HEADER);
            if self.layout == Layout::Page {
                view.scroll = self.scroll.clone();
            }
            view.server = name.map(Into::into);
            view.open = true;
            // It lists sessions only while the server answers.
            view.acts = true;
            view
        });
        let events = cx.subscribe(&sessions, move |view, _, event, cx| match event {
            // Of a header, which this view draws.
            SessionsEvent::Toggle | SessionsEvent::AddServer => {}
            SessionsEvent::Watch {
                session,
                tab,
                banner,
            } => {
                if let Some(entry) = view.servers.read(cx).entry(id) {
                    let tab = entry.tab(session.clone(), tab.clone(), banner);
                    cx.emit(ServersEvent::Watch(tab.into()));
                }
            }
            SessionsEvent::Ask(change) => view.ask(id, change.clone(), cx),
        });
        Section {
            id,
            sessions,
            answered: false,
            refused: None,
            _events: events,
        }
    }

    fn section_mut(&mut self, id: u64) -> Option<&mut Section> {
        self.sections.iter_mut().find(|section| section.id == id)
    }

    fn ask(&mut self, id: u64, change: Change, cx: &mut Context<Self>) {
        let Some(section) = self.section_mut(id) else {
            return;
        };
        section.refused = None;
        let sessions = section.sessions.clone();
        let session = sessions.read(cx).key(change.session());
        let servers = self.servers.read(cx);
        let asked = (session.clone()).and_then(|session| servers.ask(id, session, change.clone()));
        let Some(asked) = asked else {
            sessions.update(cx, |sessions, cx| sessions.failed(&change, cx));
            return self.refuse(id, "The session is gone.".into(), false, cx);
        };
        cx.spawn(async move |view, cx| {
            let done = asked.await;
            let _ = view.update(cx, |view, cx| {
                let Some(section) = view.sections.iter().find(|s| s.id == id) else {
                    return;
                };
                section.sessions.update(cx, |sessions, cx| match &done {
                    // Another session has the id by now.
                    _ if sessions.key(change.session()) != session => {}
                    Ok(()) => sessions.done(&change),
                    Err(_) => sessions.failed(&change, cx),
                });
                if let Err(why) = done {
                    view.refuse(id, why, false, cx);
                }
            });
        })
        .detach();
    }

    /// Says why something on the server did not happen.
    fn refuse(&mut self, id: u64, why: String, of_list: bool, cx: &mut Context<Self>) {
        if self.layout == Layout::Section {
            cx.emit(ServersEvent::Failed(why));
        } else if let Some(section) = self.section_mut(id) {
            let why = why.into();
            section.refused = Some(Refused { why, of_list });
            cx.notify();
        }
    }

    /// What came of keeping a change to the list. Once one is kept, that an
    /// earlier one was not is over.
    fn kept(&mut self, id: u64, done: Result<(), String>, cx: &mut Context<Self>) {
        if let Some(section) = self.section_mut(id) {
            section.refused.take_if(|refused| refused.of_list);
        }
        if let Err(why) = done {
            self.refuse(id, why, true, cx);
        }
    }

    /// What waits for the person's answer on a page, and why their last
    /// change on a server did not happen. The window keeps it in view.
    pub fn waiting(&self, cx: &mut Context<Self>) -> Vec<AnyElement> {
        let mut waiting = Vec::new();
        for section in &self.sections {
            if let (Some(Refused { why, .. }), Some(entry)) =
                (&section.refused, self.servers.read(cx).entry(section.id))
            {
                let refused = div()
                    .debug_selector(|| "server-refused".to_owned())
                    .px(theme::ui(12.))
                    .py(theme::ui(8.))
                    .text_color(theme::NEGATIVE)
                    .child(format!("{}: {why}", entry.server.name));
                waiting.push(refused.into_any_element());
            }
            let asked = section.sessions.update(cx, |view, cx| view.waiting(cx));
            if !asked.is_empty() {
                // The buttons have the same ids on every server.
                let asked = div()
                    .id(("server-waiting", section.id))
                    .flex()
                    .flex_col()
                    .flex_shrink_0()
                    .children(asked);
                waiting.push(asked.into_any_element());
            }
        }
        waiting
    }

    /// What the keys can choose, in the order it shows: each server, then its
    /// sessions.
    pub fn stops(&self, cx: &App) -> Vec<Chosen> {
        let servers = self.servers.read(cx);
        let mut stops = Vec::new();
        for section in &self.sections {
            let server = ServerId(section.id);
            let stop = |session| Chosen { server, session };
            stops.push(stop(None));
            if servers.is_open(section.id) {
                let sessions = section.sessions.read(cx).stops(cx).into_iter();
                stops.extend(sessions.map(|session| stop(Some(session))));
            }
        }
        stops
    }

    /// Whether the keys are at this server itself.
    fn has_chosen(&self, id: u64) -> bool {
        let chosen = self.chosen.as_ref();
        chosen.is_some_and(|chosen| chosen.server.0 == id && chosen.session.is_none())
    }

    pub fn chosen(&self) -> Option<&Chosen> {
        self.chosen.as_ref()
    }

    /// Whether `server` is chosen and unfolded, and no form is open.
    pub fn rests_on(&self, server: &Chosen, cx: &App) -> bool {
        self.chosen.as_ref() == Some(server)
            && self.form.is_none()
            && self.servers.read(cx).is_open(server.server.0)
    }

    /// Chooses this server or session, or none.
    pub fn choose(&mut self, chosen: Option<Chosen>, cx: &mut Context<Self>) {
        for section in &self.sections {
            let here = chosen.as_ref().filter(|c| c.server.0 == section.id);
            let session = here.and_then(|chosen| chosen.session.clone());
            section
                .sessions
                .update(cx, |view, cx| view.choose(session, cx));
        }
        self.reveal
            .want(chosen.as_ref().is_some_and(|c| c.session.is_none()));
        self.chosen = chosen;
        cx.notify();
    }

    /// The chosen server itself, or the view of the chosen session. Nothing
    /// while that is folded away: no key acts on what does not show.
    fn target(&self, cx: &App) -> Option<(u64, Option<Entity<SessionsView>>)> {
        let chosen = self.chosen.as_ref()?;
        let section = self.sections.iter().find(|s| s.id == chosen.server.0)?;
        if chosen.session.is_none() {
            return Some((section.id, None));
        }
        let shows = self.servers.read(cx).is_open(section.id);
        shows.then(|| (section.id, Some(section.sessions.clone())))
    }

    /// Shows or folds the chosen server, or watches the chosen session's tab.
    pub fn open_chosen(&mut self, cx: &mut Context<Self>) {
        match self.target(cx) {
            Some((id, None)) => self.toggle(id, cx),
            Some((_, Some(sessions))) => sessions.update(cx, |view, cx| view.watch_selected(cx)),
            None => {}
        }
    }

    /// Takes the chosen server off the list, or ends the chosen session.
    pub fn end_chosen(&mut self, cx: &mut Context<Self>) {
        match self.target(cx) {
            Some((id, None)) => {
                let place = self.sections.iter().position(|s| s.id == id);
                self.remove(id, cx);
                if self.servers.read(cx).entry(id).is_some() {
                    return;
                }
                // The keys go on from where it was.
                let servers = self.servers.read(cx).entries.iter().map(|e| ServerId(e.id));
                let servers: Vec<_> = servers.collect();
                let at = place.unwrap_or_default().min(servers.len().max(1) - 1);
                self.sync(cx);
                let next = servers.get(at).map(|server| Chosen {
                    server: *server,
                    session: None,
                });
                self.choose(next, cx);
            }
            Some((_, Some(sessions))) => sessions.update(cx, |view, cx| view.end_selected(cx)),
            None => {}
        }
    }

    /// Asks the chosen server again if it failed, or revives the chosen
    /// session if it is settled.
    pub fn retry_chosen(&mut self, cx: &mut Context<Self>) {
        match self.target(cx) {
            Some((id, None)) if self.failure_of(id, cx).is_some() => self.try_again(id, cx),
            Some((_, Some(sessions))) => sessions.update(cx, |view, cx| view.revive_selected(cx)),
            _ => {}
        }
    }

    /// Asks where `clast-browser` is on the chosen server, if it needs that.
    pub fn name_path_of_chosen(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some((id, None)) = self.target(cx)
            && let Some(failure) = self.failure_of(id, cx)
            && self.takes_path(id, failure, cx)
        {
            self.open_path_form(id, window, cx);
        }
    }

    /// The failure that shows under the server's name.
    fn failure_of<'a>(&self, id: u64, cx: &'a App) -> Option<&'a Failure> {
        let entry = self.servers.read(cx).entry(id)?;
        match &entry.answer {
            Some(Answer::Failed(failure)) if entry.server.open => Some(failure),
            _ => None,
        }
    }

    /// Whether the person can name where `clast-browser` is, or name another
    /// place than before.
    fn takes_path(&self, id: u64, failure: &Failure, cx: &App) -> bool {
        let entry = self.servers.read(cx).entry(id);
        failure.needs_path || entry.is_some_and(|entry| entry.server.browser.is_some())
    }

    /// The sessions of each server, and whether they are folded away.
    pub fn views<'a>(
        &'a self,
        cx: &'a App,
    ) -> impl Iterator<Item = (&'a Entity<SessionsView>, bool)> {
        let servers = self.servers.read(cx);
        let view = |section: &'a Section| (&section.sessions, !servers.is_open(section.id));
        self.sections.iter().map(view)
    }

    /// Whether this session on `server` is about to end.
    pub fn ends(&self, server: ServerId, session: &str, cx: &App) -> bool {
        let section = self.sections.iter().find(|section| section.id == server.0);
        section.is_some_and(|section| section.sessions.read(cx).ends(session))
    }

    fn toggle(&mut self, id: u64, cx: &mut Context<Self>) {
        // The person looks at this one now, not at what the keys chose.
        self.reveal.let_go();
        for section in &self.sections {
            section.sessions.read(cx).let_go();
        }
        let servers = self.servers.clone();
        let done = servers.update(cx, |servers, cx| servers.toggle(id, cx));
        self.kept(id, done, cx);
    }

    fn remove(&mut self, id: u64, cx: &mut Context<Self>) {
        let servers = self.servers.clone();
        let done = servers.update(cx, |servers, cx| servers.remove(id, cx));
        self.kept(id, done, cx);
    }

    fn try_again(&mut self, id: u64, cx: &mut Context<Self>) {
        self.servers
            .update(cx, |servers, cx| servers.try_again(id, cx));
        cx.emit(ServersEvent::TryAgain(ServerId(id)));
    }

    fn open_path_form(&mut self, id: u64, window: &mut Window, cx: &mut Context<Self>) {
        self.show_form(Some(id), "~/.local/bin/clast-browser", window, cx);
    }

    /// Whether the person has the form open, which has the keys then.
    pub fn is_asking(&self) -> bool {
        self.form.is_some()
    }

    /// The servers this shows.
    pub fn servers(&self) -> &Entity<Servers> {
        &self.servers
    }

    /// Asks the person for a server to add.
    pub fn open_form(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.show_form(None, "devbox or me@devbox", window, cx);
        let looking = self.servers.read(cx).tasks.spawn(servers::devices());
        let devices = cx.spawn(async move |view, cx| {
            let devices = looking.await.unwrap_or_default();
            let _ = view.update(cx, |view, cx| {
                if let Some(form) = &mut view.form {
                    form.devices = devices;
                    view.reveal.want(true);
                    cx.notify();
                }
            });
        });
        if let Some(form) = &mut self.form {
            form._devices = Some(devices);
        }
        if self.layout == Layout::Section {
            self.scroll.scroll_to_item(0);
        }
    }

    fn show_form(
        &mut self,
        of: Option<u64>,
        placeholder: &'static str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.reveal.want(true);
        cx.notify();
        if let Some(form) = self.form.as_ref().filter(|form| form.of == of) {
            // It is open and only lost the keys.
            return form.input.update(cx, |input, cx| input.focus(window, cx));
        }
        let input = cx.new(|cx| InputState::new(window, cx).placeholder(placeholder));
        let events = cx.subscribe_in(&input, window, |view, _, event, _, cx| match event {
            InputEvent::PressEnter { .. } => view.submit(cx),
            InputEvent::Change => view.edited(cx),
            InputEvent::Focus | InputEvent::Blur => {}
        });
        let entry = of.and_then(|id| self.servers.read(cx).entry(id));
        let path = entry.and_then(|entry| entry.server.browser.clone());
        input.update(cx, |input, cx| {
            input.set_value(path.unwrap_or_default(), window, cx);
            input.focus(window, cx);
        });
        let focus = cx.focus_handle();
        cx.emit(ServersEvent::Opened(focus.clone()));
        self.form = Some(Form {
            of,
            focus,
            input,
            devices: Vec::new(),
            error: None,
            _events: events,
            _devices: None,
        });
        self.reveal.want(true);
        cx.notify();
    }

    /// Puts the next or the previous device into the field.
    fn step_device(&mut self, forward: bool, window: &mut Window, cx: &mut Context<Self>) {
        let Some(form) = &self.form else {
            return;
        };
        let name = form.input.read(cx).value();
        let at = (form.devices.iter()).position(|device| device.name == *name);
        if let Some(place) = neighbor(form.devices.len(), at, forward) {
            let name = form.devices[place].name.clone();
            (form.input).update(cx, |input, cx| input.set_value(name, window, cx));
            self.edited(cx);
        }
    }

    /// Why the last text was refused is not about this one.
    fn edited(&mut self, cx: &mut Context<Self>) {
        if let Some(form) = &mut self.form {
            let text = form.input.read(cx).value();
            form.error.take_if(|(refused, _)| *refused != text);
        }
        cx.notify();
    }

    fn submit(&mut self, cx: &mut Context<Self>) {
        let Some(form) = &self.form else {
            return;
        };
        let (of, text) = (form.of, form.input.read(cx).value());
        let done = self.servers.update(cx, |servers, cx| match of {
            Some(id) => servers.set_path(id, &text, cx),
            None => servers.add(&text, cx),
        });
        match (done, &mut self.form) {
            (Err(why), Some(form)) => {
                form.error = Some((text, why));
                cx.notify();
            }
            _ if self.layout == Layout::Page => {
                self.close_form(cx);
                // A server that got another path is a new one in its place.
                let place = match of {
                    Some(id) => self.sections.iter().position(|s| s.id == id),
                    None => self.servers.read(cx).entries.len().checked_sub(1),
                };
                self.sync(cx);
                let server = place.and_then(|place| self.sections.get(place));
                let chosen = server.map(|section| Chosen {
                    server: ServerId(section.id),
                    session: None,
                });
                self.choose(chosen, cx);
            }
            _ => {
                self.close_form(cx);
                if of.is_none() {
                    let servers = self.servers.read(cx);
                    let above = servers.entries.len() - 1 + usize::from(servers.unread.is_some());
                    self.scroll.scroll_to_item(above);
                }
            }
        }
    }

    /// Closes the form, if one is open, and gives the keys back.
    pub fn close_form(&mut self, cx: &mut Context<Self>) {
        if self.form.take().is_some() {
            cx.emit(ServersEvent::Closed);
            cx.notify();
        }
    }

    /// Where the connections to the servers run.
    pub fn tasks(&self, cx: &App) -> Handle {
        self.servers.read(cx).tasks.clone()
    }

    /// Whether there is anything to draw.
    pub fn is_empty(&self, cx: &App) -> bool {
        let unread = self.servers.read(cx).unread.is_some();
        self.sections.is_empty() && self.form.is_none() && !unread
    }

    /// How many sessions each server lists, for the windows' tests.
    #[cfg(test)]
    pub fn listed(&self, cx: &App) -> Vec<usize> {
        let listed = |s: &Section| s.sessions.read(cx).list().map_or(0, <[_]>::len);
        self.sections.iter().map(listed).collect()
    }

    /// What the form has in its field, for the windows' tests.
    #[cfg(test)]
    pub fn typed(&self, cx: &App) -> Option<SharedString> {
        let form = self.form.as_ref()?;
        Some(form.input.read(cx).value())
    }

    #[cfg(test)]
    pub fn id(&self, place: usize) -> ServerId {
        ServerId(self.sections[place].id)
    }

    /// How many servers failed.
    #[cfg(test)]
    pub fn failed(&self, cx: &App) -> usize {
        let entries = self.servers.read(cx).entries.iter();
        let failed = |entry: &&Entry| matches!(entry.answer, Some(Answer::Failed(_)));
        entries.filter(failed).count()
    }

    /// Picks the first session's tab on the server at `place`.
    #[cfg(test)]
    pub fn watch(&self, place: usize, cx: &mut Context<Self>) {
        self.sections[place].sessions.update(cx, |sessions, cx| {
            let first = sessions.stops(cx).into_iter().next();
            sessions.choose(first, cx);
            sessions.watch_selected(cx);
        });
    }

    /// Removes the server at `place`.
    #[cfg(test)]
    pub fn take_off(&self, place: usize, cx: &mut Context<Self>) {
        let id = self.sections[place].id;
        let removed = |servers: &mut Servers, cx: &mut Context<Servers>| servers.remove(id, cx);
        self.servers.update(cx, removed).unwrap();
    }

    fn form(&self, form: &Form, cx: &mut Context<Self>) -> AnyElement {
        let note = |text: SharedString, color: theme::Oklch| {
            div()
                .text_size(theme::ui(theme::TEXT_XS))
                .text_color(color)
                .child(text)
        };
        let (about, add) = match form.of {
            Some(_) => ("Where clast-browser is on the server.", "Look there"),
            None => ("Connects with your SSH setup.", "Add"),
        };
        let named = form.input.read(cx).value();
        let page = self.layout == Layout::Page;
        let devices = form.devices.iter().map(|device| {
            let picked = SharedString::from(device.name.clone());
            let system = match device.online {
                true => device.system.clone(),
                false => format!("{} · offline", device.system),
            };
            div()
                .id(SharedString::from(format!("device-{}", device.name)))
                .debug_selector(|| format!("device-{}", device.name))
                .flex()
                .items_center()
                .gap_2()
                .px(theme::ui(4.))
                .py(theme::ui(3.))
                .rounded(theme::RADIUS_SM)
                .when(*device.name == *named, |row| row.bg(theme::SURFACE_3))
                .cursor_pointer()
                .hover(|row| row.bg(theme::SURFACE_3))
                .on_click(cx.listener(move |view, _, window, cx| {
                    // Not added yet: the login may need a name before it.
                    if let Some(form) = &view.form {
                        form.input.update(cx, |input, cx| {
                            input.set_value(picked.clone(), window, cx);
                            input.focus(window, cx);
                        });
                    }
                    view.edited(cx);
                }))
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .truncate()
                        .text_size(theme::ui(theme::TEXT_SM))
                        .text_color(match device.online {
                            true => theme::FG,
                            false => theme::FG_3,
                        })
                        .child(device.name.clone()),
                )
                .child(note(system.into(), theme::FG_3).flex_shrink_0())
        });
        div()
            .id("server-form")
            .debug_selector(|| "server-form".to_owned())
            .track_focus(&form.focus)
            .flex()
            .flex_col()
            .flex_shrink_0()
            .gap(theme::ui(6.))
            .mx(theme::ui(6.))
            .my(theme::ui(4.))
            .p(theme::ui(8.))
            .rounded(theme::RADIUS_SM)
            .bg(theme::SURFACE_2)
            .when(page, |form| {
                form.relative().child(reveal(
                    self.scroll.clone(),
                    self.reveal.clone(),
                    Pixels::ZERO,
                ))
            })
            .capture_key_down(cx.listener(|view, key: &KeyDownEvent, window, cx| {
                match key.keystroke.key.as_str() {
                    "escape" => view.close_form(cx),
                    "down" => view.step_device(true, window, cx),
                    "up" => view.step_device(false, window, cx),
                    _ => return,
                }
                cx.stop_propagation();
            }))
            .child(
                Input::new(&form.input)
                    .small()
                    .bg(theme::BG)
                    .border_color(theme::LINE)
                    .rounded(theme::RADIUS_SM),
            )
            .child(match &form.error {
                Some((_, why)) => note(why.clone().into(), theme::WARNING),
                None => note(about.into(), theme::FG_3),
            })
            .when(!form.devices.is_empty(), |form| {
                form.child(
                    div()
                        .flex()
                        .flex_col()
                        .child(note("On your Tailscale network".into(), theme::FG_3))
                        .children(devices),
                )
            })
            .child(
                div()
                    .flex()
                    .justify_end()
                    .gap_1()
                    .child(
                        Button::new("cancel-server")
                            .ghost()
                            .xsmall()
                            .label("Cancel")
                            .on_click(cx.listener(|view, _, _, cx| view.close_form(cx))),
                    )
                    .child(
                        div().debug_selector(|| "save-server".to_owned()).child(
                            Button::new("save-server")
                                .primary()
                                .xsmall()
                                .label(add)
                                .on_click(cx.listener(|view, _, _, cx| view.submit(cx))),
                        ),
                    ),
            )
            .into_any_element()
    }

    fn header(
        &self,
        section: &Section,
        server: &Server,
        answer: Option<&Answer>,
        cx: &mut Context<Self>,
    ) -> impl IntoElement + use<> {
        let (id, open) = (section.id, server.open);
        let name = SharedString::from(server.name.clone());
        let sessions = section.sessions.read(cx);
        let asks = sessions.needs_you(cx);
        let (summary, color) = match answer {
            None => ("connecting…".to_owned(), theme::FG_3),
            Some(Answer::Failed(failure)) => (failure.short.to_owned(), theme::WARNING),
            // Its row says so once it shows.
            Some(Answer::Sessions { .. }) if asks && !open => ("needs you".into(), theme::INFO),
            Some(Answer::Sessions { .. }) => {
                let summary = match self.layout {
                    // The groups under the name say how many they are.
                    Layout::Page if open => String::new(),
                    Layout::Section | Layout::Page => sessions.summary(cx),
                };
                (summary, theme::FG_3)
            }
        };
        let hint = self.hint.clone();
        let page = self.layout == Layout::Page;
        let key = if page { " (Delete)" } else { "" };
        let remove = SharedString::from(format!("Remove {name}{key}. Its sessions go on."));
        let chosen = self.has_chosen(id);
        div()
            .id(SharedString::from(format!("server-{id}")))
            .debug_selector(|| format!("server-{name}"))
            .h(theme::ui(if page { PAGE_HEADER } else { 28. }))
            .flex_shrink_0()
            .flex()
            .items_center()
            .gap_1()
            .pl(theme::ui(10.))
            .pr(theme::ui(9.))
            .border_color(theme::LINE)
            .map(|header| match (page, chosen) {
                (false, _) | (true, false) => header.border_t_1(),
                (true, true) => header.border_1().border_color(theme::FG_2),
            })
            .when(chosen, |header| header.bg(theme::SURFACE_3))
            .text_size(theme::ui(theme::TEXT_XS))
            .text_color(theme::FG_3)
            .whitespace_nowrap()
            .overflow_hidden()
            .when(!chosen, |header| {
                header.hover(|header| header.bg(theme::SURFACE))
            })
            .on_click(cx.listener(move |view, _, _, cx| view.toggle(id, cx)))
            .child(
                Icon::new(match open {
                    true => IconName::ChevronDown,
                    false => IconName::ChevronRight,
                })
                .size(theme::ui(12.)),
            )
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .truncate()
                    .text_color(theme::FG_2)
                    .when(page, |name| {
                        name.text_size(theme::ui(theme::TEXT_SM))
                            .text_color(theme::FG)
                    })
                    .child(name.clone()),
            )
            .child(div().flex_shrink_0().text_color(color).child(summary))
            .when(open, |header| {
                header.child(
                    div()
                        .id("remove-server-hint")
                        .debug_selector(|| format!("remove-{name}"))
                        .flex_shrink_0()
                        .tooltip({
                            let remove = remove.clone();
                            move |window, cx| hint(&remove, None, window, cx)
                        })
                        .child(
                            Button::new("remove-server")
                                .ghost()
                                .xsmall()
                                // On a page Delete does it.
                                .tab_stop(!page)
                                // An × ends a session.
                                .icon(IconName::Minus)
                                .accessibility_label(format!("Remove {name}"))
                                .on_click(cx.listener(move |view, click: &ClickEvent, _, cx| {
                                    // Not the header's click too.
                                    cx.stop_propagation();
                                    // The next server's button can be there by
                                    // the second click of a double click.
                                    if click.click_count() > 1 {
                                        return;
                                    }
                                    view.remove(id, cx);
                                })),
                        ),
                )
            })
    }

    /// Why the server gives no sessions, and what the person can do.
    fn failure(&self, id: u64, failure: &Failure, cx: &mut Context<Self>) -> AnyElement {
        let takes_path = self.takes_path(id, failure, cx);
        div()
            .debug_selector(|| "server-failure".to_owned())
            .flex()
            .flex_col()
            .gap(theme::ui(4.))
            .px(theme::ui(10.))
            .pb(theme::ui(6.))
            .text_size(theme::ui(theme::TEXT_XS))
            .text_color(theme::FG_2)
            .child(failure.message.clone())
            .child(
                div()
                    .flex()
                    .gap_1()
                    .child(
                        div().debug_selector(|| "try-server".to_owned()).child(
                            Button::new("try-server")
                                .outline()
                                .xsmall()
                                .label("Try again")
                                .on_click(
                                    cx.listener(move |view, _, _, cx| view.try_again(id, cx)),
                                ),
                        ),
                    )
                    .when(takes_path, |buttons| {
                        buttons.child(
                            div().debug_selector(|| "server-path".to_owned()).child(
                                Button::new("server-path")
                                    .ghost()
                                    .xsmall()
                                    .label("Name its path…")
                                    .on_click(cx.listener(move |view, _, window, cx| {
                                        view.open_path_form(id, window, cx);
                                    })),
                            ),
                        )
                    }),
            )
            .into_any_element()
    }
}

impl Render for ServersView {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let adding = self.form.as_ref().filter(|form| form.of.is_none());
        let mut parts: Vec<_> = adding.map(|form| self.form(form, cx)).into_iter().collect();
        if let Some(why) = &self.servers.read(cx).unread {
            let unread = div()
                .px(theme::ui(10.))
                .py(theme::ui(4.))
                .text_size(theme::ui(theme::TEXT_XS))
                .text_color(theme::WARNING)
                .child(why.clone());
            parts.push(unread.into_any_element());
        }
        for section in &self.sections {
            let entry = self.servers.read(cx).entry(section.id);
            let Some((server, answer)) = entry.map(|e| (e.server.clone(), e.answer.clone())) else {
                continue;
            };
            let header = self.header(section, &server, answer.as_ref(), cx);
            section.sessions.update(cx, |view, _| {
                view.hint = self.hint.clone();
                view.gives_way = self.form.is_some();
                view.watched = (self.watched.as_ref())
                    .filter(|(server, ..)| server.0 == section.id)
                    .map(|(_, session, tab)| (session.clone(), tab.clone()));
                view.watched_made = self.watched_made;
                view.watched_tabs = match view.watched {
                    Some(_) => self.watched_tabs.clone(),
                    None => Vec::new(),
                };
            });
            let form = self
                .form
                .as_ref()
                .filter(|form| form.of == Some(section.id));
            let body = match answer {
                _ if !server.open => None,
                None => None,
                Some(Answer::Sessions { .. }) => Some(section.sessions.clone().into_any_element()),
                Some(Answer::Failed(_)) if form.is_some() => None,
                Some(Answer::Failed(failure)) => Some(self.failure(section.id, &failure, cx)),
            };
            // It has the keys until the person closes it, whatever the server
            // answers meanwhile.
            let form = form.map(|form| self.form(form, cx));
            parts.push(
                div()
                    .id(section.id as usize)
                    .flex()
                    .flex_col()
                    .flex_shrink_0()
                    // With what the server says. The form comes into view
                    // with the same mark.
                    .when(self.has_chosen(section.id) && self.form.is_none(), |part| {
                        let (page, kept) = (self.scroll.clone(), self.reveal.clone());
                        part.relative().child(reveal(page, kept, Pixels::ZERO))
                    })
                    .child(header)
                    .children(form)
                    .children(body)
                    .into_any_element(),
            );
        }
        div()
            .id("servers")
            .debug_selector(|| "servers".to_owned())
            .flex()
            .flex_col()
            .map(|servers| match self.layout {
                Layout::Page => servers.flex_shrink_0(),
                Layout::Section => servers
                    .flex_shrink(GIVES_WAY)
                    // The field of the form that the person fills in.
                    .when(self.form.is_some(), |servers| servers.min_h(theme::ui(60.)))
                    .max_h(self.max_height)
                    .overflow_y_scroll()
                    .track_scroll(&self.scroll),
            })
            .children(parts)
    }
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;
    use std::path::Path;
    use std::rc::Rc;

    use clast_browser_sdk::SessionInfo;
    use gpui::{Modifiers, TestAppContext, VisualTestContext};
    use gpui_component::Root;
    use tokio::runtime::{Builder, Runtime};

    use super::*;

    type Events = Rc<RefCell<Vec<ServersEvent>>>;

    /// Runs nothing: only [`answer`] answers in these tests.
    fn idle() -> Runtime {
        Builder::new_current_thread().build().unwrap()
    }

    fn open<'a>(
        dir: &Path,
        runtime: &Runtime,
        cx: &'a mut TestAppContext,
    ) -> (Entity<ServersView>, Events, &'a mut VisualTestContext) {
        cx.update(crate::ui::init);
        let events = Events::default();
        let heard = events.clone();
        let (dir, tasks) = (Some(dir.to_owned()), runtime.handle().clone());
        let servers = cx.new(|cx| Servers::new(dir, tasks, Server::endpoint, cx));
        let mut opened = None;
        let (_, window) = cx.add_window_view(|window, cx| {
            let hint: Hint = Rc::new(|text, _, window, cx| {
                gpui_component::tooltip::Tooltip::new(text.to_owned()).build(window, cx)
            });
            let view = cx.new(|cx| {
                let mut view = ServersView::new(servers, hint, cx);
                view.max_height = gpui::px(900.);
                view
            });
            cx.subscribe(&view, move |_, _, event: &ServersEvent, _| {
                heard.borrow_mut().push(match event {
                    ServersEvent::Watch(tab) => ServersEvent::Watch(tab.clone()),
                    ServersEvent::Removed(server) => ServersEvent::Removed(*server),
                    ServersEvent::Failed(why) => ServersEvent::Failed(why.clone()),
                    ServersEvent::TryAgain(server) => ServersEvent::TryAgain(*server),
                    ServersEvent::Opened(_) => return,
                    ServersEvent::Closed => ServersEvent::Closed,
                });
            })
            .detach();
            opened = Some(view.clone());
            Root::new(view, window, cx)
        });
        window.run_until_parked();
        (opened.unwrap(), events, window)
    }

    fn add(view: &Entity<ServersView>, name: &str, window: &mut VisualTestContext) {
        window.update(|window, cx| view.update(cx, |view, cx| view.open_form(window, cx)));
        window.run_until_parked();
        window.simulate_input(name);
        window.simulate_keystrokes("enter");
        window.run_until_parked();
    }

    /// Has the server at `place` answer this.
    fn answer(
        view: &Entity<ServersView>,
        place: usize,
        answer: Answer,
        window: &mut VisualTestContext,
    ) {
        view.update(window, |view, cx| {
            (view.servers).update(cx, |servers, cx| servers.answer(place, answer, cx));
        });
        window.run_until_parked();
    }

    /// The session `w1` with the tab `t1`, made at this time.
    fn session(created_ms: u64) -> SessionInfo {
        serde_json::from_value(serde_json::json!({
            "id": "w1", "created_ms": created_ms, "agents": 1, "tabs": 1,
            "provenance": "explicit", "state": "active", "engine": "chromium",
            "mode": "headless", "open_tabs": ["t1"],
        }))
        .unwrap()
    }

    fn sessions(session: SessionInfo) -> Answer {
        Answer::Sessions {
            list: vec![session],
            login: None,
        }
    }

    fn click(window: &mut VisualTestContext, selector: &'static str) {
        let at = window.debug_bounds(selector).expect(selector).center();
        window.simulate_click(at, Modifiers::none());
        window.run_until_parked();
    }

    fn names(view: &Entity<ServersView>, cx: &VisualTestContext) -> Vec<String> {
        cx.read(|cx| {
            let servers = view.read(cx).servers.read(cx);
            (servers.entries.iter().map(|e| e.server.name.clone())).collect()
        })
    }

    #[gpui::test]
    fn the_form_adds_a_server_once_and_keeps_it(cx: &mut TestAppContext) {
        let (dir, runtime) = (tempfile::tempdir().unwrap(), idle());
        let (view, events, window) = open(dir.path(), &runtime, cx);
        assert!(window.read(|cx| view.read(cx).is_empty(cx)));
        add(&view, " devbox ", window);
        assert_eq!(names(&view, window), ["devbox"]);
        assert!(matches!(events.take()[..], [ServersEvent::Closed]));
        assert!(window.debug_bounds("server-form").is_none());

        for (refused, why) in [
            ("devbox", "devbox is in the list already."),
            ("", "Type the name that ssh connects to."),
            (
                "-oProxyCommand=x",
                "\"-oProxyCommand=x\" is not a host that ssh can connect to",
            ),
        ] {
            add(&view, refused, window);
            let error = |view: &ServersView| {
                let (_, why) = view.form.as_ref()?.error.clone()?;
                Some(why)
            };
            assert_eq!(window.read(|cx| error(view.read(cx))).as_deref(), Some(why));
            window.simulate_input("x");
            assert_eq!(window.read(|cx| error(view.read(cx))), None);
            window.simulate_keystrokes("escape");
        }
        assert!(window.read(|cx| view.read(cx).form.is_none()));
        assert_eq!(names(&view, window), ["devbox"]);
        assert_eq!(servers::load(dir.path()), Ok(vec![Server::new("devbox")]));

        // The next start has it, and goes by it whether its sessions show.
        click(window, "server-devbox");
        let (view, _, window) = open(dir.path(), &runtime, cx);
        assert_eq!(names(&view, window), ["devbox"]);
        assert!(!servers::load(dir.path()).unwrap()[0].open);
    }

    #[gpui::test]
    fn a_new_server_shows_and_a_double_click_removes_one(cx: &mut TestAppContext) {
        let (dir, runtime) = (tempfile::tempdir().unwrap(), idle());
        let (view, _, window) = open(dir.path(), &runtime, cx);
        let low = gpui::px(90.);
        view.update(window, |view, _| view.max_height = low);
        for name in ["one", "two", "three", "four", "five", "six"] {
            add(&view, name, window);
        }
        let row = window.debug_bounds("server-six").unwrap();
        assert!(row.top() >= gpui::px(0.) && row.bottom() <= low, "{row:?}");

        let at = window.debug_bounds("remove-six").unwrap().center();
        window.simulate_click(at, Modifiers::none());
        // At the end of the list the one above comes down to the pointer.
        window.run_until_parked();
        let at = window.debug_bounds("remove-five").unwrap().center();
        window.simulate_event(gpui::MouseDownEvent {
            position: at,
            click_count: 2,
            ..Default::default()
        });
        window.simulate_event(gpui::MouseUpEvent {
            position: at,
            click_count: 2,
            ..Default::default()
        });
        window.run_until_parked();
        assert_eq!(
            names(&view, window),
            ["one", "two", "three", "four", "five"]
        );
    }

    #[gpui::test]
    fn a_device_goes_into_the_field_and_connects_to_nothing_by_itself(cx: &mut TestAppContext) {
        let (dir, runtime) = (tempfile::tempdir().unwrap(), idle());
        let (view, _, window) = open(dir.path(), &runtime, cx);
        window.update(|window, cx| {
            view.update(cx, |view, cx| {
                view.show_form(None, "", window, cx);
                view.form.as_mut().unwrap().devices = vec![Device {
                    name: "devbox".into(),
                    system: "linux".into(),
                    online: true,
                }];
            });
        });
        window.run_until_parked();
        click(window, "device-devbox");
        assert!(names(&view, window).is_empty(), "picked, not added");
        click(window, "save-server");
        assert_eq!(names(&view, window), ["devbox"]);
    }

    /// Two services give out the same ids.
    #[gpui::test]
    fn what_the_person_does_is_for_the_server_they_did_it_on(cx: &mut TestAppContext) {
        let (dir, runtime) = (tempfile::tempdir().unwrap(), idle());
        let (view, events, window) = open(dir.path(), &runtime, cx);
        let mut asked = Vec::new();
        for (place, name) in ["one", "two"].into_iter().enumerate() {
            add(&view, name, window);
            answer(&view, place, sessions(session(place as u64)), window);
            let (changes, received) = mpsc::unbounded_channel();
            view.update(window, |view, cx| {
                view.servers.update(cx, |servers, _| {
                    servers.entries[place].changes = changes;
                });
            });
            asked.push(received);
        }
        events.take();
        let ids = window.read(|cx| {
            view.read(cx)
                .sections
                .iter()
                .map(|s| s.id)
                .collect::<Vec<_>>()
        });
        // The first one's rows are out of the way: only the second's draw.
        click(window, "server-one");
        click(window, "watch-w1-t1-hint");
        match &events.take()[..] {
            [ServersEvent::Watch(tab)] => {
                assert_eq!((tab.server, tab.name.as_str()), (ServerId(ids[1]), "two"));
                assert_eq!(tab.endpoint.server(), "two");
                assert_eq!((tab.session.id.as_str(), tab.tab.0.as_str()), ("w1", "t1"));
                assert_eq!(tab.banner, "Watching w1 · Chromium on two");
            }
            other => panic!("{other:?}"),
        }
        click(window, "end-w1-hint");
        let rows = |cx: &VisualTestContext| {
            cx.read(|cx| {
                let sections = &view.read(cx).sections;
                let rows = |s: &Section| s.sessions.read(cx).groups(cx).active.len();
                sections.iter().map(rows).collect::<Vec<_>>()
            })
        };
        assert_eq!(rows(window), [1, 0], "ended on the second alone");
        assert!(asked[0].try_recv().is_err());
        let end = asked[1].try_recv().unwrap();
        assert_eq!(end.change, Change::End("w1".into()));
        assert_eq!(end.session.created_ms, 1, "the very session in the row");
        end.done.send(Err("no".into())).unwrap();
        window.run_until_parked();
        assert_eq!(rows(window), [1, 1], "the row is back");
        assert!(matches!(&events.take()[..], [ServersEvent::Failed(why)] if why == "no"));

        click(window, "remove-two");
        assert!(matches!(events.take()[..], [ServersEvent::Removed(ServerId(id))] if id == ids[1]));
        assert_eq!(servers::load(dir.path()).unwrap().len(), 1);
    }

    #[gpui::test]
    fn a_server_that_fails_says_why_and_takes_another_path(cx: &mut TestAppContext) {
        let (dir, runtime) = (tempfile::tempdir().unwrap(), idle());
        let (view, events, window) = open(dir.path(), &runtime, cx);
        add(&view, "devbox", window);
        answer(&view, 0, sessions(session(0)), window);
        assert!(window.debug_bounds("server-failure").is_none());
        let failure = |needs_path| {
            Answer::Failed(Failure {
                short: "not installed",
                message: "devbox has no clast-browser.".into(),
                needs_path,
                sign_in: false,
            })
        };
        answer(&view, 0, failure(false), window);
        assert!(window.debug_bounds("server-failure").is_some());
        assert!(window.debug_bounds("watch-w1-t1-hint").is_none());
        assert!(window.debug_bounds("server-path").is_none());
        answer(&view, 0, failure(true), window);
        events.take();
        click(window, "server-path");
        window.simulate_input("~/bin/clast-browser");
        window.simulate_keystrokes("enter");
        window.run_until_parked();
        let kept = servers::load(dir.path()).unwrap();
        assert_eq!(kept[0].browser.as_deref(), Some("~/bin/clast-browser"));
        let changed = |events: &Events| {
            assert!(
                matches!(
                    events.take()[..],
                    [ServersEvent::Closed, ServersEvent::Removed(_)]
                        | [ServersEvent::Removed(_), ServersEvent::Closed]
                ),
                "nothing of the old connection shows any longer"
            );
        };
        changed(&events);
        // There is something else, whatever the server says of it.
        answer(&view, 0, failure(false), window);
        click(window, "server-path");
        window.simulate_input("2");
        window.simulate_keystrokes("enter");
        window.run_until_parked();
        let kept = servers::load(dir.path()).unwrap();
        assert_eq!(kept[0].browser.as_deref(), Some("~/bin/clast-browser2"));
        changed(&events);
    }

    #[gpui::test]
    fn opening_the_list_asks_the_servers_that_failed_at_once(cx: &mut TestAppContext) {
        let (dir, runtime) = (tempfile::tempdir().unwrap(), idle());
        let (view, _, window) = open(dir.path(), &runtime, cx);
        for name in ["refused", "fine"] {
            add(&view, name, window);
        }
        let failed = Answer::Failed(Failure {
            short: "can't sign in",
            message: "Permission denied.".into(),
            needs_path: false,
            sign_in: true,
        });
        answer(&view, 0, failed.clone(), window);
        answer(&view, 1, sessions(session(0)), window);
        let servers = view.read_with(window, |view, _| view.servers.clone());
        let asked = |window: &mut VisualTestContext| {
            servers.read_with(window, |servers, _| servers.asked_at_once())
        };
        assert_eq!(asked(window), [false, false]);
        let hint: Hint = Rc::new(|_, _, _, _| unreachable!("nothing is pointed at"));
        let new =
            |cx: &mut Context<ServersView>| ServersView::new(servers.clone(), hint.clone(), cx);
        window.new(new);
        assert_eq!(asked(window), [false, false], "an agent can open that");
        let scroll = ScrollHandle::new();
        let page = |cx: &mut Context<ServersView>| {
            ServersView::for_page(servers.clone(), hint.clone(), scroll, None, cx)
        };
        window.new(page);
        assert_eq!(asked(window), [false, false], "the window made it again");
        servers.read_with(window, |servers, _| servers.try_failed());
        assert_eq!(asked(window), [true, false]);
        // What it said last shows until it answers.
        servers.read_with(window, |servers, _| {
            assert_eq!(servers.entries[0].answer, Some(failed));
        });
    }

    /// It shows only in the app that hosts it, on the server.
    #[gpui::test]
    fn a_space_on_a_server_offers_no_tab_to_watch(cx: &mut TestAppContext) {
        let (dir, runtime) = (tempfile::tempdir().unwrap(), idle());
        let (view, _, window) = open(dir.path(), &runtime, cx);
        add(&view, "devbox", window);
        let space = SessionInfo {
            space: Some("/src/shop".into()),
            ..session(0)
        };
        answer(&view, 0, sessions(space), window);
        assert!(window.debug_bounds("session-w1").is_some());
        assert!(window.debug_bounds("watch-w1-t1-hint").is_none());
    }

    #[gpui::test]
    fn a_change_that_cannot_be_kept_is_not_made(cx: &mut TestAppContext) {
        let (dir, runtime) = (tempfile::tempdir().unwrap(), idle());
        let (view, events, window) = open(dir.path(), &runtime, cx);
        add(&view, "devbox", window);
        events.take();
        // In the way of the file that is written first.
        std::fs::create_dir(dir.path().join("shell-servers.json.new")).unwrap();
        click(window, "remove-devbox");
        assert!(matches!(events.take()[..], [ServersEvent::Failed(_)]));
        add(&view, "other", window);
        assert!(window.read(|cx| view.read(cx).form.as_ref().unwrap().error.is_some()));
        assert_eq!(names(&view, window), ["devbox"]);
    }

    /// Two apps have the same list.
    #[gpui::test]
    fn a_server_that_another_app_changed_is_taken_as_it_is_kept(cx: &mut TestAppContext) {
        let (dir, runtime) = (tempfile::tempdir().unwrap(), idle());
        let (view, _, window) = open(dir.path(), &runtime, cx);
        let elsewhere = |servers: Vec<Server>| {
            servers::change(dir.path(), |kept| {
                *kept = servers;
                Ok(())
            })
            .unwrap();
        };
        let devbox = Server {
            browser: Some("~/bin/clast-browser".into()),
            ..Server::new("devbox")
        };
        elsewhere(vec![devbox.clone()]);
        add(&view, "devbox", window);
        let shown = |window: &mut VisualTestContext| {
            let servers = view.read_with(window, |view, _| view.servers.clone());
            servers.read_with(window, |servers, _| servers.entries[0].server.clone())
        };
        assert_eq!(shown(window), devbox);

        elsewhere(Vec::new());
        let set = view.update(window, |view, cx| {
            view.servers.update(cx, |servers, cx| {
                servers.set_path(servers.entries[0].id, "/opt/clast-browser", cx)
            })
        });
        assert!(set.unwrap_err().contains("removed devbox"));
        assert_eq!(shown(window), devbox, "it would be gone at the next start");
        assert_eq!(servers::load(dir.path()), Ok(Vec::new()));
    }

    #[gpui::test]
    fn a_list_that_cannot_be_read_is_said_and_never_written_over(cx: &mut TestAppContext) {
        let (dir, runtime) = (tempfile::tempdir().unwrap(), idle());
        let file = dir.path().join("shell-servers.json");
        std::fs::write(&file, "{").unwrap();
        let (view, _, window) = open(dir.path(), &runtime, cx);
        assert!(!window.read(|cx| view.read(cx).is_empty(cx)));
        add(&view, "devbox", window);
        assert!(names(&view, window).is_empty());
        assert_eq!(std::fs::read_to_string(file).unwrap(), "{");
    }
}
