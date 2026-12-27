"""Linux-only synthetic terminal benchmark for a locally built harw binary.

No existing Harw home, credentials, actual model or external endpoint.
Only aggregate durations leave the fixture. The child sees an empty environment
apart from the explicit allowlist below. Never point this at a live launcher.
"""
import argparse
import contextlib
import errno
import fcntl
import json
import math
import os
from pathlib import Path
import pty
import re
import select
import struct
import subprocess
import tempfile
import termios
import threading
from http.server import BaseHTTPRequestHandler, HTTPServer
from time import monotonic_ns, sleep


class Fixture(BaseHTTPRequestHandler):
    def log_message(self, *_):
        pass

    def do_POST(self):
        self.connection.settimeout(4)
        size = int(self.headers.get("Content-Length", "0"))
        if (self.path != "/v1/chat/completions" or not 0 < size < 4_000_000
                or self.headers.get("Authorization") or self.headers.get("api-key")):
            self.send_error(400)
            return
        self.rfile.read(size)
        self.server.arrivals.append(monotonic_ns())
        i = len(self.server.arrivals)
        if i > 2:
            self.send_error(400)
            return
        value = "ALPHAFIXTURE" if i == 1 else "ZOMBLYQWPK"
        event = {"choices": [{"index": 0, "delta": {"content": value}, "finish_reason": None}]}
        end = {"choices": [{"index": 0, "delta": {}, "finish_reason": "stop"}]}
        body = f"data: {json.dumps(event)}\n\ndata: {json.dumps(end)}\n\ndata: [DONE]\n\n".encode()
        self.send_response(200)
        self.send_header("Content-Type", "text/event-stream")
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)


def profile(root, port):
    home = root / "home"
    base = home / "profiles" / "default"
    agent = base / "agents" / "fixture-uia"
    agent.mkdir(parents=True)
    (agent / "definition.toml").write_text(
        'schema = "harwness.agent/v1"\nid = "harwness.agent.fixture-uia@1"\n'
        'version = "1.0.0"\nrole = "user-interface"\nspecialization = "terminal-ui"\n')
    (base / "config.toml").write_text(
        'active_uia_definition = "harwness.agent.fixture-uia@1"\n'
        'default_provider = "fixturelocal"\ndefault_model = "fixturemodel"\n'
        '[session]\ntitle_generation = false\n')
    (base / "providers").mkdir()
    (base / "providers" / "fixturelocal.toml").write_text(
        'name = "fixturelocal"\napi = "openai-chat"\nauth_header = "none"\n'
        f'base_url = "http://127.0.0.1:{port}/v1"\nstream = true\nmodels = ["fixturemodel"]\n')
    (base / "models").mkdir()
    (base / "models" / "fixturemodel.toml").write_text(
        'id = "fixturemodel"\nprovider = "fixturelocal"\nstream = true\n')
    project = root / "project"
    project.mkdir()
    (project / "Cargo.toml").write_text("[workspace]\n")
    return home, project


def visible(master, marker, stage, startup=None):
    # Inspect only this synthetic PTY. Never save terminal output or model inputs.
    deadline = monotonic_ns() + 45_000_000_000
    data = bytearray()
    while len(data) < 2_000_000:
        remaining = (deadline - monotonic_ns()) / 1e9
        if remaining <= 0 or not select.select([master], [], [], remaining)[0]:
            break
        try:
            part = os.read(master, 16384)
        except OSError as err:
            if err.errno != errno.EIO:
                raise
            break
        if not part:
            break
        data.extend(part)
        if startup is not None and not startup and b"\x1b[?1049h" in data:
            startup.append(monotonic_ns())
        if marker in data or marker in re.sub(rb"\x1b\[[0-?]*[ -/]*[@-~]", b"", data):
            return monotonic_ns()
    raise RuntimeError(f"no {stage} marker within fixture limits")


