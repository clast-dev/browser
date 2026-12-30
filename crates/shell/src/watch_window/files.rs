//! What the pages of the person's own tabs, and of an agent's session they
//! watch, want to save and to read. The service asks this app about each
//! download and each file field, and a card over the page asks the person. The
//! card takes no room from the page, which would lay itself out again.

use std::collections::HashSet;
use std::convert::Infallible;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime};

use clast_browser_sdk::{
    AppAnswer, AppHost, AppRequestEnd, AppWant, Error, Event, LocalEndpoint, SecretValue, Tab,
};
use gpui::{
    App, ClickEvent, Context, EventEmitter, FocusHandle, Global, PathPromptOptions, Pixels, Role,
    SharedString, Task, WeakEntity, Window, canvas, div, prelude::*,
};
use gpui_component::{
    Disableable as _, Icon, Sizable as _,
    button::{Button, ButtonVariants as _},
};
use gpui_kit_assets::IconName;
use tokio::sync::mpsc;
use tokio::time::timeout;

use crate::ui::{RAW_KEYS, theme};

/// The wait before it attaches again after it lost the service, which hangs
/// up on an app that falls behind.
pub(super) const ATTACH_AGAIN: Duration = Duration::from_secs(1);
/// How long the service may take to accept this app.
const ATTACHED_WITHIN: Duration = Duration::from_secs(3);
/// How long a window that nobody watches with waits for the end of a download
/// that can have ended while the connection was lost.
const UNSURE_FOR: Duration = Duration::from_secs(10 * 60);
/// How long a question is on show before its buttons work: a click meant for
/// the one before it, or for the page, answers nothing.
const SETTLED_AFTER: Duration = Duration::from_millis(500);
/// How long the card says that a file was saved.
const SAVED_FOR: Duration = Duration::from_secs(10);
const LOOK_AGAIN: Duration = Duration::from_secs(1);
/// How many downloads that waited too long for an answer the card tells of: a
/// page can offer any number.
const MAX_LATE: usize = 3;
/// How much of a file's name and of a site the card shows.
const MAX_NAME: usize = 48;
const MAX_SITE: usize = 40;
/// Below this height the card has no line of its own for its key.
const LOW_BELOW: f32 = 100.;
/// What it says there of its key.
const KEY: &str = "F6";

/// Whether the system's dialog closes once nobody waits for its answer.
const DIALOG_CLOSES: bool = cfg!(windows);

#[cfg(target_os = "linux")]
const NO_DIALOG: &str =
    "The file dialog did not open. Check that xdg-desktop-portal is installed and runs.";
#[cfg(not(target_os = "linux"))]
const NO_DIALOG: &str = "The file dialog did not open.";

/// What the service tells of a question, by its number for it.
#[derive(Debug, PartialEq)]
pub(super) enum News {
    Asked {
        request: u64,
        tab: Tab,
        /// The origin of the document that asked, `null` for an opaque one.
        origin: String,
        want: AppWant,
        /// The person had the tab, not an agent.
        by_person: bool,
    },
    /// It is over: answered, too late, or its page or its tab went.
    Ended { request: u64, end: AppRequestEnd },
    /// The person's yes was carried out, or that failed.
    Done { request: u64, ok: bool },
    /// The service hung up, which ends every open question. Downloads go on,
    /// but the end of one may not be heard.
    Lost,
}

/// The person's answer to a question of the service.
pub(super) type Answer = (u64, AppAnswer);

/// Makes this app the one that answers for the pages of `session`.
pub(super) async fn attach(endpoint: &LocalEndpoint, session: &str) -> Result<AppHost, Error> {
    let attached = async { AppHost::attach(endpoint.driver().await?, Some(session)).await };
    let attached = timeout(ATTACHED_WITHIN, attached).await;
    attached.unwrap_or_else(|_| Err(Error::Protocol("the service does not answer".into())))
}

/// Passes on what the service asks and what the person answers.
pub(super) async fn relay(
    endpoint: &LocalEndpoint,
    session: &str,
    mut attached: Result<AppHost, Error>,
    mut answers: mpsc::UnboundedReceiver<Answer>,
    tell: impl Fn(News),
) -> Infallible {
    let mut approved = HashSet::new();
    loop {
        match attached {
            Ok(app) => {
                if !follow(app, &mut answers, &mut approved, &tell).await {
                    break;
                }
                tell(News::Lost);
            }
            // The session ended, or the service asks no app.
            Err(error) if error.code().is_some() => break,
            Err(_) => {}
        }
        tokio::time::sleep(ATTACH_AGAIN).await;
        attached = attach(endpoint, session).await;
    }
    std::future::pending().await
}

/// Until the service hangs up. `false` if there is nothing more to follow:
/// nobody can answer any more and no download runs, or the service is too old
/// to say how a download went. Then it refuses all, as it does without an app.
/// `approved` has the downloads this app said yes to, also over an earlier
/// connection: the end of those may have come in between.
pub(super) async fn follow(
    mut app: AppHost,
    answers: &mut mpsc::UnboundedReceiver<Answer>,
    approved: &mut HashSet<u64>,
    tell: &impl Fn(News),
) -> bool {
    let mut answering = true;
    let mut saving = HashSet::new();
    let given_up = tokio::time::sleep(UNSURE_FOR);
    tokio::pin!(given_up);
    while answering || !approved.is_empty() {
        tokio::select! {
            () = &mut given_up, if !answering && saving.is_empty() => break,
            answer = answers.recv(), if answering => {
                let Some((request, answer)) = answer else {
                    answering = false;
                    given_up.as_mut().reset(tokio::time::Instant::now() + UNSURE_FOR);
                    if !approved.is_empty() {
                        // Without a connection its end follows.
                        let _ = app.stop_answering().await;
                    }
                    continue;
                };
                let files = matches!(answer, AppAnswer::Files { .. });
                let saves = matches!(answer, AppAnswer::Save { .. });
                let refuses = answer == AppAnswer::Refuse;
                let taken = match app.answer(request, answer).await {
                    Ok(()) => true,
                    Err(error) if error.code().is_some() => false,
                    // Nobody knows whether it arrived.
                    Err(_) => return true,
                };
                if !taken && !refuses {
                    // An answer the service cannot use leaves the page waiting.
                    let _ = app.answer(request, AppAnswer::Refuse).await;
                }
                if taken && saves {
                    saving.insert(request);
                    approved.insert(request);
                }
                // How a download went comes later, and only if it was taken.
                if files || !taken && !refuses {
                    tell(News::Done { request, ok: taken });
                }
            }
            event = app.next() => match event {
                Ok(Some(Event::AppRequested { by_person: None, .. })) => return false,
                Ok(Some(Event::AppRequested { .. })) if !answering => {}
                Ok(Some(Event::AppRequested { request, want: AppWant::Unknown, .. })) => {
                    let _ = app.answer(request, AppAnswer::Refuse).await;
                }
                Ok(Some(Event::AppRequested {
                    request,
                    tab,
                    origin,
                    want,
                    by_person: Some(by_person),
                    ..
                })) => {
                    let tab = Tab(tab);
                    tell(News::Asked { request, tab, origin, want, by_person });
                }
                Ok(Some(Event::AppRequestEnded { request, reason: end })) => {
                    tell(News::Ended { request, end });
                }
                Ok(Some(Event::AppDownloadEnded { request, saved })) => {
                    // Every app hears of it, also of what another one saved.
                    saving.remove(&request);
                    if approved.remove(&request) {
                        tell(News::Done { request, ok: saved });
                    }
                }
                Ok(Some(_)) => {}
                Ok(None) | Err(_) => return true,
            }
        }
    }
    false
}

