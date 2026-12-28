//! The window's Settings screen: the shared view with the settings that work
//! on Linux and Windows, and what the running service uses of them.

use std::path::PathBuf;
use std::time::Duration;

use clast_browser_sdk::settings::{Key, Setting};
use clast_browser_sdk::{Endpoint, Error, ErrorCode};
use gpui::{
    Context, Entity, FocusHandle, KeyDownEvent, Modifiers, SharedString, SvgRenderer, Task, Window,
    div, prelude::*,
};
use gpui_component::{
    Placement, Sizable as _,
    button::{Button, ButtonVariants as _},
};
use gpui_kit_assets::IconName;
use tokio::sync::mpsc;
use tokio::time::timeout;

use super::home::{HomeWindow, NO_ANSWER, NOT_RUNNING, OTHER_STATE_DIR, failure};
use super::own_window::OwnWindow;
use super::{content_width, replace_view};
use crate::sessions::{POLL_EVERY, SessionKey};
use crate::settings::Section;
use crate::settings_search::{Entry, Target};
use crate::ui::settings::{Offer, Own, SettingsEvent, SettingsView};
use crate::ui::theme;

/// How long the service may take to say what it runs with.
const ANSWER_WITHIN: Duration = Duration::from_secs(5);

/// A narrower window lists the sections as icons.
const NAMES_SECTIONS: f32 = 640.;

/// The settings that do something without a window that hosts personal tabs.
const OFFER: Offer = Offer {
    sections: &[
        Section::Tabs,
        Section::Appearance,
        Section::Sessions,
        Section::Agents,
        Section::Search,
        Section::Journal,
        Section::Service,
    ],
    without: &[
        Target::Key(Key::PersonalEngine),
        Target::Key(Key::AutoAllowJoin),
        Target::Key(Key::AgentOpen),
        Target::Key(Key::CursorRefActions),
        Target::Login,
        // Half of them choose between engines.
        Target::Prefixes,
        #[cfg(windows)]
        Target::AgentApps,
        #[cfg(windows)]
        Target::Key(Key::UpdateAgents),
    ],
    engines: if cfg!(target_os = "linux") {
        &["automatic", "chromium", "firefox"]
    } else {
        &["automatic", "chromium"]
    },
    describe: |section| match section {
        Section::Tabs if cfg!(target_os = "linux") => {
            "Choose the engine for new agent workspaces, and manage idle tabs. Sleep and the limit are for Chromium: an idle Firefox tab only slows down."
        }
        Section::Tabs => "Choose the engine for new agent workspaces, and manage idle tabs.",
        Section::Appearance => {
            "How large the browser's own controls are. A page you watch gets the room they leave."
        }
        Section::Agents if cfg!(target_os = "linux") => {
            "Which coding agents use this browser, and how often a tab you watch or drive is drawn."
        }
        Section::Agents => "How often a tab you watch or drive is drawn.",
        Section::Search => {
            "Where the address bar of your own tabs sends text that is not an address."
        }
        Section::Service => "When the browser service stops on its own.",
        _ => section.description(),
    },
    size_hint: None,
    restarts: false,
    // Only the cursor preview moves, and the section is not here yet. Its pages
    // make GPU devices of their own. Some Vulkan loaders crash when a device
    // comes or goes while another thread uses one, as this window does (#830).
    reduce_motion: || false,
};

/// Whether a setting is on this screen.
pub(super) fn offers(entry: &Entry) -> bool {
    OFFER.has(entry)
}

