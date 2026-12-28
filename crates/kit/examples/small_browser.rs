//! A small browser in a terminal, on the kit alone: it opens, selects, loads
//! and closes the tabs of a workspace of its own, and streams the one it
//! shows. A real one would draw the frames; this one counts them and writes
//! the newest to a file.
//!
//! ```sh
//! cargo run -p clast-browser-kit --example small_browser
//! ```
//!
//! It needs a running browser service (`clast-browser serve`), found like
//! every client finds it. `help` lists the commands.

use std::io::BufRead as _;

use clast_browser_kit::tab_control::sdk::Watched;
use clast_browser_kit::tab_control::{Frame, Frames as _};
use clast_browser_kit::tabs::{
    Load, SessionTabs, TabChange, TabCommand, TabControl, TabRow, TabSession,
};
use clast_browser_sdk::{Endpoint, Role, Tab};
use tokio::sync::{mpsc, watch};

const HELP: &str = "open [ADDRESS]  select N  go ADDRESS  back  forward  reload  stop  close
frame FILE  help  quit";

type Failure = Box<dyn std::error::Error>;

#[tokio::main]
async fn main() -> Result<(), Failure> {
    // Without a token this makes a workspace of its own, which it may end.
    let endpoint = Endpoint {
        token: None,
        host_token: None,
        ..Endpoint::from_env()?
    };
    let (mut session, _) = TabSession::connect(&endpoint).await?;
    let Role::Host { workspace, .. } = session.requests().role().clone() else {
        return Err("The service gave no workspace to host.".into());
    };
    let (tabs, mut changes) = SessionTabs::start(session);
    let mut browser = Browser {
        endpoint: endpoint.clone(),
        workspace: workspace.clone(),
        tabs,
        rows: Vec::new(),
        shown: None,
    };
    let mut lines = lines();
    println!("{HELP}");
    loop {
        tokio::select! {
            line = lines.recv() => {
                let Some(line) = line else { break };
                if line.trim() == "quit" {
                    break;
                }
                if let Err(error) = browser.obey(&line) {
                    println!("! {error}");
                }
            }
            change = changes.recv() => {
                let Some(change) = change else { break };
                browser.follow(change);
            }
        }
    }
    endpoint.end_session(&workspace).await?;
    Ok(())
}

struct Browser {
    endpoint: Endpoint,
    workspace: String,
    tabs: SessionTabs,
    rows: Vec<TabRow>,
    shown: Option<Stream>,
}

/// The shown tab's frames. Dropping it ends the stream.
struct Stream {
    tab: Tab,
    newest: watch::Receiver<(usize, Option<Frame>)>,
    task: tokio::task::JoinHandle<()>,
}

impl Drop for Stream {
    fn drop(&mut self) {
        self.task.abort();
    }
}

impl Browser {
    fn obey(&mut self, line: &str) -> Result<(), Failure> {
        let (word, rest) = line.trim().split_once(' ').unwrap_or((line.trim(), ""));
        let rest = rest.trim();
        let shown = || Ok::<_, Failure>(self.shown.as_ref().ok_or("No tab is shown.")?.tab.clone());
        let command = match word {
            "open" => TabCommand::Open((!rest.is_empty()).then(|| rest.to_owned())),
            "select" => {
                let row = rest.parse::<usize>()?.checked_sub(1);
                let row = row
                    .and_then(|row| self.rows.get(row))
                    .ok_or("No such tab.")?;
                TabCommand::Select(row.tab.clone())
            }
            "go" => TabCommand::Load(shown()?, Load::Address(rest.to_owned())),
            "back" => TabCommand::Load(shown()?, Load::Back),
            "forward" => TabCommand::Load(shown()?, Load::Forward),
            "reload" => TabCommand::Load(shown()?, Load::Reload),
            "stop" => TabCommand::Stop(shown()?),
            "close" => TabCommand::Close(shown()?),
            "frame" => {
                let stream = self.shown.as_ref().ok_or("No tab is shown.")?;
                let (count, frame) = stream.newest.borrow().clone();
                std::fs::write(rest, &frame.ok_or("No frame came yet.")?.image)?;
                println!("frame {count} -> {rest}");
                return Ok(());
            }
            _ => {
                println!("{HELP}");
                return Ok(());
            }
        };
        Ok(self.tabs.control(command)?)
    }

    fn follow(&mut self, change: TabChange) {
        match change {
            TabChange::Opened(tab) => self.rows.push(TabRow::new(tab)),
            TabChange::Changed(new) => {
                if let Some(row) = self.rows.iter_mut().find(|row| row.tab == new.tab) {
                    *row = new;
                }
            }
            TabChange::Shown(tab) => self.shown = tab.map(|tab| self.stream(tab)),
            TabChange::Closed(tab) => self.rows.retain(|row| row.tab != tab),
            TabChange::Failed(_, error) => {
                println!("! {error}");
                return;
            }
        }
        self.draw();
    }

    fn stream(&self, tab: Tab) -> Stream {
        let mut frames = Watched::new(self.endpoint.clone(), self.workspace.clone(), tab.clone());
        let (sender, newest) = watch::channel((0, None));
        let task = tokio::spawn(async move {
            while let Ok(frame) = frames.next().await {
                sender.send_modify(|(count, newest)| {
                    *count += 1;
                    *newest = Some(frame);
                });
            }
        });
        Stream { tab, newest, task }
    }

    fn draw(&self) {
        let shown = self.shown.as_ref().map(|stream| &stream.tab);
        println!("---");
        for (index, row) in self.rows.iter().enumerate() {
            let mark = if shown == Some(&row.tab) { '>' } else { ' ' };
            let state = match (&row.navigation_error, row.loading) {
                (Some(error), _) => error,
                (None, true) => "loading",
                (None, false) => "",
            };
            println!("{mark}{} {} \"{}\" {state}", index + 1, row.url, row.title);
        }
    }
}

/// Standard input, read on a thread of its own because it blocks.
fn lines() -> mpsc::Receiver<String> {
    let (sender, lines) = mpsc::channel(1);
    std::thread::spawn(move || {
        for line in std::io::stdin().lock().lines().map_while(Result::ok) {
            if sender.blocking_send(line).is_err() {
                return;
            }
        }
    });
    lines
}
