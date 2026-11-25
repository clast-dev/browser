//! `clast-browser`: the MCP adapter's verbs for a shell, over the SDK.
//!
//! ```text
//! eval "$(clast-browser workspace)"      # export CLAST_BROWSER_TOKEN=...
//! clast-browser open [URL]               # prints the tab id
//! clast-browser navigate TAB URL
//! clast-browser snapshot TAB [--ref REF | --selector CSS] [--depth N] [--interactive] [--max N]
//! clast-browser click TAB REF
//! clast-browser type TAB REF TEXT
//! clast-browser press TAB [REF] KEY      # Enter, Mod+A, Shift+Tab
//! clast-browser fill TAB REF TEXT        # prints the field's new value
//! clast-browser select-option TAB REF OPTION  # by value or label; prints the value
//! clast-browser paste TAB [REF] TEXT     # never uses the system clipboard
//! clast-browser pointer TAB REF GESTURE [--border] [--frac]
//!     # GESTURE: {"kind":"drag","path":[[0.1,0.1],[0.5,0.5]]}; prints the input path
//! clast-browser answer-dialog TAB accept|dismiss [TEXT]  # a prompt's answer
//! clast-browser screenshot TAB FILE      # writes a PNG
//! clast-browser tabs
//! clast-browser close TAB
//! ```
//!
//! A command whose action opens a JavaScript dialog (alert, confirm, prompt,
//! beforeunload) succeeds at once and prints `dialog_open: KIND` and the
//! dialog's message; answer it with `answer-dialog`.
//!
//! Each run is one connection, so every verb except `workspace` needs
//! `CLAST_BROWSER_TOKEN`: without it each run would land in a new, empty
//! workspace. Paths come from `clast_browser_sdk::Endpoint`.

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use clast_browser_sdk::{
    Client, Endpoint, Error, Gesture, Origin, SnapshotScope, Tab, Target, Unit, describe_notice,
};

const USAGE: &str = "usage: clast-browser workspace | open [URL] | navigate TAB URL | snapshot TAB [--ref REF | --selector CSS] [--depth N] [--interactive] [--max N] | click TAB REF | type TAB REF TEXT | press TAB [REF] KEY | fill TAB REF TEXT | select-option TAB REF OPTION | paste TAB [REF] TEXT | answer-dialog TAB accept|dismiss [TEXT] | pointer TAB REF GESTURE [--border] [--frac] | screenshot TAB FILE | tabs | select TAB | close TAB";

#[tokio::main]
async fn main() -> ExitCode {
    let raw: Vec<OsString> = std::env::args_os().skip(1).collect();
    // The screenshot destination is a path and may be any bytes; every other
    // argument must be text, or the command is malformed.
    let file = (raw.len() == 3 && raw[0] == "screenshot").then(|| PathBuf::from(&raw[2]));
    let args: Option<Vec<&str>> = raw
        .iter()
        .enumerate()
        .map(|(i, a)| {
            if file.is_some() && i == 2 {
                Some("FILE")
            } else {
                a.to_str()
            }
        })
        .collect();
    let result = match args {
        Some(args) => run(&args, file.as_deref()).await,
        None => Err(Failure::Usage),
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(Failure::Usage) => {
            eprintln!("{USAGE}");
            ExitCode::from(2)
        }
        Err(Failure::Sdk(e)) => {
            eprintln!("clast-browser: {e}");
            ExitCode::FAILURE
        }
    }
}

enum Failure {
    Usage,
    Sdk(Error),
}

impl From<Error> for Failure {
    fn from(e: Error) -> Self {
        Failure::Sdk(e)
    }
}

/// Accepted command shapes, checked before any setup so a bad command
/// prints usage (exit 2) without touching the service.
fn valid(args: &[&str]) -> bool {
    matches!(
        args,
        ["workspace"]
            | ["open"]
            | ["open", _]
            | ["navigate", _, _]
            | ["click", _, _]
            | ["type", _, _, _]
            | ["press", _, _]
            | ["press", _, _, _]
            | ["fill", _, _, _]
            | ["select-option", _, _, _]
            | ["paste", _, _]
            | ["paste", _, _, _]
            | ["answer-dialog", _, "accept" | "dismiss"]
            | ["answer-dialog", _, "accept" | "dismiss", _]
            | ["screenshot", _, _]
            | ["tabs"]
            | ["close", _]
            | ["select", _]
    ) || matches!(args, ["snapshot", _, options @ ..] if scope(options).is_some())
        || matches!(args, ["pointer", _, _, gesture, options @ ..] if point(gesture, options).is_some())
}

/// `pointer`'s gesture (JSON) and options: `--border`, `--frac`.
fn point(gesture: &str, options: &[&str]) -> Option<(Gesture, Origin, Unit)> {
    let gesture = serde_json::from_str(gesture).ok()?;
    // The button would go up when this invocation's connection ends.
    if matches!(gesture, Gesture::Down { .. } | Gesture::Up { .. }) {
        return None;
    }
    let (mut origin, mut unit) = (Origin::Content, Unit::Px);
    for option in options {
        match *option {
            "--border" => origin = Origin::Border,
            "--frac" => unit = Unit::Frac,
            _ => return None,
        }
    }
    Some((gesture, origin, unit))
}

/// `snapshot`'s options: `--ref REF` or `--selector CSS`, `--depth N`,
/// `--interactive`, `--max N`.
fn scope(options: &[&str]) -> Option<SnapshotScope> {
    let mut scope = SnapshotScope::default();
    let mut rest = options.iter();
    while let Some(option) = rest.next() {
        match *option {
            "--interactive" => scope.interactive = true,
            "--ref" | "--selector" if scope.root.is_some() => return None,
            "--ref" => scope.root = Some(Target::Ref((*rest.next()?).to_owned())),
            "--selector" => scope.root = Some(Target::Selector((*rest.next()?).to_owned())),
            "--depth" => scope.depth = Some(rest.next()?.parse().ok()?),
            "--max" => scope.max_items = Some(rest.next()?.parse().ok()?),
            _ => return None,
        }
    }
    Some(scope)
}

