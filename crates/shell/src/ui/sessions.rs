//! The agents' sessions, Active and Settled, with their tabs to watch, End,
//! Undo and Revive.

use std::rc::Rc;
use std::time::Instant;

use clast_browser_avatar::{GRID, Ink, Shape};
use clast_browser_sdk::{AgentMark, SessionInfo, SessionState, Stats, Tab};
use gpui::{
    AnyElement, AnyView, App, ClickEvent, Context, Div, EventEmitter, Pixels, ScrollHandle,
    SharedString, Stateful, Window, div, prelude::*,
};
use gpui_component::{
    Disableable as _, Icon, Selectable as _, Sizable as _,
    button::{Button, ButtonVariants as _},
    tooltip::Tooltip,
};
use gpui_kit_assets::IconName;

use super::{InView, reveal, theme};
use crate::sessions::{self, Change, Ended, Groups, Row, SessionKey, UNDO_FOR, unix_ms};

/// The most the open section takes from a sidebar.
pub(crate) const SECTION_HEIGHT: f32 = 220.;

/// How much faster than the tabs above it a section shrinks where the
/// sidebar is too low for both: only then do the tabs.
pub(crate) const GIVES_WAY: f32 = 1000.;

/// What the person asked the view's window for.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum SessionsEvent {
    /// Open the section, or close it.
    Toggle,
    /// Show this tab live, with the line that names it.
    Watch {
        session: SessionKey,
        tab: Tab,
        banner: String,
    },
    /// Ask the service for this. The view already shows it as done;
    /// [`SessionsView::failed`] takes it back.
    Ask(Change),
    /// Ask the person for a server to add.
    AddServer,
}

/// How much room the window gives the view.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) enum Layout {
    /// A section of a sidebar that opens under its header.
    Section,
    /// A part of a page that scrolls as a whole, as in [`super::sidebar`]. It
    /// says what an agent asks for, and a click on a row or a key watches its
    /// tab. Who draws the page draws [`SessionsView::waiting`] where it stays
    /// in view.
    Page,
}

/// A tab of the watched session, by the name of its page.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct NamedTab {
    pub tab: Tab,
    pub label: SharedString,
    /// Its page waits for the person's answer.
    pub asks: bool,
}

/// An avatar's shapes and its session's color, drawn beside a hint.
pub(crate) type Face<'a> = Option<(&'a [Shape], u32)>;

/// Builds a hint: a window whose page would cover GPUI's own brings one.
pub(crate) type Hint = Rc<dyn Fn(&str, Face, &mut Window, &mut App) -> AnyView>;

pub(crate) struct SessionsView {
    layout: Layout,
    /// The last list the service gave; `None` until one arrives or when it
    /// did not answer.
    list: Option<Vec<SessionInfo>>,
    ended: Ended,
    /// The service's stats, and when they were read.
    stats: Option<(Rc<Stats>, Instant)>,
    /// When the last connection ended: older stats tell of other sessions.
    disconnected: Option<Instant>,
    /// The space whose delete waits for the person's confirmation.
    deleting: Option<String>,
    /// Sessions whose revive the service has not answered: one at a time,
    /// so an earlier one's failure never ends a later pick.
    reviving: Vec<String>,
    /// The ends the service is asked to take back, in the order it answers,
    /// and until when Undo can: offered again when it refuses.
    undoing: Vec<(String, u64)>,
    /// Which sessions the four above are about: theirs is only the id, which
    /// a restarted service gives to another.
    marked: Vec<SessionKey>,
    /// The session the keys chose on a page.
    pub selected: Option<SessionKey>,
    /// Keeps the chosen session in view.
    reveal: Rc<InView>,
    /// Keeps the watched tab in view on a page, and which one that is.
    watched_reveal: Rc<InView>,
    named: Option<(String, Tab)>,

    // The window sets these before it draws the view.
    /// Whether the section is open; a page always is.
    pub open: bool,
    /// Whether the service can be asked for anything now.
    pub acts: bool,
    /// The session and tab the window shows live.
    pub watched: Option<(String, Tab)>,
    /// When that session was made, if the window knows: another one can have
    /// its id since.
    pub watched_made: Option<u64>,
    /// The tabs of that session, once the window knows their names: a page
    /// lists them in place of the numbered buttons.
    pub watched_tabs: Vec<NamedTab>,
    /// Whether the app hosts this session out of sight, so that its tabs can
    /// be shown too.
    pub backstage: fn(&App, &str) -> bool,
    /// The most the open section's list takes.
    pub max_height: Pixels,
    /// What scrolls the list: on a page the window's own.
    pub scroll: ScrollHandle,
    /// The height of what names the sessions, above a page's part.
    pub above: Pixels,
    /// Whether the page keeps something else in view than the chosen session.
    pub gives_way: bool,
    pub hint: Hint,
    /// Whose sessions these are, when the view is a server's
    /// ([`super::servers`]): that draws the header, and scrolls the list.
    pub server: Option<SharedString>,
    /// Whether these are this computer's and the page has servers, too.
    pub among_servers: bool,
    /// What the list says without a session.
    pub nothing: SharedString,
}

impl EventEmitter<SessionsEvent> for SessionsView {}

impl SessionsView {
    pub fn new(layout: Layout) -> Self {
        Self {
            layout,
            list: None,
            ended: Ended::default(),
            stats: None,
            disconnected: None,
            deleting: None,
            reviving: Vec::new(),
            undoing: Vec::new(),
            marked: Vec::new(),
            selected: None,
            reveal: Rc::default(),
            watched_reveal: Rc::default(),
            named: None,
            open: false,
            acts: false,
            watched: None,
            watched_made: None,
            watched_tabs: Vec::new(),
            backstage: |_, _| false,
            max_height: theme::ui(SECTION_HEIGHT),
            scroll: ScrollHandle::new(),
            above: Pixels::ZERO,
            gives_way: false,
            hint: Rc::new(|text, _, window, cx| {
                let text = SharedString::from(text.to_owned());
                // Wrapped, so that it fits the smallest window.
                let hint = move |_: &mut Window, _: &mut App| {
                    div().max_w(theme::ui(360.)).child(text.clone())
                };
                Tooltip::element(hint).build(window, cx)
            }),
            server: None,
            among_servers: false,
            nothing: match layout {
                Layout::Page => "No sessions yet. An agent's session shows here once it starts.",
                Layout::Section => "No sessions",
            }
            .into(),
        }
    }

    pub fn list(&self) -> Option<&[SessionInfo]> {
        self.list.as_deref()
    }

    fn listed(&self) -> &[SessionInfo] {
        self.list.as_deref().unwrap_or_default()
    }

    /// Takes the service's list, or that it gave none.
    pub fn set_list(&mut self, list: Option<Vec<SessionInfo>>, cx: &mut Context<Self>) {
        let before = self.selected_place(cx);
        self.list = list;
        self.forget_replaced();
        self.expire();
        // The chosen session stays in view when the order changes.
        let place = self.selected_place(cx);
        if place.is_some() && place != before {
            self.reveal.want(true);
        }
        cx.notify();
    }

    /// The session a change to `id` is about.
    pub fn key(&self, id: &str) -> Option<SessionKey> {
        let marked = self.marked.iter().find(|marked| marked.id == id);
        marked.cloned().or_else(|| self.listed_key(id))
    }

    fn listed_key(&self, id: &str) -> Option<SessionKey> {
        let session = self.listed().iter().find(|session| session.id == id)?;
        Some(SessionKey {
            id: session.id.clone(),
            created_ms: session.created_ms,
        })
    }

    fn mark(&mut self, id: &str) {
        if let Some(listed) = self.listed_key(id) {
            self.marked.retain(|marked| marked.id != id);
            self.marked.push(listed);
        }
    }

    /// Forgets what was asked of a session whose id another one has now.
    fn forget_replaced(&mut self) {
        let list = self.list.as_deref().unwrap_or_default();
        let replaced = |marked: &SessionKey| {
            let other = |s: &SessionInfo| s.id == marked.id && s.created_ms != marked.created_ms;
            list.iter().any(other)
        };
        for SessionKey { id, .. } in self.marked.extract_if(.., |marked| replaced(marked)) {
            self.ended.undo(&id, unix_ms());
            self.deleting.take_if(|deleting| *deleting == id);
            self.reviving.retain(|reviving| *reviving != id);
            self.undoing.retain(|(undone, _)| *undone != id);
        }
    }

    /// Takes the service's stats, read at this time, or that it gave none.
    pub fn show_stats(&mut self, stats: Option<(Rc<Stats>, Instant)>, cx: &mut Context<Self>) {
        self.stats = stats.filter(|(_, at)| self.disconnected.is_none_or(|end| *at > end));
        cx.notify();
    }

