//! The window's Settings screen: the shared view with the settings that work
//! on Linux and Windows, and what the running service uses of them.

use std::path::PathBuf;
use std::time::Duration;

use clast_browser_sdk::Endpoint;
use clast_browser_sdk::settings::{Key, Setting};
use gpui::{
    Context, Entity, FocusHandle, KeyDownEvent, Modifiers, SharedString, Subscription, SvgRenderer,
    Task, Window, div, prelude::*,
};
use gpui_component::{
    Placement, Sizable as _,
    button::{Button, ButtonVariants as _},
};
use gpui_kit_assets::IconName;
use tokio::sync::mpsc;
use tokio::time::timeout;

use super::home::{HomeWindow, NO_ANSWER, failure};
use super::{content_width, replace_view};
use crate::sessions::{POLL_EVERY, SessionKey};
use crate::settings::Section;
use crate::settings_search::Target;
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
        Section::Sessions,
        Section::Agents,
        Section::Journal,
        Section::Service,
    ],
    without: &[
        Target::Key(Key::PersonalEngine),
        Target::Key(Key::AutoAllowJoin),
        Target::Key(Key::UpdateAgents),
        Target::Key(Key::AgentOpen),
        Target::Key(Key::CursorRefActions),
        Target::Login,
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
        Section::Agents => "How often a tab you watch or drive is drawn.",
        Section::Service => "When the browser service stops on its own.",
        _ => section.description(),
    },
    restarts: false,
};

/// What the service runs with, or for the person why it does not say.
type Running = Result<Vec<Setting>, String>;

/// Reads what the service runs with, now, when asked and from time to time:
/// it can restart meanwhile.
async fn read_running(
    endpoint: Endpoint,
    mut asks: mpsc::UnboundedReceiver<()>,
    running: mpsc::UnboundedSender<Running>,
) {
    loop {
        let read = match timeout(ANSWER_WITHIN, endpoint.settings()).await {
            Ok(read) => read.map_err(|error| failure(&error, endpoint.state_dir.as_deref())),
            Err(_) => Err(NO_ANSWER.into()),
        };
        if running.send(read).is_err() {
            return;
        }
        tokio::select! {
            ask = asks.recv() => if ask.is_none() { return },
            () = tokio::time::sleep(POLL_EVERY) => {}
        }
    }
}

pub(super) struct SettingsWindow {
    view: Entity<SettingsView>,
    focus: FocusHandle,
    endpoint: Endpoint,
    tasks: tokio::runtime::Handle,
    svg: SvgRenderer,
    /// The session marked in the list the person came from.
    selected: Option<SessionKey>,
    /// Why nobody knows which saved values the service uses.
    unknown: Option<SharedString>,
    _events: Subscription,
    _listener: Task<()>,
}

impl SettingsWindow {
    /// `state_dir` is the folder with the service's `settings.toml`.
    pub fn new(
        endpoint: Endpoint,
        state_dir: PathBuf,
        tasks: tokio::runtime::Handle,
        svg: SvgRenderer,
        selected: Option<SessionKey>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        window.set_window_title("Clast Browser — Settings");
        // Tab comes back to it after the last control, for the arrows.
        let focus = cx.focus_handle().tab_stop(true);
        focus.focus(window, cx);
        let view = cx.new(|cx| SettingsView::new(state_dir, OFFER, focus.clone(), window, cx));
        let (ask, asks) = mpsc::unbounded_channel();
        let (running, mut answers) = mpsc::unbounded_channel();
        tasks.spawn(read_running(endpoint.clone(), asks, running));
        let events = cx.subscribe(&view, move |_, _, event, _| match event {
            SettingsEvent::Saved => {
                ask.send(()).ok();
            }
            // The view does all a section of this window needs, and the
            // window offers no restart.
            SettingsEvent::Opened(..) | SettingsEvent::Restart => {}
        });
        let listener = cx.spawn_in(window, async move |this, cx| {
            while let Some(running) = answers.recv().await {
                let shown = this.update_in(cx, |host, window, cx| {
                    let (running, unknown) = match running {
                        Ok(running) => (Some(running), None),
                        Err(why) => (None, Some(why.into())),
                    };
                    host.unknown = unknown;
                    host.view
                        .update(cx, |view, cx| view.show_running(running, window, cx));
                });
                if shown.is_err() {
                    break;
                }
            }
        });
        cx.observe(&view, |_, _, cx| cx.notify()).detach();
        Self {
            view,
            focus,
            endpoint,
            tasks,
            svg,
            selected,
            unknown: None,
            _events: events,
            _listener: listener,
        }
    }