struct Item {
    /// The card's number for it. A service that starts again counts anew.
    id: u64,
    /// The service's, for as long as it can answer.
    request: Option<u64>,
    tab: Tab,
    origin: String,
    want: AppWant,
    state: State,
    /// The person does not want to see it until something happens.
    hidden: bool,
    /// What went wrong, though it is not over.
    problem: Option<&'static str>,
    /// Waits for the system's dialog.
    dialog: Option<Task<()>>,
}

#[derive(Debug, PartialEq)]
enum State {
    Asking,
    /// The system's dialog is up for it. It says why once an answer comes to
    /// nothing, where the app cannot close the dialog.
    Dialog {
        over: Option<Why>,
    },
    /// The page is about to get the files.
    Giving,
    Saving(PathBuf),
    Saved(PathBuf),
    Failed(Why),
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum Why {
    Broke,
    /// Nobody answered in time.
    Late,
    /// The page went, or the person said no, while the dialog was up.
    Over,
    /// The watch of the session ended while the dialog was up.
    Left,
}

impl Item {
    fn is_question(&self) -> bool {
        matches!(self.state, State::Asking | State::Dialog { over: None })
    }

    /// Whether the card has something to say of it.
    fn tells(&self) -> bool {
        !self.hidden && !matches!(self.state, State::Giving | State::Dialog { over: Some(_) })
    }

    /// The name of the download, `None` for a file field.
    fn name(&self) -> Option<&str> {
        match &self.want {
            AppWant::Download { filename, .. } => Some(filename),
            _ => None,
        }
    }

    /// Who asks, or where the file is, as for an address the person entered.
    fn site(&self) -> Option<String> {
        let origin = url::Url::parse(&self.origin).ok();
        let url = match &self.want {
            AppWant::Download { url, .. } => url::Url::parse(url).ok(),
            _ => None,
        };
        let url = origin.or(url)?;
        let host = url.host_str()?;
        Some(match url.port() {
            Some(port) => format!("{host}:{port}"),
            None => host.to_owned(),
        })
    }

    fn says(&self) -> String {
        let site = self.site().map(|site| middle(&site, MAX_SITE));
        let Some(name) = self.name().map(|name| middle(name, MAX_NAME)) else {
            let site = site.unwrap_or_else(|| "A page".into());
            let files = match self.want {
                AppWant::Files { multiple: true } => "files",
                _ => "a file",
            };
            return match self.state {
                State::Failed(Why::Over | Why::Left) => {
                    format!("{site} no longer waits for {files}.")
                }
                State::Failed(_) => format!("{site} did not get {files}."),
                _ => format!("{site} asks for {files}."),
            };
        };
        match &self.state {
            State::Asking | State::Dialog { .. } | State::Giving => match site {
                Some(site) => format!("Save “{name}” from {site}?"),
                None => format!("Save “{name}”?"),
            },
            State::Saving(_) => format!("Downloading “{name}”…"),
            State::Saved(path) => {
                let short = |part: &std::ffi::OsStr| middle(&part.to_string_lossy(), MAX_NAME);
                let saved = path.file_name().map(short).unwrap_or_default();
                match path.parent().and_then(Path::file_name) {
                    Some(folder) => format!("“{saved}” is in {}.", short(folder)),
                    None => format!("“{saved}” was saved."),
                }
            }
            State::Failed(Why::Broke) => format!("“{name}” could not be saved."),
            State::Failed(Why::Late) => {
                format!("“{name}” was not saved: the question waited too long for an answer.")
            }
            State::Failed(Why::Over) => {
                format!("“{name}” was not saved: its page no longer offers it.")
            }
            State::Failed(Why::Left) => {
                format!("“{name}” was not saved: the watch of its tab ended.")
            }
        }
    }
}

/// `text` with its middle left out if it is longer than `most`: the end of a
/// file's name says what it is, and the end of a host whose it is.
fn middle(text: &str, most: usize) -> String {
    let length = text.chars().count();
    if length <= most {
        return text.into();
    }
    let kept = most / 2;
    let start: String = text.chars().take(kept).collect();
    let end: String = text.chars().skip(length - kept).collect();
    format!("{start}…{end}")
}

/// Whether `path` is one of `taken`. Windows ignores case in names.
fn reserved(taken: &[PathBuf], path: &Path) -> bool {
    let name = |path: &Path| path.to_string_lossy().to_lowercase();
    taken.iter().any(|taken| name(taken) == name(path))
}

/// Where `name` goes in `folder` without replacing anything, and without
/// taking a name that a running download has.
fn free_name(folder: &Path, name: &str, taken: &[PathBuf]) -> PathBuf {
    let whole = Path::new(name);
    let stem = whole.file_stem().unwrap_or_default().to_string_lossy();
    let extension = whole.extension().map(|end| end.to_string_lossy());
    let extension = extension.map_or_else(String::new, |end| format!(".{end}"));
    (1..)
        .map(|n| match n {
            1 => folder.join(name),
            n => folder.join(format!("{stem} ({n}){extension}")),
        })
        .find(|path| !reserved(taken, path) && path.symlink_metadata().is_err())
        .expect("some number is free")
}

/// The person answered: the page can have the keys again.
pub(super) struct Answered;

/// Whoever saved a file: none takes the name of another's running download.
#[derive(Default)]
struct Savers(Vec<WeakEntity<Files>>);

impl Global for Savers {}

/// The questions of one session's tabs and what came of them, oldest first,
/// with the card that tells of one. They outlast the window that shows them.
pub(super) struct Files {
    items: Vec<Item>,
    last_id: u64,
    answers: Option<mpsc::UnboundedSender<Answer>>,
    /// The person does not watch the session any more.
    stopped: bool,
    /// Where a plain Save goes.
    folder: Option<PathBuf>,
    /// Whether the window shows the tabs now, and the one on show.
    open: bool,
    shown: Option<Tab>,
    /// The person's clicks in the tab on show come from this window.
    drives: bool,
    /// The item the card is about, and since when.
    front_since: Option<(u64, Instant)>,
    /// When the last press on the card began.
    pressed: Option<Instant>,
    /// The focus of the card's buttons, from the first one on. Another item
    /// gets others: a key for one never presses a button of the next.
    stops: [FocusHandle; 3],
    /// The item whose buttons have the keys. No other question takes the place
    /// of one.
    held: Option<u64>,
    came_from: Option<CameFrom>,
    /// Has the keys while the system's dialog opens and is up: what the person
    /// types for it is for nothing in the window.
    waits: FocusHandle,
    /// An answer opens a dialog, and [`Self::waits`] has yet to get the keys.
    wants_keys: bool,
}

/// Where the keys were before the card had them.
struct CameFrom {
    before: FocusHandle,
    /// The view of the whole window, which `before` can leave meanwhile.
    root: FocusHandle,
    /// The buttons that got them.
    stops: [FocusHandle; 3],
}

fn new_stops(cx: &App) -> [FocusHandle; 3] {
    std::array::from_fn(|_| cx.focus_handle().tab_stop(true))
}

impl EventEmitter<Answered> for Files {}

impl Files {
    pub fn new(folder: Option<PathBuf>, cx: &App) -> Self {
        Self {
            items: Vec::new(),
            last_id: 0,
            answers: None,
            stopped: false,
            folder,
            open: false,
            shown: None,
            drives: true,
            front_since: None,
            pressed: None,
            stops: new_stops(cx),
            held: None,
            came_from: None,
            waits: cx.focus_handle(),
            wants_keys: false,
        }
    }