    /// Forgets what belongs to the connection that ended: a restarted service
    /// gives the ids to other sessions.
    pub fn disconnect(&mut self, cx: &mut Context<Self>) {
        self.list = None;
        self.stats = None;
        self.disconnected = Some(Instant::now());
        self.ended = Ended::default();
        self.deleting = None;
        self.reviving.clear();
        self.undoing.clear();
        self.marked.clear();
        cx.notify();
    }

    pub fn fresh_stats(&self) -> Option<&Stats> {
        let (stats, at) = self.stats.as_ref()?;
        crate::usage::fresh(*at).then_some(&**stats)
    }

    /// Whether session `id` is a project's own space (#21).
    pub fn is_space(&self, id: &str) -> bool {
        self.listed()
            .iter()
            .any(|s| s.id == id && s.space.is_some())
    }

    /// The space the view asks about deleting.
    pub fn deleting(&self) -> Option<&str> {
        self.deleting.as_deref()
    }

    /// The rows, with the figures and every tab that can be watched here.
    pub fn groups(&self, cx: &App) -> Groups {
        let hidden = self.ended.hidden();
        let mut groups = sessions::groups(self.listed(), unix_ms(), &hidden);
        if let Some(stats) = self.fresh_stats() {
            sessions::add_stats(&mut groups, stats);
        }
        sessions::add_backstage(&mut groups, self.listed(), |id| (self.backstage)(cx, id));
        if self.server.is_some() {
            // A space shows in the app that hosts it, and this one hosts none
            // of a server's.
            let rows = groups.active.iter_mut().chain(&mut groups.settled);
            for row in rows.filter(|row| row.space) {
                row.watchable.clear();
            }
        }
        if self.layout == Layout::Page {
            sessions::add_settled(&mut groups, self.listed());
            for rows in [&mut groups.active, &mut groups.settled] {
                rows.sort_by_key(|row| !row.needs_you);
            }
        }
        groups
    }

    /// Hides the row and offers Undo until the service's grace runs out. A
    /// project's own space asks first ([`Self::delete_space`]).
    #[must_use]
    pub fn end(&mut self, id: &str, cx: &mut Context<Self>) -> Option<Change> {
        if self.is_space(id) {
            self.mark(id);
            self.deleting = Some(id.to_owned());
            cx.notify();
            return None;
        }
        self.hide(id, cx);
        Some(Change::End(id.to_owned()))
    }

    /// The person's answer to the confirmation [`Self::end`] asked for:
    /// deletes the space, with Undo as for any session, or keeps it.
    #[must_use]
    pub fn delete_space(&mut self, delete: bool, cx: &mut Context<Self>) -> Option<Change> {
        let id = self.deleting.take();
        cx.notify();
        let id = id.filter(|_| delete)?;
        self.hide(&id, cx);
        Some(Change::DeleteSpace(id))
    }

