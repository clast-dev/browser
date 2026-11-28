//! `clast-browserd`: the old name of `clast-browser serve` (#928), kept for
//! one release. It takes the same arguments.

fn main() -> std::process::ExitCode {
    let mut args = std::env::args_os().skip(1).peekable();
    if args.next_if(|first| first == "firefox-host").is_some() {
        return clast_browser_service::daemon::firefox_host(args);
    }
    eprintln!("clast-browserd is deprecated; run `clast-browser serve` instead");
    // SAFETY: the first thing this process does; no thread runs yet.
    unsafe { clast_browser_service::daemon::main(args) }
}
