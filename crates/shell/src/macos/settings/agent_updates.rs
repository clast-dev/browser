//! Updating the connected agents with the app (`crate::agents::update`): at
//! each start unless `sessions.update_agents` is off, and from the Agents
//! section's Retry.

use clast_browser_sdk::settings::{self, Key};
use gpui::{App, AppContext as _, Context, Entity};

use super::Shell;
use crate::agents::{self, Agent, Env};

/// What an agent's last update came to: its new build, or why it failed.
pub(super) type Outcome = Result<String, String>;

/// The app's one update of its agents; every window shows it.
#[derive(Default)]
pub(in crate::macos) struct AgentUpdates {
    /// This start's update ran, or the setting kept it from running.
    started: bool,
    running: bool,
    outcomes: Vec<(Agent, Outcome)>,
}

struct AppAgentUpdates(Entity<AgentUpdates>);

impl gpui::Global for AppAgentUpdates {}

pub(in crate::macos) fn agent_updates(cx: &mut App) -> Entity<AgentUpdates> {
    if let Some(updates) = cx.try_global::<AppAgentUpdates>() {
        return updates.0.clone();
    }
    let updates = cx.new(|_| AgentUpdates::default());
    cx.set_global(AppAgentUpdates(updates.clone()));
    updates
}

impl AgentUpdates {
    /// The agents' CLIs are changing entries; nothing else should.
    pub(in crate::macos) fn running(&self) -> bool {
        self.running
    }

    pub(super) fn outcome(&self, agent: Agent) -> Option<&Outcome> {
        let of = |(of, _): &&(Agent, Outcome)| *of == agent;
        self.outcomes.iter().find(of).map(|(_, outcome)| outcome)
    }

    /// Drops `agent`'s outcome once the person changed its entry.
    pub(super) fn forget(&mut self, agent: Agent) {
        self.outcomes.retain(|(of, _)| *of != agent);
    }

    fn run(&mut self, env: Option<Env>, retry: Option<Agent>, cx: &mut Context<Self>) {
        if self.running {
            return;
        }
        self.running = true;
        cx.notify();
        let task = cx.background_executor().spawn(async move {
            let env = env.or_else(Env::from_process);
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

impl Shell {
    /// The app's first window updates the agents, unless the setting is off.
    pub(in crate::macos) fn update_agents_at_start(&mut self, cx: &mut Context<Self>) {
        let first = self.agent_updates.update(cx, |updates, _| {
            !std::mem::replace(&mut updates.started, true)
        });
        let file = self
            .preferences
            .as_deref()
            .and_then(|dir| settings::File::read(dir).ok());
        let off = file.is_some_and(|file| file.get(Key::UpdateAgents) == Some("off"));
        if first && !off {
            self.update_agents(None, cx);
        }
    }

    /// Updates the agents now, as a start does and as `retry`'s button does.
    /// Also used by the native checks.
    #[doc(hidden)]
    pub fn update_agents(&mut self, retry: Option<Agent>, cx: &mut Context<Self>) {
        let env = self.agents_env.clone();
        self.agent_updates
            .update(cx, |updates, cx| updates.run(env, retry, cx));
    }
}
