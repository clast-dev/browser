use clast_browser_sdk::{Endpoint, Error, Tab};
use clast_browser_shell::{
    Action, ActionError, Frame, FrameTab, Session, SessionEvent, navigation_url,
};
use gpui::{
    AppContext as _, Bounds, Context, Entity, EntityInputHandler, FocusHandle, Focusable as _,
    KeyBinding, Render, ScrollHandle, SharedString, Subscription, TitlebarOptions, Window,
    WindowBounds, WindowOptions, actions, div, prelude::*, px, size,
};
use gpui_component::{
    ActiveTheme as _, Disableable as _, Root, Sizable as _,
    button::{Button, ButtonVariants as _},
    input::{Input, InputEvent, InputState},
};
use gpui_kit_assets::IconName;
use tokio::sync::mpsc;

actions!(shell, [FocusAddress, NewTab, CloseTab, Quit]);

enum Update {
    Ready(Frame),
    Changed(Frame),
    Finished(Frame, Option<String>),
    Disconnected(String),
}

async fn drive(mut actions: mpsc::Receiver<Action>, updates: mpsc::Sender<Update>) {
    async fn run(
        actions: &mut mpsc::Receiver<Action>,
        updates: &mpsc::Sender<Update>,
    ) -> Result<(), ActionError> {
        let mut session = Session::connect(&Endpoint::from_env()?).await?;
        if session.frame().active().is_none() && session.frame().browser_exit_message().is_none() {
            session.act(Action::Open).await?;
        }
        if updates
            .send(Update::Ready(session.frame().clone()))
            .await
            .is_err()
        {
            return Ok(());
        }
        loop {
            let update = tokio::select! {
                action = actions.recv() => {
                    let Some(action) = action else { return Ok(()) };
                    let error = match session.act(action).await {
                        Ok(()) => None,
                        Err(error @ (ActionError::InvalidAddress | ActionError::Sdk(Error::Service(_)))) => {
                            Some(error.to_string())
                        }
                        Err(error) => return Err(error),
                    };
                    Update::Finished(session.frame().clone(), error)
                }
                event = session.recv() => {
                    if let SessionEvent::Browser(event) = event? {
                        session.apply_event(&event).await?;
                    }
                    Update::Changed(session.frame().clone())
                }
            };
            if updates.send(update).await.is_err() {
                return Ok(());
            }
        }
    }
    if let Err(error) = run(&mut actions, &updates).await {
        let _ = updates.send(Update::Disconnected(error.to_string())).await;
    }
}

struct Shell {
    frame: Frame,
    address: Entity<InputState>,
    synced_address: String,
    focus: FocusHandle,
    tab_scroll: ScrollHandle,
    actions: mpsc::Sender<Action>,
    connected: bool,
    error: Option<String>,
    _address_events: Subscription,
}

impl Shell {
    fn new(
        window: &mut Window,
        cx: &mut Context<Self>,
        actions: mpsc::Sender<Action>,
        mut updates: mpsc::Receiver<Update>,
    ) -> Self {
        let address = cx.new(|cx| InputState::new(window, cx).placeholder("Enter a URL"));
        let address_events = cx.subscribe_in(&address, window, |shell, _, event, window, cx| {
            if matches!(
                event,
                InputEvent::PressEnter {
                    shift: false,
                    secondary: false
                }
            ) {
                shell.submit_address(window, cx);
            }
        });
        cx.spawn_in(window, async move |shell, cx| {
            while let Some(update) = updates.recv().await {
                if cx
                    .update(|window, cx| {
                        shell.update(cx, |shell, cx| shell.update(update, window, cx))
                    })
                    .is_err()
                {
                    break;
                }
            }
        })
        .detach();
        Self {
            frame: Frame::default(),
            address,
            synced_address: String::new(),
            focus: cx.focus_handle(),
            tab_scroll: ScrollHandle::new(),
            actions,
            connected: false,
            error: None,
            _address_events: address_events,
        }
    }

    fn can_act(&self) -> bool {
        self.connected
    }

    fn send(&mut self, action: Action, cx: &mut Context<Self>) -> bool {
        if !self.can_act() {
            return false;
        }
        if let Err(error) = self.actions.try_send(action) {
            self.error = Some(
                match error {
                    mpsc::error::TrySendError::Full(_) => {
                        "The browser is handling too many actions. Try again."
                    }
                    mpsc::error::TrySendError::Closed(_) => "The browser connection closed.",
                }
                .into(),
            );
            cx.notify();
            return false;
        }
        self.error = None;
        cx.notify();
        true
    }

