//! What the pages of the person's tabs, and of an agent's session they watch,
//! want to save and to read (#533). For a personal Chromium tab and an
//! agent's the questions stand in the line above the page, which is there
//! anyway: a bar of their own would make Chromium lay the page out again. The
//! window's own WebKit tabs and the home screen have no such line and get a
//! bar.

use std::path::{Path, PathBuf};
use std::time::Duration;

use clast_browser_sdk::SecretValue;
use clast_browser_view::personal::{AppAnswer, AppWant, FileAnswers, FileEvent, FileRequest};
use gpui::{AnyElement, prelude::*};
use objc2_app_kit::NSWorkspace;
use objc2_foundation::NSArray;

use super::super::file_panel::{self, Ask, Chosen};
use super::super::page_slot::chrome_view;
use super::super::watch::{Said, ToSession};
use super::*;

/// How long the window says that a file was saved.
const SAVED_FOR: Duration = Duration::from_secs(10);
/// How much of a name and of a site the line shows, so that both fit above
/// a narrow page.
const MAX_NAME: usize = 24;
const MAX_SITE: usize = 30;

/// Where the person's answers to a page go.
pub(in crate::macos) enum Answers {
    /// To a page that this process runs.
    Page(FileAnswers),
    /// To the task that answers for an agent's session.
    Session(ToSession),
}

impl Answers {
    fn want(&self, id: u64) {
        match self {
            Self::Page(answers) => answers.want(id),
            Self::Session(task) => drop(task.send(Said::Want(id))),
        }
    }

    fn answer(&self, id: u64, answer: AppAnswer) {
        match self {
            Self::Page(answers) => drop(answers.answer(id, answer)),
            Self::Session(task) => drop(task.send(Said::Answer(id, answer))),
        }
    }
}

/// Downloads and file pickers: questions oldest first, and among the others
/// the one last that changed last.
#[derive(Default)]
pub(super) struct Files(Vec<Item>);

struct Item {
    /// Whose tab it is: a tab's id is only unique among those.
    kind: Kind,
    request: FileRequest,
    answers: Answers,
    state: State,
    /// [`Shell::time_saved`] counts its time in the line.
    timed: bool,
}

enum State {
    Asking,
    /// The system's panel is up for it, until this is dropped.
    Panel {
        _close: oneshot::Sender<()>,
    },
    /// None until its name is found.
    Saving(Option<PathBuf>),
    Saved(PathBuf),
    Failed,
    /// It ended before an answer, as the disk was nearly full.
    NoSpace,
}

/// The person's answer in the line above the page.
#[derive(Clone, Copy)]
enum Choice {
    Save,
    Panel,
    No,
}

impl Item {
    fn of(&self, kind: &Kind, tab: &Tab) -> bool {
        self.kind == *kind && self.request.tab.0 == tab.0
    }

    /// Whether it asks for a tab of the agent's session `kind`.
    fn in_session(&self, kind: &Kind) -> bool {
        matches!(kind, Kind::Agent(_)) && self.kind == *kind
    }

    /// The name of the download, `None` for a file picker.
    fn name(&self) -> Option<&str> {
        match &self.request.want {
            AppWant::Download { filename, .. } => Some(filename),
            _ => None,
        }
    }

    fn open(&self) -> bool {
        matches!(self.state, State::Asking | State::Panel { .. })
    }

    fn says(&self, waiting: usize) -> String {
        self.says_within(waiting, MAX_NAME, MAX_SITE)
    }

    /// As [`Self::says`], with this much of the file's name and of the site.
    fn says_within(&self, waiting: usize, most: usize, most_site: usize) -> String {
        let site = site(&self.request.origin, most_site);
        let name = middle(self.name().unwrap_or_default(), most);
        match &self.state {
            State::Asking | State::Panel { .. } => {
                let more = match waiting {
                    0 | 1 => String::new(),
                    all => format!(" (1 of {all})"),
                };
                match &self.request.want {
                    AppWant::Files { multiple: true } => format!("{site} asks for files.{more}"),
                    AppWant::Files { .. } => format!("{site} asks for a file.{more}"),
                    _ => format!("Save “{name}” from {site}?{more}"),
                }
            }
            State::Saving(_) => format!("Downloading “{name}”…"),
            State::Saved(path) => {
                let saved = path.file_name().unwrap_or_default().to_string_lossy();
                let saved = middle(&saved, most);
                match path.parent() == downloads().as_deref() {
                    true => format!("“{saved}” is in Downloads."),
                    false => format!("“{saved}” was saved."),
                }
            }
            State::Failed => format!("“{name}” could not be saved."),
            State::NoSpace => format!("“{name}” was stopped: the disk is almost full."),
        }
    }
}

impl Files {
    fn item(&mut self, id: u64) -> Option<&mut Item> {
        self.0.iter_mut().find(|item| item.request.id == id)
    }

    fn remove(&mut self, id: u64) {
        self.0.retain(|item| item.request.id != id);
    }

    /// The line tells of `id` before the others that need no answer.
    fn newest(&mut self, id: u64) {
        if let Some(at) = self.0.iter().position(|item| item.request.id == id) {
            let item = self.0.remove(at);
            self.0.push(item);
        }
    }

    /// Where downloads go, or went after another began to look for a name.
    fn taken(&self) -> Vec<PathBuf> {
        let taken = self.0.iter().filter_map(|item| match &item.state {
            State::Saving(path) => path.clone(),
            State::Saved(path) => Some(path.clone()),
            _ => None,
        });
        taken.collect()
    }

    /// Whether the download still waits for its name. It may have failed.
    fn unnamed(&mut self, id: u64) -> bool {
        let item = self.item(id);
        item.is_some_and(|item| matches!(item.state, State::Saving(None)))
    }

    /// Whether a tab has a question that waits for the person.
    pub(super) fn asks(&self, kind: &Kind, tab: &Tab) -> bool {
        let mut items = self.0.iter();
        items.any(|item| item.of(kind, tab) && item.open())
    }
}

