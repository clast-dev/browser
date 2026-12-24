"""Drives one version of the Linux window in headless Sway (#538).

    drive.py VERSION FRAME

FRAME is `desktop` (Sway draws no frame and tiles the window) or `app` (the
window floats and draws its own, as on GNOME). A VNC server gives the
compositor one lasting pointer and keyboard. Captures and a log of every
check go to $RUNNER_TEMP/out/VERSION-FRAME.
"""

import os
import re
import shutil
import signal
import subprocess
import sys
import time
from pathlib import Path

from PIL import Image
from vncdotool import api

version, frame = sys.argv[1:]
temp = Path(os.environ["RUNNER_TEMP"])
bin_dir = temp / "bin" / version
out = temp / "out" / f"{version}-{frame}"
state = temp / f"state-{version}-{frame}"
runtime = temp / f"run-{version}-{frame}"
for directory in (out, state, runtime):
    shutil.rmtree(directory, ignore_errors=True)
    directory.mkdir(parents=True, mode=0o700)
PORT = 8731
URL = f"http://127.0.0.1:{PORT}/linux-watch.html"
env = os.environ | {
    "XDG_RUNTIME_DIR": str(runtime),
    "CLAST_BROWSER_STATE_DIR": str(state),
    "WLR_BACKENDS": "headless",
    "WLR_LIBINPUT_NO_DEVICES": "1",
    "WLR_RENDERER": "pixman",
}
env.pop("DISPLAY", None)
failures = []
processes = []


def check(what, ok, seen=""):
    print(f"{'ok' if ok else 'FAILED'}: {what}{'' if ok else f' — {seen}'}", flush=True)
    if not ok:
        failures.append(what)
    return ok


def start(*command, **options):
    log = open(out / f"{Path(command[0]).name}.log", "ab")
    process = subprocess.Popen(command, env=env, stdout=log, stderr=log, **options)
    processes.append(process)
    return process


def run(*command):
    done = subprocess.run(command, env=env, capture_output=True, text=True, timeout=60)
    return done.returncode, (done.stdout + done.stderr).strip()


def browser(*args):
    code, answer = run(str(bin_dir / "clast-browser"), *args)
    if code:
        raise RuntimeError(f"clast-browser {args} exited {code}: {answer}")
    return answer


def wait(what, see, seconds=20):
    until = time.time() + seconds
    while time.time() < until:
        if seen := see():
            return seen
        time.sleep(0.2)
    capture("timed-out")
    raise RuntimeError(f"timed out: {what}")


def capture(name):
    path = out / f"{name}.png"
    run("grim", str(path))
    return path


def swaymsg(*args):
    return run("swaymsg", *args)