    fn submit_address(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(tab) = self.frame.active() else {
            return;
        };
        let value = self
            .address
            .update(cx, |state, cx| submitted_address(state, window, cx));
        let Some(value) = value else {
            return;
        };
        let url = match navigation_url(&value) {
            Ok(url) => url,
            Err(error) => {
                self.error = Some(error.to_string());
                self.address.update(cx, |state, cx| state.focus(window, cx));
                cx.notify();
                return;
            }
        };
        if self.send(Action::Submit(tab.tab.clone(), url), cx) {
            // Once submitted, a navigation event may replace this value
            // with the committed URL unless the user has started a new edit.
            self.synced_address = value.to_string();
            self.focus.focus(window, cx);
        }
    }

    fn focus_address(&self, window: &mut Window, cx: &mut Context<Self>) {
        if self.connected && self.frame.active().is_some() {
            self.address.update(cx, |state, cx| {
                state.focus(window, cx);
                state.select_all(window, cx);
            });
        }
    }

    fn update(&mut self, update: Update, window: &mut Window, cx: &mut Context<Self>) {
        let frame = match update {
            Update::Ready(frame) => {
                self.connected = true;
                frame
            }
            Update::Changed(frame) => frame,
            Update::Finished(frame, error) => {
                if error.is_some() {
                    self.error = error;
                }
                frame
            }
            Update::Disconnected(error) => {
                self.connected = false;
                self.error = Some(error);
                cx.notify();
                return;
            }
        };
        let selected =
            self.frame.active().map(|tab| &tab.tab) != frame.active().map(|tab| &tab.tab);
        let url_changed =
            self.frame.active().map(|tab| &tab.url) != frame.active().map(|tab| &tab.url);
        if selected || url_changed {
            self.sync_address(frame.active(), selected, window, cx);
        }
        if selected
            && let Some(active) = frame.active()
            && let Some(index) = frame.tabs().iter().position(|tab| tab.tab == active.tab)
        {
            self.tab_scroll.scroll_to_item(index);
        }
        self.frame = frame;
        if selected {
            match self.frame.active() {
                Some(tab) if tab.url == "about:blank" => self.focus_address(window, cx),
                None => self.focus.focus(window, cx),
                _ => {}
            }
        }
        cx.notify();
    }

    fn sync_address(
        &mut self,
        active: Option<&FrameTab>,
        selected: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let address = active
            .filter(|tab| tab.url != "about:blank")
            .map_or("", |tab| &tab.url);
        let updated = self.address.update(cx, |state, cx| {
            let editing = state.focus_handle(cx).is_focused(window)
                && (state.value().as_ref() != self.synced_address
                    || state.marked_text_range(window, cx).is_some());
            if selected || !editing {
                state.set_value(address, window, cx);
                true
            } else {
                false
            }
        });
        if updated {
            self.synced_address = address.to_owned();
        }
    }

    fn tab(&self, tab: &FrameTab, cx: &mut Context<Self>) -> gpui::Div {
        let theme = cx.theme();
        let active = self
            .frame
            .active()
            .is_some_and(|active| active.tab == tab.tab);
        let title = tab.title.trim();
        let label: SharedString = if !title.is_empty() && title != "about:blank" {
            title.to_owned()
        } else if tab.url == "about:blank" {
            "New tab".into()
        } else {
            tab.url.clone()
        }
        .into();
        let select = tab.tab.clone();
        let close = tab.tab.clone();
        div()
            .flex()
            .items_center()
            .gap_1()
            .px_1()
            .h_8()
            .w(px(176.))
            .flex_shrink_0()
            .rounded_md()
            .border_1()
            .border_color(if active {
                theme.border
            } else {
                gpui::transparent_black()
            })
            .bg(if active {
                theme.background
            } else {
                gpui::transparent_black()
            })
            .child(
                Button::new(format!("select-{}", tab.tab.0))
                    .ghost()
                    .small()
                    .flex_1()
                    .min_w_0()
                    .label(label.clone())
                    .tooltip(label.clone())
                    .disabled(!self.can_act())
                    .on_click(cx.listener(move |shell, _, _, cx| {
                        shell.send(Action::Select(select.clone()), cx);
                    })),
            )
            .child(
                Button::new(format!("close-{}", tab.tab.0))
                    .ghost()
                    .small()
                    .icon(IconName::Close)
                    .tooltip("Close tab")
                    .accessibility_label(format!("Close {label}"))
                    .flex_shrink_0()
                    .disabled(!self.can_act())
                    .on_click(cx.listener(move |shell, _, _, cx| {
                        shell.send(Action::Close(close.clone()), cx);
                    })),
            )
    }