    fn hide(&mut self, id: &str, cx: &mut Context<Self>) {
        self.mark(id);
        self.ended.end(id, unix_ms());
        cx.spawn(async move |view, cx| {
            cx.background_executor().timer(UNDO_FOR).await;
            let _ = view.update(cx, |view, cx| {
                view.expire();
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    fn expire(&mut self) {
        let listed = self.list.as_deref().unwrap_or_default();
        self.ended.expire(unix_ms(), listed);
        let ended = self.ended.hidden();
        self.marked.retain(|SessionKey { id, .. }| {
            ended.contains(id)
                || self.deleting.as_ref() == Some(id)
                || self.reviving.contains(id)
                || self.undoing.iter().any(|(undone, _)| undone == id)
        });
    }

    /// Takes the last end back. A page also takes back one it did not ask
    /// for itself, as before the person left it and came back: the chosen
    /// one or the only one, since the list does not say which was last.
    #[must_use]
    pub fn undo(&mut self, cx: &mut Context<Self>) -> Option<Change> {
        let Some(id) = self.ended.latest(unix_ms()).map(str::to_owned) else {
            let groups = (self.layout == Layout::Page).then(|| self.groups(cx))?;
            let ending: Vec<_> = groups.active.iter().filter(|row| row.ending).collect();
            let only = ending.first().filter(|_| ending.len() == 1);
            let row = ending.iter().find(|row| self.is_selected(row)).or(only)?;
            return self.keep(&row.id);
        };
        let until = self.ended.undo(&id, unix_ms())?;
        self.undoing.push((id.clone(), until));
        cx.notify();
        Some(Change::CancelEnd(id))
    }

    /// Takes back the end of a session whose row shows; `None` once it is
    /// taken back, and while the service is at it.
    fn keep(&mut self, id: &str) -> Option<Change> {
        let ending = |s: &SessionInfo| s.id == id && s.state == SessionState::Ending;
        if !self.listed().iter().any(ending) || self.undoing.iter().any(|(undone, _)| undone == id)
        {
            return None;
        }
        self.mark(id);
        // Its row offers Undo again by itself when the service refuses.
        self.undoing.push((id.to_owned(), 0));
        Some(Change::CancelEnd(id.to_owned()))
    }

    fn undone(&mut self, id: &str) -> Option<(String, u64)> {
        let at = self.undoing.iter().position(|(undone, _)| undone == id)?;
        Some(self.undoing.remove(at))
    }

    /// `None` while the service is at it already.
    #[must_use]
    pub fn revive(&mut self, id: &str) -> Option<Change> {
        if self.reviving.iter().any(|reviving| reviving == id) {
            return None;
        }
        self.mark(id);
        self.reviving.push(id.to_owned());
        Some(Change::Revive(id.to_owned()))
    }

    /// The service did what `change` asks.
    pub fn done(&mut self, change: &Change) {
        match change {
            Change::Revive(id) => self.reviving.retain(|reviving| reviving != id),
            Change::CancelEnd(id) => {
                self.undone(id);
                // The list that says so comes later. Until then a second Undo
                // would ask for what is done.
                let list = self.list.iter_mut().flatten();
                for session in list.filter(|s| s.id == *id && s.state == SessionState::Ending) {
                    session.state = SessionState::Active;
                }
            }
            Change::End(_) | Change::DeleteSpace(_) => {}
        }
    }

    /// The service refused `change`, or never got it: shows the session as
    /// it still is.
    pub fn failed(&mut self, change: &Change, cx: &mut Context<Self>) {
        match change {
            // The service still has it: its row comes back, and an Undo on its
            // way has nothing to take back.
            Change::End(id) | Change::DeleteSpace(id) => {
                self.ended.undo(id, unix_ms());
                self.undoing.retain(|(undone, _)| undone != id);
            }
            // It still ends: Undo is offered again for the time left.
            Change::CancelEnd(id) => {
                if let Some((id, until)) = self.undone(id)
                    && unix_ms() < until
                {
                    self.ended.restore(id, until);
                }
            }
            Change::Revive(_) => self.done(change),
        }
        cx.notify();
    }

    fn ask(&self, change: Option<Change>, cx: &mut Context<Self>) {
        if let Some(change) = change {
            cx.emit(SessionsEvent::Ask(change));
        }
    }

    fn watch(row: &Row, tab: &str, cx: &mut Context<Self>) {
        cx.emit(SessionsEvent::Watch {
            session: row.key(),
            tab: Tab(tab.to_owned()),
            banner: sessions::watch_banner(row),
        });
    }

    /// Whether an agent waits for the person.
    pub fn needs_you(&self, cx: &App) -> bool {
        self.groups(cx).active.iter().any(|row| row.needs_you)
    }

    /// How many sessions there are, in words.
    pub fn summary(&self, cx: &App) -> String {
        sessions::summary(&self.groups(cx))
    }

    /// What a click on `row` does, unless its session is gone: a list that
    /// came after the row was drawn can give the id to another session. The
    /// second click of a double click does nothing: after Undo × is there, and
    /// after × the next row.
    fn click<F: Fn(&mut Self, &Row, &mut Context<Self>) + 'static>(
        row: &Row,
        act: F,
        cx: &Context<Self>,
    ) -> impl Fn(&ClickEvent, &mut Window, &mut App) + use<F> {
        let (view, row) = (cx.weak_entity(), row.clone());
        move |event, _, cx| {
            if event.click_count() > 1 {
                return;
            }
            let same = |s: &SessionInfo| s.id == row.id && s.created_ms == row.created_ms;
            let click = |view: &mut Self, cx: &mut Context<Self>| {
                if view.listed().iter().any(same) {
                    act(view, &row, cx);
                }
            };
            view.update(cx, click).ok();
        }
    }

    fn selected_place(&self, cx: &App) -> Option<usize> {
        self.selected.as_ref()?;
        let groups = self.groups(cx);
        rows(&groups).position(|row| self.is_selected(row))
    }

    /// The sessions the keys can choose, in the order the view lists them.
    pub fn stops(&self, cx: &App) -> Vec<SessionKey> {
        rows(&self.groups(cx)).map(Row::key).collect()
    }

    /// Chooses this session, or none.
    pub fn choose(&mut self, session: Option<SessionKey>, cx: &mut Context<Self>) {
        self.reveal.want(session.is_some());
        self.selected = session;
        cx.notify();
    }

    /// The chosen session may move out of view now.
    pub fn let_go(&self) {
        self.reveal.let_go();
    }

    /// How many sessions the service is about to end.
    pub fn ending(&self) -> usize {
        let ending = |s: &&SessionInfo| s.state == SessionState::Ending;
        self.listed().iter().filter(ending).count()
    }

    /// Whether this one is, or the person just ended it here and did not take
    /// that back.
    pub fn ends(&self, id: &str) -> bool {
        let ending = |s: &SessionInfo| s.id == id && s.state == SessionState::Ending;
        let undone = self.undoing.iter().any(|(undone, _)| undone == id);
        !undone && (self.listed().iter().any(ending) || self.ended.hidden().iter().any(|e| e == id))
    }

    /// Whether the chosen session is one of them.
    pub fn chosen_ends(&self, cx: &App) -> bool {
        self.selected_row(cx).is_some_and(|row| row.ending)
    }

    /// Until when Undo takes back the session that was ended last here.
    pub fn undo_until(&self) -> Option<u64> {
        self.ended.latest_until(unix_ms())
    }

    /// Ends the chosen session, as its button does.
    pub fn end_selected(&mut self, cx: &mut Context<Self>) {
        if let Some(row) = self.selected_row(cx).filter(|row| !row.ending) {
            let change = self.end(&row.id, cx);
            self.ask(change, cx);
        }
    }

    /// Revives the chosen session, if it is settled.
    pub fn revive_selected(&mut self, cx: &mut Context<Self>) {
        let groups = self.groups(cx);
        if let Some(row) = groups.settled.iter().find(|row| self.is_selected(row)) {
            let change = self.revive(&row.id);
            self.ask(change, cx);
        }
    }

    /// Takes the last end back, as Undo does.
    pub fn undo_last(&mut self, cx: &mut Context<Self>) {
        let change = self.undo(cx);
        self.ask(change, cx);
    }

    fn is_selected(&self, row: &Row) -> bool {
        (self.selected.as_ref())
            .is_some_and(|key| key.id == row.id && key.created_ms == row.created_ms)
    }

    fn selected_row(&self, cx: &App) -> Option<Row> {
        let groups = self.groups(cx);
        rows(&groups).find(|row| self.is_selected(row)).cloned()
    }

    /// Watches the chosen session's tab.
    pub fn watch_selected(&self, cx: &mut Context<Self>) {
        if let Some(row) = self.selected_row(cx)
            && let Some(tab) = row.tab()
        {
            Self::watch(&row, tab, cx);
        }
    }

    fn hinted(
        &self,
        id: String,
        text: impl Into<SharedString>,
        child: impl IntoElement,
    ) -> Stateful<Div> {
        let (hint, text) = (self.hint.clone(), text.into());
        div()
            .id(SharedString::from(id.clone()))
            .debug_selector(move || id)
            .flex_shrink_0()
            .tooltip(move |window, cx| hint(&text, None, window, cx))
            .child(child)
    }

    /// The browser's totals under the list, labelled as estimates.
    fn stats_footer(&self) -> Option<impl IntoElement + use<>> {
        let (line, note) = sessions::totals(self.fresh_stats()?);
        let hint = self.hint.clone();
        Some(
            div()
                .id("sessions-stats")
                .flex_shrink_0()
                .px(theme::ui(10.))
                .py(theme::ui(4.))
                .border_t_1()
                .border_color(theme::LINE)
                .text_size(theme::ui(theme::TEXT_XS))
                .text_color(theme::FG_3)
                .truncate()
                .tooltip(move |window, cx| hint(&note, None, window, cx))
                .child(line),
        )
    }

    fn header(&self, groups: &Groups, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let summary: SharedString = match &self.list {
            Some(_) => sessions::summary(groups).into(),
            None => "unavailable".into(),
        };
        div()
            .id("sessions-header")
            .h(theme::ui(28.))
            .flex_shrink_0()
            .flex()
            .items_center()
            .gap_1()
            .pl(theme::ui(10.))
            .pr(theme::ui(9.))
            .border_t_1()
            .border_color(theme::LINE)
            .text_size(theme::ui(theme::TEXT_XS))
            .text_color(theme::FG_3)
            .whitespace_nowrap()
            .overflow_hidden()
            .hover(|header| header.bg(theme::SURFACE))
            .on_click(cx.listener(|_, _, _, cx| cx.emit(SessionsEvent::Toggle)))
            .child(
                Icon::new(if self.open {
                    IconName::ChevronDown
                } else {
                    IconName::ChevronRight
                })
                .size(theme::ui(12.)),
            )
            .child(div().child("BROWSER SESSIONS"))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .truncate()
                    .text_right()
                    .child(summary),
            )
            .child(
                self.hinted(
                    "add-server-hint".into(),
                    "Add a server",
                    Button::new("add-server")
                        .ghost()
                        .xsmall()
                        .icon(IconName::Plus)
                        .accessibility_label("Add a server")
                        .on_click(cx.listener(|_, _, _, cx| {
                            // Not the header's click too.
                            cx.stop_propagation();
                            cx.emit(SessionsEvent::AddServer);
                        })),
                ),
            )
    }

    /// Which computer it is, for what a page shows apart from its name.
    fn computer(&self) -> Option<&str> {
        match self.layout {
            Layout::Page if self.among_servers => Some("this computer"),
            Layout::Page => self.server.as_deref(),
            Layout::Section => None,
        }
    }

    fn undo_line(&self, cx: &mut Context<Self>) -> Option<impl IntoElement + use<>> {
        let ended = if self.is_space(self.ended.latest(unix_ms())?) {
            "Space deleted"
        } else {
            "Session ended"
        };
        let ended = match self.computer() {
            Some(computer) => format!("{ended} on {computer}"),
            None => ended.to_owned(),
        };
        Some(
            div()
                .id("sessions-undo")
                .h(theme::ui(28.))
                .flex_shrink_0()
                .flex()
                .items_center()
                .justify_between()
                // In line with the group headings.
                .px(theme::ui(match self.layout {
                    Layout::Page => 12.,
                    Layout::Section => 10.,
                }))
                .text_size(theme::ui(theme::TEXT_XS))
                .text_color(theme::FG_2)
                .child(div().min_w_0().truncate().child(ended))
                .child(
                    div()
                        .flex_shrink_0()
                        .debug_selector(|| "undo-end".to_owned())
                        .child(
                            Button::new("undo-end")
                                .ghost()
                                .xsmall()
                                .label("Undo")
                                .on_click(cx.listener(|view, click: &ClickEvent, _, cx| {
                                    // The second of a double click would be
                                    // on the next line.
                                    if click.click_count() <= 1 {
                                        view.undo_last(cx);
                                    }
                                })),
                        ),
                ),
        )
    }

    /// What deleting the space of `row` loses, with Keep and Delete. Above
    /// the list, as Undo is: in it, a long list could scroll it out of sight.
    fn delete_confirmation(
        &self,
        row: &Row,
        working: bool,
        cx: &mut Context<Self>,
    ) -> impl IntoElement + use<> {
        let answer = |delete: bool| {
            let about = row.id.clone();
            cx.listener(move |view: &mut Self, click: &ClickEvent, _, cx| {
                // The second of a double click would answer the next question,
                // and the keys can ask about another space before this draws.
                if click.click_count() > 1 || view.deleting() != Some(about.as_str()) {
                    return;
                }
                let change = view.delete_space(delete, cx);
                view.ask(change, cx);
            })
        };
        div()
            // A press on a button of one question never answers the next one.
            .id(SharedString::from(format!(
                "delete-{}@{}",
                row.id, row.created_ms
            )))
            .debug_selector(|| "delete-space".to_owned())
            .flex_shrink_0()
            .flex()
            .flex_col()
            .gap_1()
            .mx(theme::ui(10.))
            .my(theme::ui(2.))
            .p(theme::ui(8.))
            .rounded(theme::RADIUS_SM)
            .bg(theme::SURFACE_3)
            .text_size(theme::ui(theme::TEXT_XS))
            .text_color(theme::FG)
            .children(self.computer().map(|computer| format!("On {computer}")))
            .child(sessions::delete_warning(row, working))
            .child(
                div()
                    .flex()
                    .justify_end()
                    .gap_1()
                    .child(
                        Button::new("keep-space")
                            .ghost()
                            .xsmall()
                            .label("Keep")
                            .on_click(answer(false)),
                    )
                    .child(
                        div()
                            .debug_selector(|| "confirm-delete-space".to_owned())
                            .child(
                                Button::new("confirm-delete-space")
                                    .danger()
                                    .xsmall()
                                    .label("Delete")
                                    .disabled(!self.acts)
                                    .on_click(answer(true)),
                            ),
                    ),
            )
    }

    /// What waits for the person's answer: Undo, and the question before a
    /// space is deleted. They stand above the list, which a long one would
    /// scroll out of sight.
    pub fn waiting(&self, cx: &mut Context<Self>) -> Vec<AnyElement> {
        let groups = self.groups(cx);
        let asked = |row: &&Row| self.deleting() == Some(row.id.as_str());
        let confirmation = (groups.active.iter().find(asked).map(|row| (row, true)))
            .or_else(|| groups.settled.iter().find(asked).map(|row| (row, false)))
            .map(|(row, working)| self.delete_confirmation(row, working, cx));
        let undo = self.undo_line(cx).map(IntoElement::into_any_element);
        undo.into_iter()
            .chain(confirmation.map(IntoElement::into_any_element))
            .collect()
    }

    /// The group's heading and its rows.
    fn group(
        &self,
        title: &'static str,
        rows: &[Row],
        settled: bool,
        cx: &mut Context<Self>,
    ) -> Vec<AnyElement> {
        if rows.is_empty() {
            return Vec::new();
        }
        let heading = div()
            .px(theme::ui(4.))
            .pt(theme::ui(4.))
            .text_size(theme::ui(theme::TEXT_XS))
            .text_color(theme::FG_3)
            .child(format!("{title} · {}", rows.len()));
        std::iter::once(heading.into_any_element())
            .chain(rows.iter().enumerate().map(|(place, row)| {
                let page = self.layout == Layout::Page;
                let named = page && self.names_tabs_of(row);
                // On a page the row itself watches a session's only tab.
                let tabs = !named && row.watchable.len() > usize::from(page);
                div()
                    // A press on a row whose id goes to another session before
                    // the release clicks nothing.
                    .id(SharedString::from(format!("{}@{}", row.id, row.created_ms)))
                    .flex()
                    .flex_col()
                    .flex_shrink_0()
                    .when(page, |card| self.card(card, row, place == 0))
                    .child(self.row(row, settled, cx))
                    .when(tabs, |group| group.child(self.watch_buttons(row, cx)))
                    .when(named, |group| group.child(self.named_tabs(row, cx)))
                    .into_any_element()
            }))
            .collect()
    }

    /// A page's row as a card, which stands out while its agent asks for the
    /// person or the keys chose it.
    fn card(&self, card: Stateful<Div>, row: &Row, first: bool) -> Stateful<Div> {
        let chosen = self.is_selected(row);
        // The first one brings what names it into view.
        let above = match first {
            true => theme::ui(36.) + self.above,
            false => theme::ui(6.),
        };
        card.relative()
            .when(chosen && !self.gives_way, |card| {
                card.child(reveal(self.scroll.clone(), self.reveal.clone(), above))
            })
            .rounded(theme::RADIUS_SM)
            .border_1()
            .border_color(match (row.needs_you, chosen) {
                (true, _) => theme::WARNING,
                (false, true) => theme::FG_2,
                (false, false) => theme::LINE,
            })
            .map(|card| match chosen {
                true => card.bg(theme::SURFACE_3),
                false => card
                    .bg(theme::SURFACE)
                    .hover(|card| card.bg(theme::SURFACE_2)),
            })
    }

    /// A row's button. On a page the keys act on the chosen session instead.
    fn button(&self, id: String) -> Button {
        Button::new(SharedString::from(id))
            .ghost()
            .xsmall()
            .tab_stop(self.layout == Layout::Section)
    }

    /// The tab on show, if it is one of this session.
    fn watched_tab_of(&self, row: &Row) -> Option<&Tab> {
        let (session, tab) = self.watched.as_ref()?;
        let same = self.watched_made.is_none_or(|made| made == row.created_ms);
        (same && *session == row.id).then_some(tab)
    }

    fn names_tabs_of(&self, row: &Row) -> bool {
        self.watched_tab_of(row).is_some() && !self.watched_tabs.is_empty()
    }

    /// The tabs of the watched session, with the watched one marked.
    fn named_tabs(&self, row: &Row, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let shown = self.watched.as_ref().map(|(_, tab)| tab);
        let tabs = self.watched_tabs.iter().map(|named| {
            let watched = shown == Some(&named.tab);
            let id = format!("watch-{}-{}", row.id, named.tab.0);
            let tab = named.tab.0.clone();
            let watch = Self::click(row, move |_, row, cx| Self::watch(row, &tab, cx), cx);
            let (hint, title) = (self.hint.clone(), named.label.clone());
            div()
                // By its tab, not its place: a press stays with the tab it
                // began on when the list changes under it.
                .id(SharedString::from(id.clone()))
                .debug_selector(move || id)
                .relative()
                .h(theme::ui(24.))
                .px(theme::ui(6.))
                .flex()
                .items_center()
                .gap_1()
                .rounded(theme::RADIUS_XS)
                .text_color(if watched { theme::FG } else { theme::FG_2 })
                .when(watched, |tab| {
                    let (page, kept) = (self.scroll.clone(), self.watched_reveal.clone());
                    // On the card of a watched session.
                    tab.bg(theme::LINE_STRONG)
                        .child(reveal(page, kept, theme::ui(6.)))
                        .child(
                            div()
                                .absolute()
                                .inset_0()
                                .debug_selector(|| "watched-tab".to_owned()),
                        )
                })
                .when(!watched, |tab| tab.hover(|tab| tab.text_color(theme::FG)))
                .cursor_pointer()
                .role(gpui::Role::Button)
                .aria_label(format!("Watch {}", named.label))
                .tooltip(move |window, cx| hint(&title, None, window, cx))
                .on_click(watch)
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .truncate()
                        .child(named.label.clone()),
                )
                .when(named.asks, |tab| tab.child(asks_mark()))
        });
        div()
            .flex()
            .flex_col()
            .gap(theme::ui(1.))
            .pl(theme::ui(PAGE_TEXT))
            .pr(theme::ui(4.))
            .pb(theme::ui(4.))
            .text_size(theme::ui(theme::TEXT_XS))
            .children(tabs)
    }

    /// One button per tab of the session that can be watched (#9).
    fn watch_buttons(&self, row: &Row, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let (left, bottom) = match self.layout {
            // Under the label, beside the avatar.
            Layout::Page => (PAGE_TEXT, 6.),
            Layout::Section => (30., 2.),
        };
        div()
            .flex()
            .flex_wrap()
            .gap_1()
            .pl(theme::ui(left))
            .pb(theme::ui(bottom))
            .children(row.watchable.iter().enumerate().map(|(i, tab)| {
                let selected = (self.watched_tab_of(row)).is_some_and(|shown| shown.0 == *tab);
                let id = format!("watch-{}-{tab}", row.id);
                let hint = sessions::watch_tooltip(self.fresh_stats(), &row.id, tab);
                let tab = tab.clone();
                let watch = Self::click(row, move |_, row, cx| Self::watch(row, &tab, cx), cx);
                let button = match self.layout {
                    Layout::Page => self
                        .button(id.clone())
                        .outline()
                        // The usual outline is lost on a chosen card.
                        .when(self.is_selected(row), |button| {
                            button.border_color(theme::FG_3)
                        }),
                    Layout::Section => self.button(id.clone()),
                };
                let button = button
                    .label(format!("Tab {}", i + 1))
                    .selected(selected)
                    .accessibility_label(format!("Watch tab {} of {}", i + 1, row.label))
                    .disabled(!self.acts)
                    .on_click(watch);
                self.hinted(format!("{id}-hint"), hint, button)
            }))
    }

    fn row(&self, row: &Row, settled: bool, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let page = self.layout == Layout::Page;
        let (hint, card) = (self.hint.clone(), row.card.join("\n"));
        let (avatar, color) = (row.avatar.clone(), row.color);
        let (end_tooltip, end_label) = if row.space {
            (
                "Delete space…",
                format!("Delete the space of {}", row.label),
            )
        } else {
            let tooltip = match page {
                true => "End session (Delete)",
                false => "End session",
            };
            (tooltip, format!("End {}", row.label))
        };
        let text = div()
            .flex_1()
            .min_w_0()
            .flex()
            .flex_col()
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_1()
                    // Beside an avatar the glyph moves next to the label,
                    // where it stays legible.
                    .when(row.avatar.is_some(), |line| {
                        line.child(
                            glyph_chip(row.color, &row.glyph)
                                .h(theme::ui(14.))
                                .px(theme::ui(3.)),
                        )
                    })
                    .child(
                        div()
                            .truncate()
                            .text_size(theme::ui(theme::TEXT_SM))
                            .text_color(theme::FG)
                            .child(row.label.clone()),
                    ),
            )
            .child(
                div()
                    .truncate()
                    .text_size(theme::ui(theme::TEXT_XS))
                    .text_color(if page { theme::FG_2 } else { theme::FG_3 })
                    .child(match page {
                        true => state_first(row),
                        false => row.detail(),
                    }),
            )
            .when(page, |text| {
                text.children(row.needs.iter().map(|needs| {
                    div()
                        .text_size(theme::ui(theme::TEXT_XS))
                        .text_color(theme::WARNING)
                        .child(needs.clone())
                }))
            });
        // By session and tab, not place: a press whose row moves or gets
        // another tab before the release opens nothing else.
        let target = row.tab().filter(|_| page).map(str::to_owned);
        let opens = format!("open-{}-{}", row.id, target.as_deref().unwrap_or_default());
        let about = div()
            .id(SharedString::from(opens))
            .debug_selector({
                let id = row.id.clone();
                move || format!("open-{id}")
            })
            .flex_1()
            .min_w_0()
            .flex()
            .items_center()
            .gap_2()
            // To the card's edge, so that a click there watches too.
            .when(page, |about| {
                about.pl(theme::ui(PAGE_LEFT)).py(theme::ui(5.))
            })
            .when_some(target, |about, tab| {
                let watch = Self::click(row, move |_, row, cx| Self::watch(row, &tab, cx), cx);
                about.cursor_pointer().on_click(watch)
            })
            .child(match &row.avatar {
                Some(shapes) => avatar_view(shapes, ROW_AVATAR, row.color),
                None => glyph_chip(row.color, &row.glyph).size(theme::ui(18.)),
            })
            .child(text);
        div()
            .id(SharedString::from(format!("session-{}", row.id)))
            .debug_selector({
                let id = row.id.clone();
                move || format!("session-{id}")
            })
            .flex_shrink_0()
            .flex()
            .items_center()
            .gap_2()
            .map(|line| match page {
                // Its card has the rest.
                true => line.pr(theme::ui(4.)),
                false => line
                    .px(theme::ui(4.))
                    .py(theme::ui(3.))
                    .rounded(theme::RADIUS_SM)
                    .when(settled, |line| line.opacity(0.7))
                    .hover(|line| line.bg(theme::SURFACE)),
            })
            .tooltip(move |window, cx| {
                let face = avatar.as_deref().map(|shapes| (shapes, color));
                hint(&card, face, window, cx)
            })
            .child(about)
            // A page says what it needs under the label.
            .when(row.needs_you && !page, |line| {
                line.child(
                    div()
                        .flex_shrink_0()
                        .px(theme::ui(5.))
                        .rounded(theme::RADIUS_XS)
                        .bg(theme::SURFACE_3)
                        .text_size(theme::ui(theme::TEXT_XS))
                        .text_color(theme::INFO)
                        .child("needs you"),
                )
            })
            .when(settled, |line| {
                line.child(
                    self.button(format!("revive-{}", row.id))
                        .label("Revive")
                        .disabled(!self.acts)
                        .on_click(Self::click(
                            row,
                            |view, row, cx| {
                                let change = view.revive(&row.id);
                                view.ask(change, cx);
                            },
                            cx,
                        )),
                )
            })
            .child(if page && row.ending {
                // Ended before the person came back here, or elsewhere.
                self.hinted(
                    format!("undo-{}-hint", row.id),
                    "Keep the session (Ctrl+Z)",
                    self.button(format!("undo-{}", row.id))
                        .label("Undo")
                        .disabled(!self.acts)
                        .on_click(Self::click(
                            row,
                            |view, row, cx| {
                                let change = view.keep(&row.id);
                                view.ask(change, cx);
                            },
                            cx,
                        )),
                )
            } else {
                self.hinted(
                    format!("end-{}-hint", row.id),
                    end_tooltip,
                    self.button(format!("end-{}", row.id))
                        .icon(IconName::Close)
                        .accessibility_label(end_label)
                        .disabled(!self.acts)
                        .on_click(Self::click(
                            row,
                            |view, row, cx| {
                                let change = view.end(&row.id, cx);
                                view.ask(change, cx);
                            },
                            cx,
                        )),
                )
            })
    }
}

impl Render for SessionsView {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let page = self.layout == Layout::Page;
        let named = (self.watched.clone()).filter(|_| !self.watched_tabs.is_empty());
        if self.named != named {
            self.watched_reveal.want(named.is_some());
            self.named = named;
        }
        let groups = self.groups(cx);
        let header = (!page && self.server.is_none()).then(|| self.header(&groups, cx));
        let section = div()
            .id("sessions")
            .when(self.server.is_none(), |section| {
                section.debug_selector(|| "sessions-section".to_owned())
            })
            .flex()
            .flex_col()
            .map(|section| match page {
                true => section.flex_shrink_0(),
                // A server's list scrolls with the other servers.
                false if self.server.is_some() => section.flex_shrink_0(),
                false => {
                    // Its header stays, and what waits for the person's answer.
                    let kept = match (self.deleting(), self.ended.latest(unix_ms())) {
                        _ if !self.open => 28.,
                        (Some(_), _) => 150.,
                        (None, Some(_)) => 56.,
                        (None, None) => 28.,
                    };
                    let section = section.flex_shrink(GIVES_WAY).overflow_hidden();
                    section.min_h(theme::ui(kept))
                }
            })
            .children(header);
        if !page && !self.open {
            return section;
        }
        let waiting = match page {
            true => Vec::new(),
            false => self.waiting(cx),
        };
        let empty = groups.active.is_empty() && groups.settled.is_empty();
        let list = div()
            .id("sessions-list")
            .flex()
            .flex_col()
            .gap(theme::ui(if page { 6. } else { 2. }))
            .when(empty, |list| {
                list.child(
                    div()
                        .px(theme::ui(4.))
                        .py(theme::ui(4.))
                        .text_size(theme::ui(theme::TEXT_XS))
                        .text_color(theme::FG_3)
                        .child(self.nothing.clone()),
                )
            })
            .when(!empty, |list| {
                list.children(self.group("Active", &groups.active, false, cx))
                    .children(self.group("Settled", &groups.settled, true, cx))
            });
        let list = match page {
            true => list.p(theme::ui(6.)).into_any_element(),
            false => list
                .overflow_y_scroll()
                .track_scroll(&self.scroll)
                .when(self.server.is_none(), |list| list.max_h(self.max_height))
                .px(theme::ui(6.))
                .pb(theme::ui(4.))
                .into_any_element(),
        };
        section
            .children(waiting)
            .child(list)
            .children(self.stats_footer())
    }
}

