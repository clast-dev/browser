// AppKit must run on the test executable's main thread.
#[cfg(target_os = "macos")]
#[path = "support/daemon.rs"]
mod daemon;

#[cfg(target_os = "macos")]
#[path = "native/page_view.rs"]
mod macos;

#[cfg(target_os = "macos")]
#[path = "../../../tests/support/native_focus.rs"]
mod native_focus;

#[cfg(target_os = "macos")]
#[path = "../../../tests/support/window_lock.rs"]
mod window_lock;

fn main() -> std::process::ExitCode {
    #[cfg(target_os = "macos")]
    {
        if std::env::args_os()
            .nth(1)
            .is_some_and(|arg| arg == "--notes-mcp")
        {
            return clast_browser_mcp::serve();
        }
        let _desktop = window_lock::acquire();
        macos::shell_mounts_the_default_workspace();
    }
    std::process::ExitCode::SUCCESS
}
