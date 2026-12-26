//! The coding agents in Settings → Agents: the state of each one's
//! `clast-browser` entry, the changes it allows, and the update of the
//! connected agents (`crate::agents::update`) at each start, unless
//! `sessions.update_agents` is off, and from Retry.

use super::*;
use crate::agents::{self, Action, Agent, Env, Report, Status};

/// What an agent's last update came to: its new build, or why it failed.
pub(crate) type Outcome = Result<String, String>;

/// The app's one update of its agents; every window shows it.
#[derive(Default)]
pub(crate) struct AgentUpdates {
    /// This start's update ran, or the setting kept it from running.
    started: bool,
    running: bool,
    outcomes: Vec<(Agent, Outcome)>,
}

struct AppAgentUpdates(Entity<AgentUpdates>);

impl gpui::Global for AppAgentUpdates {}

pub(crate) fn agent_updates(cx: &mut App) -> Entity<AgentUpdates> {
    if let Some(updates) = cx.try_global::<AppAgentUpdates>() {
        return updates.0.clone();
    }
    let updates = cx.new(|_| AgentUpdates::default());
    cx.set_global(AppAgentUpdates(updates.clone()));
    updates
}

impl AgentUpdates {
    pub(crate) fn outcome(&self, agent: Agent) -> Option<&Outcome> {
        let of = |(of, _): &&(Agent, Outcome)| *of == agent;
        self.outcomes.iter().find(of).map(|(_, outcome)| outcome)
    }

    /// Drops `agent`'s outcome once the person changed its entry.
    fn forget(&mut self, agent: Agent) {
        self.outcomes.retain(|(of, _)| *of != agent);
    }

    /// The app's first window updates the agents, unless the setting in
    /// `state_dir` is off.
    pub(crate) fn start(
        &mut self,
        state_dir: Option<&Path>,
        env: Option<Env>,
        cx: &mut Context<Self>,
    ) {
        let first = !std::mem::replace(&mut self.started, true);
        let file = state_dir.and_then(|dir| service::File::read(dir).ok());
        let off = file.is_some_and(|file| file.get(Key::UpdateAgents) == Some("off"));
        if first && !off {
            self.run(env, None, cx);
        }
    }

    fn run(&mut self, env: Option<Env>, retry: Option<Agent>, cx: &mut Context<Self>) {
        if self.running {
            return;
        }
        self.running = true;
        cx.notify();
        let task = cx.background_executor().spawn(async move {
            let env = env.or_else(Env::of_the_person);
            env.map_or_else(Vec::new, |env| agents::update(&env, retry))
        });
        cx.spawn(async move |updates, cx| {
            let changed = task.await;
            let _ = updates.update(cx, |updates, cx| {
                updates.running = false;
                if let Some(agent) = retry {
                    updates.forget(agent);
                }
                for (agent, outcome) in changed {
                    updates.forget(agent);
                    updates.outcomes.push((agent, outcome));
                }
                cx.notify();
            });
        })
        .detach();
    }
}

/// The coding agents' MCP entries, as their CLIs last reported.
pub(super) struct AgentApps {
    /// Where to look instead of the process's environment.
    env: Option<Env>,
    /// `None` until the first read finishes.
    reports: Option<Vec<Report>>,
    /// A CLI call is running; the buttons wait for it.
    busy: bool,
    /// The last change's failure.
    error: Option<String>,
    updates: Entity<AgentUpdates>,
}

impl AgentApps {
    pub(super) fn new(cx: &mut App) -> Self {
        Self {
            env: None,
            reports: None,
            busy: false,
            error: None,
            updates: agent_updates(cx),
        }
    }

    pub(super) fn updates(&self) -> &Entity<AgentUpdates> {
        &self.updates
    }
}

impl SettingsView {
    /// Reads and changes the agents in `env` instead of the process's.
    pub fn use_agents_env(&mut self, env: Option<Env>) {
        self.agents.env = env;
    }

    pub(super) fn has_agent_apps(&self) -> bool {
        !self.offer.without.contains(&Target::AgentApps)
    }