/// Where the screen was opened, and where closing it goes.
pub(super) enum Back {
    /// The session marked in the list.
    Sessions(Option<SessionKey>),
    /// Opened for a setting, if there is one, from the person's own tabs.
    OwnTabs(Option<&'static Entry>),
}

/// What the window learns of the service's settings.
#[derive(Debug)]
enum Read {
    /// What the service runs with.
    Running(Vec<Setting>),
    /// Why it does not say, for the person. It reads the window's file when
    /// it next starts.
    Unknown(String),
    /// The service that answers has another state directory: it never reads
    /// the window's file.
    Elsewhere,
}

async fn read_settings(endpoint: &Endpoint) -> Read {
    let ask = || timeout(ANSWER_WITHIN, endpoint.settings());
    let refused = |error: &Error| error.code() == Some(ErrorCode::Unauthorized);
    let mut read = ask().await;
    // A service writes a new token when it starts, as it may have done for
    // this connection.
    if matches!(&read, Ok(Err(error)) if refused(error)) {
        read = ask().await;
    }
    match read {
        Ok(Ok(running)) => Read::Running(running),
        Ok(Err(error)) => match failure(&error, endpoint) {
            why if refused(&error) || why == OTHER_STATE_DIR => Read::Elsewhere,
            why => Read::Unknown(why),
        },
        Err(_) => Read::Unknown(NO_ANSWER.into()),
    }
}

/// Reads what the service runs with, now, when asked and from time to time:
/// it can restart meanwhile.
async fn read_running(
    endpoint: Endpoint,
    mut asks: mpsc::UnboundedReceiver<()>,
    reads: mpsc::UnboundedSender<Read>,
) {
    loop {
        if reads.send(read_settings(&endpoint).await).is_err() {
            return;
        }
        tokio::select! {
            ask = asks.recv() => if ask.is_none() { return },
            () = tokio::time::sleep(POLL_EVERY) => {}
        }
    }
}

pub(super) struct SettingsWindow {
    /// `None` before the first read, and while the service that answers
    /// would not use what is saved.
    view: Option<Entity<SettingsView>>,
    focus: FocusHandle,
    endpoint: Endpoint,
    state_dir: PathBuf,
    /// Asks for a new read of what the service runs with.
    ask: mpsc::UnboundedSender<()>,
    tasks: tokio::runtime::Handle,
    svg: SvgRenderer,
    back: Back,
    /// Why nobody knows which saved values the service uses, or why there
    /// are no settings.
    message: Option<SharedString>,
    _listener: Task<()>,
}

impl SettingsWindow {
    /// `state_dir` is the folder with the service's `settings.toml`.
    pub fn new(
        endpoint: Endpoint,
        state_dir: PathBuf,
        tasks: tokio::runtime::Handle,
        svg: SvgRenderer,
        back: Back,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        window.set_window_title("Clast Browser — Settings");
        // Tab comes back to it after the last control, for the arrows.
        let focus = cx.focus_handle().tab_stop(true);
        focus.focus(window, cx);
        let (ask, asks) = mpsc::unbounded_channel();
        let (reads, mut answers) = mpsc::unbounded_channel();
        tasks.spawn(read_running(endpoint.clone(), asks, reads));
        let listener = cx.spawn_in(window, async move |this, cx| {
            while let Some(read) = answers.recv().await {
                let shown = this.update_in(cx, |host, window, cx| host.take(read, window, cx));
                if shown.is_err() {
                    break;
                }
            }
        });
        Self {
            view: None,
            focus,
            endpoint,
            state_dir,
            ask,
            tasks,
            svg,
            back,
            message: None,
            _listener: listener,
        }
    }

    fn take(&mut self, read: Read, window: &mut Window, cx: &mut Context<Self>) {
        // A service with another state directory that hangs is still there.
        let elsewhere = self.message.as_ref().is_some_and(|m| m == OTHER_STATE_DIR);
        if elsewhere && matches!(&read, Read::Unknown(why) if why != NOT_RUNNING) {
            return;
        }
        cx.notify();
        let (running, message) = match read {
            Read::Running(running) => (Some(running), None),
            Read::Unknown(why) => (None, Some(why.into())),
            Read::Elsewhere => {
                // What was typed goes with the view, unsaved.
                if self.view.take().is_some() {
                    self.focus.focus(window, cx);
                }
                self.message = Some(OTHER_STATE_DIR.into());
                return;
            }
        };
        self.message = message;
        self.show_view(window, cx)
            .update(cx, |view, cx| view.show_running(running, window, cx));
    }

