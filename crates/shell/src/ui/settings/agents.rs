//! The coding agents in Settings → Agents: the state of each one's
//! `clast-browser` entry, the changes it allows, and the update of the
//! connected agents (`crate::agents::update`) at each start, unless
//! `sessions.update_agents` is off, and from Retry.

use super::*;
use crate::agents::{self, Action, Agent, Env, Report, Status};

/// What an agent's last update came to: its new build, or why it failed.
pub(crate) type Outcome = Result<String, String>;

/// The coding agents' MCP entries, as their CLIs last reported. The app has
/// one, which every window shows: a change goes on when Settings closes.
#[derive(Default)]
pub(crate) struct AgentApps {
    /// This start's update ran, or the setting kept it from running.
    started: bool,
    /// `None` until the first read finishes.
    reports: Option<Vec<Report>>,
    /// A CLI call is running; the buttons wait for it.
    busy: bool,
    /// Someone asked for a read meanwhile.
    stale: bool,
    /// The last change's failure.
    error: Option<String>,
    outcomes: Vec<(Agent, Outcome)>,
}

struct AppAgents(Entity<AgentApps>);

impl gpui::Global for AppAgents {}

pub(crate) fn agent_apps(cx: &mut App) -> Entity<AgentApps> {
    if let Some(apps) = cx.try_global::<AppAgents>() {
        return apps.0.clone();
    }
    let apps = cx.new(|_| AgentApps::default());
    cx.set_global(AppAgents(apps.clone()));
    apps
}

impl AgentApps {
    /// The agents' states once read, and no change is running.
    pub(crate) fn reports(&self) -> Option<&[Report]> {
        self.reports.as_deref().filter(|_| !self.busy)
    }

    #[cfg(test)]
    pub(super) fn set_reports(&mut self, reports: Vec<Report>) {
        self.reports = Some(reports);
    }

    /// Why the last change failed.
    pub(crate) fn error(&self) -> Option<&str> {
        self.error.as_deref()
    }

    pub(crate) fn outcome(&self, agent: Agent) -> Option<&Outcome> {
        let of = |(of, _): &&(Agent, Outcome)| *of == agent;
        self.outcomes.iter().find(of).map(|(_, outcome)| outcome)
    }

    fn forget(&mut self, agent: Agent) {
        self.outcomes.retain(|(of, _)| *of != agent);
    }

    /// The app's first window updates the agents, unless the setting in
    /// `state_dir` is off or cannot be read.
    pub(crate) fn start(
        &mut self,
        state_dir: Option<&Path>,
        env: Option<Env>,
        cx: &mut Context<Self>,
    ) {
        let first = !std::mem::replace(&mut self.started, true);
        let file = state_dir.and_then(|dir| service::File::read(dir).ok());
        let on = file.is_some_and(|file| file.get(Key::UpdateAgents) != Some("off"));
        if first && on {
            self.update(env, None, cx);
        }
    }

