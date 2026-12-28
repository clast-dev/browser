//! What the pages of the person's own tabs want to save and to read. The
//! service asks this app about each download and each file field, and a card
//! over the page asks the person. The card takes no room from the page, which
//! would lay itself out again.

use std::convert::Infallible;
use std::path::{Path, PathBuf};
use std::time::Duration;

use clast_browser_sdk::{
    AppAnswer, AppHost, AppRequestEnd, AppWant, Endpoint, Error, Event, SecretValue, Tab,
};
use gpui::{Context, EventEmitter, PathPromptOptions, Role, SharedString, Window, div, prelude::*};
use gpui_component::{
    Disableable as _, Icon, Sizable as _,
    button::{Button, ButtonVariants as _},
};
use gpui_kit_assets::IconName;
use tokio::sync::mpsc;

use crate::ui::theme;

/// The wait before it attaches again after it lost the service, which hangs
/// up on an app that falls behind.
const ATTACH_AGAIN: Duration = Duration::from_secs(1);
/// How long the card says that a file was saved.
const SAVED_FOR: Duration = Duration::from_secs(10);
/// How much of a file's name and of a site the card shows.
const MAX_NAME: usize = 60;
const MAX_SITE: usize = 48;

#[cfg(target_os = "linux")]
const NO_DIALOG: &str = "The file dialog did not open. It needs xdg-desktop-portal.";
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
    },
    /// It is over without the person's answer. `late` if that took too long,
    /// else its page or its tab went.
    Ended { request: u64, late: bool },
    /// The person's yes was carried out, or that failed.
    Done { request: u64, ok: bool },
    /// Nothing more comes of what was asked so far.
    Lost,
}

/// The person's answer to a question of the service.
pub(super) type Answer = (u64, AppAnswer);

/// Makes this app the one that answers for the pages of `session`.
pub(super) async fn attach(endpoint: &Endpoint, session: &str) -> Result<AppHost, Error> {
    AppHost::attach(endpoint.for_person().await?, Some(session)).await
}