    /// Reads every agent's state.
    pub fn read_agents(&mut self, cx: &mut Context<Self>) {
        self.agent_apps(None, cx);
    }

    /// Runs `action` on `agent` as its button does.
    pub fn change_agent(&mut self, agent: Agent, action: Action, cx: &mut Context<Self>) {
        self.agent_apps(Some((agent, action)), cx);
    }

    /// Updates the agents as a start does, `retry` also after a failure.
    pub fn retry_agent(&mut self, retry: Agent, cx: &mut Context<Self>) {
        let env = self.agents.env.clone();
        let updates = self.agents.updates.clone();
        updates.update(cx, |updates, cx| updates.run(env, Some(retry), cx));
    }

    /// The agents' states once read, and no change is running.
    pub fn agent_reports(&self) -> Option<Vec<Report>> {
        self.agents.reports.clone().filter(|_| !self.agents.busy)
    }

    /// Reads every agent's state, after first running `change` (an agent
    /// and what to do to its entry). The agents' CLIs run on the background
    /// executor, never on the UI thread.
    fn agent_apps(&mut self, change: Option<(Agent, Action)>, cx: &mut Context<Self>) {
        // Once an update finishes, the view reads the agents again.
        if self.agents.busy || self.agents.updates.read(cx).running {
            return;
        }
        self.agents.busy = true;
        self.agents.error = None;
        let env = self.agents.env.clone();
        cx.spawn(async move |view, cx| {
            let (error, reports) = cx
                .background_executor()
                .spawn(async move {
                    let Some(env) = env.or_else(Env::of_the_person) else {
                        return (Some("HOME is not set".to_owned()), Vec::new());
                    };
                    let error = change.and_then(|(agent, action)| {
                        agents::act(agent, action, &env)
                            .err()
                            .map(|e| format!("{} {}: {e}", action.label(), agent.label()))
                    });
                    (error, Agent::ALL.map(|a| agents::report(a, &env)).to_vec())
                })
                .await;
            let _ = view.update(cx, |view, cx| {
                let apps = &mut view.agents;
                if let (Some((agent, _)), None) = (change, &error) {
                    apps.updates.update(cx, |u, _| u.forget(agent));
                }
                apps.reports = Some(reports);
                apps.busy = false;
                apps.error = error;
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    /// Shows what an update of the agents changed.
    pub(super) fn agents_updated(&mut self, cx: &mut Context<Self>) {
        if self.has_agent_apps() && !self.agents.updates.read(cx).running {
            self.read_agents(cx);
        }
        cx.notify();
    }

    /// One row for each coding agent: its state, and the changes it allows.
    pub(super) fn agent_apps_card(&self, cx: &mut Context<Self>) -> AnyElement {
        let apps = &self.agents;
        let updates = apps.updates.read(cx);
        let busy = apps.busy || updates.running;
        let rows = match &apps.reports {
            Some(reports) => reports
                .iter()
                .map(|report| {
                    let agent = report.agent;
                    let outcome = updates.outcome(agent);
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
        let card = div()
            .flex()
            .flex_col()
            .gap_2()
            .child(
                div()
                    .text_size(theme::ui(theme::TEXT_XS))
                    .text_color(theme::FG_3)
                    .child(model::AGENT_APPS_LABEL.to_uppercase()),
            )
            .child(card().children(rows).children(apps.error.clone().map(|error| {
                div()
                    .px(theme::ui(14.))
                    .py(theme::ui(10.))
                    .text_size(theme::ui(theme::TEXT_XS))
                    .text_color(theme::NEGATIVE)
                    .child(error)
            })))
            .child(
                div()
                    .text_size(theme::ui(theme::TEXT_XS))
                    .text_color(theme::FG_3)
                    .child(
                        "Connect registers this app's clast-browser mcp with the agent through its own CLI and installs the /clast-browser skill.",
                    ),
            );
        self.mark_row(Target::AgentApps, card)
    }
}

/// An agent row's status line, with the bundled build, and what is wrong.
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
        (_, Some(build)) if detected => hint.push_str(&format!(" · bundled build {build}")),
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
