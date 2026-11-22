# Clast Browser shell

The macOS shell opens a standalone window with tabs, an address bar and
history controls. Its page area is empty until #669
mounts the page view. The shell needs a running `clast-browserd`. It uses the
SDK's endpoint settings and creates a Chromium workspace unless you supply a
workspace token through `CLAST_BROWSER_TOKEN`.

## Run on macOS

From `browser/`, start the service in one terminal and copy the state directory
it prints.

```sh
shell_state=$(mktemp -d /tmp/clast-shell.XXXXXX)
printf '%s\n' "$shell_state"
cargo run --locked --bin clast-browserd -- \
  --socket "$shell_state/browser.sock" --state-dir "$shell_state"
```

In a second terminal, from `browser/`, substitute the printed path.

```sh
CLAST_BROWSER_STATE_DIR=/tmp/clast-shell.XXXXXX \
  cargo run --locked --bin clast-browser-shell
```

Use **⌘T** or **+** for a new tab, **⌘L** to focus the address, and **⌘W** or the
tab's close button to close a tab. Type an HTTP or HTTPS URL and press Return.
A hostname without a scheme uses HTTPS. The window selects a neighboring tab
when you close the active tab. Quit with **⌘Q** and stop the service with
**Ctrl+C** when done.

## Real-keyboard IME check

1. Start the shell and service as above. In a third terminal, from `browser/`,
   run `python3 -m http.server 8765 --bind 127.0.0.1 --directory fixtures`.
2. Set the macOS input source to **Japanese – Romaji** in Hiragana mode.
   Refocus the shell, open a new tab, and paste
   `http://127.0.0.1:8765/counter.html?q=` into the address bar. If needed,
   press Right Arrow to place the caret at the end.
3. On the keyboard, type `nihon`. Confirm that marked `にほん` appears in
   the address field. Press Space and select `日本` from the candidates.
4. Press Return once. Confirm the marking disappears, the address field
   contains `日本`, and the tab still shows **New tab**. The fixture server
   should receive no request for this check yet.
5. Press Return again. Confirm that the server receives the URL with
   `q=%E6%97%A5%E6%9C%AC` and the tab title changes to **Counter**. The
   address bar should show the committed URL. Stop the fixture server and
   restore the previous input source.

Record which step failed and repeat from a fresh tab if a step fails.
A reproducible real-keyboard failure triggers the Tauri comparison from
#662.

`cargo test -p clast-browser-shell --locked` exercises shell actions and
event handling with the real daemon and Chromium. On macOS it also sends
marked and committed text to the GPUI input handler in a test window.
AppKit's physical keyboard and candidate window are exercised by the
manual check.

## GPUI dependencies

GPUI is not published by Zed. `gpui-pre` and `gpui-pre-platform` (`=0.3.12`)
are a crates.io snapshot of Zed commit
[`d2a4fb6`](https://github.com/zed-industries/zed/commit/d2a4fb6ded7c470be25d1541281da3882495b65b),
published by `huacnlee`, the maintainer of
[gpui-component](https://github.com/longbridge/gpui-component). The same
account publishes `gpui-component` and `gpui-kit-assets` (`=0.10.0`, from
gpui-component `f697c31`). These are the versions the #662 spike measured.

To bump them, change all four pins together. Check that each new snapshot names
a Zed or gpui-component commit that exists upstream. Review the `Cargo.lock`
diff for new or moved packages, then rerun the shell tests and the manual IME
check on macOS.

Licences: `gpui-pre*`, `gpui-component` and `gpui-kit-assets` are Apache-2.0.
The bundled icons are Lucide (ISC, `LICENSE-LUCIDE` in `gpui-kit-assets`).
A distributed build must ship these notices. No licence or advisory check
covers this dependency tree yet.
