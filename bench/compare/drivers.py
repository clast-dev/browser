"""Deterministic adapters. Each session only drives its own controller."""

import base64
import json
import os
import queue
import re
import subprocess
import threading
import time
from pathlib import Path


HERE = Path(__file__).resolve().parent


def ref(snapshot, name):
    for line in snapshot.splitlines():
        if f'"{name}"' in line:
            match = re.search(r"\bref=([\w.~]+)(?=[, \]])", line)
            if match:
                return match[1]
    raise ValueError(f"no snapshot ref for {name!r}")


class ToolError(RuntimeError):
    pass


class Pipe:
    def __init__(self, command, folder, env, timeout):
        self.timeout = timeout
        self.replies = queue.Queue()
        self.counter = 0
        with (folder / "controller.log").open("w") as log:
            self.proc = subprocess.Popen(command, cwd=folder, env=env, stdin=subprocess.PIPE,
                                         stdout=subprocess.PIPE, stderr=log, text=True)
        threading.Thread(target=self.read, daemon=True).start()

    def read(self):
        try:
            for line in self.proc.stdout:
                self.replies.put(json.loads(line))
        except ValueError as error:
            self.replies.put({"parse_error": str(error)})
        finally:
            self.replies.put(None)

    def send(self, payload):
        self.proc.stdin.write(json.dumps(payload) + "\n")
        self.proc.stdin.flush()

    def call(self, method, params):
        self.counter += 1
        self.send({"jsonrpc": "2.0", "id": self.counter, "method": method, "params": params})
        deadline = time.monotonic() + self.timeout
        while True:
            try:
                reply = self.replies.get(timeout=max(0, deadline - time.monotonic()))
            except queue.Empty:
                raise TimeoutError(f"{method} timed out") from None
            if reply is None:
                raise ToolError(f"controller exited calling {method}")
            if "parse_error" in reply:
                raise ToolError(f"invalid controller response: {reply['parse_error']}")
            if reply.get("id") == self.counter:
                if "error" in reply:
                    raise ToolError(str(reply["error"]))
                return reply["result"]

    def start_mcp(self):
        self.call("initialize", {"protocolVersion": "2025-06-18", "capabilities": {},
                                 "clientInfo": {"name": "headless-bench", "version": "1"}})
        self.send({"jsonrpc": "2.0", "method": "notifications/initialized"})

    def tool(self, name, **args):
        result = self.call("tools/call", {"name": name, "arguments": args})
        content = result["content"]
        if result.get("isError"):
            raise ToolError(f"{name}: {content}")
        return content


def content_text(content):
    return "\n".join(part["text"] for part in content if part["type"] == "text")


class Clast:
    def __init__(self, pipe):
        self.pipe = pipe

    def text(self, tool, **args):
        return content_text(self.pipe.tool(tool, **args))

    def open(self, url):
        reply = self.text("open", url=url)
        match = re.search(r"opened tab (\S+)", reply)
        if not match:
            raise ToolError(f"missing tab in open response: {reply}")
        return match[1]

    def close(self, tab):
        self.text("close", tab=tab)

    def snapshot(self, tab):
        return self.text("snapshot", tab=tab)

    def fill(self, tab, snapshot, name, value):
        self.text("fill", tab=tab, ref=ref(snapshot, name), text=value)

    def click(self, tab, snapshot, name):
        self.text("click", tab=tab, ref=ref(snapshot, name))

    def screenshot(self, tab, path):
        image = next((part for part in self.pipe.tool("screenshot", tab=tab) if part["type"] == "image"), None)
        if image is None:
            raise ToolError("screenshot response has no image")
        path.write_bytes(base64.b64decode(image["data"], validate=True))


class PlaywrightMcp:
    def __init__(self, pipe):
        self.pipe = pipe
        self.tabs = []

    def text(self, name, **args):
        return content_text(self.pipe.tool("browser_" + name, **args))

    def open(self, url):
        if self.tabs:
            self.text("tabs", action="new", url=url)
        else:
            self.text("navigate", url=url)
        tab = len(self.tabs)
        self.tabs.append(tab)
        return tab

    def close(self, tab):
        # The harness closes in reverse order, keeping indices stable.
        self.text("tabs", action="close", index=tab)
        self.tabs.pop()

    def snapshot(self, tab):
        return self.text("snapshot")

    def fill(self, tab, snapshot, name, value):
        self.text("type", target=ref(snapshot, name), element=name, text=value)

    def click(self, tab, snapshot, name):
        self.text("click", target=ref(snapshot, name), element=name)

    def screenshot(self, tab, path):
        self.pipe.tool("browser_take_screenshot", type="png", filename=path.name, scale="device")


class AgentBrowser:
    def __init__(self, command, folder, env, timeout, viewport):
        self.command = command
        self.folder = folder
        self.env = env
        self.timeout = timeout
        self.viewport = viewport
        self.next_tab = 0

    def call(self, *args):
        with (self.folder / "controller.log").open("a") as log:
            proc = subprocess.run([*self.command, *args], cwd=self.folder, env=self.env,
                                  stdout=subprocess.PIPE, stderr=log, text=True, timeout=self.timeout)
        result = json.loads(proc.stdout)
        if proc.returncode or not result.get("success"):
            raise ToolError(f"{args[0]}: {result}")
        return result["data"]

    def open(self, url):
        tab = f"qa-{self.next_tab}"
        if self.next_tab:
            self.call("tab", "new", "--label", tab, url)
        else:
            self.call("open", url)
            self.call("set", "viewport", *map(str, self.viewport[:2]))
        self.next_tab += 1
        return tab

    def close(self, tab):
        self.call("tab", "close", tab)

    def snapshot(self, tab):
        return self.call("snapshot")["snapshot"]

    def fill(self, tab, snapshot, name, value):
        self.call("fill", "@" + ref(snapshot, name), value)

    def click(self, tab, snapshot, name):
        self.call("click", "@" + ref(snapshot, name))

    def screenshot(self, tab, path):
        self.call("screenshot", str(path))