    /// The answers go here from now on.
    pub fn answer_to(&mut self, answers: mpsc::UnboundedSender<Answer>) {
        self.answers = Some(answers);
    }

    /// The window shows the tabs, `shown` among them.
    pub fn show(&mut self, shown: Option<Tab>, cx: &mut Context<Self>) {
        if !self.open || self.shown != shown {
            (self.open, self.shown) = (true, shown);
            cx.notify();
        }
    }

    /// Whether the person has control of the tab on show in this window.
    pub fn drives(&mut self, drives: bool) {
        self.drives = drives;
    }

    /// The window shows something else, or it closed.
    pub fn leave(&mut self) {
        (self.open, self.shown, self.front_since) = (false, None, None);
    }

    /// The person does not watch the session any more. Its open questions are
    /// up to other apps, and its downloads go on.
    pub fn stop(&mut self, cx: &mut Context<Self>) {
        (self.answers, self.stopped) = (None, true);
        for at in (0..self.items.len()).rev() {
            if self.items[at].is_question() {
                self.over(at, Why::Left, cx);
            }
        }
        self.keep_late(0);
        cx.notify();
    }

    /// Whether there is nothing to tell, now or later.
    pub fn is_empty(&self) -> bool {
        self.items.is_empty()
    }

    pub fn has_card(&self) -> bool {
        self.front().is_some()
    }

    /// Whether one of the card's buttons has the keys, or had them until its
    /// question went, or a dialog keeps them from the window.
    pub fn has_keys(&self, window: &Window) -> bool {
        let before = self.came_from.iter().flat_map(|from| &from.stops);
        let mut stops = self.stops.iter().chain(before).chain([&self.waits]);
        stops.any(|stop| stop.is_focused(window))
    }

    /// Gives the keys to the card's first button. With `root`, the view of the
    /// whole window, what has them now gets them back.
    pub fn take_keys(
        &mut self,
        root: Option<FocusHandle>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.come_from(root, window, cx);
        self.stops[0].focus(window, cx);
    }

    /// Keeps the keys from the whole window while a dialog is up. `root` as for
    /// [`Self::take_keys`], unless the card has the keys already.
    pub fn hold_keys(
        &mut self,
        root: Option<FocusHandle>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.has_keys(window) {
            self.come_from(root, window, cx);
        }
        self.waits.focus(window, cx);
    }

    fn come_from(&mut self, root: Option<FocusHandle>, window: &Window, cx: &App) {
        let before = window.focused(cx).zip(root);
        // The whole window takes no keys itself.
        let before = before.filter(|(before, root)| before != root);
        self.came_from = before.map(|(before, root)| CameFrom {
            before,
            root,
            stops: self.stops.clone(),
        });
    }

    /// Whether an answer opens a dialog that the keys have to wait for, with
    /// [`Self::hold_keys`]. It says so once.
    pub fn wants_keys(&mut self) -> bool {
        std::mem::take(&mut self.wants_keys) && self.awaits_dialog()
    }

    /// Whether the keys are still kept for a dialog that closed.
    pub fn holds_for_nothing(&self, window: &Window) -> bool {
        self.waits.is_focused(window) && !self.awaits_dialog()
    }

    /// What has the keys for [`Self::hold_keys`]. The card can go before the
    /// dialog does, so this is not a part of it.
    pub fn key_holder(&self) -> impl IntoElement + use<> {
        div()
            .absolute()
            .key_context(RAW_KEYS)
            .track_focus(&self.waits)
            .on_key_down(|_, _, cx| cx.stop_propagation())
    }

    /// Gives the keys back to what had them before the card. `false` if the
    /// card does not have them from there, or that is gone.
    pub fn give_back(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        let has_keys = self.has_keys(window);
        let from = self.came_from.take().filter(|_| has_keys);
        let from = from.filter(|from| from.root.contains(&from.before, window));
        if let Some(from) = &from {
            from.before.focus(window, cx);
        }
        from.is_some()
    }

    /// Whether `tab` has a question that waits for the person.
    pub fn asks(&self, tab: &Tab) -> bool {
        self.items
            .iter()
            .any(|item| item.tab == *tab && item.is_question())
    }

    pub fn hear(&mut self, news: News, cx: &mut Context<Self>) {
        match news {
            News::Asked {
                request,
                tab,
                origin,
                want,
                by_person,
            } => {
                if self.stopped {
                    return;
                }
                // It comes again after a lost connection if its answer did not
                // arrive.
                self.items.retain(|item| item.request != Some(request));
                self.last_id += 1;
                let id = self.last_id;
                // Only for a click in the page the person sees, and one dialog
                // at a time.
                let by_itself = by_person
                    && self.drives
                    && matches!(want, AppWant::Files { .. })
                    && self.shown.as_ref() == Some(&tab)
                    && !self.has_dialog();
                self.items.push(Item {
                    id,
                    request: Some(request),
                    tab,
                    origin,
                    want,
                    state: State::Asking,
                    hidden: false,
                    problem: None,
                    dialog: None,
                });
                if by_itself {
                    self.ask_with_dialog(id, cx);
                }
            }
            News::Ended { request, end } => {
                let answered = matches!(end, AppRequestEnd::Answered | AppRequestEnd::Refused);
                let why = match end {
                    AppRequestEnd::Timeout => Why::Late,
                    _ => Why::Over,
                };
                match self.at_request(request) {
                    // The person's own answer. Another app's ends a question.
                    Some(at) if answered && !self.items[at].is_question() => {}
                    Some(at) => self.over(at, why, cx),
                    None => {}
                }
            }
            News::Done { request, ok } => {
                if let Some(at) = self.at_request(request) {
                    self.done(at, ok, cx);
                }
            }
            News::Lost => {
                for at in (0..self.items.len()).rev() {
                    let item = &mut self.items[at];
                    if item.request.is_none() {
                        continue;
                    }
                    if matches!(item.state, State::Saving(_)) {
                        // Its end can come while nobody listens.
                        item.hidden = false;
                        item.problem = Some("The app lost track of it. Look in the folder.");
                        continue;
                    }
                    self.over(at, Why::Over, cx);
                }
            }
        }
        cx.notify();
    }

    /// The workspace is gone, and its downloads with it.
    pub fn end(&mut self, cx: &mut Context<Self>) {
        for at in (0..self.items.len()).rev() {
            if self.items[at].request.is_some() {
                self.over(at, Why::Over, cx);
            }
        }
        cx.notify();
    }

    fn at_request(&self, request: u64) -> Option<usize> {
        let asked = |item: &Item| item.request == Some(request);
        self.items.iter().position(asked)
    }

    /// The question at `at` is over without an answer that counted.
    fn over(&mut self, at: usize, why: Why, cx: &mut Context<Self>) {
        let item = &mut self.items[at];
        item.request = None;
        match &mut item.state {
            State::Dialog { over } if !DIALOG_CLOSES => *over = Some(why),
            State::Asking | State::Dialog { .. } if why == Why::Late => {
                self.becomes(at, State::Failed(why), cx);
                self.keep_late(MAX_LATE);
            }
            State::Asking | State::Dialog { .. } | State::Giving => drop(self.items.remove(at)),
            State::Saving(_) => self.becomes(at, State::Failed(Why::Broke), cx),
            State::Saved(_) | State::Failed(_) => {}
        }
    }