def marker():
    """The fixture's 48 by 48 px marker, 20 from the page's top and 24 from
    its right: the scale, and the page's right and top on the screen."""
    picture = Image.open(capture("now")).convert("RGB")
    points = [
        (x, y)
        for y in range(40, picture.height, 2)
        for x in range(picture.width // 3, picture.width, 2)
        if (lambda c: (c[0] > 200 and c[1] < 90 and c[2] < 90) or (c[2] > 200 and c[0] < 60 and c[1] < 130))(
            picture.getpixel((x, y))
        )
    ]
    if len(points) < 20:
        return None
    left, right = min(x for x, _ in points), max(x for x, _ in points)
    top = min(y for _, y in points)
    scale = (right - left + 2) / 48
    return scale, right + 1 + 24 * scale, top - 20 * scale


try:
    start("python3", "-m", "http.server", str(PORT), "--bind", "127.0.0.1", "--directory", str(temp / "fixtures"))
    config = runtime / "sway.conf"
    place = "border none" if frame == "desktop" else "floating enable, border csd, resize set 1000 690, move absolute position 0 0"
    config.write_text(
        "output HEADLESS-1 resolution 1000x690\nseat * hide_cursor 0\ndefault_border none\n"
        f'for_window [app_id="clast-browser"] {place}\n'
    )
    start("sway", "-c", str(config))
    wait("sway starts", lambda: list(runtime.glob("wayland-*")) and list(runtime.glob("sway-ipc.*")))
    env["WAYLAND_DISPLAY"] = next(p.name for p in runtime.glob("wayland-*") if not p.name.endswith(".lock"))
    env["SWAYSOCK"] = str(next(runtime.glob("sway-ipc.*")))
    start("wayvnc", "--output=HEADLESS-1", "127.0.0.1", "5900")
    time.sleep(2)
    hands = api.connect("127.0.0.1::5900", password=None, timeout=20)

    def key(*names):
        for name in names:
            hands.keyPress(name)
            time.sleep(0.08)

    def text(words):
        key(*("space" if letter == " " else letter for letter in words))

    def click(x, y):
        hands.mouseMove(int(x), int(y))
        time.sleep(0.15)
        hands.mousePress(1)
        time.sleep(0.4)

    def click_bar(x, y):
        """Clicks in the window's bar. Its color shows where the content
        starts: inside a frame the app draws, wherever Sway put that."""
        picture = Image.open(capture("now")).convert("RGB")
        left, top = next(
            (a, b)
            for b in range(picture.height)
            for a in range(picture.width)
            if picture.getpixel((a, b)) == (0x26, 0x33, 0x46)
        )
        click(left + x, top + y)

    env["CLAST_BROWSER_TOKEN"] = re.sub(r".*=", "", browser("workspace"))
    tab = browser("open", URL).split()[0]
    page = browser("snapshot", tab)
    width = int(re.search(r"Viewport (\d+)", page)[1])

    def field(seen):
        return re.search(r"textbox[^\n]*?\b(e\d+)\b", seen)[1]

    def click_page(x, y):
        scale, right, top = marker()
        click(right - (width - x) * scale, top + y * scale)

    def visited():
        history = state / "history.jsonl"
        return history.exists() and "linux-watch.html" in history.read_text()

    shell = start(str(bin_dir / "clast-browser-shell"))
    wait("the window opens", lambda: "clast-browser" in swaymsg("-t", "get_tree")[1])
    time.sleep(3)
    capture("1-sessions")
    key("tab", "enter")
    check("Tab and Enter choose the session", wait("the page shows", marker))
    capture("2-agent-control")

    click_bar(160, 21)
    time.sleep(1)
    code, refused = run(str(bin_dir / "clast-browser"), "type", tab, field(page), "x")
    check("the agent is refused while the person drives", code and "UnderHumanControl" in refused, refused)
    key("f5")
    wait("the reload is in the history", visited)
    time.sleep(3)
    wait("the page is back", marker)

    click_page(220, 78)
    text("copy me")
    key("ctrl-a", "ctrl-c", "end", "ctrl-v")
    time.sleep(1)
    capture("3-typed")
    key("tab", "enter")
    time.sleep(1)
    capture("4-saved")

    if frame == "app" and version != "base":
        # On the frame's band over the page: it resizes, the page hears nothing.
        click_bar(2, 400)
    key("ctrl-l", "end")
    time.sleep(0.5)
    capture("5-address-end")
    key("esc")

    if frame == "app":
        swaymsg('[app_id="clast-browser"]', "resize set 720 520, move absolute position 0 0")
        time.sleep(1.5)
        capture("6-smaller")
        click_page(220, 78)
        key("end", "x")
        time.sleep(0.5)
    click_bar(150, 21)
    time.sleep(1)
    page = browser("snapshot", tab)
    (out / "page.txt").write_text(page)
    check("Tab, Enter, copy and paste reached the page", "Saved: copy mecopy me" in page, page)
    if frame == "app":
        check("a click lands right after a resize", "copy mecopy mex" in page, page)
    browser("type", tab, field(page), "agent again")
    check("the agent edits after the hand back", "agent again" in browser("snapshot", tab))

    click_bar(50, 21)
    time.sleep(1.5)
    capture("7-back-in-sessions")

    if version == "history":
        key("ctrl-h")
        time.sleep(1.5)
        capture("8-history")
        text("fixture")
        time.sleep(1)
        capture("9-history-search")
        text("zzz")
        time.sleep(1)
        capture("10-history-nothing-found")
        key("ctrl-a", "bsp")
        time.sleep(1)
        check("the visit is still kept", visited())
        if frame == "app":
            swaymsg('[app_id="clast-browser"]', "resize set 420 260, move absolute position 0 0")
            time.sleep(1.5)
            text("watch")
            time.sleep(1)
            capture("10b-history-smallest")
            key("ctrl-a", "bsp")
            swaymsg('[app_id="clast-browser"]', "resize set 720 520, move absolute position 0 0")
            time.sleep(1.5)
        key("tab", "enter")
        time.sleep(1.5)
        check("the keys clear the last hour", not visited())
        capture("11-history-cleared")
        key("ctrl-h")
        time.sleep(1.5)
        capture("12-back-from-history")

    # The failure path: the service stops under the watched tab.
    key("enter")
    wait("the tab is watched again", marker)
    run("pkill", "-x", "clast-browser")
    time.sleep(4)
    capture("13-service-stopped")
    check("the window outlives the service", shell.poll() is None, shell.poll())
    click_bar(50, 21)
    time.sleep(3)
    capture("14-sessions-without-service")
    if version == "history":
        key("ctrl-h")
        time.sleep(3)
        capture("15-history-without-service")
        key("ctrl-h")
        time.sleep(1)
    check("the window still runs", shell.poll() is None, shell.poll())
except Exception as error:  # noqa: BLE001 - the run reports and cleans up
    check("the run", False, error)
finally:
    (out / "now.png").unlink(missing_ok=True)
    for process in reversed(processes):
        process.send_signal(signal.SIGTERM)
    run("pkill", "-x", "clast-browser")
    for name in ("service.log",):
        if (state / name).exists():
            shutil.copy(state / name, out / name)
    (out / "result.txt").write_text("\n".join(failures) or "every check passed")
    # vncdotool keeps a reactor thread alive.
    sys.stdout.flush()
    os._exit(bool(failures))
