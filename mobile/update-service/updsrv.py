#!/usr/bin/env python3
"""harw Update-Dienst (upd.harw.dev): Manifest, SSE-Ereignisstrom und APK-Download,
dazu Manifest und Archive der CLI."""
import json, os, re, stat, sys, time
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from urllib.parse import parse_qs, urlsplit

ROOT = os.environ.get("HARW_UPD_ROOT", os.path.expanduser("~/harw-updates"))
LATEST = {"stable": "latest.json", "beta": "latest-beta.json"}
CLI_LATEST = {"stable": "cli-latest.json", "beta": "cli-latest-beta.json"}
APK_DIR = os.path.join(ROOT, "apk")
CLI_DIR = os.path.join(ROOT, "cli")
JSON_CONTENT_TYPE = "application/json"
NAME_RE = re.compile(r"[A-Za-z0-9][A-Za-z0-9._-]{0,79}\.apk")
CLI_NAME_RE = re.compile(r"harw-v[0-9][A-Za-z0-9._-]{0,120}\.tar\.gz")


def open_regular(directory, name):
    parent = os.open(directory, os.O_DIRECTORY | os.O_NOFOLLOW)
    try:
        fd = os.open(name, os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK, dir_fd=parent)
    finally:
        os.close(parent)
    if not stat.S_ISREG(os.fstat(fd).st_mode):
        os.close(fd)
        raise OSError("Kein reguläres Update-Artefakt")
    return os.fdopen(fd, "rb")


def read_latest(channel, manifests=LATEST):
    try:
        with open_regular(ROOT, manifests[channel]) as f:
            data = f.read(1048577)
            if len(data) <= 1048576 and isinstance(json.loads(data), dict):
                return data
    except (OSError, ValueError, RecursionError):
        return None


class H(BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"
    server_version = "harw-upd"

    def log_message(self, fmt, *a):
        sys.stderr.write("%s %s\n" % (self.address_string(), fmt % a))

    def _send(self, code, body=b"", ctype="text/plain; charset=utf-8", extra=()):
        self.send_response(code)
        self.send_header("Content-Type", ctype)
        self.send_header("Content-Length", str(len(body)))
        self.send_header("Cache-Control", "no-store")
        for k, v in extra:
            self.send_header(k, v)
        self.end_headers()
        if self.command != "HEAD":
            self.wfile.write(body)

    do_HEAD = lambda self: self.do_GET()

    def do_GET(self):
        request = urlsplit(self.path)
        path = request.path
        if path in ("/v1/latest", "/v1/events", "/v1/cli/latest"):
            values = parse_qs(request.query, keep_blank_values=True).get("channel", ["stable"])
            if len(values) != 1 or values[0] not in LATEST:
                return self._send(400, b'{"error":"unknown channel"}', JSON_CONTENT_TYPE)
            channel = values[0]
        if path in ("/v1/latest", "/v1/cli/latest"):
            data = read_latest(channel, LATEST if path == "/v1/latest" else CLI_LATEST)
            if data is None:
                return self._send(404, b'{"error":"no release"}', JSON_CONTENT_TYPE)
            return self._send(200, data, JSON_CONTENT_TYPE)
        if path == "/v1/events":
            return self._events(channel)
        if path.startswith("/apk/"):
            return self._apk(path[5:])
        if path.startswith("/cli/"):
            return self._cli(path[5:])
        if path in ("/", "/healthz"):
            return self._send(200, b"harw update service\n")
        self._send(404, b"Nicht gefunden.\n")

    def _events(self, channel):
        self.send_response(200)
        self.send_header("Content-Type", "text/event-stream")
        self.send_header("Cache-Control", "no-cache, no-transform")
        self.send_header("X-Accel-Buffering", "no")
        self.send_header("Connection", "keep-alive")
        self.end_headers()
        last = None
        idle = 0
        try:
            while True:
                data = read_latest(channel)
                if data is not None and data != last:
                    last = data
                    one = json.dumps(json.loads(data))  # eine Zeile
                    self.wfile.write(b"event: update\ndata: " + one.encode() + b"\n\n")
                    self.wfile.flush()
                    idle = 0
                time.sleep(2)
                idle += 2
                if idle >= 20:
                    self.wfile.write(b": ping\n\n")
                    self.wfile.flush()
                    idle = 0
        except OSError:
            pass
        self.close_connection = True

    def _apk(self, name):
        if not NAME_RE.fullmatch(name):
            return self._send(404, b"Nicht gefunden.\n")
        self._file(APK_DIR, name, "application/vnd.android.package-archive")

    def _cli(self, name):
        if not CLI_NAME_RE.fullmatch(name):
            return self._send(404, b"Nicht gefunden.\n")
        self._file(CLI_DIR, name, "application/gzip")

    def _file(self, directory, name, ctype):
        try:
            f = open_regular(directory, name)
        except OSError:
            return self._send(404, b"Nicht gefunden.\n")
        with f:
            size = os.fstat(f.fileno()).st_size
            self.send_response(200)
            self.send_header("Content-Type", ctype)
            self.send_header("Content-Length", str(size))
            self.send_header("Content-Disposition", 'attachment; filename="%s"' % name)
            self.end_headers()
            if self.command == "HEAD":
                return
            while chunk := f.read(1 << 20):
                self.wfile.write(chunk)


if __name__ == "__main__":
    addr = os.environ.get("HARW_UPD_LISTEN", "127.0.0.1:7451")
    host, port = addr.rsplit(":", 1)
    ThreadingHTTPServer.daemon_threads = True
    ThreadingHTTPServer((host, int(port)), H).serve_forever()