    /// Forgets all but the last `most` downloads that nobody answered in time.
    fn keep_late(&mut self, most: usize) {
        let late = |item: &Item| item.state == State::Failed(Why::Late);
        let mut over = self.items.iter().filter(|item| late(item)).count();
        self.items.retain(|item| {
            let goes = late(item) && over > most;
            over -= usize::from(late(item));
            !goes
        });
    }

    fn done(&mut self, at: usize, ok: bool, cx: &mut Context<Self>) {
        let item = &mut self.items[at];
        item.request = None;
        match std::mem::replace(&mut item.state, State::Failed(Why::Broke)) {
            State::Giving if ok => drop(self.items.remove(at)),
            State::Saving(path) if ok => {
                let id = item.id;
                self.becomes(at, State::Saved(path), cx);
                self.drop_saved_later(id, cx);
            }
            _ => self.becomes(at, State::Failed(Why::Broke), cx),
        }
    }

    /// The item at `at` changes, and the card tells of it before the others
    /// that need no answer.
    fn becomes(&mut self, at: usize, state: State, cx: &mut Context<Self>) {
        let mut item = self.items.remove(at);
        item.state = state;
        (item.hidden, item.problem, item.dialog) = (false, None, None);
        // What it says now is new to the person.
        self.front_since.take_if(|(front, _)| *front == item.id);
        self.items.push(item);
        cx.notify();
    }

    fn item(&mut self, id: u64) -> Option<&mut Item> {
        self.items.iter_mut().find(|item| item.id == id)
    }

    fn at(&self, id: u64) -> Option<usize> {
        self.items.iter().position(|item| item.id == id)
    }

    /// The item the card is about. A question goes first, and one of the tab
    /// on show before the others. One the person is at with the keys stays.
    fn front(&self) -> Option<&Item> {
        let mut questions = self.items.iter().filter(|item| item.is_question());
        let here = |item: &&Item| Some(&item.tab) == self.shown.as_ref();
        let held = |item: &&Item| Some(item.id) == self.held;
        (questions.clone().find(held))
            .or_else(|| questions.clone().find(here))
            .or_else(|| questions.next())
            .or_else(|| self.items.iter().rev().find(|item| item.tells()))
    }

    fn says(&self, item: &Item) -> String {
        if !item.is_question() {
            return item.says();
        }
        let all = self.items.iter().filter(|item| item.is_question()).count();
        let more = match all {
            1 => String::new(),
            all => format!(" (1 of {all})"),
        };
        match self.shown.as_ref() == Some(&item.tab) {
            true => format!("{}{more}", item.says()),
            false => format!("Another tab: {}{more}", item.says()),
        }
    }

    /// Takes the word of a saved file down once it was on show for a while.
    fn drop_saved_later(&self, id: u64, cx: &mut Context<Self>) {
        cx.spawn(async move |files, cx| {
            loop {
                cx.background_executor().timer(LOOK_AGAIN).await;
                let waits = files.update(cx, |files, cx| {
                    let at = files.at(id)?;
                    let now = cx.background_executor().now();
                    let read = |(front, since): (u64, Instant)| {
                        front == id && now.duration_since(since) >= SAVED_FOR
                    };
                    if !files.open || !files.front_since.is_some_and(read) {
                        return Some(());
                    }
                    files.items.remove(at);
                    cx.notify();
                    None
                });
                if !matches!(waits, Ok(Some(()))) {
                    return;
                }
            }
        })
        .detach();
    }

    fn answer(&self, id: u64, answer: AppAnswer) {
        let request = self.at(id).and_then(|at| self.items[at].request);
        if let (Some(request), Some(answers)) = (request, &self.answers) {
            answers.send((request, answer)).ok();
        }
    }

    fn refuse(&mut self, id: u64, cx: &mut Context<Self>) {
        self.answer(id, AppAnswer::Refuse);
        if let Some(at) = self.at(id) {
            self.over(at, Why::Over, cx);
        }
        cx.notify();
    }

    /// Takes away what the card says of `id`, until it changes.
    fn dismiss(&mut self, id: u64, cx: &mut Context<Self>) {
        match self.item(id) {
            Some(item) if matches!(item.state, State::Saving(_)) && item.problem.is_none() => {
                item.hidden = true;
            }
            _ => self.items.retain(|item| item.id != id),
        }
        cx.notify();
    }

    /// Where downloads go that still run.
    fn places(&self) -> impl Iterator<Item = PathBuf> {
        self.items.iter().filter_map(|item| match &item.state {
            State::Saving(path) => Some(path.clone()),
            _ => None,
        })
    }

    /// The same for all sessions.
    fn taken(&self, cx: &Context<Self>) -> Vec<PathBuf> {
        let mut taken: Vec<_> = self.places().collect();
        let savers = cx.try_global::<Savers>().into_iter().flat_map(|all| &all.0);
        for other in savers.filter(|other| other.entity_id() != cx.entity_id()) {
            if let Some(other) = other.upgrade() {
                taken.extend(other.read(cx).places());
            }
        }
        taken
    }

    /// Saves a download under a name that is free in the person's folder.
    fn save(&mut self, id: u64, cx: &mut Context<Self>) {
        let Some(folder) = &self.folder else {
            return self.problem(id, "Your Downloads folder is not known. Use Save As…", cx);
        };
        let name = self.at(id).and_then(|at| self.items[at].name());
        let Some(name) = name else { return };
        // If this fails, so does the save, which then says so.
        let _ = std::fs::create_dir_all(folder);
        let path = free_name(folder, name, &self.taken(cx));
        self.save_at(id, path, false, cx);
    }

    fn save_at(&mut self, id: u64, path: PathBuf, replace: bool, cx: &mut Context<Self>) {
        let Some(at) = self.at(id) else { return };
        let Some(text) = path.to_str() else {
            return self.problem(id, "That place has a name that cannot be used.", cx);
        };
        let text = SecretValue(text.to_owned());
        self.answer(
            id,
            AppAnswer::Save {
                path: text,
                replace,
            },
        );
        self.becomes(at, State::Saving(path), cx);
        let this = cx.weak_entity();
        let savers = &mut cx.default_global::<Savers>().0;
        savers.retain(|saver| *saver != this && saver.upgrade().is_some());
        savers.push(this);
    }

    /// `id` stays a question, and the card says why.
    fn problem(&mut self, id: u64, why: &'static str, cx: &mut Context<Self>) {
        if let Some(item) = self.item(id) {
            item.state = State::Asking;
            item.problem = Some(why);
        }
        cx.notify();
    }

    /// Carries out a click on a button of question `id`, unless its press came
    /// too soon to be meant for that, or is the second one of a double-click.
    /// A key is always meant for the button that has the keys.
    fn choose(
        &mut self,
        id: u64,
        click: &ClickEvent,
        act: fn(&mut Self, u64, &mut Context<Self>),
        window: &Window,
        cx: &mut Context<Self>,
    ) {
        let by_key = matches!(click, ClickEvent::Keyboard(_));
        let pressed = match click {
            ClickEvent::Mouse(_) => self.pressed,
            _ => None,
        };
        let pressed = pressed.unwrap_or_else(|| cx.background_executor().now());
        let meant = |(front, since): (u64, Instant)| {
            let settled = pressed.saturating_duration_since(since) >= SETTLED_AFTER;
            front == id && (by_key || settled)
        };
        if click.click_count() < 2 && self.front_since.is_some_and(meant) {
            act(self, id, cx);
            let opened = |item: &mut Item| item.state == State::Dialog { over: None };
            self.wants_keys = self.item(id).is_some_and(opened);
            self.answered(window, cx);
        }
    }

