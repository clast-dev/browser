# Embedded view prototype: results

> This record predates the standalone Browser project. Its issue numbers
> refer to the original design work and do not link to issues here.

The prototype and its measurement script are in
[`../prototypes/embedded-view`](../prototypes/embedded-view/README.md).

**Status:** recommendation, waiting for the owner's decision on #616. No SDK
view API is built until then. Delete the prototype directory once that
decision is implemented.

## Recommendation: WKWebView on macOS

Use WKWebView for the embedded view on macOS, and build the WebKit engine
backend before the visible browser on macOS.

**Deciding reason.** On the same pages, the Chromium view (CEF) needs about
3.5 times the memory at idle (233 MB against 65 MB) and about 200 MB more after
four real pages (780 MB against 578 MB). The last page favoured CEF (see
caveats), so the real gap is at least that large. It also adds 331 MB to the app
(145 MB zipped) against nothing for WKWebView. Input latency is a few
milliseconds in both and does not separate them.

That meets ADR 0034's reversal condition "Embedding a Chromium view in a native
window on macOS proves much costlier than WKWebView": the visible browser ships
on WebKit first on macOS. Because a session uses one engine, a person watching
a WKWebView is watching a WebKit session, so the WebKit backend is a
prerequisite for the visible browser on macOS, not a later addition.

This rules out CEF, not a view that shows frames streamed from the service's
own Chromium. That option adds no second engine, so it could beat WKWebView on
memory; it was not measured. Choosing WKWebView over it rests on keeping the
watched tab in a real native view, not on cost alone.

**What it costs.**

- **CDP-only features.** WKWebView's public API has no equivalent of CDP's
  performance traces or general http(s) request mocking. It has partial
  substitutes: `WKContentRuleList` for blocking, `WKURLSchemeHandler` for
  custom schemes, `takeSnapshot` for still images. The visible browser on
  macOS would ship without performance profiling until a WebKit equivalent
  exists.
- **Engine split.** Every session a person watches on macOS runs on WebKit,
  while unwatched and cloud sessions run on Chromium. An agent testing a site
  for a person on a Mac tests Safari's engine.
- **Outside the shared service.** A WKWebView runs in the embedding app's
  process tree, so a watched tab is not in a service workspace and gets none
  of the sharing saving. How the service drives a tab that lives in the app
  (an app-side bridge under the public SDK, with no raw CDP) is designed in
  [view-hosting.md](view-hosting.md).

**Consequences for the build order.** ADR 0034 starts the WebKit backend once
the Chromium engine interface is stable and leaves it unestimated (phase 4,
overlapping phases 2 and 3). This recommendation makes enough of that backend
a prerequisite for the visible browser (phase 3) on macOS. Not estimated here.
The owner decides whether the visible browser on macOS may ship without
recording and profiling, which ADR 0034 lists for people.

**What would change it.** If the visible browser on macOS must offer CDP-only
features in the session the person watches, the view has to be Chromium. The
choice is then CEF at the cost measured here, or frames streamed from the
service's own Chromium, which this prototype did not measure.

## Measurements

One Mac (arm64, 16 GB RAM, macOS 27.2), 2026-11-17, three runs per engine.
Pages: `en.wikipedia.org/wiki/Web_browser`, MDN's HTML docs,
`news.ycombinator.com` and `www.youtube.com`, loaded in that order in the same
view, 4 s apart. Engines: the system WebKit and CEF 156.0.30 (Chromium
156.0.8078.96, Alloy runtime style).

### Memory

Physical footprint (what Activity Monitor shows as Memory), summed over the
host and every process serving it. Ranges are over the three runs. The
highest per-page sample is the largest of four samples taken 4 s after each
page loaded.

| State                        | WKWebView           | CEF                  |
| ---------------------------- | ------------------- | -------------------- |
| Idle on `about:blank`        | 63–67 MB, 4 procs   | 232–234 MB, 6 procs  |
| Settled after the four pages | 576–580 MB, 8 procs | 780–783 MB, 12 procs |
| Highest per-page sample      | 576–596 MB          | 837–841 MB           |

At idle, CEF's browser process alone is about 101 MB; WebKit's host process is
25 MB. WebKit puts the GPU, network and page work in system XPC services, which
macOS attributes to the app that launched the host.

### Input latency

Time from posting a native event to NSApp's queue until the page's signal
reaches the host, on the host's clock. It includes one page-to-host message, so
it is an upper bound on the input path. p50 and p95 over 30 events (p95 is the
29th of 30 sorted samples, so one outlier moves it), ranges over the three
runs. "rAF callback" is the next `requestAnimationFrame` callback, not a
presented frame.

| Path                  | WKWebView p50 / p95   | CEF p50 / p95         |
| --------------------- | --------------------- | --------------------- |
| Key to handler        | 0.6–0.9 / 2.5–2.8 ms  | 2.9–3.2 / 8.7–13.6 ms |
| Key to rAF callback   | 2.3 / 5.2–6.3 ms      | 3.3–3.9 / 9.9–13.8 ms |
| Click to handler      | 2.0–2.5 / 7.3–14.1 ms | 0.7–1.4 / 2.7–3.2 ms  |
| Click to rAF callback | 2.2–2.9 / 7.5–14.3 ms | 0.9–1.9 / 3.0–3.7 ms  |

The window was not key and may have been covered, so rAF timing need not
follow the display's refresh, and these numbers are not input-to-photon. The
page reports back over different paths (a script message handler in WebKit,
the console in CEF), so differences below about 3 ms are not attributable to
the engine. By eye, in the captures
below, typed text and the colour change on each input appear without visible
delay in both; at about 3 frames per second the captures only rule out gross
lag.

### Glue code and distribution

Line counts skip blank and comment lines and include the same stdin
measurement harness in both hosts.

