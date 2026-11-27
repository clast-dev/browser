//! `clast-browser-mcp`: the old name of `clast-browser mcp` (#928), kept for
//! one release.

fn main() -> std::process::ExitCode {
    eprintln!("clast-browser-mcp is deprecated; run `clast-browser mcp` instead");
    clast_browser_mcp::serve()
}
