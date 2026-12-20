//! The per-tab action log: the agent's recent actions in the shown tab and
//! how each ended.

use std::time::Duration;

use clast_browser_view::AgentAction;
use gpui::{Context, Div, Stateful, Task, div, prelude::*};
use gpui_component::{
    ActiveTheme as _, Selectable as _, StyledExt as _,
    button::{Button, ButtonVariants as _},
};
use gpui_kit_assets::IconName;

use super::sidebar_hint::{Place, hinted};
use super::theme;
use super::{Shell, sidebar};

/// How often the open log looks for new actions. The host sends no event
/// per action: a pointer drag is many, and each would wake the window.
const POLL: Duration = Duration::from_millis(250);

#[derive(Default)]
pub(super) struct ActivityUi {
    pub(super) visible: bool,
    /// The host's action count at the last redraw.
    seen: u64,
    /// Polls while the log is open; dropping it stops polling.
    poll: Option<Task<()>>,
}

impl ActivityUi {
    #[cfg(test)]
    pub(super) fn is_polling(&self) -> bool {
        self.poll.is_some()
    }
}

impl Shell {
    pub(super) fn activity_button(&self, cx: &mut Context<Self>) -> Stateful<Div> {
        let label = if self.activity.visible {
            "Hide agent activity"
        } else {
            "Show agent activity"
        };
        let button = Button::new("toggle-activity")
            .ghost()
            .size(theme::ui(sidebar::TOOLBAR_BUTTON))
            .icon(IconName::Activity)
            .selected(self.activity.visible)
            .accessibility_label(label)
            .on_click(cx.listener(|shell, _, _, cx| {
                let visible = !shell.activity.visible;
                shell.show_activity(visible, cx);
            }));
        hinted("activity-hint", label, Place::Toolbar, button)
    }

    pub(super) fn show_activity(&mut self, visible: bool, cx: &mut Context<Self>) {
        self.activity.visible = visible;
        self.activity.poll = visible.then(|| {
            cx.spawn(async move |shell, cx| {
                loop {
                    cx.background_executor().timer(POLL).await;
                    let polled = shell.update(cx, |shell, cx| {
                        let recorded = shell
                            .page
                            .host
                            .as_ref()
                            .map_or(0, |host| host.agent_actions_recorded());
                        if std::mem::replace(&mut shell.activity.seen, recorded) != recorded {
                            cx.notify();
                        }
                    });
                    if polled.is_err() {
                        break;
                    }
                }
            })
        });
        cx.notify();
    }

    /// The actions the open action log lists, newest first; `None` while
    /// it is closed.
    pub fn agent_activity(&self) -> Option<Vec<AgentAction>> {
        self.activity.visible.then(|| self.shown_actions())
    }

    /// The shown tab's agent actions, newest first.
    fn shown_actions(&self) -> Vec<AgentAction> {
        self.frame
            .active()
            .zip(self.page.host.as_ref())
            .map(|(tab, host)| host.agent_actions(&tab.tab))
            .unwrap_or_default()
    }

    pub(super) fn activity_panel(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme().clone();
        let actions = self.shown_actions();
        div()
            .id("activity-panel")
            .debug_selector(|| "activity-panel".to_owned())
            .w(theme::ui(280.))
            .max_w(gpui::relative(0.36))
            .flex_shrink_0()
            .flex()
            .flex_col()
            .border_l_1()
            .border_color(theme.border)
            .child(
                div()
                    .p_3()
                    .border_b_1()
                    .border_color(theme.border)
                    .font_semibold()
                    .child("Agent activity"),
            )
            .child(
                div()
                    .id("activity-list")
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scroll()
                    .p_2()
                    .flex()
                    .flex_col()
                    .gap_1()
                    .when(actions.is_empty(), |list| {
                        list.child(
                            div()
                                .debug_selector(|| "activity-empty".to_owned())
                                .p_1()
                                .text_color(theme.muted_foreground)
                                .child("No agent actions in this tab yet."),
                        )
                    })
                    .children(actions.iter().enumerate().map(|(row, action)| {
                        let text = match action.count {
                            1 => action.action.clone(),
                            n => format!("{} ×{n}", action.action),
                        };
                        let (outcome, color) = match &action.failure {
                            None => ("Done".to_owned(), theme.muted_foreground),
                            Some(why) => (format!("Failed: {why}"), theme.danger),
                        };
                        div()
                            .id(("activity-row", row))
                            .debug_selector(move || format!("activity-row-{row}"))
                            .px_1()
                            .py(theme::ui(3.))
                            .flex()
                            .flex_col()
                            .child(div().child(text))
                            .child(div().text_xs().text_color(color).child(outcome))
                    })),
            )
    }
}
