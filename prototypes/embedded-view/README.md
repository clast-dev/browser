# Embedded view prototype (throwaway)

Prototype for the [embedded view decision](../../docs/embedded-view-prototype.md). It is not
product code and does not use the service. Results and the recommendation are
in [../../docs/embedded-view-prototype.md](../../docs/embedded-view-prototype.md).

Both hosts open a plain AppKit window with a native sidebar (one button per
page) and one browser view as a child view filling the rest:

- `wkwebview/main.swift`: WKWebView.
- `cef/`: Chromium through CEF 156 (Alloy runtime style), adapted from CEF's
  `tests/cefsimple`.

## Build

```sh
swiftc -O wkwebview/main.swift -o build/EmbeddedWK
cmake -G Ninja -DCEF_ROOT="$(./fetch-cef.sh)" -B build/cef cef
ninja -C build/cef
```

`fetch-cef.sh` downloads the pinned CEF minimal distribution (about 130 MB)
into `~/Library/Caches/clast-embedded-proto` and checks its SHA-1.

## Run

To try it by hand, start a host with a comma-separated page list and use the
sidebar, mouse and keyboard:

```sh
build/EmbeddedWK "file://$PWD/pages/latency.html,https://en.wikipedia.org/wiki/Web_browser"
build/cef/Release/EmbeddedCEF.app/Contents/MacOS/EmbeddedCEF "<same list>"
```

To measure, `measure.py <name> <host executable> [--no-capture]` drives a host
over stdin and writes `results/<name>.json` and, unless `--no-capture`,
`results/<name>.mp4` from window-only screenshots:

```sh
python3 -I measure.py wkwebview-1 build/EmbeddedWK
python3 -I measure.py cef-1 build/cef/Release/EmbeddedCEF.app/Contents/MacOS/EmbeddedCEF
```

Leave the host window alone during a run; a sidebar click would change the
page under measurement. Capturing needs `ffmpeg` and Screen Recording permission for the terminal.
The host never activates itself, so a run does not take focus from other
apps.

## Line protocol

The host prints `READY pid=<pid> window=<window number>` once its view exists,
then reads one command per line on stdin:

| Command          | Reply                                             |
| ---------------- | ------------------------------------------------- |
| `load <url>`     | `LOADED <ms> <url>` or `FAILED <reason>`          |
| `resize <w> <h>` | `RESIZED`                                         |
| `latency <n>`    | `LATENCY <json>` after n key presses and n clicks |
| `quit`           | The host closes the view and exits                |

For `latency`, the host posts native key and mouse events through NSApp's
event queue and records when it posted each. `pages/latency.html` signals the
host when its handler runs and when the next frame starts (WKWebView through a
script message handler, CEF through the console), and the host records when
each signal arrives, on its own clock.
