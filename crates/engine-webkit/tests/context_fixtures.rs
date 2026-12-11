// The engine checks that need no window: a tab's `WKWebView` stays
// unparented, so no desktop lock and plain `cargo test` runs them. WebKit
// still needs the process's main thread, hence `harness = false`.
// `native_fixtures` keeps what needs a window.
#[cfg(target_os = "macos")]
#[path = "context_fixtures/macos.rs"]
mod macos;

#[cfg(target_os = "macos")]
#[path = "../../../tests/support/request_details_http.rs"]
mod request_fixture;

fn main() {
    #[cfg(target_os = "macos")]
    macos::run();
}