    fn show_view(&mut self, window: &mut Window, cx: &mut Context<Self>) -> Entity<SettingsView> {
        if let Some(view) = &self.view {
            return view.clone();
        }
        let (state_dir, focus) = (self.state_dir.clone(), self.focus.clone());
        let view = cx.new(|cx| SettingsView::new(state_dir, OFFER, focus, window, cx));
        cx.subscribe(&view, |host, _, event, _| match event {
            SettingsEvent::Saved => {
                host.ask.send(()).ok();
            }
            // The view does all a section of this window needs, and the
            // window offers no restart.
            SettingsEvent::Opened(_) | SettingsEvent::Restart => {}
        })
        .detach();
        cx.observe(&view, |_, _, cx| cx.notify()).detach();
        if let Back::OwnTabs(Some(entry)) = self.back {
            view.update(cx, |view, cx| view.jump(entry, window, cx));
        }
        self.view = Some(view.clone());
        view
    }

    /// Closes unless what was typed is refused: the person reads why first,
    /// and leaves with the same again.
    fn save_and_close(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let view = self.view.clone();
        if view.is_none_or(|view| view.update(cx, |view, cx| view.save_typed(window, cx))) {
            self.close(window, cx);
        }
    }

    fn close(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let (endpoint, tasks) = (self.endpoint.clone(), self.tasks.clone());
        let svg = self.svg.clone();
        match &self.back {
            Back::Sessions(selected) => {
                let selected = selected.clone();
                replace_view(window, cx, |window, cx| {
                    HomeWindow::new(endpoint, tasks, svg, selected, window, cx)
                });
            }
            Back::OwnTabs(_) => replace_view(window, cx, |window, cx| {
                OwnWindow::new(endpoint, tasks, svg, false, window, cx)
            }),
        }
    }
}

impl Render for SettingsWindow {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let collapsed = content_width(window) < theme::ui(NAMES_SECTIONS);
        let parts = self.view.clone().map(|view| {
            view.update(cx, |view, cx| {
                (
                    view.nav(collapsed, cx).into_any_element(),
                    view.search_field(),
                    view.page(Own::default(), window.viewport_size().height, cx),
                )
            })
        });
        let (search, sections) = match parts {
            Some((nav, search, page)) => (Some(search), Some((nav, page))),
            None => (None, None),
        };
        div()
            .size_full()
            .flex()
            .flex_col()
            .bg(theme::BG)
            .text_color(theme::FG)
            .text_size(theme::ui(theme::TEXT_SM))
            .track_focus(&self.focus)
            .on_key_down(cx.listener(|host, event: &KeyDownEvent, window, cx| {
                let stroke = &event.keystroke;
                let arrow = matches!(stroke.key.as_str(), "up" | "down");
                // A focused control keeps its arrows.
                if arrow && !stroke.modifiers.modified() && host.focus.is_focused(window) {
                    if let Some(view) = host.view.clone() {
                        view.update(cx, |view, cx| view.step(stroke.key == "down", window, cx));
                    }
                    cx.stop_propagation();
                    return;
                }
                // The keys that opened the screen may still be down.
                if event.is_held {
                    return;
                }
                match stroke.key.as_str() {
                    // Escape drops what is being typed.
                    "escape" if !stroke.modifiers.modified() => host.close(window, cx),
                    "," if stroke.modifiers == Modifiers::control() => {
                        host.save_and_close(window, cx);
                    }
                    _ => return,
                }
                cx.stop_propagation();
            }))
            .child(
                div()
                    .flex_none()
                    .min_h(theme::ui(44.))
                    .px(theme::ui(12.))
                    .flex()
                    .items_center()
                    .gap(theme::ui(8.))
                    .border_b_1()
                    .border_color(theme::LINE)
                    .child(div().flex_1().text_color(theme::FG_3).child("Settings"))
                    .children(search)
                    .child(
                        Button::new("close-settings")
                            .ghost()
                            .small()
                            .icon(IconName::Close)
                            .tooltip(match self.back {
                                Back::Sessions(_) => "Back to sessions (Ctrl+,)",
                                Back::OwnTabs(_) => "Back to your tabs (Ctrl+,)",
                            })
                            .tooltip_placement(Placement::Bottom)
                            .accessibility_label("Close settings")
                            .on_click(cx.listener(|host, _, window, cx| {
                                host.save_and_close(window, cx);
                            })),
                    ),
            )
            .children(self.message.clone().map(|why| {
                div()
                    .flex_none()
                    .px(theme::ui(12.))
                    .py(theme::ui(8.))
                    .text_color(theme::FG_3)
                    .child(why)
            }))
            .children(sections.map(|(nav, page)| {
                div()
                    .flex_1()
                    .min_h_0()
                    .flex()
                    .child(
                        div()
                            .flex_none()
                            .w(theme::ui(if collapsed { 52. } else { 180. }))
                            .flex()
                            .flex_col()
                            .py(theme::ui(8.))
                            .border_r_1()
                            .border_color(theme::LINE)
                            .child(nav),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .p(theme::ui(8.))
                            .child(div().relative().size_full().child(page)),
                    )
            }))
    }
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use clast_browser_os::local;
    use gpui::{Keystroke, TestAppContext, VisualTestContext, point, px};
    use gpui_component::Root;
    use tokio::io::{AsyncBufReadExt as _, AsyncWriteExt as _, BufReader};

