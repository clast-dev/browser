"""Input methods and dead keys in the History search field: Wayland, Fcitx."""
import json, os, re, shutil, signal, subprocess as sp, sys, time
from pathlib import Path
out = Path("/out"); home = Path.home()
run_dir, state = home / "run", home / "state"
for d in (run_dir, state): d.mkdir(mode=0o700)
env = os.environ
env |= {"XDG_RUNTIME_DIR": str(run_dir), "CLAST_BROWSER_STATE_DIR": str(state), "WLR_BACKENDS": "headless",
        "WLR_LIBINPUT_NO_DEVICES": "1", "WLR_RENDERER": "pixman", "VK_DRIVER_FILES": "/usr/share/vulkan/icd.d/lvp_icd.json"}
fails = []
def check(what, got, want):
    ok = got == want
    print(f"{'ok  ' if ok else 'FAIL'} {what}: {got!r}" + ("" if ok else f" wanted {want!r}"), flush=True)
    if not ok: fails.append(what)
now = int(time.time() * 1000)
titles = ["你好世界", "日本語の本", "café crème", "Plain page"]
(state / "history.jsonl").write_text("".join(json.dumps({"id": f"h{i}", "url": f"http://site{i}.test/", "title": t, "at": now - 60000 * i, "agent": None}) + "\n" for i, t in enumerate(titles)))
prof = home / ".config/fcitx5"; prof.mkdir(parents=True)
(prof / "profile").write_text("[Groups/0]\nName=Default\nDefault Layout=us\nDefaultIM=pinyin\n[Groups/0/Items/0]\nName=keyboard-us\nLayout=\n[Groups/0/Items/1]\nName=pinyin\nLayout=\n[Groups/0/Items/2]\nName=mozc\nLayout=\n[GroupOrder]\n0=Default\n")
conf = run_dir / "sway.conf"
conf.write_text('xwayland disable\noutput HEADLESS-1 resolution 1000x690\nseat seat0 fallback true\ndefault_border none\ndefault_floating_border none\n')
log = lambda n: open(out / f"{n}.log", "ab")
sway = sp.Popen(["dbus-run-session", "--", "sway", "-c", str(conf)], stdout=log("sway"), stderr=sp.STDOUT)
def wait(what, f, s=20):
    end = time.time() + s
    while time.time() < end:
        if r := f(): return r
        time.sleep(.1)
    shot("timeout"); raise SystemExit(f"timed out: {what}")
n = 0
def shot(name):
    global n; n += 1; sp.run(["grim", str(out / f"{n:02}-{name}.png")])
wait("sway", lambda: list(run_dir.glob("wayland-?")) and list(run_dir.glob("sway-ipc.*")))
env["WAYLAND_DISPLAY"] = next(p.name for p in run_dir.glob("wayland-?")); env["SWAYSOCK"] = str(next(run_dir.glob("sway-ipc.*")))
def msg(*a): return sp.run(["swaymsg", *a], capture_output=True, text=True).stdout
hands = sp.Popen(["virtual-pointer"], stdin=sp.PIPE, stdout=sp.PIPE, text=True); assert hands.stdout.readline().strip() == "ready"
def tell(l): hands.stdin.write(l + "\n"); hands.stdin.flush(); assert hands.stdout.readline().strip() == "ok", l
K = dict(zip("qwertyuiop", range(16, 26))) | dict(zip("asdfghjkl", range(30, 39))) | dict(zip("zxcvbnm", range(44, 51))) | {"esc": 1, "bsp": 14, "tab": 15, "enter": 28, "space": 57, "dead": 13, "2": 3, "left": 105, "end": 107}
def key(*names, ctrl=0, shift=0):
    for k in names: tell(f"key {K[k]} {shift} {ctrl}"); time.sleep(.06)
def typed(w): key(*w)
def click(x, y): tell(f"move {x} {y} 1000 690"); time.sleep(.1); tell("down"); tell("up"); time.sleep(.3)
def text():
    sp.run(["wl-copy", "--clear"]); time.sleep(.1); key("a", ctrl=1); key("c", ctrl=1); time.sleep(.4)
    r = sp.run(["wl-paste", "-n"], stdout=sp.PIPE, stderr=sp.DEVNULL, timeout=8).stdout.decode(); key("end"); return r
def clear(): key("a", ctrl=1); key("bsp"); time.sleep(.3)
part = sys.argv[1]
if part != 'dead':
    print("== Fcitx"); msg("exec fcitx5 --disable=kimpanel,xim -r"); wait("fcitx", lambda: sp.run(["pgrep", "-x", "fcitx5"], stdout=sp.DEVNULL).returncode == 0); time.sleep(2)
r = sp.run(["/bin-under-test/clast-browser", "sessions", "list"], capture_output=True, text=True, timeout=30); check("the service starts", r.returncode, 0)
app = sp.Popen(["/bin-under-test/clast-browser-shell"], stdout=log("app"), stderr=sp.STDOUT)
wait("the window", lambda: "clast-browser" in msg("-t", "get_tree")); time.sleep(3)
key("h", ctrl=1); time.sleep(1.5); shot("history")