    fn navigation_button(
        &self,
        label: &'static str,
        icon: IconName,
        available: bool,
        action: fn(Tab) -> Action,
        cx: &mut Context<Self>,
    ) -> Button {
        let tab = self.frame.active().map(|tab| tab.tab.clone());
        Button::new(label)
            .ghost()
            .icon(icon)
            .tooltip(label)
            .accessibility_label(label)
            .disabled(!available || !self.can_act())
            .on_click(cx.listener(move |shell, _, _, cx| {
                if let Some(tab) = &tab {
                    shell.send(action(tab.clone()), cx);
                }
            }))
    }
}

fn submitted_address(
    state: &InputState,
    window: &mut Window,
    cx: &mut Context<InputState>,
) -> Option<SharedString> {
    let value = state.value();
    state
        .marked_text_range(window, cx)
        .is_none()
        .then_some(value)
}

impl Render for Shell {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let active = self.frame.active();
        let back = active.is_some_and(|tab| tab.can_go_back);
        let forward = active.is_some_and(|tab| tab.can_go_forward);
        let (label, icon, action): (_, _, fn(Tab) -> Action) =
            if active.is_some_and(|tab| tab.loading) {
                ("Stop", IconName::Square, Action::Stop)
            } else {
                ("Reload", IconName::RefreshCw, Action::Reload)
            };
        let error = self
            .error
            .clone()
            .or_else(|| active.and_then(|tab| tab.navigation_error.clone()));
        let theme = cx.theme().clone();
        div()
            .size_full()
            .flex()
            .flex_col()
            .bg(theme.background)
            .text_color(theme.foreground)
            .key_context("BrowserShell")
            .track_focus(&self.focus)
            .on_action(
                cx.listener(|shell, _: &FocusAddress, window, cx| shell.focus_address(window, cx)),
            )
            .on_action(cx.listener(|shell, _: &NewTab, _, cx| {
                shell.send(Action::Open, cx);
            }))
            .on_action(cx.listener(|shell, _: &CloseTab, _, cx| {
                if let Some(tab) = shell.frame.active() {
                    shell.send(Action::Close(tab.tab.clone()), cx);
                }
            }))
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .px_3()
                    .py_2()
                    .bg(theme.muted)
                    .border_b_1()
                    .border_color(theme.border)
                    .child(
                        div()
                            .id("tabs")
                            .flex()
                            .items_center()
                            .gap_1()
                            .min_w_0()
                            .overflow_x_scroll()
                            .track_scroll(&self.tab_scroll)
                            .children(self.frame.tabs().iter().map(|tab| self.tab(tab, cx))),
                    )
                    .child(
                        Button::new("new-tab")
                            .ghost()
                            .small()
                            .icon(IconName::Plus)
                            .tooltip("New tab")
                            .accessibility_label("New tab")
                            .flex_shrink_0()
                            .disabled(!self.can_act())
                            .on_click(cx.listener(|shell, _, _, cx| {
                                shell.send(Action::Open, cx);
                            })),
                    ),
            )
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_1()
                    .px_3()
                    .py_2()
                    .border_b_1()
                    .border_color(theme.border)
                    .child(self.navigation_button(
                        "Back",
                        IconName::ArrowLeft,
                        back,
                        Action::Back,
                        cx,
                    ))
                    .child(self.navigation_button(
                        "Forward",
                        IconName::ArrowRight,
                        forward,
                        Action::Forward,
                        cx,
                    ))
                    .child(self.navigation_button(label, icon, active.is_some(), action, cx))
                    .child(div().flex_1().min_w_0().ml_2().child(
                        Input::new(&self.address).disabled(!self.connected || active.is_none()),
                    )),
            )
            .when_some(error, |frame, error| {
                frame.child(
                    div()
                        .px_4()
                        .py_2()
                        .text_sm()
                        .text_color(theme.danger)
                        .bg(theme.muted)
                        .child(error),
                )
            })
            .when_some(self.frame.browser_exit_message(), |frame, message| {
                frame.child(
                    div()
                        .px_4()
                        .py_2()
                        .text_sm()
                        .text_color(theme.muted_foreground)
                        .child(message),
                )
            })
            .when(!self.connected && self.error.is_none(), |frame| {
                frame.child(
                    div()
                        .px_4()
                        .py_2()
                        .text_sm()
                        .text_color(theme.muted_foreground)
                        .child("Connecting to browser service…"),
                )
            })
            .child(div().flex_1())
    }
}