|                   | WKWebView                    | CEF                                                                               |
| ----------------- | ---------------------------- | --------------------------------------------------------------------------------- |
| Glue code         | 157 lines of Swift, one file | 391 lines (332 Objective-C++, 10 helper, 49 CMake), two plists, CEF's C++ wrapper |
| Build             | `swiftc`, one step           | CMake, 226 build steps, a 130 MB pinned download                                  |
| Shipped size      | 116 KB executable            | 331 MB app, 145 MB zipped (the CEF framework is 327 MB)                           |
| Processes to sign | The app                      | The app, the framework and five helper apps                                       |
| Engine updates    | With macOS                   | A new app release for each Chromium security release                              |
| Private API       | None                         | None from Apple; click-through replaces a method on Chromium's private view class |

Distribution blockers found for CEF, none for WKWebView:

- **Signing and notarization.** Not tried here. The framework and each helper
  need signing, and Chromium's helpers need hardened-runtime exceptions for
  JIT.
- **Keychain.** Without `--use-mock-keychain`, every network load waited on a
  Keychain permission prompt for Chromium's cookie encryption key. A shipped
  app needs a stable signature so the Keychain grant survives updates.
- **Sandbox.** The prototype runs CEF without its sandbox. Shipping with it
  means building against `cef_sandbox` and the helper launch rules.
- **Version lag.** The newest stable macOS arm64 build in
  `cef-builds.spotifycdn.com/index.json` on 2026-11-17 was CEF 156.0.30
  (Chromium 156); the service
  pins `chrome-headless-shell` 157. A CEF view would be a second Chromium,
  usually a release behind the one the agents use.

### Captures

Window-only captures from a separate run on the final prototype code, in real
time at about 3 frames per second: page loads, a resize, then 30 key presses
and 30 clicks on the latency page. All 60 inputs were acknowledged in both.

- [`wkwebview.mp4`](../prototypes/embedded-view/results/wkwebview.mp4)
- [`cef.mp4`](../prototypes/embedded-view/results/cef.mp4)

### Caveats

- The input is synthetic, posted into the app's own event queue with the
  window not key, so the window server's share of real input latency is not
  included.
- WebKit's `performance.now()` has 1 ms resolution, so the in-page
  handler-to-frame numbers in the JSON results are coarse for WKWebView. The
  host-clock numbers above are not affected.
- The settled state includes processes kept from earlier pages: WebKit's
  process cache and Chromium's renderers for the back/forward cache.
- YouTube served CEF a cookie-consent page and WKWebView its home feed, so the
  last page differs. The consent page is lighter, which favours CEF.
- WebKit's services are matched by their responsible process and start time.
  A second WebKit app launched from the same terminal during a run would be
  counted too; none was. The process counts were identical in every run.
- The three measured runs used the prototype before the review fixes in this
  PR (input validation, close handling, capture timing). One run per engine
  after the fixes stayed within the recorded ranges.
- Resident memory (RSS) is in the JSON but not compared: it counts the shared
  framework pages once per process.

## Where the tab lives

Both views run their own engine inside the embedding app's process tree.
Neither shows a tab that lives in the service's `chrome-headless-shell`, and
macOS has no public API for showing one process's view inside another
process's window. So an embedded view of an agent's tab takes one of two
shapes:

1. **The view's engine is the session's engine.** The app hosts the tab and the
   service drives it through the app. With WKWebView this is the WebKit
   backend, driven through WKWebView's API rather than CDP.
2. **The service renders and the view displays.** The service streams frames
   from its own browser and forwards input; the view is a plain native layer.
   It needs no second engine and no debugging port, but it was not measured
   here.

The recommendation above is shape 1 on macOS.

## SDK calls an embedding app needs

| SDK call              | WKWebView                                                          | CEF                                                                                       |
| --------------------- | ------------------------------------------------------------------ | ----------------------------------------------------------------------------------------- |
| Create view in parent | `WKWebView(frame:configuration:)`, then `addSubview`               | `CefWindowInfo::SetAsChild(parentView, rect)`, `CreateBrowser`; ready on `OnAfterCreated` |
| Resize                | Auto Layout or the view's frame                                    | Autoresizing on the view from `GetWindowHandle()`                                         |
| Focus                 | `window.makeFirstResponder(webView)`                               | `CefBrowserHost::SetFocus(true)`                                                          |
| Input                 | AppKit delivers it; override `acceptsFirstMouse` for click-through | AppKit delivers it; click-through needed the method replacement above                     |
| Synthetic input       | No public API; JavaScript events only                              | `SendKeyEvent`, `SendMouseClickEvent`                                                     |
| Devtools              | `isInspectable = true`, then Safari's Web Inspector; not in-app    | `ShowDevTools`, in its own window or a child view                                         |
| Close                 | `removeFromSuperview`                                              | `CloseBrowser`, then wait for `OnBeforeClose`                                             |

As SDK calls: create a view in a parent handle with bounds (returns a view
id), set bounds, focus, open devtools and close. Navigation and state stay on
the existing tab calls. Whether these live on an engine `Capability` or in a
separate native-view crate stays open for the owner.

## Linux and Windows

Not built or measured here.

- **Linux.** ADR 0034 plans no WebKit backend on Linux. CEF embeds a child view
  under X11 by parent window id. I found no CEF child-window embedding for
  Wayland, only off-screen rendering into the app's own surface; this is
  unverified. Frames streamed from the service's headless Chromium work on
  both and keep the agent's engine, which makes them the stronger Linux
  candidate for ADR 0034's open question.
- **Windows.** WebView2 as a child window, with the Evergreen runtime shared
  with Edge so it adds little to the app, as the ADR already plans; or CEF
  with `SetAsChild` on a window handle, at a size cost like the one measured
  on macOS.
