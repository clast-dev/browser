//! `clast-browser-mcp`: the old name of `clast-browser mcp` (#928), kept for
//! one release. It takes no flag but `--unattended` (#610); for an engine
//! or a mode, run `clast-browser mcp`.

fn main() -> std::process::ExitCode {
    eprintln!("clast-browser-mcp is deprecated; run `clast-browser mcp` instead");
    let args: Vec<_> = std::env::args_os().skip(1).collect();
    if !args.iter().any(|arg| arg == "--unattended") {
        return clast_browser_mcp::serve();
    }
    if args.len() > 1 {
        eprintln!(
            "clast-browser-mcp: --unattended takes no other flag here; run `clast-browser mcp --unattended` with them"
        );
        return std::process::ExitCode::from(2);
    }
    clast_browser_mcp::serve_unattended(None, None, true)
}
