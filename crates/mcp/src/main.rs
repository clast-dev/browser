//! `clast-browser-mcp`: the old name of `clast-browser mcp` (#928), kept for
//! one release. Of `clast-browser mcp`'s flags it honors only
//! `--unattended` (#610), so an unattended run never falls back to joining.

fn main() -> std::process::ExitCode {
    eprintln!("clast-browser-mcp is deprecated; run `clast-browser mcp` instead");
    if std::env::args_os().skip(1).any(|arg| arg == "--unattended") {
        clast_browser_mcp::serve_unattended(None, None, true)
    } else {
        clast_browser_mcp::serve()
    }
}