    /// The person is done with the card. Keys that wait for a dialog go back
    /// once that closed.
    fn answered(&mut self, window: &Window, cx: &mut Context<Self>) {
        if !self.wants_keys && !self.waits.is_focused(window) {
            cx.emit(Answered);
        }
        cx.notify();
    }

    /// The buttons under a question.
    fn choices(
        &self,
        item: &Item,
        keys: Option<&'static str>,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let id = item.id;
        let waits = item.state == State::Asking;
        let dialogs = waits && !self.has_dialog();
        // Their ids have the question's: a press on one never ends as a click
        // on the next one's.
        let button = |at: usize, name: &'static str, label: &'static str, enabled: bool, act| {
            Button::new((name, id))
                .track_focus(&self.stops[at])
                .tab_index(at as isize)
                .debug_selector(move || name.to_owned())
                .small()
                .label(label)
                .disabled(!enabled)
                .on_click(cx.listener(move |files, click, window, cx| {
                    files.choose(id, click, act, window, cx);
                }))
        };
        let buttons = match &item.want {
            AppWant::Files { multiple } => {
                let label = match multiple {
                    true => "Choose Files…",
                    false => "Choose File…",
                };
                vec![
                    button(0, "file-no", "Cancel", true, Self::refuse).ghost(),
                    button(1, "file-choose", label, dialogs, Self::ask_with_dialog).primary(),
                ]
            }
            _ => vec![
                button(0, "file-no", "Don’t Save", true, Self::refuse).ghost(),
                button(
                    1,
                    "file-save-as",
                    "Save As…",
                    dialogs,
                    Self::ask_with_dialog,
                ),
                button(2, "file-save", "Save", waits, Self::save).primary(),
            ],
        };
        // From the right: where the line is too short for all, only the key
        // goes below.
        div()
            .flex_none()
            .flex()
            .flex_row_reverse()
            .flex_wrap()
            .items_center()
            .gap(theme::ui(6.))
            .children(buttons.into_iter().rev())
            .children(keys.map(|keys| {
                div()
                    // By what it says, which the tests look for.
                    .debug_selector(move || keys.into())
                    .flex_1()
                    .whitespace_nowrap()
                    .text_color(theme::FG_2)
                    .child(keys)
            }))
    }

    /// Whether a dialog is up whose answer still counts.
    fn has_dialog(&self) -> bool {
        let up = |item: &Item| item.state == State::Dialog { over: None };
        self.items.iter().any(up)
    }

    /// Whether a dialog is up, or on its way, also for a question that is over.
    fn awaits_dialog(&self) -> bool {
        let up = |item: &Item| matches!(item.state, State::Dialog { .. });
        self.items.iter().any(up)
    }

    /// Asks with the system's dialog.
    fn ask_with_dialog(&mut self, id: u64, cx: &mut Context<Self>) {
        if self.has_dialog() {
            return;
        }
        let folder = self.folder.clone().unwrap_or_default();
        let Some(item) = self.item(id) else { return };
        item.state = State::Dialog { over: None };
        item.problem = None;
        let dialog = match &item.want {
            AppWant::Files { multiple } => {
                let chosen = cx.prompt_for_paths(PathPromptOptions {
                    files: true,
                    directories: false,
                    multiple: *multiple,
                    prompt: None,
                });
                cx.spawn(async move |files, cx| {
                    let chosen = chosen.await.ok().and_then(Result::ok);
                    let done = files.update(cx, |files, cx| files.files_chosen(id, chosen, cx));
                    done.ok();
                })
            }
            _ => {
                let chosen = cx.prompt_for_new_path(&folder, item.name());
                let opened = SystemTime::now();
                cx.spawn(async move |files, cx| {
                    let chosen = chosen.await.ok().and_then(Result::ok);
                    let done =
                        files.update(cx, |files, cx| files.place_chosen(id, chosen, opened, cx));
                    done.ok();
                })
            }
        };
        if let Some(item) = self.item(id) {
            item.dialog = Some(dialog);
        }
        cx.notify();
    }

    /// What the person chose in the dialog of `id`, if the page still needs
    /// it. `None` when the dialog did not open or was cancelled.
    fn chosen<T>(
        &mut self,
        id: u64,
        chosen: Option<Option<T>>,
        cx: &mut Context<Self>,
    ) -> Option<T> {
        cx.notify();
        let at = self.at(id)?;
        match (&self.items[at].state, chosen) {
            (State::Dialog { over: Some(why) }, Some(Some(_))) => {
                self.becomes(at, State::Failed(*why), cx);
                None
            }
            (State::Dialog { over: Some(_) }, _) => {
                self.items.remove(at);
                None
            }
            (_, None) => {
                self.problem(id, NO_DIALOG, cx);
                None
            }
            (_, Some(None)) => {
                // The question of a download stands until a no to it.
                self.items[at].state = State::Asking;
                if self.items[at].name().is_none() {
                    self.refuse(id, cx);
                }
                None
            }
            (_, Some(chosen)) => chosen,
        }
    }

    fn files_chosen(
        &mut self,
        id: u64,
        chosen: Option<Option<Vec<PathBuf>>>,
        cx: &mut Context<Self>,
    ) {
        let Some(paths) = self.chosen(id, chosen, cx) else {
            return;
        };
        let text = |path: PathBuf| path.into_os_string().into_string().ok().map(SecretValue);
        match paths.into_iter().map(text).collect::<Option<Vec<_>>>() {
            Some(paths) if !paths.is_empty() => {
                self.answer(id, AppAnswer::Files { paths });
                if let Some(item) = self.item(id) {
                    item.state = State::Giving;
                }
            }
            _ => self.problem(id, "That file cannot be used. Choose another one.", cx),
        }
    }