pub fn run() {
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .expect("start SDK runtime");
    let (actions, commands) = mpsc::channel(32);
    let (updates, changes) = mpsc::channel(32);
    runtime.spawn(drive(commands, updates));

    gpui_platform::application()
        .with_assets(gpui_kit_assets::Assets)
        .run(move |cx| {
            gpui_component::init(cx);
            cx.bind_keys([
                KeyBinding::new("cmd-l", FocusAddress, Some("BrowserShell")),
                KeyBinding::new("cmd-t", NewTab, Some("BrowserShell")),
                KeyBinding::new("cmd-w", CloseTab, Some("BrowserShell")),
                KeyBinding::new("cmd-q", Quit, None),
            ]);
            cx.on_action(|_: &Quit, cx| cx.quit());
            cx.on_window_closed(|cx, _| cx.quit()).detach();
            cx.open_window(
                WindowOptions {
                    window_bounds: Some(WindowBounds::Windowed(Bounds::centered(
                        None,
                        size(px(960.), px(640.)),
                        cx,
                    ))),
                    titlebar: Some(TitlebarOptions {
                        title: Some("Clast Browser".into()),
                        ..Default::default()
                    }),
                    ..Default::default()
                },
                |window, cx| {
                    let shell = cx.new(|cx| Shell::new(window, cx, actions, changes));
                    cx.new(|cx| Root::new(shell, window, cx))
                },
            )
            .expect("open Clast Browser window");
            cx.activate(true);
        });
    runtime.shutdown_timeout(std::time::Duration::from_secs(1));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[gpui::test]
    fn full_action_queue_reports_the_dropped_action(cx: &mut gpui::TestAppContext) {
        cx.update(gpui_component::init);
        let (actions, mut commands) = mpsc::channel(1);
        let window = cx.add_window(|window, cx| {
            let (_, updates) = mpsc::channel(1);
            Shell::new(window, cx, actions, updates)
        });
        window
            .update(cx, |shell, _, cx| {
                shell.connected = true;
                assert!(shell.send(Action::Open, cx));
                assert!(!shell.send(Action::Open, cx));
                assert!(shell.error.as_deref().unwrap().contains("Try again"));
                assert!(matches!(commands.try_recv(), Ok(Action::Open)));
                assert!(shell.send(Action::Open, cx));
                assert!(shell.error.is_none());
            })
            .unwrap();
    }

    #[gpui::test]
    fn marked_address_is_not_submitted_until_ime_commit(cx: &mut gpui::TestAppContext) {
        cx.update(gpui_component::init);
        let window = cx.add_window(|window, cx| {
            let (actions, _) = mpsc::channel(1);
            let (_, updates) = mpsc::channel(1);
            Shell::new(window, cx, actions, updates)
        });
        window
            .update(cx, |_, window, cx| {
                let address = cx.new(|cx| InputState::new(window, cx));
                address.update(cx, |state, cx| {
                    state.set_value("https://example.com/", window, cx);
                    state.replace_and_mark_text_in_range(None, "にほん", Some(3..3), window, cx);
                    assert!(submitted_address(state, window, cx).is_none());
                    state.replace_and_mark_text_in_range(None, "日本", Some(2..2), window, cx);
                    assert!(submitted_address(state, window, cx).is_none());
                    state.replace_text_in_range(None, "日本", window, cx);
                    assert_eq!(
                        submitted_address(state, window, cx).as_deref(),
                        Some("https://example.com/日本")
                    );
                });
            })
            .unwrap();
    }
}