    use super::super::shown;
    use super::*;

    fn endpoint(state: &Path) -> Endpoint {
        Endpoint {
            socket: state.join("none"),
            state_dir: Some(state.to_owned()),
            token: None,
            host_token: None,
        }
    }

    /// The start screen of a window whose service never answers: nothing
    /// drives the runtime.
    fn home(cx: &mut TestAppContext, state: &Path) -> gpui::AnyWindowHandle {
        cx.update(crate::ui::init);
        let runtime = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        let endpoint = endpoint(state);
        let svg = cx.update(|cx| cx.svg_renderer());
        let window = cx.add_window(|window, cx| {
            let tasks = runtime.handle().clone();
            let view = cx.new(|cx| HomeWindow::new(endpoint, tasks, svg, None, window, cx));
            Root::new(view, window, cx)
        });
        // Its handle outlives this function.
        std::mem::forget(runtime);
        window.into()
    }

    fn press(cx: &mut VisualTestContext, keys: &'static str, is_held: bool) {
        cx.simulate_event(KeyDownEvent {
            keystroke: Keystroke::parse(keys).unwrap(),
            is_held,
            prefer_character_input: false,
        });
        cx.run_until_parked();
    }

    fn settings(cx: &mut VisualTestContext) -> Option<Entity<SettingsWindow>> {
        cx.update(|window, cx| {
            let root = window.root::<Root>().flatten().unwrap();
            shown::<SettingsWindow>(root.into(), cx)
        })
    }

    fn open_without_a_service(cx: &mut VisualTestContext) -> Entity<SettingsWindow> {
        press(cx, "ctrl-,", false);
        let host = settings(cx).unwrap();
        take(&host, Read::Unknown(NOT_RUNNING.into()), cx);
        host
    }

    fn take(host: &Entity<SettingsWindow>, read: Read, cx: &mut VisualTestContext) {
        host.update_in(cx, |host, window, cx| host.take(read, window, cx));
        cx.run_until_parked();
    }