    fn place_chosen(
        &mut self,
        id: u64,
        chosen: Option<Option<PathBuf>>,
        opened: SystemTime,
        cx: &mut Context<Self>,
    ) {
        let Some(mut path) = self.chosen(id, chosen, cx) else {
            return;
        };
        // The dialog asks before it gives the name of a file that is there. One
        // that came while it was up may have come after that, and one that is
        // on its way it does not know.
        let changed = changed_at(&path);
        let taken = self.taken(cx);
        if (changed.is_some_and(|changed| changed >= opened) || reserved(&taken, &path))
            && let (Some(folder), Some(name)) = (path.parent(), path.file_name())
        {
            path = free_name(folder, &name.to_string_lossy(), &taken);
            return self.save_at(id, path, false, cx);
        }
        self.save_at(id, path, changed.is_some(), cx);
    }
}

/// When a file came to `path` or changed there, or `None` if there is none.
fn changed_at(path: &Path) -> Option<SystemTime> {
    let there = path.symlink_metadata().ok()?;
    let times = [there.modified().ok(), there.created().ok()];
    // A finished download is moved here, which keeps its other times.
    #[cfg(unix)]
    let moved = {
        use std::os::unix::fs::MetadataExt as _;
        let nanos = Duration::from_nanos(there.ctime_nsec().unsigned_abs());
        let since = Duration::from_secs(there.ctime().unsigned_abs()) + nanos;
        Some(SystemTime::UNIX_EPOCH + since)
    };
    #[cfg(not(unix))]
    let moved = None;
    let latest = times.into_iter().chain([moved]).flatten().max();
    Some(latest.unwrap_or(SystemTime::UNIX_EPOCH))
}

impl Render for Files {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        // It takes no pointer beside the card.
        let place = div()
            .absolute()
            .top(theme::ui(8.))
            .left(theme::ui(8.))
            .right(theme::ui(8.))
            .bottom(theme::ui(8.))
            .flex()
            .justify_end()
            .items_start()
            .text_color(theme::FG)
            .text_size(theme::ui(theme::TEXT_SM));
        // How high the card can be, as last drawn.
        let room = window.use_keyed_state("file-room", cx, |_, _| Pixels::MAX);
        let low = *room.read(cx) < theme::ui(LOW_BELOW);
        let measured = canvas(
            move |bounds, window, cx| {
                let height = bounds.size.height;
                if *room.read(cx) != height {
                    window.defer(cx, move |_, cx| {
                        room.update(cx, |room, cx| {
                            *room = height;
                            cx.notify();
                        });
                    });
                }
            },
            |_, (), _, _| {},
        );
        let place = place.child(measured.absolute().inset_0());
        if !self.has_keys(window) {
            (self.came_from, self.held) = (None, None);
        }
        let front = self.front().map(|item| item.id);
        if front != self.front_since.map(|(id, _)| id) {
            let now = cx.background_executor().now();
            self.front_since = front.map(|id| (id, now));
            self.stops = new_stops(cx);
        }
        let mut stops = self.stops.iter().chain([&self.waits]);
        let has_keys = stops.any(|stop| stop.is_focused(window));
        self.held = front.filter(|_| has_keys);
        let Some(item) = self.front() else {
            return place;
        };
        let (id, download) = (item.id, item.name().is_some());
        let question = item.is_question();
        let failed = matches!(item.state, State::Failed(_));
        let icon = match (&item.state, download) {
            (State::Failed(_), _) => IconName::TriangleAlert,
            (State::Saved(_), _) => IconName::Check,
            (_, true) => IconName::Download,
            (_, false) => IconName::File,
        };
        let says = SharedString::from(self.says(item));
        let keys = match has_keys {
            true => "F6 to go back",
            false => "F6 to answer",
        };
        let icon = match question && low {
            true => div()
                .debug_selector(|| KEY.into())
                .flex_none()
                .text_color(theme::FG_2)
                .child(KEY)
                .into_any_element(),
            false => Icon::new(icon)
                .size(theme::ui(16.))
                .flex_none()
                .text_color(if failed { theme::NEGATIVE } else { theme::FG_2 })
                .into_any_element(),
        };
        let dismiss = Button::new(("file-dismiss", id))
            .track_focus(&self.stops[0])
            .ghost()
            .xsmall()
            .icon(IconName::Close)
            .accessibility_label("Close message")
            .on_click(cx.listener(move |files, _, window, cx| {
                files.dismiss(id, cx);
                files.answered(window, cx);
            }));
        // The text gives way, so the smallest window keeps the buttons.
        let line = div()
            .min_h_0()
            .flex()
            .items_start()
            .gap(theme::ui(8.))
            .child(icon)
            .child(
                div()
                    .id(("file-text", id))
                    .debug_selector(|| "file-text".into())
                    .flex_1()
                    .min_w_0()
                    .max_h_full()
                    .overflow_y_scroll()
                    .child(says.clone())
                    .children(
                        (item.problem).map(|why| div().text_color(theme::NEGATIVE).child(why)),
                    ),
            )
            .when(!question, |line| line.child(dismiss));
        let saved = match &item.state {
            State::Saved(path) => Some(path.clone()),
            _ => None,
        };
        let label = match question {
            true => format!("{says} {keys}.").into(),
            false => says,
        };
        let card = div()
            .id(("file-card", id))
            .debug_selector(|| "file-card".into())
            // Tab takes the buttons in their own order.
            .tab_group()
            .role(Role::Alert)
            .aria_label(label)
            .occlude()
            // One held since the page had the keys is no answer.
            .capture_key_down(|event, _, cx| {
                if event.is_held && matches!(event.keystroke.key.as_str(), "enter" | "space") {
                    cx.stop_propagation();
                }
            })
            .capture_any_mouse_down(cx.listener(|files, _, _, cx| {
                files.pressed = Some(cx.background_executor().now());
            }))
            .min_w_0()
            .max_h_full()
            .w(theme::ui(340.))
            .p(theme::ui(10.))
            .flex()
            .flex_col()
            .gap(theme::ui(8.))
            .rounded(theme::RADIUS_MD)
            .border_1()
            .border_color(theme::LINE_STRONG)
            .bg(theme::SURFACE)
            .shadow_md()
            .child(line)
            .when(question, |card| {
                card.child(self.choices(item, (!low).then_some(keys), cx))
            })
            .when_some(saved, |card, path| {
                let show = Button::new(("file-show", id))
                    .track_focus(&self.stops[1])
                    .small()
                    .label("Show in Folder")
                    .on_click(cx.listener(move |files, click, window, cx| {
                        cx.reveal_path(&path);
                        if matches!(click, ClickEvent::Keyboard(_)) {
                            files.answered(window, cx);
                        }
                    }));
                // Not where Save was: a second click would press it.
                card.child(div().flex_none().flex().child(show))
            });
        place.child(card)
    }
}

#[cfg(test)]
impl Files {
    /// What the card says, or nothing.
    pub fn line(&self) -> String {
        self.front().map(|item| self.says(item)).unwrap_or_default()
    }

    /// A download that the person said yes to goes to `path`.
    pub fn pretend_saving(&mut self, request: u64, path: PathBuf, cx: &mut Context<Self>) {
        let (url, filename) = ("blob:".into(), "a.pdf".into());
        self.hear(
            News::Asked {
                request,
                tab: Tab("t0".into()),
                origin: "null".into(),
                want: AppWant::Download { url, filename },
                by_person: true,
            },
            cx,
        );
        self.save_at(self.last_id, path, false, cx);
    }
}

#[cfg(test)]
mod tests {
    use gpui::{Entity, TestAppContext};

    use super::*;

    #[test]
    fn a_taken_name_gets_a_number() {
        let folder = tempfile::tempdir().unwrap();
        let folder = folder.path();
        let free = |name: &str, taken: &[PathBuf]| {
            let path = free_name(folder, name, taken);
            path.file_name().unwrap().to_str().unwrap().to_owned()
        };
        assert_eq!(free("report.pdf", &[]), "report.pdf");
        std::fs::write(folder.join("report.pdf"), "").unwrap();
        assert_eq!(free("report.pdf", &[]), "report (2).pdf");
        let running = [folder.join("Report (2).PDF")];
        assert_eq!(free("report.pdf", &running), "report (3).pdf");
        std::fs::write(folder.join(".env"), "").unwrap();
        assert_eq!(free(".env", &[]), ".env (2)");
    }