async fn run(args: &[&str], file: Option<&Path>) -> Result<(), Failure> {
    if !valid(args) {
        return Err(Failure::Usage);
    }
    let endpoint = Endpoint::from_env()?;
    if args == ["workspace"] {
        let token = Endpoint {
            token: None,
            ..endpoint
        }
        .workspace_token()
        .await?;
        println!("export CLAST_BROWSER_TOKEN={token}");
        return Ok(());
    }
    let Some(token) = endpoint.token.clone() else {
        return Err(Failure::Sdk(Error::Protocol(
            "set CLAST_BROWSER_TOKEN first: eval \"$(clast-browser workspace)\"".into(),
        )));
    };
    let mut c = Client::connect(&endpoint.socket, &token).await?;
    let tab = |t: &str| Tab(t.to_owned());
    // One SDK call per command; its notice is printed whether it succeeded.
    let result: Result<(), Error> = async {
        match args {
            ["open"] | ["open", _] => println!("{}", c.open_tab(args.get(1).copied()).await?.0),
            ["navigate", t, url] => c.navigate(&tab(t), url).await?,
            ["snapshot", t, options @ ..] => {
                let scope = scope(options).expect("checked by valid()");
                let snap = c.snapshot_scoped(&tab(t), scope).await?;
                println!("url: {}", snap.url);
                if snap.omitted > 0 {
                    println!("omitted: {} lines", snap.omitted);
                }
                println!("{}", snap.content.marked());
            }
            ["click", t, r] => c.click(&tab(t), r).await?,
            ["type", t, r, text] => c.type_text(&tab(t), r, text).await?,
            ["press", t, key] => c.press(&tab(t), None, key).await?,
            ["press", t, r, key] => c.press(&tab(t), Some(r), key).await?,
            ["fill", t, r, text] => println!("{}", c.fill(&tab(t), r, text).await?.marked()),
            ["select-option", t, r, option] => {
                let (value, _) = c.select_option(&tab(t), r, option).await?;
                println!("{}", value.marked());
            }
            ["paste", t, text] => c.paste(&tab(t), None, text).await?,
            ["paste", t, r, text] => c.paste(&tab(t), Some(r), text).await?,
            ["pointer", t, r, gesture, options @ ..] => {
                let (gesture, origin, unit) = point(gesture, options).expect("checked by valid()");
                let input = c.pointer(&tab(t), r, gesture, origin, unit).await?;
                println!("input: {input}");
            }
            ["answer-dialog", t, verdict, text @ ..] => {
                let accept = *verdict == "accept";
                c.answer_dialog(&tab(t), accept, text.first().copied())
                    .await?
            }
            ["screenshot", t, _] => {
                let shot = c.screenshot(&tab(t)).await?;
                let file = file.expect("set for screenshot");
                tokio::fs::write(file, shot.png).await.map_err(Error::Io)?;
            }
            ["tabs"] => {
                for t in c.list_tabs().await? {
                    let incarnation = t.incarnation.unwrap_or_default();
                    let (tab, url, title) = (t.tab.0, t.url, t.title.marked());
                    println!("{tab}\t{incarnation}\t{url}\t{title}");
                }
            }
            ["close", t] => c.close_tab(&tab(t)).await?,
            ["select", t] => c.select_tab(&tab(t)).await?,
            _ => unreachable!("checked by valid()"),
        }
        Ok(())
    }
    .await;
    if let Some(notice) = c.take_notice() {
        eprintln!("clast-browser: {}", describe_notice(&notice));
    }
    if let Some(identity) = c.last_identity() {
        eprintln!("clast-browser: {identity}");
    }
    if let Some(reason) = c.last_close_reason() {
        eprintln!("clast-browser: close reason {reason}");
    }
    // The action ran and opened a dialog: a result, not a failure.
    if let Err(Error::DialogOpened(dialog)) = &result {
        let kind = format!("{:?}", dialog.kind).to_lowercase();
        println!("dialog_open: {kind}\n{}", dialog.message.marked());
        if let Some(prompt) = &dialog.default_prompt {
            println!("default prompt text:\n{}", prompt.marked());
        }
        return Ok(());
    }
    result?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pointer_flags_pick_the_box_and_the_unit() {
        let hover = r#"{"kind":"hover","x":1,"y":2}"#;
        let (gesture, origin, unit) = point(hover, &[]).unwrap();
        assert_eq!(gesture, Gesture::Hover { x: 1.0, y: 2.0 });
        assert_eq!((origin, unit), (Origin::Content, Unit::Px));
        let (_, origin, unit) = point(hover, &["--border"]).unwrap();
        assert_eq!((origin, unit), (Origin::Border, Unit::Px));
        let (_, origin, unit) = point(hover, &["--frac"]).unwrap();
        assert_eq!((origin, unit), (Origin::Content, Unit::Frac));
        assert!(point(hover, &["--fraction"]).is_none());
        // Held gestures need a connection that outlives the call.
        for held in [
            r#"{"kind":"down","x":1,"y":2}"#,
            r#"{"kind":"up","x":1,"y":2}"#,
        ] {
            assert!(point(held, &[]).is_none(), "{held}");
        }
        assert!(point(r#"{"kind":"move","x":1,"y":2}"#, &[]).is_some());
    }
}
