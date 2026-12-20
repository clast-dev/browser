"""Local workshop form and independent receipts for fixture version 1."""

import html
import http.server
import json
import struct
import threading
from pathlib import Path
from urllib.parse import parse_qs, urlsplit


PAGE = Path(__file__).with_name("qa.html").read_bytes()


class Fixture(http.server.ThreadingHTTPServer):
    def __init__(self):
        super().__init__(("127.0.0.1", 0), Handler)
        self.receipts = {}
        self.lock = threading.Lock()

    @property
    def url(self):
        return f"http://127.0.0.1:{self.server_port}"


class Handler(http.server.BaseHTTPRequestHandler):
    def log_message(self, *_):
        pass

    def reply(self, body, content_type="text/html; charset=utf-8"):
        self.send_response(200)
        self.send_header("Content-Type", content_type)
        self.send_header("Cache-Control", "no-store")
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)

    def route(self):
        url = urlsplit(self.path)
        return url.path, parse_qs(url.query).get("id", [""])[0]

    def do_GET(self):
        path, case = self.route()
        if path == "/qa.html" and case:
            self.reply(PAGE)
        elif path == "/receipt" and case:
            with self.server.lock:
                body = json.dumps(self.server.receipts.get(case, {})).encode()
            self.reply(body, "application/json")
        else:
            self.send_error(404)

    def do_POST(self):
        path, case = self.route()
        size = int(self.headers.get("Content-Length", "0"))
        if not case or path not in ("/qa.html", "/observe") or not 0 < size <= 4096:
            self.send_error(400)
            return
        data = self.rfile.read(size)
        with self.server.lock:
            record = self.server.receipts.setdefault(case, {})
            if path == "/observe":
                record.setdefault("observations", []).append(json.loads(data))
            else:
                form = {key: values[0] for key, values in parse_qs(data.decode()).items()}
                record.setdefault("submissions", []).append(form)
        if path == "/observe":
            self.reply(b"{}", "application/json")
        else:
            name = html.escape(form.get("name", ""))
            self.reply(f"<!doctype html><meta charset=utf-8><title>Seat reserved</title>"
                       f"<h1>Seat reserved</h1><p>{name}</p>".encode())


def verify(receipt, session, viewport, *, value=None, snapshot="", confirmation="", png=b""):
    observations = receipt.get("observations", [])
    if len(observations) != 1 or observations[0]["viewport"] != viewport:
        raise ValueError(f"expected one observation at viewport {viewport}: {observations!r}")
    if observations[0]["previous"] not in (None, session):
        raise ValueError("fixture storage leaked between sessions")
    if value is None:
        return
    if receipt.get("submissions") != [{"name": value, "owner": session}]:
        raise ValueError("fixture did not receive exactly one expected isolated submission")
    if confirmation not in snapshot:
        raise ValueError("confirmation missing from the browser snapshot")
    if (len(png) < 33 or not png.startswith(b"\x89PNG\r\n\x1a\n\x00\x00\x00\rIHDR")
            or struct.unpack(">II", png[16:24]) != tuple(round(v * viewport[2]) for v in viewport[:2])
            or not png.endswith(b"\x00\x00\x00\x00IEND\xaeB\x60\x82")):
        raise ValueError("screenshot is missing or does not match the viewport")
