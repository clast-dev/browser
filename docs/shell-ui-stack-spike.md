# Shell UI stack spike: results

> This record predates the standalone Browser project. Its issue numbers
> refer to the original design work and do not link to issues here.

Follows the WKWebView choice in [the embedded view prototype](embedded-view-prototype.md).

**Status:** recommendation, waiting for the owner's decision on #662. The
spike code was throwaway and is not kept.

## Recommendation: GPUI

Build the shell on GPUI, with WKWebView as a native child view on macOS.

**Deciding reason.** GPUI passed every check on this Mac. The shell
(tab strip, address bar, AppKit menu over the live page) adds a few tens of
MB on top of WebKit's own processes, and each extra tab costs about 14 MB,
which is just WebKit's page process. Address-bar keystrokes reach a GPUI
paint in 8 ms at the median. Tauri was not built: the brief was to try it only
if GPUI failed a check, and none failed. Tauri would also add a second
webview for the UI, about the size of one more page process, plus its
`unstable` child-webview API.

**What would change this:** a real-keyboard IME test in the address bar that
fails (see [IME](#ime)), or Linux/Windows embedding turning out to be a hard
requirement for v1 (see [other platforms](#linux-and-windows)). GPUI's
embedding story there is weaker than Tauri's.

## What was built

A window with a 10-tab strip and a GPUI address input above one live
`WKWebView` per tab (nonpersistent shared data store), plus a Menu button that
opens an `NSMenu` over the page. Each page is a local fixture with an editable
input that reports focus, input and composition events.

| Pin                 | Value                                                                              |
| ------------------- | ---------------------------------------------------------------------------------- |
| gpui-component      | `0.10.0`, published from `f697c3133d55c64fa8a5b67926147fb3dadd276d`                |
| gpui, gpui platform | `0.3.12`, a published snapshot of Zed `d2a4fb6ded7c470be25d1541281da3882495b65b`   |
| Shaders             | `runtime_shaders` (upstream gpui-component setting); Metal compiles them at launch |
| Build               | `cargo build --release --locked`, arm64, ad-hoc signed `.app`                      |

## Mac measurements

Apple M4, 16 GB, macOS 27.2.1, 2026-11-19. Release build, launched with
`open -n`. Three trials per tab count, alternating order.

### Idle memory

Physical footprint (`proc_pid_rusage`, `ri_phys_footprint`) of the shell
plus every WebKit XPC service attributed to it, after 10 s idle.

| Tabs | Trial 1   | Trial 2   | Trial 3   | Processes                             |
| ---- | --------- | --------- | --------- | ------------------------------------- |
| 1    | 73.0 MiB  | 132.6 MiB | 127.5 MiB | shell, GPU, 1 WebContent, Networking  |
| 10   | 212.8 MiB | 212.0 MiB | 262.8 MiB | shell, GPU, 10 WebContent, Networking |

- Each WebContent process holds 14.1–14.7 MiB. GPU is 10.5–17.8 MiB,
  Networking 5.4–5.8 MiB.
- The shell process itself is bimodal: 42–47 MiB in three runs, 94–98 MiB in
  the other three, independent of tab count. The cause was not isolated;
  likely candidates are Metal shader/pipeline caches or font atlases being
  retained or not. Read the totals as a range.
- For scale: #616's bare WKWebView host idled at 63–67 MB with 4 processes.

### Cold start

Milliseconds from `open` to each trace event in the app.

| Tabs | Trial            | Process entry | First chrome paint | First page ready | All pages ready |
| ---- | ---------------- | ------------- | ------------------ | ---------------- | --------------- |
| 1    | 1 (first launch) | 370           | 2794               | 3277             | 3277            |
| 1    | 2                | 180           | 1546               | 2384             | 2384            |
| 1    | 3                | 143           | 1495               | 2176             | 2176            |
| 10   | 1                | 69            | 1272               | 1859             | 1859            |
| 10   | 2                | 129           | 1624               | 2363             | 2363            |
| 10   | 3                | 199           | 1982               | 2644             | 2644            |

About 1.2–1.8 s passes between process entry and the first chrome paint.
That gap is mostly runtime Metal shader compilation. Precompiled shaders
should remove most of it; that was not tested. Ten tabs are not slower than
one.

### Address-bar keystroke latency

From the AppKit key-down in the app to the GPUI scene paint that shows the
change (`CLOCK_UPTIME_RAW`). It excludes WindowServer delivery and display
presentation. Keys posted as HID events 150–350 ms apart.

| Samples | Median | p95     | Min    | Max    |
| ------- | ------ | ------- | ------ | ------ |
| 40      | 8.2 ms | 12.4 ms | 2.5 ms | 117 ms |

The outliers are the first keystroke after focus (86–117 ms), which looks
like first-use warm-up.

### Focus, tabs, resize and menu

| Check                                                                    | Result                                                                                                             |
| ------------------------------------------------------------------------ | ------------------------------------------------------------------------------------------------------------------ |
| ⌘L focuses the GPUI address input; ⌘⇧L moves first responder to the page | pass: `native_focus` shows `GPUIView` and then `SpikeWebView`; the page gets `focus`, typed text and `blur`        |
| Tab switch keeps page state                                              | pass: tab 1's page text survived switching to tabs 2 and 10 and back                                               |
| Resize                                                                   | pass: all tab views follow the window (940×680 → 1200×820 → 700×520 points); pages report their new viewport sizes |
| Menu over the page                                                       | pass: the `NSMenu` draws over the live WKWebView, and Escape closes it                                             |

### IME

Japanese Romaji input, driven by HID key events.

| Step                  | GPUI address bar                                          | WKWebView page                                   |
| --------------------- | --------------------------------------------------------- | ------------------------------------------------ |
| Preedit (marked text) | pass in one run: `にほん` marked, with the range reported | pass: `compositionstart` and updates to `にほん` |
| Space converts        | not seen                                                  | pass in one run (`日本`)                         |
| Return commits        | not seen                                                  | not seen                                         |

When the input source was switched (programmatically) while a view already
had focus, that view received plain `nihon` until focus moved. This affected
the GPUI input and the WKWebView equally. Return didn't commit in either
view, so the synthetic driver is the likely cause, not GPUI. A typing test on
a real keyboard in both inputs is still owed before this check counts as
passed.

## Linux and Windows

Neither was exercised. These are upstream implementation paths and reported
results.

| Platform      | GPUI                                                                                                                                                                                                                                                                                                                     | Tauri v2 with Wry                                                                                                                                                                      |
| ------------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------ | -------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| Windows       | gpui-component's experimental WebView2 example disables GPUI DirectComposition to make the child view render. GPUI-drawn overlays over the child are unreliable in that example. Cydonia reports shipping a live WebView2 with a snapshot behind overlays. [gpui-component example][gpui-kit], [Cydonia report][cydonia] | Tauri creates a native child window with Wry's `build_as_child` for WebView2. [Tauri runtime][tauri-runtime], [Wry child API][wry-child]                                               |
| Linux X11     | gpui-component documents experimental WebKitGTK with deferred GPUI overlays. Cydonia reports dropping its Linux embedding after X11 reparenting and GTK event-loop integration failed to show pages. [gpui-component example][gpui-kit], [Cydonia report][cydonia]                                                       | Tauri attaches the child to the window's GTK container with Wry's `build_gtk`. Wry also has a raw child-window API for X11. [Tauri runtime][tauri-runtime], [Wry child API][wry-child] |
| Linux Wayland | gpui-component documents XWayland as the fallback; its native embedding needs the app on X11. [gpui-component Linux notes][gpui-linux]                                                                                                                                                                                   | Same GTK-container path; Wry documents it for X11 and Wayland. Layering and input on Wayland are untested. [Tauri runtime][tauri-runtime], [Wry platform notes][wry-child]             |

Tauri's separate UI and page webviews need the desktop `unstable` feature for
`Window::add_child` in the inspected revision. [Tauri child API][tauri-child]

On macOS both stacks host the same WKWebView, so the comparison comes down to
the UI layer. On Windows and Linux, overlays over the page are the open risk
for GPUI. One workaround is a page snapshot behind GPUI-drawn menus, which is
what Cydonia ships.

## Not measured

- Tauri. GPUI failed no check, so it was not built.
- IME conversion and commit on a real keyboard (offered, not run).
- Display presentation latency (key to photons).
- Real pages: every tab loaded a small local fixture.
- Precompiled-shader startup.

[gpui-kit]: https://github.com/metroncorp/gpui-component/blob/917610a9787b020f835d0a7571966c2fbea80d17/website/docs/webview.md#platform-support
[gpui-linux]: https://github.com/metroncorp/gpui-component/blob/917610a9787b020f835d0a7571966c2fbea80d17/website/docs/webview.md#linux
[cydonia]: https://cydonia.sh/blog/a-browser-inside-a-gpui-app/
[tauri-runtime]: https://github.com/tauri-apps/tauri/blob/9319e539f34237035cb4693bed9246660bc0a926/crates/tauri-runtime-wry/src/lib.rs#L4867-L4885
[tauri-child]: https://github.com/tauri-apps/tauri/blob/9319e539f34237035cb4693bed9246660bc0a926/crates/tauri/src/window/mod.rs#L1150-L1158
[wry-child]: https://docs.rs/wry/0.57.3/wry/struct.WebViewBuilder.html#method.build_as_child