/// The site of `origin` as a person knows it.
fn site(origin: &str, most: usize) -> String {
    match origin.split_once("://") {
        Some((_, host)) if !host.is_empty() => middle(host, most),
        _ => "this page".into(),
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

fn downloads() -> Option<PathBuf> {
    Some(PathBuf::from(std::env::var_os("HOME")?).join("Downloads"))
}

/// Whether `path` is one of `taken`. A Mac's disk ignores case as a rule.
fn reserved(taken: &[PathBuf], path: &Path) -> bool {
    let name = |path: &Path| path.to_string_lossy().to_lowercase();
    taken.iter().any(|taken| name(taken) == name(path))
}

/// Where `name` goes in `folder` without replacing anything, and without
/// taking a name that a running download has.
fn free_name(folder: &Path, name: &str, taken: &[PathBuf]) -> PathBuf {
    let whole = Path::new(name);
    let stem = whole.file_stem().unwrap_or_default().to_string_lossy();
    let extension = whole
        .extension()
        .map(|e| format!(".{}", e.to_string_lossy()));
    let extension = extension.unwrap_or_default();
    (1..)
        .map(|n| match n {
            1 => folder.join(name),
            n => folder.join(format!("{stem} ({n}){extension}")),
        })
        .find(|path| !reserved(taken, path) && path.symlink_metadata().is_err())
        .expect("some number is free")
}

impl Shell {
    /// The pages of the window's own tabs are gone, and their downloads. The
    /// next workspace gives the ids to other tabs.
    pub(in crate::macos) fn own_pages_gone(&mut self) {
        let own = |item: &Item| item.kind == Kind::Window;
        let files = &mut self.personal.files.0;
        files.retain(|item| !own(item) || matches!(item.state, State::Saving(_)));
        for item in files.iter_mut().filter(|item| own(item)) {
            item.state = State::Failed;
            item.request.tab.0.clear();
        }
    }

    pub(in crate::macos) fn page_file(
        &mut self,
        kind: Kind,
        event: FileEvent,
        answers: Answers,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match event {
            FileEvent::Asked(request) => {
                let id = request.id;
                let panel = self.wants_panel(&kind, &request);
                // The page stays, and so does its address.
                if let AppWant::Download { url, .. } = &request.want
                    && kind == Kind::Window
                    && self.on_show(&kind, &request)
                    && self.address_ui.view.read(cx).text(cx).as_ref() == url
                {
                    self.restore_address(window, cx);
                }
                let state = State::Asking;
                self.personal.files.0.push(Item {
                    kind,
                    request,
                    answers,
                    state,
                    timed: false,
                });
                if panel {
                    self.ask_with_panel(id, window, cx);
                }
            }
            FileEvent::Ended(id) => match self.personal.files.item(id) {
                // It ended just as the person said yes.
                Some(item) if matches!(item.state, State::Saving(_)) => {
                    item.state = State::Failed;
                    self.personal.files.newest(id);
                }
                _ => self.personal.files.remove(id),
            },
            FileEvent::Saved(id, _) | FileEvent::NoSpace(id) => {
                let Some(item) = self.personal.files.item(id) else {
                    return;
                };
                let was = std::mem::replace(&mut item.state, State::Failed);
                item.state = match (event, was) {
                    (FileEvent::NoSpace(_), _) => State::NoSpace,
                    (FileEvent::Saved(_, true), State::Saving(Some(path))) => State::Saved(path),
                    _ => State::Failed,
                };
                // The last word of a kind is enough to read and to dismiss.
                let end = std::mem::discriminant(&item.state);
                let tab = item.request.tab.clone();
                self.personal.files.0.retain(|item| {
                    let same = std::mem::discriminant(&item.state) == end;
                    !same || item.request.id == id || item.kind != kind || item.request.tab != tab
                });
                self.personal.files.newest(id);
            }
        }
        cx.notify();
    }

    /// Whether the system's panel opens for `request` by itself: only for the
    /// person's own click in the page they see. An agent brings its files.
    fn wants_panel(&self, kind: &Kind, request: &FileRequest) -> bool {
        let shown = self.on_show(kind, request);
        let covered = self.settings_open() || self.history_open() || self.viewer.is_some();
        shown && !covered && !request.by_agent && matches!(request.want, AppWant::Files { .. })
    }

    /// Whether the tab of `request` is the one on show.
    fn on_show(&self, kind: &Kind, request: &FileRequest) -> bool {
        self.file_place()
            .is_some_and(|(place, tab)| place == *kind && tab.0 == request.tab.0)
    }

    /// The tab on show.
    fn file_place(&self) -> Option<(Kind, &Tab)> {
        if let Some(watch) = &self.watching {
            let session = watch.session.clone();
            let kind = match (&watch.server, watch.personal) {
                (Some(on), _) => Kind::Server(on.id, session),
                (None, true) => Kind::Personal,
                (None, false) => Kind::Agent(session),
            };
            return Some((kind, &watch.tab));
        }
        if let Some(shown) = &self.showing {
            return Some((Kind::Agent(shown.session.clone()), &shown.tab));
        }
        self.own_page().map(|page| (Kind::Window, &page.tab))
    }

    /// The item the line above the page is about, and how many of its tab
    /// wait. A tab that closed has no line, so any other tells of its files, or
    /// the home screen.
    /// An agent's tab also speaks for the hidden ones of its session, after
    /// its own: nothing else in the window shows that they wait.
    fn shown_file(&self) -> Option<(&Item, usize)> {
        let items = &self.personal.files.0;
        if let Some((kind, tab)) = self.file_place() {
            let own = |item: &Item| item.of(&kind, tab);
            let asks = |item: &&Item| item.open() && (own(item) || item.in_session(&kind));
            let open: Vec<_> = items.iter().filter(asks).collect();
            if let Some(first) = (open.iter().find(|item| own(item))).or(open.first()) {
                return Some((first, open.len()));
            }
        }
        let here = |item: &&Item| self.tells_here(item);
        let over = |item: &&Item| here(item) && !item.open();
        Some((items.iter().rev().find(over)?, 0))
    }

    /// Whether what is on show is the place for `item`.
    fn tells_here(&self, item: &Item) -> bool {
        let mut personal = self.personal.tabs.iter();
        let mut own = self.frame.tabs().iter();
        let place = self.file_place();
        place.is_some_and(|(kind, tab)| item.of(&kind, tab))
            || !personal.any(|page| item.of(&Kind::Personal, &page.tab))
                && !own.any(|row| item.of(&Kind::Window, &row.tab))
    }

    /// Whether the word of the saved file `id` is on show, or would be if no
    /// question stood there.
    fn tells_saved(&self, id: u64) -> bool {
        let shown = self.shown_file().map(|(shown, _)| shown);
        let covered = shown.is_some_and(|shown| !shown.open() && shown.request.id != id);
        let mut items = self.personal.files.0.iter();
        !covered && items.any(|item| item.request.id == id && self.tells_here(item))
    }

    /// Takes the word of a saved file down once its time in the line is over,
    /// also if a question stands there by then. Called whenever the window
    /// draws, so the time begins when the word is on show.
    pub(in crate::macos) fn time_saved(&mut self, cx: &mut Context<Self>) {
        let shown = self.shown_file().map(|(shown, _)| shown);
        let shown = shown.filter(|shown| matches!(shown.state, State::Saved(_)) && !shown.timed);
        let Some(id) = shown.map(|shown| shown.request.id) else {
            return;
        };
        if let Some(item) = self.personal.files.item(id) {
            item.timed = true;
        }
        cx.spawn(async move |shell, cx| {
            cx.background_executor().timer(SAVED_FOR).await;
            let _ = shell.update(cx, |shell, cx| {
                if shell.tells_saved(id) {
                    shell.personal.files.remove(id);
                } else if let Some(item) = shell.personal.files.item(id) {
                    item.timed = false;
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn answer_file(
        &mut self,
        id: u64,
        choice: Choice,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match choice {
            Choice::Panel => self.ask_with_panel(id, window, cx),
            Choice::Save => match downloads() {
                Some(folder) => self.save_into(id, folder, cx),
                None => self.error = Some("Home folder unavailable".into()),
            },
            Choice::No => {
                if let Some(item) = self.personal.files.item(id) {
                    item.answers.answer(id, AppAnswer::Refuse);
                    self.personal.files.remove(id);
                }
            }
        }
        cx.notify();
    }

    /// Saves the download in `folder`, under a name that is free there.
    fn save_into(&mut self, id: u64, folder: PathBuf, cx: &mut Context<Self>) {
        let Some(name) = self
            .personal
            .files
            .item(id)
            .and_then(|i| i.name().map(str::to_owned))
        else {
            return;
        };
        let taken = self.personal.files.taken();
        if let Some(item) = self.personal.files.item(id) {
            // The tab may close before the name is found.
            item.answers.want(id);
            item.state = State::Saving(None);
        }
        // macOS may ask the person about the folder first, which takes as
        // long as they do.
        let place = folder.clone();
        let free = cx.background_executor().spawn(async move {
            let _ = std::fs::create_dir_all(&place);
            free_name(&place, &name, &taken)
        });
        cx.spawn(async move |shell, cx| {
            let path = free.await;
            let _ = shell.update(cx, |shell, cx| {
                if !shell.personal.files.unnamed(id) {
                    return;
                }
                // Another download may have got the name meanwhile.
                match reserved(&shell.personal.files.taken(), &path) {
                    true => shell.save_into(id, folder, cx),
                    false => shell.save_file(id, path, false, cx),
                }
            });
        })
        .detach();
    }

    fn save_file(&mut self, id: u64, path: PathBuf, replace: bool, cx: &mut Context<Self>) {
        let unplaced = |item: &&mut Item| item.open() || matches!(item.state, State::Saving(None));
        let Some(item) = self.personal.files.item(id).filter(unplaced) else {
            return;
        };
        let save = AppAnswer::Save {
            path: SecretValue(path.to_string_lossy().into_owned()),
            replace,
        };
        // If it ended just now, its event is on the way.
        item.answers.answer(id, save);
        item.state = State::Saving(Some(path));
        self.personal.files.newest(id);
        cx.notify();
    }

    /// Asks with the system's panel, unless one is up already.
    fn ask_with_panel(&mut self, id: u64, window: &mut Window, cx: &mut Context<Self>) {
        let sheet = |item: &Item| matches!(item.state, State::Panel { .. });
        if self.personal.files.0.iter().any(sheet) {
            return;
        }
        let Some(on) = chrome_view(window).and_then(|view| view.window()) else {
            return;
        };
        let Some(item) = self.personal.files.item(id) else {
            return;
        };
        let ask = match &item.request.want {
            AppWant::Download { filename, .. } => {
                Ask::Save(filename.clone(), downloads().unwrap_or_default())
            }
            AppWant::Files { multiple } => Ask::Open {
                message: item.says(0),
                multiple: *multiple,
            },
            AppWant::Unknown => return,
        };
        let (close, closed) = oneshot::channel();
        item.state = State::Panel { _close: close };
        cx.spawn(async move |shell, cx| {
            let closed = async { drop(closed.await) };
            let chosen = file_panel::ask(on, ask, closed).await;
            let _ = shell.update(cx, |shell, cx| shell.panel_closed(id, chosen, cx));
        })
        .detach();
    }

    fn panel_closed(&mut self, id: u64, chosen: Option<Chosen>, cx: &mut Context<Self>) {
        let Some(item) = self.personal.files.item(id) else {
            return;
        };
        if item.name().is_none() {
            let answer = chosen.map_or(AppAnswer::Refuse, |chosen| AppAnswer::Files {
                paths: chosen.paths.into_iter().map(SecretValue).collect(),
            });
            item.answers.answer(id, answer);
            self.personal.files.remove(id);
        } else if let Some(chosen) = chosen
            && let Some(path) = chosen.paths.into_iter().next()
        {
            self.save_file(id, path.into(), chosen.replace, cx);
        } else if item.open() {
            // The question stands until the person says no to it.
            item.state = State::Asking;
        }
        cx.notify();
    }

    /// What the line above the page says of files, for native checks.
    #[doc(hidden)]
    pub fn file_line(&self) -> Option<String> {
        let (item, waiting) = self.shown_file()?;
        Some(self.names_tab(item, item.says(waiting)))
    }

    /// `says`, and that a tab which is not on show asks it.
    fn names_tab(&self, item: &Item, says: String) -> String {
        let place = self.file_place();
        let here = place.is_some_and(|(kind, tab)| item.of(&kind, tab));
        match here || !item.open() {
            true => says,
            false => format!("Another tab: {says}"),
        }
    }

    /// The bar about files where no line stands above a page.
    pub(in crate::macos) fn file_bar(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        if self.strip().is_some() {
            return None;
        }
        let strip = self.file_strip(cx)?;
        let bar = div()
            .id("file-bar")
            .flex()
            .px_4()
            .py_1()
            .text_sm()
            .bg(cx.theme().muted)
            .child(strip);
        Some(bar.into_any_element())
    }

    /// The part of the line above the page that is about files.
    pub(in crate::macos) fn file_strip(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let (item, waiting) = self.shown_file()?;
        let theme = cx.theme();
        let (id, says) = (item.request.id, self.names_tab(item, item.says(waiting)));
        let choices: &[(&str, &str, Choice)] = match (&item.state, item.name().is_some()) {
            (State::Asking, true) => &[
                ("file-save", "Save", Choice::Save),
                ("file-save-as", "Save As…", Choice::Panel),
                ("file-no", "Don’t Save", Choice::No),
            ],
            (State::Asking, false) => &[
                ("file-choose", "Choose File…", Choice::Panel),
                ("file-no", "Cancel", Choice::No),
            ],
            _ => &[],
        };
        let saved = match &item.state {
            State::Saved(path) => Some(path.clone()),
            _ => None,
        };
        let over = matches!(item.state, State::Saved(_) | State::Failed | State::NoSpace);
        let color = match item.state {
            State::Failed | State::NoSpace => theme.danger,
            _ => theme.foreground,
        };
        // Only for what the line leaves out: a hint covers the buttons.
        let full = self.names_tab(item, item.says_within(waiting, usize::MAX, usize::MAX));
        let full = Some(full).filter(|full| *full != says);
        // Another line is another element, or the old one's hint would stay.
        let line = gpui::SharedString::from(format!("file-line-{id}-{says}"));
        let strip = div()
            .id("file-strip")
            .flex()
            .flex_shrink_0()
            .max_w(gpui::relative(0.8))
            .items_center()
            .gap_1()
            .text_color(color)
            .child(
                div()
                    .id(line)
                    .min_w_0()
                    .mr_1()
                    .truncate()
                    .when_some(full, |line, full| {
                        let place = sidebar_hint::Place::Toolbar;
                        line.tooltip(move |window, cx| {
                            sidebar_hint::build(&full, None, place, window, cx)
                        })
                    })
                    .child(says),
            )
            .children(
                choices
                    .iter()
                    .enumerate()
                    .map(|(n, (name, label, choice))| {
                        let choice = *choice;
                        Button::new(*name)
                            .map(|button| match n {
                                0 => button.primary(),
                                _ => button.ghost(),
                            })
                            .xsmall()
                            .label(*label)
                            .on_click(cx.listener(move |shell, _, window, cx| {
                                shell.answer_file(id, choice, window, cx);
                            }))
                    }),
            )
            .when_some(saved, |strip, path| {
                strip.child(
                    Button::new("file-show")
                        .ghost()
                        .xsmall()
                        .label("Show in Finder")
                        .on_click(move |_, _, _| show_in_finder(&path)),
                )
            })
            .when(over, |strip| {
                strip.child(
                    Button::new("file-dismiss")
                        .ghost()
                        .xsmall()
                        .icon(IconName::Close)
                        .accessibility_label("Dismiss")
                        .on_click(cx.listener(move |shell, _, _, cx| {
                            shell.personal.files.remove(id);
                            cx.notify();
                        })),
                )
            });
        Some(strip.into_any_element())
    }
}

fn show_in_finder(path: &Path) {
    if let Some(url) = file_panel::url(path) {
        let files = NSArray::from_retained_slice(&[url]);
        NSWorkspace::sharedWorkspace().activateFileViewerSelectingURLs(&files);
    }
}

#[cfg(test)]
mod tests {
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
        let running = [folder.join("report (2).pdf")];
        assert_eq!(free("report.pdf", &running), "report (3).pdf");
        let running = [folder.join("Ärger.PDF")];
        assert_eq!(free("ärger.pdf", &running), "ärger (2).pdf");
        // A link to nowhere is not free either.
        std::os::unix::fs::symlink("nowhere", folder.join("notes")).unwrap();
        assert_eq!(free("notes", &[]), "notes (2)");
        std::fs::write(folder.join(".env"), "").unwrap();
        assert_eq!(free(".env", &[]), ".env (2)");
    }

    #[test]
    fn a_site_shows_the_end_that_says_whose_it_is() {
        assert_eq!(site("https://shop.example", MAX_SITE), "shop.example");
        assert_eq!(site("http://127.0.0.1:8080", MAX_SITE), "127.0.0.1:8080");
        assert_eq!(site("null", MAX_SITE), "this page");
        let long = format!("https://bank.example.{}.evil.example", "a".repeat(80));
        assert!(site(&long, MAX_SITE).ends_with(".evil.example"));
        assert!(middle("ä".repeat(60).as_str(), 40).chars().count() == 41);
    }

    fn asked(id: u64, tab: &str, want: AppWant) -> FileEvent {
        FileEvent::Asked(FileRequest {
            id,
            tab: TabId(tab.into()),
            origin: "https://shop.example".into(),
            want,
            by_agent: false,
        })
    }

    fn download(id: u64, tab: &str, name: &str) -> FileEvent {
        let (url, filename) = ("https://shop.example/file".into(), name.into());
        asked(id, tab, AppWant::Download { url, filename })
    }

    #[gpui::test]
    fn the_line_asks_for_the_shown_tab_and_tells_how_it_went(cx: &mut gpui::TestAppContext) {
        cx.update(gpui_component::init);
        let (actions, _commands) = mpsc::channel(8);
        let window = cx.add_window(move |window, cx| {
            let (_, updates) = mpsc::channel(1);
            Shell::new(window, cx, actions, updates, None)
        });
        let state = tempfile::tempdir().unwrap();
        let (answers, _events) = Personal::new(state.path().into()).answer_files();
        let done = window.update(cx, |shell, window, cx| {
            shell.connected = true;
            let (requests, _rx) = mpsc::channel(8);
            shell.personal.requests = Some(requests);
            let [tab, other] = ["t1", "t2"].map(|id| Tab(id.into()));
            for id in [&tab, &other] {
                shell.personal.tabs.push(Page::new(id.clone()));
            }
            shell.select_personal(tab.clone(), window, cx);
            let banner = shell.strip();
            let says = |shell: &Shell| shell.file_line().unwrap_or_default();
            macro_rules! event {
                ($event:expr) => {
                    shell.personal_reply(Reply::File($event, answers.clone()), window, cx)
                };
            }

            event!(download(1, "t1", "a.pdf"));
            event!(download(2, "t1", "b.pdf"));
            event!(download(3, "t2", "c.pdf"));
            assert_eq!(says(shell), "Save “a.pdf” from shop.example? (1 of 2)");
            assert_eq!(shell.strip(), banner, "who has the tab stays readable");
            assert_eq!(shell.notice_bar(), None, "no bar takes the page's height");
            assert!(shell.personal.asks(&Kind::Personal, &other));

            shell.answer_file(1, Choice::No, window, cx);
            assert_eq!(says(shell), "Save “b.pdf” from shop.example?");
            shell.save_file(2, "/tmp/elsewhere/b (2).pdf".into(), false, cx);
            assert_eq!(says(shell), "Downloading “b.pdf”…");
            event!(FileEvent::Saved(2, true));
            assert_eq!(says(shell), "“b (2).pdf” was saved.");
            // Only the last of several is told.
            event!(download(5, "t1", "e.pdf"));
            shell.save_file(5, "/tmp/elsewhere/e.pdf".into(), false, cx);
            event!(FileEvent::Saved(5, true));
            assert_eq!(says(shell), "“e.pdf” was saved.");
            // One that starts is not hidden by it.
            event!(download(6, "t1", "f.pdf"));
            shell.save_file(6, "/tmp/elsewhere/f.pdf".into(), false, cx);
            assert_eq!(says(shell), "Downloading “f.pdf”…");
            event!(FileEvent::Saved(6, false));
            event!(download(7, "t1", "g.pdf"));
            shell.save_file(7, "/tmp/elsewhere/g.pdf".into(), false, cx);
            assert_eq!(says(shell), "Downloading “g.pdf”…");
            event!(FileEvent::Saved(7, true));
            assert_eq!(says(shell), "“g.pdf” was saved.");
            // Its time over, what else happened is told.
            shell.personal.files.remove(7);
            assert_eq!(says(shell), "“f.pdf” could not be saved.");
            shell.personal.files.remove(6);
            assert_eq!(shell.file_line(), None);
            // A question comes before what is done.
            event!(download(4, "t1", "d.pdf"));
            assert_eq!(says(shell), "Save “d.pdf” from shop.example?");
            event!(FileEvent::NoSpace(4));
            let stopped = "“d.pdf” was stopped: the disk is almost full.";
            assert_eq!(says(shell), stopped);

            shell.select_personal(other.clone(), window, cx);
            assert_eq!(says(shell), "Save “c.pdf” from shop.example?");
            assert!(!shell.personal.asks(&Kind::Personal, &tab));
            event!(FileEvent::Ended(3));
            assert_eq!(shell.file_line(), None);
            // What a closed tab leaves is told where the person is.
            shell.personal_reply(Reply::Tab(TabChange::Closed(tab)), window, cx);
            assert_eq!(says(shell), stopped);
        });
        done.unwrap();
    }

    #[gpui::test]
    fn what_became_of_a_download_is_told_without_a_tab(cx: &mut gpui::TestAppContext) {
        cx.update(gpui_component::init);
        let (actions, _commands) = mpsc::channel(8);
        let window = cx.add_window(move |window, cx| {
            let (_, updates) = mpsc::channel(1);
            Shell::new(window, cx, actions, updates, None)
        });
        let state = tempfile::tempdir().unwrap();
        let (answers, _events) = Personal::new(state.path().into()).answer_files();
        let tab = Tab("t1".into());
        let end = window.update(cx, |shell, window, cx| {
            shell.connected = true;
            let (requests, _rx) = mpsc::channel(8);
            shell.personal.requests = Some(requests);
            shell.personal.tabs.push(Page::new(tab.clone()));
            shell.select_personal(tab.clone(), window, cx);
            for (id, name) in [(1, "a.pdf"), (2, "b.pdf")] {
                let asks = Reply::File(download(id, "t1", name), answers.clone());
                shell.personal_reply(asks, window, cx);
                shell.save_file(id, format!("/tmp/elsewhere/{name}").into(), false, cx);
            }
            assert!(shell.file_bar(cx).is_none(), "the page has its line");
            shell.personal_reply(Reply::Tab(TabChange::Closed(tab.clone())), window, cx);
            assert!(shell.file_place().is_none(), "nothing is open");
            assert_eq!(shell.file_line().unwrap(), "Downloading “b.pdf”…");
            for (id, saved) in [(1, true), (2, false)] {
                let over = Reply::File(FileEvent::Saved(id, saved), answers.clone());
                shell.personal_reply(over, window, cx);
            }
            assert_eq!(shell.file_line().unwrap(), "“b.pdf” could not be saved.");
            assert!(shell.file_bar(cx).is_some());
        });
        end.unwrap();
        cx.executor().advance_clock(SAVED_FOR);
        cx.run_until_parked();
        let uncovered = window.update(cx, |shell, _, cx| {
            let covered = shell.personal.files.item(1).unwrap();
            assert!(!covered.timed, "no timer runs for what is not on show");
            shell.personal.files.remove(2);
            cx.notify();
        });
        uncovered.unwrap();
        cx.run_until_parked();
        let told = window.update(cx, |shell, _, _| shell.file_line());
        assert_eq!(told.unwrap().unwrap(), "“a.pdf” was saved.");
        cx.executor().advance_clock(SAVED_FOR);
        cx.run_until_parked();
        let end = window.update(cx, |shell, _, _| shell.file_line());
        assert_eq!(end.unwrap(), None);
    }

    #[gpui::test]
    fn no_panel_opens_for_a_hidden_tab_or_an_agents_click(cx: &mut gpui::TestAppContext) {
        cx.update(gpui_component::init);
        let (actions, _commands) = mpsc::channel(8);
        let window = cx.add_window(move |window, cx| {
            let (_, updates) = mpsc::channel(1);
            Shell::new(window, cx, actions, updates, None)
        });
        let state = tempfile::tempdir().unwrap();
        let (answers, _events) = Personal::new(state.path().into()).answer_files();
        let done = window.update(cx, |shell, window, cx| {
            shell.connected = true;
            let (requests, _rx) = mpsc::channel(8);
            shell.personal.requests = Some(requests);
            let [tab, other] = ["t1", "t2"].map(|id| Tab(id.into()));
            for id in [&tab, &other] {
                shell.personal.tabs.push(Page::new(id.clone()));
            }
            shell.select_personal(tab.clone(), window, cx);
            for (id, tab, by_agent, panel) in [
                (1, "t1", false, true),
                (2, "t1", true, false),
                (3, "t2", false, false),
            ] {
                let want = AppWant::Files { multiple: id == 3 };
                let FileEvent::Asked(mut request) = asked(id, tab, want) else {
                    unreachable!()
                };
                request.by_agent = by_agent;
                let wants = shell.wants_panel(&Kind::Personal, &request);
                assert_eq!(wants, panel, "{id}");
                let event = FileEvent::Asked(request);
                shell.personal_reply(Reply::File(event, answers.clone()), window, cx);
            }
            shell.answer_file(1, Choice::No, window, cx);
            let line = shell.file_line();
            assert_eq!(line.as_deref(), Some("shop.example asks for a file."));
            shell.select_personal(other, window, cx);
            let line = shell.file_line();
            assert_eq!(line.as_deref(), Some("shop.example asks for files."));
        });
        done.unwrap();
    }

    #[gpui::test]
    fn the_windows_own_tab_asks_in_a_bar_and_is_no_other_tab(cx: &mut gpui::TestAppContext) {
        cx.update(gpui_component::init);
        let (actions, _commands) = mpsc::channel(8);
        let window = cx.add_window(move |window, cx| {
            let (_, updates) = mpsc::channel(1);
            Shell::new(window, cx, actions, updates, None)
        });
        let state = tempfile::tempdir().unwrap();
        let (answers, _events) = Personal::new(state.path().into()).answer_files();
        let done = window.update(cx, |shell, window, cx| {
            let says = |shell: &Shell| shell.file_line().unwrap_or_default();
            let mut frame = crate::Frame::default();
            for id in ["t2", "t1"] {
                frame.opened(Tab(id.into()));
            }
            shell.update(Update::Changed(frame), window, cx);
            let own = shell.own_page().unwrap().tab.clone();
            // A personal tab has the same id as the window's own.
            shell.connected = true;
            let (requests, _rx) = mpsc::channel(8);
            shell.personal.requests = Some(requests);
            shell.personal.tabs.push(Page::new(own.clone()));
            macro_rules! event {
                ($event:expr) => {
                    shell.update(Update::File($event, answers.clone()), window, cx)
                };
            }

            let FileEvent::Asked(request) = asked(9, &own.0, AppWant::Files { multiple: false })
            else {
                unreachable!()
            };
            assert!(shell.wants_panel(&Kind::Window, &request));
            assert!(!shell.wants_panel(&Kind::Personal, &request));
            event!(download(1, &own.0, "a.pdf"));
            event!(download(2, &own.0, "b.pdf"));
            assert_eq!(says(shell), "Save “a.pdf” from shop.example? (1 of 2)");
            assert!(shell.file_bar(cx).is_some());
            assert!(shell.personal.asks(&Kind::Window, &own));
            assert!(!shell.personal.asks(&Kind::Personal, &own));
            shell.select_personal(own.clone(), window, cx);
            assert_eq!(
                shell.file_line(),
                None,
                "another tab of that id asks nothing"
            );
            shell.stop_watching(cx);
            shell.answer_file(1, Choice::No, window, cx);
            shell.save_file(2, "/tmp/elsewhere/b.pdf".into(), false, cx);
            event!(download(3, &own.0, "c.pdf"));

            // A typed address that is a download is no failed load.
            let mut row = shell.own_page().unwrap().clone();
            row.navigation_error = Some(format!("navigation failed: {DOWNLOAD_STARTED}"));
            assert_eq!(load_error(&row), None);
            row.navigation_error = Some("navigation failed: no route".into());
            assert!(load_error(&row).is_some());
            let typed =
                |shell: &mut Shell, text: &str, window: &mut Window, cx: &mut Context<Shell>| {
                    let address = shell.own_address_input(cx);
                    address.update(cx, |field, cx| field.set_value(text.to_owned(), window, cx));
                };
            typed(shell, "https://shop.example/file", window, cx);
            event!(download(4, &own.0, "d.pdf"));
            assert_eq!(shell.own_address_input(cx).read(cx).value().as_ref(), "");
            typed(shell, "https://shop.example/file", window, cx);
            let hidden = if own.0 == "t1" { "t2" } else { "t1" };
            event!(download(6, hidden, "f.pdf"));
            let kept = shell.own_address_input(cx).read(cx).value();
            assert_eq!(
                kept.as_ref(),
                "https://shop.example/file",
                "another tab asks"
            );
            typed(shell, "words the person still writes", window, cx);
            event!(download(5, &own.0, "e.pdf"));
            let kept = shell.own_address_input(cx).read(cx).value();
            assert_eq!(kept.as_ref(), "words the person still writes");

            // The next workspace has other tabs under these ids.
            shell.own_pages_gone();
            assert!(!shell.personal.asks(&Kind::Window, &own));
            assert_eq!(says(shell), "“b.pdf” could not be saved.");
        });
        done.unwrap();
    }

    #[gpui::test]
    fn a_saved_file_is_told_after_the_download_that_covered_it(cx: &mut gpui::TestAppContext) {
        cx.update(gpui_component::init);
        let (actions, _commands) = mpsc::channel(8);
        let window = cx.add_window(move |window, cx| {
            let (_, updates) = mpsc::channel(1);
            Shell::new(window, cx, actions, updates, None)
        });
        let (task, _said) = mpsc::unbounded_channel();
        let step = |cx: &mut gpui::TestAppContext, event: Option<FileEvent>, save: Option<u64>| {
            let line = window.update(cx, |shell, window, cx| {
                if let Some(event) = event {
                    let answers = Answers::Session(task.clone());
                    shell.page_file(Kind::Agent("w1".into()), event, answers, window, cx);
                }
                if let Some(id) = save {
                    shell.save_file(id, format!("/tmp/elsewhere/{id}").into(), false, cx);
                }
                shell.file_line().unwrap_or_default()
            });
            line.unwrap()
        };
        let watched = window.update(cx, |shell, _, cx| {
            shell.connected = true;
            shell.watch_tab("w1".into(), Tab("t1".into()), "Watching".into(), cx);
        });
        watched.unwrap();
        step(cx, Some(download(1, "t2", "b.pdf")), Some(1));
        step(cx, Some(download(2, "t1", "a.pdf")), None);
        let asks = step(cx, Some(FileEvent::Saved(1, true)), None);
        assert_eq!(asks, "Save “a.pdf” from shop.example?");
        assert_eq!(step(cx, None, Some(2)), "Downloading “a.pdf”…");
        cx.executor().advance_clock(SAVED_FOR * 3);
        cx.run_until_parked();
        let failed = step(cx, Some(FileEvent::Saved(2, false)), None);
        assert_eq!(failed, "“a.pdf” could not be saved.");
        let dismissed = window.update(cx, |shell, _, cx| {
            shell.personal.files.remove(2);
            cx.notify();
        });
        dismissed.unwrap();
        assert_eq!(step(cx, None, None), "“1” was saved.", "it was never shown");
        cx.executor().advance_clock(SAVED_FOR);
        cx.run_until_parked();
        assert_eq!(step(cx, None, None), "");
    }

    #[gpui::test]
    fn the_line_above_an_agents_tab_asks_for_its_session(cx: &mut gpui::TestAppContext) {
        cx.update(gpui_component::init);
        let (actions, mut commands) = mpsc::channel(8);
        let window = cx.add_window(move |window, cx| {
            let (_, updates) = mpsc::channel(1);
            Shell::new(window, cx, actions, updates, None)
        });
        let (task, mut said) = mpsc::unbounded_channel();
        let done = window.update(cx, |shell, window, cx| {
            let says = |shell: &Shell| shell.file_line().unwrap_or_default();
            shell.connected = true;
            let mut watch =
                |shell: &mut Shell, session: &str, tab: &str, cx: &mut Context<Shell>| {
                    shell.watch_tab(session.into(), Tab(tab.into()), "Watching".into(), cx);
                    let Ok(Command::Watch(start)) = commands.try_recv() else {
                        panic!("expected a watch");
                    };
                    start
                };
            let first = watch(shell, "w1", "t1", cx);
            assert!(first.files.is_some(), "the window answers for the session");
            macro_rules! event {
                ($session:expr, $event:expr) => {
                    shell.update(
                        Update::AgentFile($session.into(), $event, task.clone()),
                        window,
                        cx,
                    )
                };
            }
            let files = || AppWant::Files { multiple: false };
            let kind = Kind::Agent("w1".into());
            // Only the person's own click in the tab they see opens the panel.
            for (tab, by_agent, panel) in [
                ("t1", false, true),
                ("t1", true, false),
                ("t2", false, false),
            ] {
                let FileEvent::Asked(mut request) = asked(9, tab, files()) else {
                    unreachable!()
                };
                request.by_agent = by_agent;
                assert_eq!(
                    shell.wants_panel(&kind, &request),
                    panel,
                    "{tab} {by_agent}"
                );
                assert!(!shell.wants_panel(&Kind::Agent("w2".into()), &request));
            }

            // The question of a hidden tab waits below the tab's own.
            event!("w1", asked(1, "t2", files()));
            assert_eq!(says(shell), "Another tab: shop.example asks for a file.");
            event!("w1", download(2, "t1", "a.pdf"));
            assert_eq!(says(shell), "Save “a.pdf” from shop.example? (1 of 2)");
            shell.answer_file(2, Choice::No, window, cx);
            assert!(shell.personal.asks(&kind, &Tab("t2".into())));
            assert!(!shell.personal.asks(&Kind::Personal, &Tab("t2".into())));

            // Another tab of the session goes on with the same task, another
            // session gets its own, which does not ask for the first.
            assert!(watch(shell, "w1", "t2", cx).files.is_none());
            shell.save_file(1, "/tmp/elsewhere/none".into(), false, cx);
            event!("w1", download(5, "t1", "b.pdf"));
            shell.save_file(5, "/tmp/elsewhere/b.pdf".into(), false, cx);
            assert!(watch(shell, "w2", "t1", cx).files.is_some());
            event!("w1", download(6, "t9", "c.pdf"));
            // A download the person wanted is told where they are.
            event!("w1", FileEvent::Saved(5, true));
            assert_eq!(says(shell), "“b.pdf” was saved.");
        });
        done.unwrap();
        assert!(matches!(
            said.try_recv(),
            Ok(Said::Answer(2, AppAnswer::Refuse))
        ));
    }

    #[gpui::test]
    fn downloads_of_one_name_saved_at_once_get_names_of_their_own(cx: &mut gpui::TestAppContext) {
        cx.update(gpui_component::init);
        let (actions, _commands) = mpsc::channel(8);
        let window = cx.add_window(move |window, cx| {
            let (_, updates) = mpsc::channel(1);
            Shell::new(window, cx, actions, updates, None)
        });
        let state = tempfile::tempdir().unwrap();
        let (answers, _events) = Personal::new(state.path().into()).answer_files();
        let folder = state.path().join("Downloads");
        let saving = window.update(cx, |shell, window, cx| {
            for (id, name) in [(1, "a.pdf"), (2, "a.pdf"), (3, "A.pdf"), (4, "a.pdf")] {
                let event = Reply::File(download(id, "t1", name), answers.clone());
                shell.personal_reply(event, window, cx);
            }
            for id in [1, 2, 3, 4] {
                shell.save_into(id, folder.clone(), cx);
            }
            // One is there before the others have their names, one fails.
            shell.save_file(1, folder.join("a.pdf"), false, cx);
            for event in [FileEvent::Saved(1, true), FileEvent::Saved(4, false)] {
                shell.personal_reply(Reply::File(event, answers.clone()), window, cx);
            }
        });
        saving.unwrap();
        cx.run_until_parked();
        let end = window.update(cx, |shell, _, _| {
            let failed = &shell.personal.files.item(4).unwrap().state;
            assert!(matches!(failed, State::Failed), "it stays as it ended");
            shell.personal.files.taken()
        });
        let mut taken = end.unwrap();
        taken.sort();
        // Which of the two looks first is open.
        let names = taken
            .iter()
            .map(|path| path.to_string_lossy().to_lowercase());
        let wanted = ["a (2).pdf", "a (3).pdf", "a.pdf"].map(|name| folder.join(name));
        let mut names: Vec<_> = names.collect();
        names.sort();
        assert_eq!(
            names,
            wanted.map(|path| path.to_string_lossy().to_lowercase())
        );
    }

    #[gpui::test]
    fn a_saved_line_ends_in_its_time_also_behind_a_question(cx: &mut gpui::TestAppContext) {
        cx.update(gpui_component::init);
        let (actions, _commands) = mpsc::channel(8);
        let window = cx.add_window(move |window, cx| {
            let (_, updates) = mpsc::channel(1);
            Shell::new(window, cx, actions, updates, None)
        });
        let state = tempfile::tempdir().unwrap();
        let (answers, _events) = Personal::new(state.path().into()).answer_files();
        let shown = window.update(cx, |shell, window, cx| {
            shell.connected = true;
            let (requests, _rx) = mpsc::channel(8);
            shell.personal.requests = Some(requests);
            let [tab, other] = ["t1", "t2"].map(|id| Tab(id.into()));
            for id in [&tab, &other] {
                shell.personal.tabs.push(Page::new(id.clone()));
            }
            shell.select_personal(tab, window, cx);
            for (id, tab) in [(1, "t1"), (2, "t2")] {
                let asks = Reply::File(download(id, tab, "a.pdf"), answers.clone());
                shell.personal_reply(asks, window, cx);
                shell.save_file(id, "/tmp/elsewhere/a.pdf".into(), false, cx);
                let saved = Reply::File(FileEvent::Saved(id, true), answers.clone());
                shell.personal_reply(saved, window, cx);
            }
        });
        shown.unwrap();
        cx.run_until_parked();
        let covered = window.update(cx, |shell, window, cx| {
            let asks = Reply::File(download(3, "t1", "b.pdf"), answers.clone());
            shell.personal_reply(asks, window, cx);
        });
        covered.unwrap();
        cx.executor().advance_clock(SAVED_FOR);
        cx.run_until_parked();
        let end = window.update(cx, |shell, window, cx| {
            shell.answer_file(3, Choice::No, window, cx);
            assert_eq!(shell.file_line(), None, "the old line is gone");
            let hidden = shell.personal.files.item(2);
            assert!(hidden.is_some_and(|item| !item.timed), "no timer runs");

            // A question covers this one before the window draws again.
            let asks = Reply::File(download(4, "t1", "c.pdf"), answers.clone());
            shell.personal_reply(asks, window, cx);
            shell.save_file(4, "/tmp/elsewhere/c.pdf".into(), false, cx);
            let saved = Reply::File(FileEvent::Saved(4, true), answers.clone());
            shell.personal_reply(saved, window, cx);
            let asks = Reply::File(download(5, "t1", "d.pdf"), answers.clone());
            shell.personal_reply(asks, window, cx);
        });
        end.unwrap();
        cx.executor().advance_clock(SAVED_FOR * 2);
        cx.run_until_parked();
        let told = window.update(cx, |shell, window, cx| {
            shell.answer_file(5, Choice::No, window, cx);
            shell.file_line()
        });
        let told = told.unwrap();
        assert_eq!(told.as_deref(), Some("“c.pdf” was saved."), "nobody saw it");
        cx.executor().advance_clock(SAVED_FOR);
        cx.run_until_parked();
        let end = window.update(cx, |shell, _, _| shell.file_line());
        assert_eq!(end.unwrap(), None);
    }
}