def trial(binary, server, tmp, home, cwd):
    with contextlib.ExitStack() as cleanup:
        env = dict(HOME=tmp, USER="SyntheticUser", TERM="xterm-256color",
                   LANG="C.UTF-8", PATH="/usr/bin:/bin", HARW_NO_UPDATE_CHECK="1")
        master, slave = pty.openpty()
        cleanup.callback(os.close, master)
        cleanup.callback(os.close, slave)
        fcntl.ioctl(slave, termios.TIOCSWINSZ, struct.pack("HHHH", 36, 140, 0, 0))
        server.arrivals = []
        start = monotonic_ns()
        child = subprocess.Popen([binary, "--home", home, "chat"], cwd=cwd,
                                 env=env, stdin=slave, stdout=slave, stderr=subprocess.DEVNULL,
                                 start_new_session=True)
        try:
            startup = []
            first = visible(master, b"SyntheticUser", "greeting", startup)
            if not startup:
                raise RuntimeError("no alternate screen before greeting")
            spans = {"spawn_to_alternate_screen": startup[0] - start,
                     "alternate_screen_to_greeting": first - startup[0],
                     "spawn_to_greeting": first - start}
            for i, marker in enumerate((b"ALPHAFIXTURE", b"ZOMBLYQWPK"), 1):
                if i == 2:
                    # Do not measure the key handling of a still-busy first turn.
                    sleep(0.5)
                prompt = b"qyxkw" if i == 1 else b"vnzpj"
                os.write(master, prompt)
                echoed = visible(master, prompt, "composer")
                if i == 1:
                    spans["spawn_to_composer_echo"] = echoed - start
                sent = monotonic_ns()
                os.write(master, b"\r")
                try:
                    shown = visible(master, marker, f"answer {i}")
                except RuntimeError as err:
                    raise RuntimeError(f"stub arrivals={len(server.arrivals)}") from err
                if len(server.arrivals) != i:
                    raise RuntimeError("unexpected number of provider calls")
                arrived = server.arrivals[-1]
                spans[f"enter_to_stub_{i}"] = arrived - sent
                spans[f"stub_to_marker_{i}"] = shown - arrived
                spans[f"enter_to_marker_{i}"] = shown - sent
            # An SSE marker can be visible while the turn is still busy.
            # Wait outside the samples. Double Ctrl+D avoids command completion.
            sleep(0.5)
            os.write(master, b"\x04\x04")
            visible(master, b"\x1b[?1049l", "leave alternate screen")
            if child.wait(timeout=5) != 0 or len(server.arrivals) != 2:
                raise RuntimeError("unclean exit or duplicate request")
            return spans
        finally:
            if child.poll() is None:
                child.kill()
                child.wait()


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binary", type=Path)
    parser.add_argument("-n", type=int, default=20, choices=range(1, 101))
    parser.add_argument("--paired", action="store_true",
                        help="also open a new chat with the same synthetic profile")
    args = parser.parse_args()
    binary = args.binary.resolve(strict=True)
    with HTTPServer(("127.0.0.1", 0), Fixture) as server:
        worker = threading.Thread(target=server.serve_forever, daemon=True)
        worker.start()
        try:
            fresh, reused = [], []
            for _ in range(args.n):
                with tempfile.TemporaryDirectory() as tmp:
                    home, cwd = profile(Path(tmp), server.server_port)
                    fresh.append(trial(binary, server, tmp, home, cwd))
                    if args.paired:
                        reused.append(trial(binary, server, tmp, home, cwd))
        finally:
            server.shutdown()
            worker.join()
    report("fresh", fresh)
    if reused:
        report("reused", reused)


def report(kind, samples):
    print(kind, "trials", len(samples))
    for stage in samples[0]:
        values = sorted(sample[stage] / 1e6 for sample in samples)
        print(stage, *(f"p{p}_ms={values[math.ceil(len(samples) * p / 100) - 1]:.3f}" for p in (50, 95)))


if __name__ == "__main__":
    main()