if part == 'dead':
    print("== plain typing"); typed("plain"); time.sleep(.6); check("plain", text(), "plain"); shot("plain"); clear()
    print("== dead keys, German layout"); tell("layout de"); time.sleep(.3)
    typed("caf"); key("dead"); time.sleep(.3); shot("dead-held"); key("e"); time.sleep(.6); shot("dead-e"); check("caf, dead acute, e", text(), "café"); clear()
    key("dead", "space"); time.sleep(.3); got = text(); check("dead acute, space", got in ("´", "'"), True); clear()
    key("dead", "x"); time.sleep(.3); check("dead acute, x", text(), "´x"); clear()
    key("dead"); time.sleep(.2); key("bsp"); time.sleep(.3); shot("dead-backspace"); print("dead acute, Backspace:", repr(text())); clear()
    key("dead"); time.sleep(.2); key("esc"); time.sleep(.3); shot("dead-escape"); print("dead acute, Escape:", repr(text())); clear()
    key("e"); time.sleep(.3); check("e after those", text(), "e"); clear()
    key("dead"); time.sleep(.2); click(600, 500); time.sleep(.3); shot("dead-click"); click(300, 21); print("dead acute, click elsewhere:", repr(text())); clear()
    
def im(name):
    f = home / "im.sh"; s = home / "im.state"; s.unlink(missing_ok=True)
    f.write_text(f"#!/bin/sh\nfor i in 1 2 3 4 5 6 7 8 9 10; do fcitx5-remote -o; fcitx5-remote -s {name}; sleep .2; n=$(fcitx5-remote -n); [ \"$n\" = {name} ] && break; done; echo \"$n\" > {s}.new; mv {s}.new {s}\n"); f.chmod(0o755); msg(f"exec {f}")
    wait("im state", s.exists); time.sleep(.3); return s.read_text().strip()
if part == 'pinyin':
    check("pinyin is on", im("pinyin"), "pinyin")
    typed("nihao"); time.sleep(.8); shot("pinyin-composing"); key("space"); time.sleep(.8); shot("pinyin-done"); check("nihao, space", text(), "你好")
    typed("shijie"); time.sleep(.6); key("space"); time.sleep(.6); shot("pinyin-two-words"); check("a second word", text(), "你好世界"); shot("pinyin-second")
    typed("ni"); time.sleep(.5); key("esc"); time.sleep(.4); check("Escape cancels", text(), "你好世界"); shot("pinyin-escape")
    typed("ni"); time.sleep(.4); key("bsp", "bsp"); time.sleep(.4); check("Backspace edits the composition", text(), "你好世界")
    key("left"); time.sleep(.1); key("left"); typed("hao"); time.sleep(.6); shot("pinyin-middle"); key("space"); time.sleep(.6); check("in the middle", text(), "你好好世界"[:0] + "你好" + "好" + "世界") 
    clear(); typed("ni"); time.sleep(.4); key("enter"); time.sleep(.5); check("Enter commits the letters", text(), "ni"); clear()
    typed("n"); time.sleep(.3); key("enter"); time.sleep(.5); check("Enter commits one letter", text(), "n"); clear()
    typed("nihao"); time.sleep(.5); click(600, 500); time.sleep(.5); shot("pinyin-click-away"); click(300, 21); print("composing, click elsewhere:", repr(text())); clear()
    typed("nihao"); time.sleep(.5); click(300, 21); time.sleep(.5); shot("pinyin-click-field"); print("composing, click in the field:", repr(text())); clear()
    typed("nihao"); time.sleep(.5); key("h", ctrl=1); time.sleep(1); shot("pinyin-ctrl-h"); 
    title = lambda: re.findall(r'"name": "(Clast Browser[^"]*)"', msg("-t", "get_tree"))
    print("composing, Ctrl+H:", title()); 
    if not any("History" in t for t in title()): key("h", ctrl=1); time.sleep(1.2)
    print("again:", title()); shot("history-again"); print("field after:", repr(text())); clear()
    typed("nihao"); time.sleep(.5); key("tab"); time.sleep(.5); shot("pinyin-tab"); print("composing, Tab:", title()); key("esc"); click(300, 21); clear()
if part == 'mozc':
    check("mozc is on", im("mozc"), "mozc")
    typed("nihongo"); time.sleep(.8); shot("mozc-kana"); key("space"); time.sleep(.8); shot("mozc-converted"); key("enter"); time.sleep(.8); check("nihongo, space, Enter", text(), "日本語"); shot("mozc-done"); clear()
    sp.run(["pkill", "-x", "fcitx5"]); time.sleep(1); click(300, 21); typed("plain"); time.sleep(.4); check("typing after Fcitx quit", text(), "plain")
check("the window still runs", app.poll(), None)
app.terminate(); sp.run(["pkill", "-f", "clast-browser"]); sway.terminate()
print("FAILED: " + ", ".join(fails) if fails else "all checks passed"); sys.exit(bool(fails))