/// Passes on what the service asks and what the person answers.
pub(super) async fn relay(
    endpoint: &Endpoint,
    session: &str,
    mut attached: Result<AppHost, Error>,
    mut answers: mpsc::UnboundedReceiver<Answer>,
    tell: impl Fn(News),
) -> Infallible {
    loop {
        match attached {
            Ok(app) => {
                if !follow(app, &mut answers, &tell).await {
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

/// Until the service hangs up. `false` if it is too old to say how a download
/// went: then it refuses all, as it does without an app.
async fn follow(
    mut app: AppHost,
    answers: &mut mpsc::UnboundedReceiver<Answer>,
    tell: &impl Fn(News),
) -> bool {
    loop {
        tokio::select! {
            Some((request, answer)) = answers.recv() => {
                let files = matches!(answer, AppAnswer::Files { .. });
                let refuses = answer == AppAnswer::Refuse;
                let taken = app.answer(request, answer).await.is_ok();
                if !taken && !refuses {
                    // An answer the service cannot use leaves the page waiting.
                    let _ = app.answer(request, AppAnswer::Refuse).await;
                }
                // How a download went comes later, and only if it was taken.
                if files || !taken && !refuses {
                    tell(News::Done { request, ok: taken });
                }
            }
            event = app.next() => match event {
                Ok(Some(Event::AppRequested { by_person: None, .. })) => return false,
                Ok(Some(Event::AppRequested { request, want: AppWant::Unknown, .. })) => {
                    let _ = app.answer(request, AppAnswer::Refuse).await;
                }
                Ok(Some(Event::AppRequested { request, tab, origin, want, .. })) => {
                    tell(News::Asked { request, tab: Tab(tab), origin, want });
                }
                Ok(Some(Event::AppRequestEnded { request, reason })) => match reason {
                    AppRequestEnd::Answered | AppRequestEnd::Refused => {}
                    reason => {
                        let late = reason == AppRequestEnd::Timeout;
                        tell(News::Ended { request, late });
                    }
                },
                Ok(Some(Event::AppDownloadEnded { request, saved })) => {
                    tell(News::Done { request, ok: saved });
                }
                Ok(Some(_)) => {}
                Ok(None) | Err(_) => return true,
            }
        }
    }
}

/// Where the person keeps downloads.
pub(super) fn downloads() -> Option<PathBuf> {
    let home = std::env::home_dir().filter(|home| home.is_absolute())?;
    let config = std::env::var_os("XDG_CONFIG_HOME").map(PathBuf::from);
    let config = config.filter(|config| config.is_absolute());
    let config = config.unwrap_or_else(|| home.join(".config"));
    let named = std::fs::read_to_string(config.join("user-dirs.dirs")).unwrap_or_default();
    Some(named_folder(&home, &named).unwrap_or_else(|| home.join("Downloads")))
}

/// The folder a Linux desktop's `user-dirs.dirs` names for downloads, which
/// has the person's language: `XDG_DOWNLOAD_DIR="$HOME/Téléchargements"`.
fn named_folder(home: &Path, user_dirs: &str) -> Option<PathBuf> {
    let mut lines = user_dirs.lines();
    let value = lines.find_map(|line| line.trim().strip_prefix("XDG_DOWNLOAD_DIR="))?;
    let value = value.trim().strip_prefix('"')?.strip_suffix('"')?;
    let folder = match value.strip_prefix("$HOME") {
        Some(below) => home.join(below.trim_start_matches('/')),
        None => PathBuf::from(value),
    };
    folder.is_absolute().then_some(folder)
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
    /// Why the person's last answer came to nothing.
    problem: Option<&'static str>,
}

#[derive(Debug, PartialEq)]
enum State {
    Asking,
    /// The system's dialog is up for it. `over` once the page needs no answer
    /// any more: the app cannot close the dialog.
    Dialog {
        over: bool,
    },
    /// The page is about to get the files.
    Giving,
    /// `None` until its name is found.
    Saving(Option<PathBuf>),
    Saved(PathBuf),
    Failed(Why),
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum Why {
    Broke,
    /// Nobody answered in time.
    Late,
    /// The page went, or stopped waiting, while the dialog was up.
    Over,
}

impl Item {
    fn is_question(&self) -> bool {
        self.state == State::Asking || self.state == State::Dialog { over: false }
    }

    /// Whether the card has something to say of it.
    fn tells(&self) -> bool {
        !self.hidden && !matches!(self.state, State::Giving | State::Dialog { over: true })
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
                State::Failed(Why::Over) => format!("{site} no longer waits for {files}."),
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

/// The questions of the person's own tabs and what came of them, oldest first,
/// with the card that tells of one. They outlast the window that shows them.
pub(super) struct Files {
    items: Vec<Item>,
    last_id: u64,
    answers: Option<mpsc::UnboundedSender<Answer>>,
    /// Where a plain Save goes.
    folder: Option<PathBuf>,
    /// Whether the window shows the tabs now, and the one on show.
    open: bool,
    shown: Option<Tab>,
}

impl EventEmitter<Answered> for Files {}

impl Files {
    pub fn new(folder: Option<PathBuf>) -> Self {
        Self {
            items: Vec::new(),
            last_id: 0,
            answers: None,
            folder,
            open: false,
            shown: None,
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

    /// The window shows something else, or it closed.
    pub fn leave(&mut self) {
        (self.open, self.shown) = (false, None);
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
            } => {
                self.last_id += 1;
                let id = self.last_id;
                // Only for a click in the page the person sees, and one dialog
                // at a time.
                let by_itself = matches!(want, AppWant::Files { .. })
                    && self.open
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
                });
                if by_itself {
                    self.ask_with_dialog(id, cx);
                }
            }
            News::Ended { request, late } => {
                if let Some(at) = self.at_request(request) {
                    self.over(at, late, cx);
                }
            }
            News::Done { request, ok } => {
                if let Some(at) = self.at_request(request) {
                    self.done(at, ok, cx);
                }
            }
            News::Lost => {
                for at in (0..self.items.len()).rev() {
                    if self.items[at].request.take().is_some() {
                        self.over(at, false, cx);
                    }
                }
            }
        }
        cx.notify();
    }

    fn at_request(&self, request: u64) -> Option<usize> {
        let asked = |item: &Item| item.request == Some(request);
        self.items.iter().position(asked)
    }

    /// The question at `at` is over without an answer that counted.
    fn over(&mut self, at: usize, late: bool, cx: &mut Context<Self>) {
        let item = &mut self.items[at];
        item.request = None;
        let download = item.name().is_some();
        match &mut item.state {
            State::Asking if late && download => {
                self.becomes(at, State::Failed(Why::Late), cx);
            }
            State::Asking | State::Giving => drop(self.items.remove(at)),
            State::Dialog { over } => *over = true,
            State::Saving(_) => self.becomes(at, State::Failed(Why::Broke), cx),
            State::Saved(_) | State::Failed(_) => {}
        }
    }

    fn done(&mut self, at: usize, ok: bool, cx: &mut Context<Self>) {
        let item = &mut self.items[at];
        item.request = None;
        match std::mem::replace(&mut item.state, State::Failed(Why::Broke)) {
            State::Giving if ok => drop(self.items.remove(at)),
            State::Saving(Some(path)) if ok => {
                // One word of this kind is enough to read and to dismiss.
                let id = item.id;
                let saved = |item: &Item| matches!(item.state, State::Saved(_));
                self.items.retain(|item| !saved(item));
                let at = self.items.iter().position(|item| item.id == id);
                self.becomes(at.expect("it is not saved yet"), State::Saved(path), cx);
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
        (item.hidden, item.problem) = (false, None);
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
    /// on show before the others.
    fn front(&self) -> Option<&Item> {
        let mut questions = self.items.iter().filter(|item| item.is_question());
        let here = |item: &&Item| Some(&item.tab) == self.shown.as_ref();
        (questions.clone().find(here))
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
                cx.background_executor().timer(SAVED_FOR).await;
                let waits = files.update(cx, |files, cx| {
                    let at = files.at(id)?;
                    if !files.open || files.front().is_none_or(|front| front.id != id) {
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
        self.items.retain(|item| item.id != id);
        cx.notify();
    }

    /// Takes away what the card says of `id`, until it changes.
    fn dismiss(&mut self, id: u64, cx: &mut Context<Self>) {
        match self.item(id) {
            Some(item) if matches!(item.state, State::Saving(_)) => item.hidden = true,
            _ => self.items.retain(|item| item.id != id),
        }
        cx.notify();
    }

    /// Where downloads are or go.
    fn taken(&self) -> Vec<PathBuf> {
        let taken = self.items.iter().filter_map(|item| match &item.state {
            State::Saving(path) => path.clone(),
            State::Saved(path) => Some(path.clone()),
            _ => None,
        });
        taken.collect()
    }

    /// Saves a download under a name that is free in the person's folder.
    fn save(&mut self, id: u64, cx: &mut Context<Self>) {
        let Some(folder) = self.folder.clone() else {
            return self.problem(id, "Your Downloads folder is not known. Use Save As…", cx);
        };
        let taken = self.taken();
        let Some(at) = self.at(id) else { return };
        let Some(name) = self.items[at].name().map(str::to_owned) else {
            return;
        };
        self.becomes(at, State::Saving(None), cx);
        let free = cx.background_executor().spawn(async move {
            let _ = std::fs::create_dir_all(&folder);
            free_name(&folder, &name, &taken)
        });
        cx.spawn(async move |files, cx| {
            let path = free.await;
            files
                .update(cx, |files, cx| {
                    let waits = |at: &usize| files.items[*at].state == State::Saving(None);
                    if files.at(id).filter(waits).is_none() {
                        return;
                    }
                    // Another download may have got the name meanwhile.
                    match reserved(&files.taken(), &path) {
                        true => files.save(id, cx),
                        false => files.save_at(id, path, false, cx),
                    }
                })
                .ok();
        })
        .detach();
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
        self.becomes(at, State::Saving(Some(path)), cx);
    }

    /// `id` stays a question, and the card says why.
    fn problem(&mut self, id: u64, why: &'static str, cx: &mut Context<Self>) {
        if let Some(item) = self.item(id) {
            item.state = State::Asking;
            item.problem = Some(why);
        }
        cx.notify();
    }

    /// The buttons under a question.
    fn choices(&self, item: &Item, cx: &mut Context<Self>) -> impl IntoElement {
        let id = item.id;
        let waits = item.state == State::Asking;
        let dialogs = waits && !self.has_dialog();
        let button = |name: &'static str, label: &'static str, enabled: bool| {
            Button::new(name)
                .debug_selector(move || name.to_owned())
                .small()
                .label(label)
                .disabled(!enabled)
        };
        let no = |label| {
            let refuse = cx.listener(move |files: &mut Self, _, _, cx| {
                files.refuse(id, cx);
                cx.emit(Answered);
            });
            button("file-no", label, waits).ghost().on_click(refuse)
        };
        let choose = cx.listener(move |files: &mut Self, _, _, cx| files.ask_with_dialog(id, cx));
        let buttons = match &item.want {
            AppWant::Files { multiple } => {
                let label = match multiple {
                    true => "Choose Files…",
                    false => "Choose File…",
                };
                let choose = button("file-choose", label, dialogs)
                    .primary()
                    .on_click(choose);
                vec![no("Cancel"), choose]
            }
            _ => {
                let save = cx.listener(move |files: &mut Self, _, _, cx| {
                    files.save(id, cx);
                    cx.emit(Answered);
                });
                vec![
                    no("Don’t Save"),
                    button("file-save-as", "Save As…", dialogs).on_click(choose),
                    button("file-save", "Save", waits).primary().on_click(save),
                ]
            }
        };
        div()
            .flex()
            .flex_wrap()
            .justify_end()
            .gap(theme::ui(6.))
            .children(buttons)
    }

    fn has_dialog(&self) -> bool {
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
        item.state = State::Dialog { over: false };
        item.problem = None;
        let (mut files, mut place) = (None, None);
        match &item.want {
            AppWant::Files { multiple } => {
                files = Some(cx.prompt_for_paths(PathPromptOptions {
                    files: true,
                    directories: false,
                    multiple: *multiple,
                    prompt: None,
                }));
            }
            _ => place = Some(cx.prompt_for_new_path(&folder, item.name())),
        }
        cx.spawn(async move |this, cx| {
            let chosen = match (files, place) {
                (Some(files), _) => files.await.ok().and_then(Result::ok),
                (_, Some(place)) => {
                    let place = place.await.ok().and_then(Result::ok);
                    place.map(|place| place.map(|place| vec![place]))
                }
                _ => None,
            };
            this.update(cx, |this, cx| this.dialog_closed(id, chosen, cx))
                .ok();
        })
        .detach();
        cx.notify();
    }

    /// `None` when the dialog did not open, and no paths when it was
    /// cancelled.
    fn dialog_closed(
        &mut self,
        id: u64,
        chosen: Option<Option<Vec<PathBuf>>>,
        cx: &mut Context<Self>,
    ) {
        let Some(at) = self.at(id) else { return };
        let item = &mut self.items[at];
        let download = item.name().is_some();
        match chosen {
            Some(Some(_)) if item.state == (State::Dialog { over: true }) => {
                self.becomes(at, State::Failed(Why::Over), cx);
            }
            _ if item.state == (State::Dialog { over: true }) => drop(self.items.remove(at)),
            None => self.problem(id, NO_DIALOG, cx),
            // The question stands until the person says no to it.
            Some(None) if download => item.state = State::Asking,
            Some(None) => self.refuse(id, cx),
            Some(Some(paths)) => {
                let text = |path: &PathBuf| path.to_str().map(|path| SecretValue(path.to_owned()));
                match paths.iter().map(text).collect::<Option<Vec<_>>>() {
                    Some(texts) if !texts.is_empty() && !download => {
                        item.state = State::Giving;
                        self.answer(id, AppAnswer::Files { paths: texts });
                    }
                    Some(texts) if !texts.is_empty() => {
                        // The dialog has asked about a file that is there.
                        let replace = paths[0].symlink_metadata().is_ok();
                        self.save_at(id, paths[0].clone(), replace, cx);
                    }
                    _ => self.problem(id, "That name cannot be used. Choose another one.", cx),
                }
            }
        }
        cx.emit(Answered);
        cx.notify();
    }
}

impl Render for Files {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        // It takes no pointer beside the card.
        let place = div()
            .absolute()
            .top(theme::ui(8.))
            .left(theme::ui(8.))
            .right(theme::ui(8.))
            .flex()
            .justify_end();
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
        let dismiss = Button::new("file-dismiss")
            .ghost()
            .xsmall()
            .icon(IconName::Close)
            .accessibility_label("Close message")
            .on_click(cx.listener(move |files, _, _, cx| {
                files.dismiss(id, cx);
                cx.emit(Answered);
            }));
        let line = div()
            .flex()
            .items_start()
            .gap(theme::ui(8.))
            .child(
                Icon::new(icon)
                    .size(theme::ui(16.))
                    .flex_none()
                    .text_color(if failed { theme::NEGATIVE } else { theme::FG_2 }),
            )
            .child(div().flex_1().min_w_0().child(says.clone()))
            .when(!question, |line| line.child(dismiss));
        let saved = match &item.state {
            State::Saved(path) => Some(path.clone()),
            _ => None,
        };
        let card = div()
            .id("file-card")
            .debug_selector(|| "file-card".into())
            .role(Role::Alert)
            .aria_label(says)
            .occlude()
            .min_w_0()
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
            .children((item.problem).map(|why| div().text_color(theme::NEGATIVE).child(why)))
            .when(question, |card| card.child(self.choices(item, cx)))
            .when_some(saved, |card, path| {
                let show = Button::new("file-show")
                    .small()
                    .label("Show in Folder")
                    .on_click(move |_, _, cx| cx.reveal_path(&path));
                // Not where Save was: a second click would press it.
                card.child(div().flex().child(show))
            });
        place.child(card)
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

    #[test]
    fn the_desktop_names_the_folder_for_downloads() {
        let home = std::env::temp_dir();
        let named = |line: &str| named_folder(&home, &format!("# made by a tool\n{line}\n"));
        let below = named(r#"XDG_DOWNLOAD_DIR="$HOME/Téléchargements""#);
        assert_eq!(below, Some(home.join("Téléchargements")));
        let elsewhere = home.join("elsewhere");
        let line = format!("XDG_DOWNLOAD_DIR=\"{}\"", elsewhere.display());
        assert_eq!(named(&line), Some(elsewhere));
        assert_eq!(named(r#"XDG_DOWNLOAD_DIR="Downloads""#), None);
        assert_eq!(named(r#"XDG_MUSIC_DIR="$HOME/Music""#), None);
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
        // Its names are real files, which another thread looks for.
        cx.executor().allow_parking();
        let (answers, answered) = mpsc::unbounded_channel();
        let files = cx.new(|cx| {
            let mut files = Files::new(Some(folder.path().to_owned()));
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
            let (tab, origin) = (Tab(tab.into()), "https://shop.example".into());
            self.hear(News::Asked {
                request,
                tab,
                origin,
                want,
            });
        }

        fn download(&mut self, request: u64, tab: &str, name: &str) {
            let (url, filename) = ("https://cdn.example:8443/file".into(), name.into());
            self.asks(request, tab, AppWant::Download { url, filename });
        }

        fn says(&mut self) -> String {
            self.files.read_with(self.cx, |files, _| {
                files
                    .front()
                    .map(|item| files.says(item))
                    .unwrap_or_default()
            })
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

        card.cx.executor().advance_clock(SAVED_FOR * 2);
        card.cx.run_until_parked();
        assert_eq!(card.says(), "", "it was read by now");
    }

    #[gpui::test]
    fn a_question_that_ends_says_so_only_where_something_was_lost(cx: &mut TestAppContext) {
        let mut card = card(cx);
        let ended = |request, late| News::Ended { request, late };
        card.download(1, "t1", "a.pdf");
        card.hear(ended(1, false));
        assert_eq!(card.says(), "", "its page went");
        card.download(2, "t1", "a.pdf");
        card.hear(ended(2, true));
        let late = "“a.pdf” was not saved: the question waited too long for an answer.";
        assert_eq!(card.says(), late);
        card.click(Files::dismiss);

        // The service stops. A new one counts from the start.
        card.download(1, "t1", "a.pdf");
        card.click(Files::save);
        card.download(2, "t1", "b.pdf");
        card.hear(News::Lost);
        assert_eq!(card.says(), "“a.pdf” could not be saved.");
        card.download(1, "t1", "c.pdf");
        card.hear(ended(1, false));
        assert_eq!(card.says(), "“a.pdf” could not be saved.");
    }

    #[gpui::test]
    fn only_a_click_in_the_shown_page_opens_the_dialog_by_itself(cx: &mut TestAppContext) {
        let mut card = card(cx);
        let files = |multiple| AppWant::Files { multiple };
        card.asks(1, "t2", files(true));
        assert!(!card.cx.did_prompt_for_paths());
        assert_eq!(card.says(), "Another tab: shop.example asks for files.");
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

        // The app cannot close a dialog that nobody needs any more.
        card.click(Files::ask_with_dialog);
        card.hear(News::Ended {
            request: 3,
            late: true,
        });
        assert_eq!(card.says(), "");
        let path = card.folder.path().join("a");
        card.cx.simulate_path_prompt_response(|_| Some(vec![path]));
        card.cx.run_until_parked();
        assert_eq!(card.answers(), []);
        assert_eq!(card.says(), "shop.example no longer waits for a file.");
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