    /// Updates the agents as a start does, `retry` also after a failure.
    fn update(&mut self, env: Option<Env>, retry: Option<Agent>, cx: &mut Context<Self>) {
        if self.busy {
            return;
        }
        self.busy = true;
        cx.notify();
        let looked = env.clone();
        let task = cx.background_executor().spawn(async move {
            let env = looked.or_else(Env::of_the_person);
            env.map_or_else(Vec::new, |env| agents::update(&env, retry))
        });
        cx.spawn(async move |apps, cx| {
            let changed = task.await;
            let _ = apps.update(cx, |apps, cx| {
                if let Some(agent) = retry {
                    apps.forget(agent);
                }
                for (agent, outcome) in changed {
                    apps.forget(agent);
                    apps.outcomes.push((agent, outcome));
                }
                apps.busy = false;
                // Nobody looked yet: the first read waits for Settings.
                if apps.stale || apps.reports.is_some() {
                    apps.read(env, cx);
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn read(&mut self, env: Option<Env>, cx: &mut Context<Self>) {
        if self.busy {
            self.stale = true;
        } else {
            self.run(None, env, cx);
        }
    }

    fn change(&mut self, agent: Agent, action: Action, env: Option<Env>, cx: &mut Context<Self>) {
        if !self.busy {
            self.run(Some((agent, action)), env, cx);
        }
    }

    /// Reads every agent's state, after first running `change` (an agent
    /// and what to do to its entry). The agents' CLIs run on the background
    /// executor, never on the UI thread.
    fn run(&mut self, change: Option<(Agent, Action)>, env: Option<Env>, cx: &mut Context<Self>) {
        self.busy = true;
        self.stale = false;
        self.error = None;
        cx.notify();
        let task = cx.background_executor().spawn(async move {
            let Some(env) = env.or_else(Env::of_the_person) else {
                return (Some("HOME is not set".to_owned()), Vec::new());
            };
            let error = change.and_then(|(agent, action)| {
                agents::act(agent, action, &env)
                    .err()
                    .map(|e| format!("{} {}: {e}", action.label(), agent.label()))
            });
            (error, Agent::ALL.map(|a| agents::report(a, &env)).to_vec())
        });
        cx.spawn(async move |apps, cx| {
            let (error, reports) = task.await;
            let _ = apps.update(cx, |apps, cx| {
                if let (Some((agent, _)), None) = (change, &error) {
                    // The person changed what the update left.
                    apps.forget(agent);
                }
                apps.reports = Some(reports);
                apps.busy = false;
                apps.stale = false;
                apps.error = error;
                cx.notify();
            });
        })
        .detach();
    }
}

impl SettingsView {
    pub(super) fn has_agent_apps(&self) -> bool {
        !self.offer.without.contains(&Target::AgentApps)
    }

    /// Reads every agent's state.
    pub fn read_agents(&mut self, cx: &mut Context<Self>) {
        let env = self.agents_env.clone();
        self.agents.update(cx, |apps, cx| apps.read(env, cx));
    }

    /// Runs `action` on `agent` as its button does.
    pub fn change_agent(&mut self, agent: Agent, action: Action, cx: &mut Context<Self>) {
        let env = self.agents_env.clone();
        self.agents
            .update(cx, |apps, cx| apps.change(agent, action, env, cx));
    }

    /// Updates `agent` as its Retry does.
    pub fn retry_agent(&mut self, agent: Agent, cx: &mut Context<Self>) {
        let env = self.agents_env.clone();
        self.agents
            .update(cx, |apps, cx| apps.update(env, Some(agent), cx));
    }

    /// One row for each coding agent: its state, and the changes it allows.
    pub(super) fn agent_apps_card(&self, cx: &mut Context<Self>) -> AnyElement {
        let apps = self.agents.read(cx);
        let busy = apps.busy;
        let rows = match &apps.reports {
            Some(reports) => reports
                .iter()
                .map(|report| {
                    let agent = report.agent;
                    let outcome = apps.outcome(agent);
                    let failed = matches!(outcome, Some(Err(_)));
                    let (hint, problems) = agent_text(report, outcome);
                    let retry = failed.then(|| {
                        Button::new(SharedString::from(format!("agent-{agent:?}-Retry")))
                            .small()
                            .primary()
                            .label("Retry")
                            .disabled(busy)
                            .on_click(cx.listener(move |view, _, _, cx| {
                                view.retry_agent(agent, cx);
                            }))
                    });
                    // Retry does what Connect and Fix would.
                    let actions = report.actions().into_iter();
                    let actions = actions.filter(|&a| !failed || a == Action::Remove);
                    let buttons = actions.map(|action| {
                        let id = SharedString::from(format!("agent-{agent:?}-{action:?}"));
                        let button = Button::new(id.clone())
                            .small()
                            .label(action.label())
                            .disabled(busy)
                            .on_click(cx.listener(move |view, _, _, cx| {
                                view.change_agent(agent, action, cx);
                            }));
                        let button = if action == Action::Remove {
                            button
                        } else {
                            button.primary()
                        };
                        div().debug_selector(move || id.to_string()).child(button)
                    });
                    setting_row(
                        report.agent.label(),
                        Some(hint),
                        None,
                        problems,
                        div()
                            .flex()
                            .gap_2()
                            .children(retry)
                            .children(buttons)
                            .into_any_element(),
                    )
                })
                .collect(),
            None => vec![setting_row(
                "Checking agents…",
                None,
                None,
                None,
                div().into_any_element(),
            )],
        };
        let heading = div()
            .text_size(theme::ui(theme::TEXT_XS))
            .text_color(theme::FG_3)
            .child(model::AGENT_APPS_LABEL.to_uppercase());
        div()
            .flex()
            .flex_col()
            .gap_2()
            .child(self.mark_row(Target::AgentApps, heading))
            .child(card().children(rows).children(apps.error().map(|error| {
                div()
                    .px(theme::ui(14.))
                    .py(theme::ui(10.))
                    .text_size(theme::ui(theme::TEXT_XS))
                    .text_color(theme::NEGATIVE)
                    .child(error.to_owned())
            })))
            .child(
                div()
                    .text_size(theme::ui(theme::TEXT_XS))
                    .text_color(theme::FG_3)
                    .child(
                        "Connect registers this app's clast-browser mcp with the agent through its own CLI and installs the /clast-browser skill.",
                    ),
            )
            .into_any_element()
    }
}

/// An agent row's status line, with the link's build, and what is wrong.
/// `outcome` is what the app's last update of it came to.
pub(crate) fn agent_text(report: &Report, outcome: Option<&Outcome>) -> (String, Option<String>) {
    let (status, problems) = match &report.status {
        Status::NotDetected => (
            format!("Not detected: {} is not on PATH", report.agent.label()),
            None,
        ),
        Status::NotRegistered => ("Not registered".to_owned(), None),
        Status::Current => ("Connected".to_owned(), None),
        Status::NeedsFix(problems) => (
            "Registered, but wrong".to_owned(),
            Some(agents::describe(problems)),
        ),
        Status::Unknown(why) => (format!("Could not read its entry: {why}"), None),
    };
    let detected = report.status != Status::NotDetected;
    let mut hint = status;
    match (outcome, &report.build) {
        (Some(Ok(build)), _) if report.status == Status::Current => {
            hint.push_str(&format!(" · Updated to {build}"));
        }
        (_, Some(build)) if detected => hint.push_str(&format!(" · the link runs build {build}")),
        _ => {}
    }
    let problems = match outcome {
        Some(Err(why)) => Some(format!("Could not update it: {why}")),
        _ => problems,
    };
    if detected && !report.link_ready {
        hint.push_str(&format!(
            " · {} is missing; {}",
            report.link.display(),
            agents::INSTALL
        ));
    }
    (hint, problems)
}
