//! `clast-browserd`: the old name of `clast-browser serve` (#928), kept for
//! one release. It takes the same arguments.

fn main() -> std::process::ExitCode {
    eprintln!("clast-browserd is deprecated; run `clast-browser serve` instead");
    // SAFETY: the first thing this process does; no thread runs yet.
    unsafe { clast_browser_service::daemon::main(std::env::args_os().skip(1)) }
}