/// The rows in the order the view lists them.
fn rows(groups: &Groups) -> impl Iterator<Item = &Row> {
    groups.active.iter().chain(&groups.settled)
}

/// The place of `len` the keys go to from `at`: the next or the previous one,
/// around the ends.
pub(crate) fn neighbor(len: usize, at: Option<usize>, forward: bool) -> Option<usize> {
    let last = len.checked_sub(1)?;
    Some(match (at, forward) {
        (Some(at), true) if at < last => at + 1,
        (_, true) => 0,
        (Some(at), false) if at > 0 => at - 1,
        (_, false) => last,
    })
}

/// Avatar sizes; smaller places keep the color and glyph chip (#20).
const ROW_AVATAR: f32 = 24.;

/// Where a page's row begins in its card, and its text beside the avatar.
const PAGE_LEFT: f32 = 6.;
const PAGE_TEXT: f32 = PAGE_LEFT + ROW_AVATAR + 8.;

/// The line under a page's label. A narrow page cuts its end, so what the
/// person has to know of the session is first.
fn state_first(row: &Row) -> String {
    let about = [
        row.ending.then_some("ending"),
        row.idle.then_some("idle"),
        row.space.then_some("space"),
        row.keeps.as_deref().filter(|_| !row.space),
        row.watchable.is_empty().then_some("nothing to watch"),
    ];
    let tabs = match row.tabs {
        1 => "1 tab".to_owned(),
        tabs => format!("{tabs} tabs"),
    };
    let rest = [tabs.as_str(), &row.engine].map(Some);
    let parts: Vec<_> = about.into_iter().chain(rest).flatten().collect();
    parts.join(" · ")
}