    #[tokio::test]
    async fn a_service_with_another_state_directory_is_told_apart_from_none() {
        let dir = tempfile::tempdir().unwrap();
        let endpoint = endpoint(dir.path());
        let stopped = |read: &Read| matches!(read, Read::Unknown(why) if why == NOT_RUNNING);
        let read = read_settings(&endpoint).await;
        assert!(stopped(&read), "no service: {read:?}");
        let service = local::listen(&endpoint.socket).unwrap();
        let read = read_settings(&endpoint).await;
        assert!(matches!(read, Read::Elsewhere), "no token here: {read:?}");
        drop(service);
        let read = read_settings(&endpoint).await;
        assert!(stopped(&read), "only this ends a mismatch: {read:?}");
    }

    /// A service that refuses the token `old`, and hangs up on another one.
    /// Refusing, it writes `next` as the window's token.
    async fn read_from_a_refusing_service(next: &str) -> Read {
        let dir = tempfile::tempdir().unwrap();
        let endpoint = endpoint(dir.path());
        let token = dir.path().join("owner-token");
        std::fs::write(&token, "old").unwrap();
        let service = local::listen(&endpoint.socket).unwrap();
        let next = next.to_owned();
        let serve = async move {
            loop {
                let (stream, _) = service.accept().await.unwrap();
                let (read, mut write) = stream.into_split();
                let mut hello = String::new();
                BufReader::new(read).read_line(&mut hello).await.unwrap();
                if hello.contains("\"old\"") {
                    std::fs::write(&token, &next).unwrap();
                    let refusal = serde_json::json!({
                        "type": "rejected",
                        "error": { "code": "unauthorized", "message": "invalid token" },
                    });
                    write
                        .write_all(format!("{refusal}\n").as_bytes())
                        .await
                        .unwrap();
                }
            }
        };
        tokio::select! {
            read = read_settings(&endpoint) => read,
            () = serve => unreachable!(),
        }
    }

    #[tokio::test]
    async fn only_a_token_refused_twice_is_of_another_service() {
        let read = read_from_a_refusing_service("old").await;
        assert!(matches!(read, Read::Elsewhere), "{read:?}");
        let read = read_from_a_refusing_service("new").await;
        assert!(matches!(read, Read::Unknown(_)), "it restarted: {read:?}");
    }

    #[gpui::test]
    fn a_setting_is_saved_without_a_service_but_not_for_another_one(cx: &mut TestAppContext) {
        let state = tempfile::tempdir().unwrap();
        let window = home(cx, state.path());
        let cx = &mut VisualTestContext::from_window(window, cx);
        let file = state.path().join("settings.toml");
        let type_in_last_field = |cx: &mut VisualTestContext| {
            let host = open_without_a_service(cx);
            for _ in OFFER.sections {
                press(cx, "down", false);
            }
            // Back from the screen itself is its last control.
            cx.update(|window, cx| window.focus_prev(cx));
            press(cx, "ctrl-a", false);
            cx.simulate_input("7m");
            host
        };

        let host = type_in_last_field(cx);
        take(&host, Read::Elsewhere, cx);
        assert!(host.read_with(cx, |host, _| host.view.is_none()));
        assert!(cx.debug_bounds("settings-Service").is_none());
        press(cx, "down", false);
        press(cx, "ctrl-,", false);
        assert!(settings(cx).is_none(), "the keys still work");
        assert!(!file.exists(), "what was typed is for no service");

        let host = type_in_last_field(cx);
        take(&host, Read::Elsewhere, cx);
        take(&host, Read::Unknown(NO_ANSWER.into()), cx);
        assert!(cx.debug_bounds("settings-Service").is_none(), "it hangs");
        take(&host, Read::Unknown(NOT_RUNNING.into()), cx);
        assert!(cx.debug_bounds("settings-Service").is_some(), "back again");
        press(cx, "escape", false);

        type_in_last_field(cx);
        press(cx, "ctrl-,", false);
        assert!(settings(cx).is_none());
        let saved = std::fs::read_to_string(&file).unwrap();
        assert!(saved.contains("7m"), "{saved}");
    }