    /// The questions of tabs `t1` and `t2`, with `t1` on show.
    struct Card<'a> {
        files: Entity<Files>,
        answered: mpsc::UnboundedReceiver<Answer>,
        folder: tempfile::TempDir,
        cx: &'a mut TestAppContext,
    }

    fn card(cx: &mut TestAppContext) -> Card<'_> {
        let folder = tempfile::tempdir().unwrap();
        let (answers, answered) = mpsc::unbounded_channel();
        let files = cx.new(|cx| {
            let mut files = Files::new(Some(folder.path().to_owned()), cx);
            files.answer_to(answers);
            files.show(Some(Tab("t1".into())), cx);
            files
        });
        Card {
            files,
            answered,
            folder,
            cx,
        }
    }

    fn save(path: &Path, replace: bool) -> AppAnswer {
        let path = SecretValue(path.to_str().unwrap().into());
        AppAnswer::Save { path, replace }
    }

    impl Card<'_> {
        fn hear(&mut self, news: News) {
            self.files.update(self.cx, |files, cx| files.hear(news, cx));
            self.cx.run_until_parked();
        }

        fn asks(&mut self, request: u64, tab: &str, want: AppWant) {
            self.asks_for(request, tab, want, true);
        }

        fn asks_for(&mut self, request: u64, tab: &str, want: AppWant, by_person: bool) {
            let (tab, origin) = (Tab(tab.into()), "https://shop.example".into());
            self.hear(News::Asked {
                request,
                tab,
                origin,
                want,
                by_person,
            });
        }

        fn download(&mut self, request: u64, tab: &str, name: &str) {
            let (url, filename) = ("https://cdn.example:8443/file".into(), name.into());
            self.asks(request, tab, AppWant::Download { url, filename });
        }

        fn says(&mut self) -> String {
            self.files.read_with(self.cx, |files, _| files.line())
        }

        /// The person clicks a button of the card.
        fn click(&mut self, act: fn(&mut Files, u64, &mut Context<Files>)) {
            self.files.update(self.cx, |files, cx| {
                let id = files.front().expect("a card").id;
                act(files, id, cx);
            });
            self.cx.run_until_parked();
        }

        fn answers(&mut self) -> Vec<Answer> {
            std::iter::from_fn(|| self.answered.try_recv().ok()).collect()
        }
    }

    #[gpui::test]
    fn the_card_asks_for_the_shown_tab_and_tells_how_it_went(cx: &mut TestAppContext) {
        let mut card = card(cx);
        card.download(1, "t2", "a.pdf");
        assert_eq!(card.says(), "Another tab: Save “a.pdf” from shop.example?");
        card.download(2, "t1", "b.pdf");
        card.download(3, "t1", "b.pdf");
        assert_eq!(card.says(), "Save “b.pdf” from shop.example? (1 of 3)");

        // Both go to the folder at once, and none replaces the other.
        card.click(Files::save);
        card.click(Files::save);
        let folder = card.folder.path().to_owned();
        let (first, second) = (folder.join("b.pdf"), folder.join("b (2).pdf"));
        assert_eq!(
            card.answers(),
            [(2, save(&first, false)), (3, save(&second, false))]
        );
        card.click(Files::refuse);
        assert_eq!(card.answers(), [(1, AppAnswer::Refuse)]);
        assert_eq!(card.says(), "Downloading “b.pdf”…");
        card.click(Files::dismiss);
        card.click(Files::dismiss);
        assert_eq!(card.says(), "", "the person took both away");
        let name = folder.file_name().unwrap().to_str().unwrap().to_owned();
        card.hear(News::Done {
            request: 3,
            ok: true,
        });
        assert_eq!(card.says(), format!("“b (2).pdf” is in {name}."));
        card.hear(News::Done {
            request: 2,
            ok: false,
        });
        assert_eq!(card.says(), "“b.pdf” could not be saved.");
        card.click(Files::dismiss);
        assert_eq!(card.says(), format!("“b (2).pdf” is in {name}."));
    }

    #[gpui::test]
    fn a_question_that_ends_says_so_only_where_something_was_lost(cx: &mut TestAppContext) {
        let mut card = card(cx);
        let ended = |request, end| News::Ended { request, end };
        card.download(1, "t1", "a.pdf");
        card.hear(ended(1, AppRequestEnd::Cancelled));
        assert_eq!(card.says(), "", "its page went");
        card.download(2, "t1", "a.pdf");
        card.hear(ended(2, AppRequestEnd::Timeout));
        let late = "“a.pdf” was not saved: the question waited too long for an answer.";
        assert_eq!(card.says(), late);
        card.click(Files::dismiss);

        card.download(3, "t1", "a.pdf");
        card.hear(ended(3, AppRequestEnd::Refused));
        assert_eq!(card.says(), "", "another app answered");

        // The service hangs up, but the download goes on.
        card.download(4, "t1", "a.pdf");
        card.click(Files::save);
        card.hear(ended(4, AppRequestEnd::Answered));
        card.download(5, "t1", "b.pdf");
        card.hear(News::Lost);
        assert_eq!(card.says(), "Downloading “a.pdf”…");
        card.hear(News::Done {
            request: 4,
            ok: true,
        });
        assert!(card.says().starts_with("“a.pdf” is in "));

        card.click(Files::dismiss);

        // Nobody may ever hear of its end, so the person can take it away.
        card.download(6, "t1", "a.pdf");
        card.click(Files::save);
        card.click(Files::dismiss);
        assert_eq!(card.says(), "");
        card.hear(News::Lost);
        assert_eq!(card.says(), "Downloading “a.pdf”…");
        card.click(Files::dismiss);
        assert!(card.files.read_with(card.cx, |files, _| files.is_empty()));

        // Its answer did not arrive, so the service asks again.
        card.download(7, "t1", "e.pdf");
        card.click(Files::save);
        card.hear(News::Lost);
        card.download(7, "t1", "e.pdf");
        assert_eq!(card.says(), "Save “e.pdf” from shop.example?");
        card.click(Files::refuse);
        assert!(card.files.read_with(card.cx, |files, _| files.is_empty()));

        // It stops. A new one counts from the start.
        card.download(1, "t1", "c.pdf");
        card.click(Files::save);
        card.files.update(card.cx, |files, cx| files.end(cx));
        assert_eq!(card.says(), "“c.pdf” could not be saved.");
        card.download(1, "t1", "d.pdf");
        card.hear(ended(1, AppRequestEnd::Cancelled));
        assert_eq!(card.says(), "“c.pdf” could not be saved.");
    }

    #[gpui::test]
    fn only_a_click_in_the_shown_page_opens_the_dialog_by_itself(cx: &mut TestAppContext) {
        let mut card = card(cx);
        let files = |multiple| AppWant::Files { multiple };
        card.asks(1, "t2", files(true));
        assert!(!card.cx.did_prompt_for_paths());
        assert_eq!(card.says(), "Another tab: shop.example asks for files.");
        card.asks_for(9, "t1", files(false), false);
        assert!(!card.cx.did_prompt_for_paths(), "an agent's click");
        card.click(Files::refuse);
        assert_eq!(card.answers(), [(9, AppAnswer::Refuse)]);
        card.asks(2, "t1", files(false));
        assert!(card.cx.did_prompt_for_paths());
        card.cx.simulate_path_prompt_response(|options| {
            assert!(options.files && !options.multiple && !options.directories);
            None
        });
        card.cx.run_until_parked();
        assert_eq!(
            card.answers(),
            [(2, AppAnswer::Refuse)],
            "the page hears of it"
        );

        card.click(Files::ask_with_dialog);
        card.asks(3, "t1", files(false));
        let paths = [card.folder.path().join("a"), card.folder.path().join("b")];
        let chosen = paths.to_vec();
        card.cx.simulate_path_prompt_response(|options| {
            assert!(options.multiple);
            Some(chosen)
        });
        card.cx.run_until_parked();
        assert!(!card.cx.did_prompt_for_paths(), "one dialog at a time");
        let text = |path: &PathBuf| SecretValue(path.to_str().unwrap().into());
        let paths = paths.iter().map(text).collect();
        assert_eq!(card.answers(), [(1, AppAnswer::Files { paths })]);
        card.hear(News::Done {
            request: 1,
            ok: true,
        });
        assert_eq!(card.says(), "shop.example asks for a file.");

        // The app cannot close a dialog that nobody needs any more, and it
        // holds up no other.
        card.click(Files::ask_with_dialog);
        card.click(Files::refuse);
        assert_eq!(card.answers(), [(3, AppAnswer::Refuse)]);
        assert_eq!(card.says(), "");
        card.asks(4, "t1", files(false));
        let path = card.folder.path().join("a");
        // Windows closes the first one, so nobody hears its answer.
        for _ in 0..2 {
            let path = path.clone();
            card.cx.simulate_path_prompt_response(|_| Some(vec![path]));
            card.cx.run_until_parked();
        }
        let paths = vec![SecretValue(path.to_str().unwrap().into())];
        assert_eq!(card.answers(), [(4, AppAnswer::Files { paths })]);
        card.hear(News::Done {
            request: 4,
            ok: true,
        });
        let stray = match DIALOG_CLOSES {
            true => "",
            false => "shop.example no longer waits for a file.",
        };
        assert_eq!(card.says(), stray);
    }

    #[gpui::test]
    fn save_as_replaces_only_what_the_dialog_asked_about(cx: &mut TestAppContext) {
        let mut card = card(cx);
        card.download(1, "t1", "a.pdf");
        card.click(Files::ask_with_dialog);
        card.cx.simulate_new_path_selection(|_| None);
        card.cx.run_until_parked();
        assert_eq!(card.answers(), []);
        assert_eq!(card.says(), "Save “a.pdf” from shop.example?");
        let there = card.folder.path().join("there.pdf");
        std::fs::write(&there, "").unwrap();
        for (request, name, replace) in [(1, "new.pdf", false), (2, "there.pdf", true)] {
            card.click(Files::ask_with_dialog);
            let path = card.folder.path().join(name);
            let chosen = path.clone();
            card.cx.simulate_new_path_selection(|_| Some(chosen));
            card.cx.run_until_parked();
            assert_eq!(card.answers(), [(request, save(&path, replace))]);
            card.download(2, "t1", "b.pdf");
        }

        // A file that comes while the dialog is up stays.
        card.click(Files::ask_with_dialog);
        let taken = card.folder.path().join("late.pdf");
        // Longer than a file system's clock takes for a step.
        std::thread::sleep(Duration::from_millis(50));
        std::fs::write(&taken, "").unwrap();
        card.cx.simulate_new_path_selection(|_| Some(taken));
        card.cx.run_until_parked();
        let free = card.folder.path().join("late (2).pdf");
        assert_eq!(card.answers(), [(2, save(&free, false))]);

        // The dialog does not know of a download on its way there.
        card.download(3, "t1", "c.pdf");
        card.click(Files::ask_with_dialog);
        card.cx.simulate_new_path_selection(|_| Some(free));
        card.cx.run_until_parked();
        let free = card.folder.path().join("late (2) (2).pdf");
        assert_eq!(card.answers(), [(3, save(&free, false))]);
    }

    #[gpui::test]
    fn a_dialog_that_was_up_too_long_says_so(cx: &mut TestAppContext) {
        let mut card = card(cx);
        card.download(1, "t1", "a.pdf");
        card.click(Files::ask_with_dialog);
        card.hear(News::Ended {
            request: 1,
            end: AppRequestEnd::Timeout,
        });
        let path = card.folder.path().join("a.pdf");
        card.cx.simulate_new_path_selection(|_| Some(path));
        card.cx.run_until_parked();
        assert_eq!(card.answers(), []);
        let late = "“a.pdf” was not saved: the question waited too long for an answer.";
        assert_eq!(card.says(), late);
    }

    #[gpui::test]
    fn a_page_cannot_fill_the_card_with_questions_nobody_answered(cx: &mut TestAppContext) {
        let mut card = card(cx);
        card.download(1, "t1", "wanted.pdf");
        card.click(Files::save);
        for request in 2..20 {
            card.download(request, "t1", &format!("{request}.pdf"));
            let end = AppRequestEnd::Timeout;
            card.hear(News::Ended { request, end });
        }
        assert!(card.says().starts_with("“19.pdf” was not saved"));
        let count = |card: &mut Card| card.files.read_with(card.cx, |files, _| files.items.len());
        assert_eq!(count(&mut card), 1 + MAX_LATE);
        card.files.update(card.cx, |files, cx| files.stop(cx));
        assert_eq!(count(&mut card), 1, "the download goes on");
    }

    #[gpui::test]
    fn questions_end_with_the_watch_and_downloads_do_not(cx: &mut TestAppContext) {
        let mut card = card(cx);
        card.download(1, "t1", "a.pdf");
        card.click(Files::save);
        card.download(2, "t1", "b.pdf");
        card.download(3, "t1", "c.pdf");
        card.click(Files::ask_with_dialog);
        card.answers();
        card.files.update(card.cx, |files, cx| files.stop(cx));
        card.download(4, "t1", "late.pdf");
        assert_eq!(card.says(), "Downloading “a.pdf”…");
        assert_eq!(card.answers(), []);
        if !DIALOG_CLOSES {
            let path = card.folder.path().join("b.pdf");
            card.cx.simulate_new_path_selection(|_| Some(path));
            card.cx.run_until_parked();
            let why = "“b.pdf” was not saved: the watch of its tab ended.";
            assert_eq!(card.says(), why);
            card.click(Files::dismiss);
        }

        // Another session's download takes another name.
        let folder = card.folder.path().to_owned();
        let other = card.cx.new(|cx| Files::new(Some(folder.clone()), cx));
        let taken = other.update(card.cx, |other, cx| other.taken(cx));
        assert_eq!(taken, [folder.join("a.pdf")]);
        card.hear(News::Done {
            request: 1,
            ok: true,
        });
        assert!(card.says().starts_with("“a.pdf” is in "));
        assert!(!card.files.read_with(card.cx, |files, _| files.is_empty()));
        card.click(Files::dismiss);
        assert!(card.files.read_with(card.cx, |files, _| files.is_empty()));
    }

    #[test]
    fn an_entered_address_names_the_site_of_the_file() {
        let mut item = Item {
            id: 1,
            request: None,
            tab: Tab("t1".into()),
            origin: "null".into(),
            want: AppWant::Download {
                url: "http://127.0.0.1:8080/a.pdf".into(),
                filename: "a.pdf".into(),
            },
            state: State::Asking,
            hidden: false,
            problem: None,
            dialog: None,
        };
        assert_eq!(item.says(), "Save “a.pdf” from 127.0.0.1:8080?");
        item.want = AppWant::Files { multiple: false };
        assert_eq!(item.says(), "A page asks for a file.");
        item.origin = format!("https://bank.example.{}.evil.example", "a".repeat(80));
        assert!(
            item.says().contains("….evil.example ") || item.says().contains(".evil.example asks")
        );
    }
}