/// Marks a tab whose question waits for the person.
fn asks_mark() -> impl IntoElement {
    div()
        .id("asks")
        .debug_selector(|| "asks-mark".into())
        .flex_none()
        .role(gpui::Role::Image)
        .aria_label("Waiting for your answer")
        .child(Icon::new(IconName::Download).size(theme::ui(12.)))
}

/// The width of [`agent_chip`].
pub(crate) const AGENT_CHIP: f32 = 20.;

/// A joined agent's color with its glyph, as tab rows and the list of
/// approved agents show it.
pub(crate) fn agent_chip(mark: &AgentMark) -> Div {
    glyph_chip(sessions::chip_color(mark.color), &mark.glyph)
        .w(theme::ui(AGENT_CHIP))
        .h(theme::ui(14.))
}

/// The session's color with its glyph, sized by the caller.
fn glyph_chip(color: u32, glyph: &str) -> Div {
    div()
        .text_size(theme::ui(9.))
        .flex_shrink_0()
        .flex()
        .items_center()
        .justify_center()
        .rounded(theme::RADIUS_XS)
        .bg(gpui::rgb(color))
        .text_color(gpui::rgb(0x111111))
        .font_weight(gpui::FontWeight::BOLD)
        .child(glyph.to_owned())
}

/// Paints an avatar's shapes in a `size`-pixel square (#20); `color` is
/// the session's.
fn avatar_view(shapes: &[Shape], size: f32, color: u32) -> Div {
    let size = theme::ui(size);
    let unit = size / f32::from(GRID);
    let at = |v: u8| unit * f32::from(v);
    div()
        .relative()
        .flex_shrink_0()
        .size(size)
        .children(shapes.iter().map(|shape| {
            let fill: gpui::Fill = match shape.ink {
                Ink::Session => gpui::rgb(color).into(),
                Ink::Body => theme::BG.into(),
                Ink::Eye => theme::FG.into(),
            };
            div()
                .absolute()
                .left(at(shape.x))
                .top(at(shape.y))
                .w(at(shape.w))
                .h(at(shape.h))
                .rounded(at(shape.radius))
                .bg(fill)
        }))
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;

    use gpui::{Entity, Modifiers, TestAppContext, VisualTestContext, px};
    use gpui_component::Root;

    use super::*;

    type Events = Rc<RefCell<Vec<SessionsEvent>>>;

    /// Chooses the next session, as the window's keys do.
    fn step(view: &mut SessionsView, forward: bool, cx: &mut Context<SessionsView>) {
        let stops = view.stops(cx);
        let at = stops
            .iter()
            .position(|stop| Some(stop) == view.selected.as_ref());
        let next = neighbor(stops.len(), at, forward).map(|place| stops[place].clone());
        view.choose(next, cx);
    }

    /// What a window with a page draws around the view.
    struct Screen(Entity<SessionsView>);

    impl Render for Screen {
        fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
            let (waiting, scroll) = self.0.update(cx, |view, cx| {
                let waiting = match view.layout {
                    Layout::Page => view.waiting(cx),
                    Layout::Section => Vec::new(),
                };
                (waiting, view.scroll.clone())
            });
            let list = div()
                .id("page")
                .flex_1()
                .min_h_0()
                .overflow_y_scroll()
                .track_scroll(&scroll)
                .child(self.0.clone());
            div()
                .size_full()
                .flex()
                .flex_col()
                .children(waiting)
                .child(list)
        }
    }

    fn open(
        layout: Layout,
        list: Vec<SessionInfo>,
        cx: &mut TestAppContext,
    ) -> (Entity<SessionsView>, Events, &mut VisualTestContext) {
        cx.update(crate::ui::init);
        let events = Events::default();
        let heard = events.clone();
        let mut opened = None;
        let (_, window) = cx.add_window_view(|window, cx| {
            let view = cx.new(|cx| {
                let mut view = SessionsView::new(layout);
                (view.open, view.acts) = (true, true);
                view.set_list(Some(list), cx);
                view
            });
            cx.subscribe(&view, move |_, _, event: &SessionsEvent, _| {
                heard.borrow_mut().push(event.clone());
            })
            .detach();
            opened = Some(view.clone());
            let screen = cx.new(|_| Screen(view));
            Root::new(screen, window, cx)
        });
        window.run_until_parked();
        (opened.unwrap(), events, window)
    }

    fn session(id: &str, state: &str, tabs: &[&str], requests: &[(&str, &str)]) -> SessionInfo {
        let requests: Vec<_> = requests
            .iter()
            .map(|(tab, detail)| {
                serde_json::json!({"tab": tab, "request": "h1", "reason": "login",
                                   "detail": detail, "since_ms": 0})
            })
            .collect();
        serde_json::from_value(serde_json::json!({
            "id": id, "created_ms": 0, "agents": 1, "tabs": tabs.len(),
            "provenance": "explicit", "state": state, "engine": "chromium",
            "mode": "headless", "open_tabs": tabs, "human_requests": requests,
        }))
        .unwrap()
    }

    fn key(id: &str) -> SessionKey {
        SessionKey {
            id: id.into(),
            created_ms: 0,
        }
    }

    fn click(window: &mut VisualTestContext, selector: &'static str) {
        let at = window.debug_bounds(selector).expect(selector).center();
        window.simulate_click(at, Modifiers::none());
        window.run_until_parked();
    }

    /// The ids and the tabs a pick watches, in the order the view lists them.
    fn listed(view: &Entity<SessionsView>, cx: &VisualTestContext) -> Vec<(String, String)> {
        cx.read(|cx| {
            let groups = view.read(cx).groups(cx);
            let tab = |row: &Row| row.tab().unwrap_or("-").to_owned();
            rows(&groups)
                .map(|row| (row.id.clone(), tab(row)))
                .collect()
        })
    }

    fn pairs(pairs: &[(&str, &str)]) -> Vec<(String, String)> {
        let owned = |(id, tab): &(&str, &str)| (id.to_string(), tab.to_string());
        pairs.iter().map(owned).collect()
    }

    /// Watches `t1` of `w1`, whose tabs are these.
    fn watch(view: &Entity<SessionsView>, tabs: &[&str], window: &mut VisualTestContext) {
        view.update(window, |view, cx| watches(view, tabs, cx));
        window.run_until_parked();
    }

    fn watches(view: &mut SessionsView, tabs: &[&str], cx: &mut Context<SessionsView>) {
        view.watched = Some(("w1".into(), Tab("t1".into())));
        let named = tabs.iter().map(|tab| NamedTab {
            tab: Tab((*tab).into()),
            label: "A page with a title".into(),
            asks: false,
        });
        view.watched_tabs = named.collect();
        view.set_list(Some(vec![session("w1", "active", tabs, &[])]), cx);
        cx.notify();
    }

    /// The sidebar has room for about 20 letters.
    #[test]
    fn a_page_says_what_a_session_is_in_before_the_room_ends() {
        let row = |state, tabs: &[&str]| {
            let groups = sessions::groups(&[session("w1", state, tabs, &[])], 0, &[]);
            state_first(rows(&groups).next().unwrap())
        };
        assert_eq!(row("active", &["t1"]), "1 tab · Chromium");
        let ending = row("ending", &["t1", "t2", "t3"]);
        assert!(ending.starts_with("ending · "), "{ending}");
        assert_eq!(row("active", &[]), "nothing to watch · 0 tabs · Chromium");
        let settled = row("settled", &["t1"]);
        assert!(settled.starts_with("kept until you end it"), "{settled}");
    }

    #[gpui::test]
    fn a_press_stays_with_the_tab_it_began_on_when_the_list_changes(cx: &mut TestAppContext) {
        let list = vec![session("w1", "active", &["t1", "t2", "t3"], &[])];
        let (view, events, window) = open(Layout::Page, list, cx);
        watch(&view, &["t2", "t3", "t1"], window);
        let at = window.debug_bounds("watch-w1-t2").unwrap().center();
        window.simulate_mouse_down(at, gpui::MouseButton::Left, Modifiers::none());
        watch(&view, &["t3", "t1"], window);
        let now = window.debug_bounds("watch-w1-t3").unwrap();
        assert!(now.contains(&at), "another tab came under the pointer");
        window.simulate_mouse_up(at, gpui::MouseButton::Left, Modifiers::none());
        assert!(events.take().is_empty());
        window.simulate_click(at, Modifiers::none());
        assert!(matches!(
            &events.take()[..],
            [SessionsEvent::Watch { tab, .. }] if tab.0 == "t3"
        ));
        // It is the same one in another place, and no other is.
        let press = |released: &'static str, window: &mut VisualTestContext| {
            watch(&view, &["t1", "t2", "t3"], window);
            let from = window.debug_bounds("watch-w1-t2").unwrap().center();
            window.simulate_mouse_down(from, gpui::MouseButton::Left, Modifiers::none());
            watch(&view, &["t2", "t3", "t1"], window);
            let to = window.debug_bounds(released).unwrap().center();
            window.simulate_mouse_up(to, gpui::MouseButton::Left, Modifiers::none());
            events.take()
        };
        assert!(matches!(
            &press("watch-w1-t2", window)[..],
            [SessionsEvent::Watch { tab, .. }] if tab.0 == "t2"
        ));
        assert!(press("watch-w1-t3", window).is_empty());
    }

    #[gpui::test]
    fn the_list_opens_and_resizes_with_the_watched_tab_in_sight(cx: &mut TestAppContext) {
        let (view, _, window) = open(Layout::Page, Vec::new(), cx);
        let resize = |window: &mut VisualTestContext, height: f32| {
            window.simulate_resize(gpui::size(px(200.), px(height)));
            window.run_until_parked();
        };
        let in_sight = |window: &mut VisualTestContext, height: f32| {
            let tab = window.debug_bounds("watched-tab").unwrap();
            tab.top() >= px(0.) && tab.bottom() <= px(height)
        };
        resize(window, 120.);
        // Tabs can close before the window draws the first list.
        let tabs = ["t2", "t3", "t4", "t5", "t6", "t1"];
        window.update(|_, cx| {
            for tabs in [&["t0", "t2", "t3", "t4", "t5", "t6", "t1"][..], &tabs] {
                view.update(cx, |view, cx| watches(view, tabs, cx));
            }
        });
        window.run_until_parked();
        assert!(in_sight(window, 120.));
        // A window can open high and get its real size after the list.
        for height in [900., 120.] {
            resize(window, height);
            assert!(in_sight(window, height), "{height}");
        }
        // A later list leaves the person where they scrolled to, also with
        // other tabs of the same session.
        let scroll_up = |window: &mut VisualTestContext| {
            view.update(window, |view, cx| {
                view.scroll.set_offset(gpui::point(px(0.), px(0.)));
                cx.notify();
            });
        };
        scroll_up(window);
        watch(&view, &["t3", "t4", "t5", "t6", "t1", "t7"], window);
        assert!(!in_sight(window, 120.));
        scroll_up(window);
        let sessions = vec![
            session("w1", "active", &tabs, &[]),
            session("w2", "active", &["t1"], &[]),
        ];
        view.update(window, |view, cx| view.set_list(Some(sessions), cx));
        window.run_until_parked();
        assert!(!in_sight(window, 120.));
    }

    #[gpui::test]
    fn on_a_page_a_session_that_needs_the_person_comes_first_with_its_tab_and_reason(
        cx: &mut TestAppContext,
    ) {
        let list = vec![
            session("w1", "active", &["t1", "t2"], &[]),
            session(
                "w2",
                "active",
                &["t1", "t2"],
                &[("t1@0", "the\nbank\u{202e}")],
            ),
        ];
        let (view, events, window) = open(Layout::Page, list.clone(), cx);
        assert_eq!(listed(&view, window), pairs(&[("w2", "t1"), ("w1", "t2")]));
        let needs = window.read(|cx| view.read(cx).groups(cx).active[0].needs.clone());
        assert_eq!(needs, ["Needs you: sign in — the bank"]);
        click(window, "open-w2");
        assert_eq!(
            events.take(),
            [SessionsEvent::Watch {
                session: key("w2"),
                tab: Tab("t1".into()),
                banner: "Watching w2 · Chromium".into(),
            }]
        );
        let (view, _, window) = open(Layout::Section, list, cx);
        assert_eq!(listed(&view, window), pairs(&[("w1", "t2"), ("w2", "t1")]));
    }

    #[gpui::test]
    fn only_a_page_offers_a_settled_sessions_tabs(cx: &mut TestAppContext) {
        let list = vec![
            session("w1", "settled", &["t1"], &[]),
            session("w2", "active", &[], &[]),
        ];
        let (view, _, window) = open(Layout::Page, list.clone(), cx);
        assert_eq!(listed(&view, window), pairs(&[("w2", "-"), ("w1", "t1")]));
        let (view, _, window) = open(Layout::Section, list, cx);
        assert_eq!(listed(&view, window), pairs(&[("w2", "-"), ("w1", "-")]));
    }

    #[gpui::test]
    fn the_keys_go_around_the_sessions_and_act_on_the_chosen_one(cx: &mut TestAppContext) {
        let list = vec![
            session("w1", "active", &["t1"], &[]),
            session("w2", "active", &[], &[]),
            session("w3", "settled", &["t1"], &[]),
        ];
        let (view, events, window) = open(Layout::Page, list, cx);
        let mut press = |forward, chosen: &str| {
            view.update(window, |view, cx| {
                step(view, forward, cx);
                assert_eq!(view.selected, Some(key(chosen)));
            });
        };
        press(false, "w3");
        press(true, "w1");
        press(false, "w3");
        press(false, "w2");
        view.update(window, |view, cx| {
            // It has no tab, and is not settled.
            view.watch_selected(cx);
            view.revive_selected(cx);
            view.end_selected(cx);
            view.selected = Some(key("gone"));
            view.end_selected(cx);
            step(view, true, cx);
            assert_eq!(view.selected, Some(key("w1")));
            view.selected = Some(key("w3"));
            view.revive_selected(cx);
            // The service is at it already.
            view.revive_selected(cx);
        });
        assert_eq!(
            events.take(),
            [
                SessionsEvent::Ask(Change::End("w2".into())),
                SessionsEvent::Ask(Change::Revive("w3".into())),
            ]
        );
    }

    #[gpui::test]
    fn end_hides_the_row_until_undo_or_a_refusal(cx: &mut TestAppContext) {
        let list = vec![session("w1", "active", &["t1"], &[])];
        let (view, events, window) = open(Layout::Page, list, cx);
        click(window, "end-w1-hint");
        let end = Change::End("w1".into());
        assert_eq!(events.take(), [SessionsEvent::Ask(end.clone())]);
        assert_eq!(listed(&view, window), []);
        view.update(window, |view, cx| view.failed(&end, cx));
        assert_eq!(listed(&view, window), pairs(&[("w1", "t1")]));

        window.run_until_parked();
        click(window, "end-w1-hint");
        click(window, "undo-end");
        let undo = Change::CancelEnd("w1".into());
        assert_eq!(
            events.take(),
            [end, undo.clone()].map(SessionsEvent::Ask),
            "a click on a button does not watch the row's tab"
        );
        assert_eq!(listed(&view, window), pairs(&[("w1", "t1")]));
        // It still ends: the row goes again, and Undo is offered again.
        view.update(window, |view, cx| view.failed(&undo, cx));
        window.run_until_parked();
        assert_eq!(listed(&view, window), []);
        assert!(window.debug_bounds("undo-end").is_some());
    }

    #[gpui::test]
    fn a_refused_end_leaves_nothing_to_undo(cx: &mut TestAppContext) {
        let list = vec![
            session("w1", "active", &["t1"], &[]),
            session("w2", "active", &["t1"], &[]),
        ];
        let (view, _, window) = open(Layout::Page, list, cx);
        let shown = |window: &VisualTestContext| -> Vec<_> {
            let listed = listed(&view, window).into_iter();
            listed.map(|(id, _)| id).collect()
        };
        let (end, undo) = (Change::End("w1".into()), Change::CancelEnd("w1".into()));
        view.update(window, |view, cx| {
            assert_eq!(view.end("w1", cx), Some(end.clone()));
            assert_eq!(view.undo(cx), Some(undo.clone()));
            view.failed(&end, cx);
            view.failed(&undo, cx);
        });
        assert_eq!(shown(window), ["w1", "w2"], "it never ended");
        // Two at once: each refusal is about its own session.
        view.update(window, |view, cx| {
            for id in ["w1", "w2"] {
                view.end(id, cx).unwrap();
            }
            assert_eq!(view.undo(cx), Some(Change::CancelEnd("w2".into())));
            assert_eq!(view.undo(cx), Some(undo.clone()));
            view.failed(&Change::CancelEnd("w2".into()), cx);
            view.done(&undo);
        });
        assert_eq!(shown(window), ["w1"]);
        view.update(window, |view, cx| view.disconnect(cx));
        assert!(window.read(|cx| view.read(cx).ended.hidden().is_empty()));
        // Undone twice: the first answer is not about the second Undo.
        view.update(window, |view, cx| {
            for _ in 0..2 {
                view.end("w1", cx).unwrap();
                assert_eq!(view.undo(cx), Some(undo.clone()));
            }
            view.done(&undo);
            view.failed(&undo, cx);
            assert_eq!(view.ended.latest(unix_ms()), Some("w1"));
        });
    }

    /// A restarted service gave the id of the chosen session to another.
    #[gpui::test]
    fn neither_a_choice_nor_an_old_row_acts_on_a_session_that_took_the_id(cx: &mut TestAppContext) {
        let first = session("w1", "active", &["t1"], &[]);
        let later = SessionInfo {
            created_ms: 1,
            ..first.clone()
        };
        let stats: Stats = serde_json::from_value(serde_json::json!({"sessions": []})).unwrap();
        let stats = Rc::new(stats);
        let (view, events, window) = open(Layout::Page, vec![first.clone()], cx);
        let at = window.debug_bounds("end-w1-hint").unwrap().center();
        let old = Instant::now();
        view.update(window, |view, cx| {
            step(view, true, cx);
            assert_eq!(view.selected, Some(key("w1")));
            view.disconnect(cx);
            view.set_list(Some(vec![later]), cx);
            view.end_selected(cx);
            view.watch_selected(cx);
            view.show_stats(Some((stats.clone(), old)), cx);
            assert!(view.fresh_stats().is_none(), "of the service before");
            view.show_stats(Some((stats, Instant::now())), cx);
            assert!(view.fresh_stats().is_some());
        });
        assert_eq!(events.take(), []);

        // Pressed on the old row, released on the new one.
        view.update(window, |view, cx| {
            view.set_list(Some(vec![first.clone()]), cx)
        });
        window.run_until_parked();
        window.simulate_mouse_down(at, gpui::MouseButton::Left, Modifiers::none());
        let later = SessionInfo {
            created_ms: 1,
            ..first.clone()
        };
        view.update(window, |view, cx| {
            view.set_list(Some(vec![later.clone()]), cx)
        });
        window.run_until_parked();
        window.simulate_mouse_up(at, gpui::MouseButton::Left, Modifiers::none());
        assert_eq!(events.take(), []);

        // Clicked before the new list was drawn.
        let row = sessions::row(&first, 0);
        let ends = |view: &mut SessionsView, row: &Row, cx: &mut Context<SessionsView>| {
            let change = view.end(&row.id, cx);
            view.ask(change, cx);
        };
        let old = view.update(window, |_, cx| SessionsView::click(&row, ends, cx));
        window.update(|window, cx| old(&ClickEvent::Mouse(Default::default()), window, cx));
        assert_eq!(events.take(), []);
        let row = sessions::row(&later, 0);
        let new = view.update(window, |_, cx| SessionsView::click(&row, ends, cx));
        let mut second = gpui::MouseClickEvent::default();
        second.up.click_count = 2;
        window.update(|window, cx| new(&ClickEvent::Mouse(second), window, cx));
        assert_eq!(events.take(), [], "the second click of a double click");
        window.update(|window, cx| new(&ClickEvent::Mouse(Default::default()), window, cx));
        assert_eq!(
            events.take(),
            [SessionsEvent::Ask(Change::End("w1".into()))]
        );
    }

    /// The connection to a server can break and come back between two lists.
    #[gpui::test]
    fn nothing_asked_of_a_session_passes_to_another_that_got_its_id(cx: &mut TestAppContext) {
        let first = session("w1", "settled", &["t1"], &[]);
        let made = |created_ms, space: Option<&str>| SessionInfo {
            created_ms,
            space: space.map(Into::into),
            ..first.clone()
        };
        let (view, _, window) = open(Layout::Section, Vec::new(), cx);
        view.update(window, |view, cx| {
            let made_at = |view: &SessionsView| view.key("w1").map(|key| key.created_ms);

            view.set_list(Some(vec![made(1, None)]), cx);
            view.end("w1", cx).unwrap();
            view.set_list(Some(Vec::new()), cx);
            assert_eq!(made_at(view), Some(1), "Undo is still about it");
            view.set_list(Some(vec![made(2, None)]), cx);
            assert_eq!(view.undo(cx), None);
            assert!(view.ended.hidden().is_empty(), "the other one shows");
            assert_eq!(made_at(view), Some(2));

            view.end("w1", cx).unwrap();
            view.undo(cx).unwrap();
            view.set_list(Some(vec![made(3, None)]), cx);
            view.failed(&Change::CancelEnd("w1".into()), cx);
            assert!(view.ended.hidden().is_empty(), "nor does a late refusal");

            view.revive("w1").unwrap();
            assert_eq!(view.revive("w1"), None);
            view.set_list(Some(vec![made(4, Some("/src/shop"))]), cx);
            assert!(view.revive("w1").is_some());

            assert_eq!(view.end("w1", cx), None);
            assert_eq!(view.deleting(), Some("w1"));
            view.set_list(Some(vec![made(5, Some("/src/shop"))]), cx);
            assert_eq!(view.delete_space(true, cx), None);
        });
    }

    #[gpui::test]
    fn a_page_shows_tab_buttons_from_the_second_tab_on(cx: &mut TestAppContext) {
        let list = vec![
            session("w1", "active", &["t1"], &[]),
            session("w2", "active", &["t1", "t2"], &[]),
        ];
        let (_, _, window) = open(Layout::Page, list.clone(), cx);
        assert!(window.debug_bounds("watch-w1-t1-hint").is_none());
        assert!(window.debug_bounds("watch-w2-t1-hint").is_some());
        let (_, _, window) = open(Layout::Section, list, cx);
        assert!(window.debug_bounds("watch-w1-t1-hint").is_some());
    }

    /// The person ended it, opened Usage and came back.
    #[gpui::test]
    fn a_page_offers_undo_for_a_session_that_is_ending(cx: &mut TestAppContext) {
        let list = vec![
            session("w1", "ending", &["t1"], &[]),
            session("w2", "active", &["t1"], &[]),
        ];
        let undo = [SessionsEvent::Ask(Change::CancelEnd("w1".into()))];
        let (view, events, window) = open(Layout::Page, list.clone(), cx);
        click(window, "undo-w1-hint");
        assert_eq!(events.take(), undo);
        view.update(window, |view, cx| {
            // The service is at it already.
            view.undo_last(cx);
            view.failed(&Change::CancelEnd("w1".into()), cx);
            view.undo_last(cx);
            view.selected = Some(key("w1"));
            view.end_selected(cx);
            // Done, and the list that says so is still to come.
            view.done(&Change::CancelEnd("w1".into()));
            view.undo_last(cx);
            assert_eq!(view.keep("w1"), None);
        });
        assert_eq!(events.take(), undo, "Ctrl+Z too, and it cannot end twice");
        // The list does not say which of two ended last.
        let two = ["w1", "w2"].map(|id| session(id, "ending", &["t1"], &[]));
        view.update(window, |view, cx| {
            view.selected = None;
            view.set_list(Some(two.to_vec()), cx);
            view.undo_last(cx);
            view.selected = Some(key("w1"));
            view.undo_last(cx);
        });
        assert_eq!(events.take(), undo, "the chosen one");
        let (view, _, window) = open(Layout::Section, list, cx);
        assert!(window.debug_bounds("undo-w1-hint").is_none());
        view.update(window, |view, cx| assert_eq!(view.undo(cx), None));
    }

    #[gpui::test]
    fn the_chosen_session_stays_in_view_when_the_order_changes(cx: &mut TestAppContext) {
        let ids: Vec<_> = (1..=30).map(|n| format!("w{n}")).collect();
        let list = |asks: &str| -> Vec<_> {
            let requests: &[_] = &[("t1", "")];
            ids.iter()
                .map(|id| {
                    let requests = if id == asks { requests } else { &[] };
                    session(id, "active", &["t1"], requests)
                })
                .collect()
        };
        let (view, _, window) = open(Layout::Page, list(""), cx);
        window.simulate_resize(gpui::size(gpui::px(420.), gpui::px(260.)));
        window.run_until_parked();
        let in_view = |window: &mut VisualTestContext| {
            let row = window.debug_bounds("session-w30").unwrap();
            row.top() >= gpui::px(0.) && row.bottom() <= gpui::px(260.)
        };
        assert!(!in_view(window));
        view.update(window, |view, cx| step(view, false, cx));
        window.run_until_parked();
        assert!(in_view(window), "the keys bring it into view");
        view.update(window, |view, cx| view.set_list(Some(list("w30")), cx));
        window.run_until_parked();
        assert!(in_view(window), "it moved to the top");
    }
}