class Playwright:
    def __init__(self, pipe):
        self.pipe = pipe

    def open(self, url):
        return self.pipe.call("open", {"url": url})

    def close(self, tab):
        self.pipe.call("close", {"tab": tab})

    def snapshot(self, tab):
        return self.pipe.call("snapshot", {"tab": tab})

    def fill(self, tab, snapshot, name, value):
        self.pipe.call("fill", {"tab": tab, "name": name, "value": value})

    def click(self, tab, snapshot, name):
        self.pipe.call("click", {"tab": tab, "name": name})

    def screenshot(self, tab, path):
        self.pipe.call("screenshot", {"tab": tab, "path": str(path)})


def start_clast(config, state, env):
    # Keep the socket short enough for sockaddr_un, and keep it out of the user's runtime.
    width, height, dpr = config["viewport"]
    command = [str(Path(config["bin_dir"]) / "clast-browser"), "serve", "--socket", str(state / "b.sock"),
               "--state-dir", str(state), "--chrome", config["chrome"],
               "--window-size", f"{width}x{height}@{dpr}"]
    if "outer_window" in config["contender"]:
        outer_width, outer_height = config["contender"]["outer_window"]
        env.update(MOZ_HEADLESS_WIDTH=str(outer_width), MOZ_HEADLESS_HEIGHT=str(outer_height))
    with (Path(config["folder"]) / "service.log").open("w") as log:
        proc = subprocess.Popen(command, env=env, stdout=log, stderr=log)
    deadline = time.monotonic() + config["timeout"]
    while not ((state / "b.sock").exists() and (state / "owner-token").exists()):
        if proc.poll() is not None:
            raise ToolError("clast-browserd exited, see service.log")
        if time.monotonic() >= deadline:
            raise TimeoutError("clast-browserd readiness timed out")
        time.sleep(0.03)
    return {"CLAST_BROWSER_STATE_DIR": str(state), "CLAST_BROWSER_SOCKET": str(state / "b.sock"),
            "CLAST_BROWSER_AUTOSTART": "off"}


def driver(config, folder, env):
    tool = config["contender"]["tool"]
    timeout = config["timeout"]
    bins = Path(config["bin_dir"])
    tools = Path(config["tools"])
    viewport = config["viewport"]
    chrome = config["chrome"]
    if tool == "agent-browser":
        command = [str(tools / "node_modules/.bin/agent-browser"), "--json",
                   "--session", folder.name, "--executable-path", chrome]
        return AgentBrowser(command, folder, env, timeout, viewport)
    if tool == "playwright":
        return Playwright(Pipe(["node", str(HERE / "playwright.cjs"), str(tools), chrome,
                                *map(str, viewport)], folder, env, timeout))
    if tool == "clast":
        # Clast resumes by harness ID. Give each isolated benchmark client its own ID.
        session_env = dict(env, T3CODE_THREAD_ID=f"headless-bench-{folder.name}")
        pipe = Pipe([str(bins / "clast-browser"), "mcp", "--engine", config["contender"]["engine"]],
                    folder, session_env, timeout)
        adapter = Clast(pipe)
    else:
        command = [str(tools / "node_modules/.bin/playwright-mcp"), "--headless", "--isolated",
                   "--browser", "chrome", "--executable-path", chrome, "--viewport-size",
                   f"{viewport[0]}x{viewport[1]}", "--image-responses", "omit", "--ignore-roots",
                   "--timeout-navigation", str(timeout * 1000)]
        pipe = Pipe(command, folder, env, timeout)
        adapter = PlaywrightMcp(pipe)
    pipe.start_mcp()
    return adapter


def clast_cache():
    return Path(os.environ.get("CLAST_BROWSER_CACHE", Path(os.environ.get(
        "XDG_CACHE_HOME", Path.home() / ".cache")) / "clast-browser")).resolve()


def isolated_env(state, cache):
    env = {key: value for key, value in os.environ.items()
           if not key.startswith(("AGENT_BROWSER_", "CLAST_BROWSER_", "PLAYWRIGHT_", "PW_"))}
    for name in ("home", "runtime", "tmp", "config", "data", "cache", "state"):
        (state / name).mkdir(mode=0o700)
    env.update(HOME=str(state / "home"), XDG_RUNTIME_DIR=str(state / "runtime"), TMPDIR=str(state / "tmp"),
               XDG_CONFIG_HOME=str(state / "config"), XDG_DATA_HOME=str(state / "data"),
               XDG_CACHE_HOME=str(state / "cache"), XDG_STATE_HOME=str(state / "state"),
               AGENT_BROWSER_SOCKET_DIR=str(state / "runtime"),
               CLAST_BROWSER_CACHE=str(cache))
    return env