    /// Closes unless what was typed is refused: the person reads why first,
    /// and leaves with the same again.
    fn save_and_close(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.view.update(cx, |view, cx| view.save_typed(window, cx)) {
            self.close(window, cx);
        }
    }

    fn close(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let (endpoint, tasks) = (self.endpoint.clone(), self.tasks.clone());
        let (svg, selected) = (self.svg.clone(), self.selected.clone());
        replace_view(window, cx, |window, cx| {
            HomeWindow::new(endpoint, tasks, svg, selected, window, cx)
        });
    }
}

impl Render for SettingsWindow {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let collapsed = content_width(window) < theme::ui(NAMES_SECTIONS);
        let (nav, search, page) = self.view.update(cx, |view, cx| {
            (
                view.nav(collapsed, cx).into_any_element(),
                view.search_field(),
                view.page(Own::default(), cx),
            )
        });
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
                    host.view.update(cx, |view, cx| {
                        view.step(stroke.key == "down", window, cx);
                    });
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
                    .child(search)
                    .child(
                        Button::new("close-settings")
                            .ghost()
                            .small()
                            .icon(IconName::Close)
                            .tooltip("Back to sessions (Ctrl+,)")
                            .tooltip_placement(Placement::Bottom)
                            .accessibility_label("Back to sessions")
                            .on_click(cx.listener(|host, _, window, cx| {
                                host.save_and_close(window, cx);
                            })),
                    ),
            )
            .children(self.unknown.clone().map(|why| {
                div()
                    .flex_none()
                    .px(theme::ui(12.))
                    .py(theme::ui(8.))
                    .text_color(theme::FG_3)
                    .child(why)
            }))
            .child(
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
                    ),
            )
    }
}

#[cfg(test)]
mod tests {
    use gpui::{Keystroke, TestAppContext, VisualTestContext, point, px};
    use gpui_component::Root;

    use super::super::shown;
    use super::*;

    /// The start screen of a window whose service never answers: nothing
    /// drives the runtime.
    fn home(cx: &mut TestAppContext, state: &std::path::Path) -> gpui::AnyWindowHandle {
        cx.update(crate::ui::init);
        let runtime = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        let endpoint = Endpoint {
            socket: state.join("none"),
            state_dir: Some(state.to_owned()),
            token: None,
            host_token: None,
        };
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
        press(cx, "ctrl-,", false);
        let view = settings(cx)
            .unwrap()
            .read_with(cx, |host, _| host.view.clone());
        let section = |cx: &mut VisualTestContext| view.read_with(cx, |view, _| view.section());
        press(cx, "up", false);
        assert_eq!(section(cx), Section::Tabs, "the first stays");
        press(cx, "down", false);
        assert_eq!(section(cx), Section::Sessions);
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
        press(cx, "ctrl-,", false);
        let view = settings(cx)
            .unwrap()
            .read_with(cx, |host, _| host.view.clone());
        for width in [420., 960.] {
            cx.simulate_resize(gpui::size(px(width), px(650.)));
            for section in OFFER.sections {
                let row = match section {
                    Section::Tabs => "settings-Tabs",
                    Section::Sessions => "settings-Sessions",
                    Section::Agents => "settings-Agents",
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
}