    /// Connect registers the program beside the window, through the agent's
    /// own command.
    #[cfg(target_os = "linux")]
    #[gpui::test]
    fn an_agent_is_connected_and_removed_with_a_click(cx: &mut TestAppContext) {
        use std::os::unix::fs::PermissionsExt as _;

        use crate::agents::{Agent, Env, Status};
        use crate::ui::settings::agents::agent_apps;

        let state = tempfile::tempdir().unwrap();
        let program = |name: &str, text: &str| {
            let path = state.path().join(name);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(&path, text).unwrap();
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
            path
        };
        program(
            "bin/claude",
            r#"#!/bin/sh
s="$HOME/entry"
case "$2" in
get) [ -f "$s" ] || { echo "No MCP server named"; exit 1; }; cat "$s";;
add) printf '  Command: %s\n  Args: %s\n' "$7" "$8" > "$s";;
remove) rm "$s";;
esac
"#,
        );
        let bundled = program("app/clast-browser", "#!/bin/sh\necho build-7\n");
        let env = Env {
            path: format!("{}:/usr/bin:/bin", state.path().join("bin").display()).into(),
            home: state.path().to_owned(),
            link: state.path().join("link/clast-browser"),
            bundled: Some(bundled.clone()),
        };
        let link = env.link.clone();

        let window = home(cx, state.path());
        let cx = &mut VisualTestContext::from_window(window, cx);
        let host = open_without_a_service(cx);
        let view = host.read_with(cx, |host, _| host.view.clone().unwrap());
        view.update(cx, |view, cx| {
            view.agents_env = Some(env);
            view.open(Section::Agents, cx);
        });
        cx.run_until_parked();
        let status = |cx: &mut VisualTestContext| {
            cx.update(|_, cx| {
                let apps = agent_apps(cx);
                let reports = apps.read(cx).reports().unwrap();
                let claude = reports.iter().find(|r| r.agent == Agent::Claude);
                claude.unwrap().status.clone()
            })
        };
        let click = |button: &'static str, cx: &mut VisualTestContext| {
            let at = cx.debug_bounds(button).expect(button).center();
            cx.simulate_click(at, Modifiers::none());
            cx.run_until_parked();
        };
        assert_eq!(status(cx), Status::NotRegistered);
        click("agent-Claude-Connect", cx);
        assert_eq!(status(cx), Status::Current);
        assert_eq!(std::fs::read_link(&link).unwrap(), bundled);
        let entry = std::fs::read_to_string(state.path().join("entry")).unwrap();
        assert!(entry.contains(link.to_str().unwrap()), "{entry}");
        click("agent-Claude-Remove", cx);
        assert_eq!(status(cx), Status::NotRegistered);
    }

    /// A token here can be an old one, of no use to the service that answers.
    #[gpui::test]
    fn no_row_shows_before_the_first_read(cx: &mut TestAppContext) {
        let state = tempfile::tempdir().unwrap();
        std::fs::write(state.path().join("owner-token"), "t").unwrap();
        let window = home(cx, state.path());
        let cx = &mut VisualTestContext::from_window(window, cx);
        press(cx, "ctrl-,", false);
        assert!(cx.debug_bounds("settings-Service").is_none());
        let host = settings(cx).unwrap();
        take(&host, Read::Unknown(NO_ANSWER.into()), cx);
        assert!(cx.debug_bounds("settings-Service").is_some());
    }

    #[gpui::test]
    fn the_keys_that_open_the_screen_close_it_only_when_pressed_again(cx: &mut TestAppContext) {
        let state = tempfile::tempdir().unwrap();
        let window = home(cx, state.path());
        let cx = &mut VisualTestContext::from_window(window, cx);
        for keys in ["ctrl-,", "escape"] {
            press(cx, "ctrl-,", false);
            assert!(settings(cx).is_some());
            press(cx, "ctrl-,", true);
            press(cx, ",", false);
            assert!(settings(cx).is_some(), "a repeat, and the comma alone");
            press(cx, keys, false);
            assert!(settings(cx).is_none(), "{keys}");
        }
    }

    #[gpui::test]
    fn the_arrows_walk_the_sections_but_not_from_a_field(cx: &mut TestAppContext) {
        let state = tempfile::tempdir().unwrap();
        let window = home(cx, state.path());
        let cx = &mut VisualTestContext::from_window(window, cx);
        let host = open_without_a_service(cx);
        let view = host.read_with(cx, |host, _| host.view.clone().unwrap());
        let section = |cx: &mut VisualTestContext| view.read_with(cx, |view, _| view.section());
        press(cx, "up", false);
        assert_eq!(section(cx), Section::Tabs, "the first stays");
        press(cx, "down", false);
        assert_eq!(section(cx), Section::Appearance);
        for _ in 0..OFFER.sections.len() {
            press(cx, "down", false);
        }
        assert_eq!(section(cx), Section::Service, "the last stays");
        cx.update(|window, cx| window.focus_next(cx));
        press(cx, "up", false);
        assert_eq!(section(cx), Section::Service, "the search has the focus");
        cx.update(|window, cx| window.focus_prev(cx));
        press(cx, "up", false);
        assert_eq!(section(cx), Section::Journal, "back from the search");
    }

    #[gpui::test]
    fn each_section_opens_at_every_width(cx: &mut TestAppContext) {
        let state = tempfile::tempdir().unwrap();
        let window = home(cx, state.path());
        let cx = &mut VisualTestContext::from_window(window, cx);
        let host = open_without_a_service(cx);
        let view = host.read_with(cx, |host, _| host.view.clone().unwrap());
        for width in [420., 960.] {
            cx.simulate_resize(gpui::size(px(width), px(650.)));
            for section in OFFER.sections {
                let row = match section {
                    Section::Tabs => "settings-Tabs",
                    Section::Appearance => "settings-Appearance",
                    Section::Sessions => "settings-Sessions",
                    Section::Agents => "settings-Agents",
                    Section::Search => "settings-Search",
                    Section::Journal => "settings-Journal",
                    _ => "settings-Service",
                };
                let row = cx.debug_bounds(row).expect(row);
                let at = point(row.left() + px(10.), row.center().y);
                cx.simulate_click(at, Modifiers::none());
                assert_eq!(view.read_with(cx, |view, _| view.section()), *section);
            }
        }
    }

    #[gpui::test]
    fn the_largest_interface_size_fits_the_narrowest_window(cx: &mut TestAppContext) {
        let state = tempfile::tempdir().unwrap();
        let window = home(cx, state.path());
        let cx = &mut VisualTestContext::from_window(window, cx);
        // A lower window scrolls to the sizes, and a click needs them in view.
        cx.simulate_resize(gpui::size(px(420.), px(650.)));
        open_without_a_service(cx);
        press(cx, "down", false);
        let strip = |cx: &mut VisualTestContext| cx.debug_bounds("settings-Tabs").unwrap();
        let before = strip(cx).size.height;
        let largest = cx.debug_bounds("interface-size-150").unwrap();
        assert!(largest.bottom() <= px(650.), "in view: {largest:?}");
        cx.simulate_click(largest.center(), Modifiers::none());
        cx.run_until_parked();
        assert_eq!(strip(cx).size.height, before * 1.5);
        assert_eq!(crate::interface_size(state.path()), 150);
        for percent in crate::INTERFACE_SIZES {
            let selector: &str = format!("interface-size-{percent}").leak();
            let button = cx.debug_bounds(selector).expect(selector);
            assert!(button.right() <= px(420.), "{selector}: {button:?}");
        }
        cx.update(|_, cx| theme::set_interface_size(100, cx));
    }
}
