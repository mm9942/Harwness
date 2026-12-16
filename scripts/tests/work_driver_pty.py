#!/usr/bin/env python3
"""H23 local TUI proof. Run only in the disposable, loopback-only sandbox."""
import argparse
import codecs
import errno
import fcntl
import hashlib
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import json
import os
from pathlib import Path
import re
import select
import struct
import subprocess
import sys
import tempfile
import termios
import threading
import time
import unicodedata

MODEL = "workdriver-loopback"
PROFILE = "workdriver-process-fixture"
BIN = "/harw"
clock = time.monotonic
now = lambda: int((clock() - start) * 1000)
start = clock()


def check(condition, reason):
    if not condition:
        raise RuntimeError(reason)


def json_bytes(value):
    return json.dumps(value, separators=(",", ":"), sort_keys=True).encode()


def digest(value):
    return hashlib.sha256(json_bytes(value)).hexdigest()


def advertised(request, suffix):
    for tool in request.get("tools") or []:
        name = tool.get("function", {}).get("name", "")
        if re.sub("[^a-z]", "", name.lower()).endswith(suffix):
            return name
    return None


def call(name, args, index):
    return {"role": "assistant", "tool_calls": [
        {"id": "h23-call-%d" % index, "type": "function",
         "function": {"name": name, "arguments": json_bytes(args).decode()}}
    ]}


def say(value):
    return {"role": "assistant", "content": value}


def response(message, stream, index):
    meta = {"id": "h23-%d" % index, "model": MODEL, "created": 1}
    finish = "tool_calls" if "tool_calls" in message else "stop"
    usage = {"prompt_tokens": 12, "completion_tokens": 12, "total_tokens": 24}
    if not stream:
        return "application/json", json_bytes(dict(meta, object="chat.completion", usage=usage,
            choices=[{"index": 0, "message": message, "finish_reason": finish}]))
    if "tool_calls" in message:
        message = dict(message, tool_calls=[dict(c, index=i) for i, c in enumerate(message["tool_calls"])])
    def frame(delta, reason, **extra):
        value = dict(meta, object="chat.completion.chunk", choices=[
            {"index": 0, "delta": delta, "finish_reason": reason}], **extra)
        return b"data: " + json_bytes(value) + b"\n\n"
    return "text/event-stream", frame(message, None) + frame({}, finish, usage=usage) + b"data: [DONE]\n\n"


def tool_text(tool):
    value = tool["content"]
    text = value if isinstance(value, str) else json.dumps(value, ensure_ascii=False)
    return text.replace(chr(92) + '"', '"')


def quoted_value(text, key):
    match = re.search('"' + re.escape(key) + r'"\s*:\s*"([^"]+)"', text)
    check(match, "tool result missing " + key)
    return match.group(1)


def foreground_frames(index):
    """Finite token stream with visible counters, then a final ACK and stop."""
    chunks = []
    for n in range(1, 61):
        delta = {"content": "H23_F%03d " % n}
        if n == 1: delta["role"] = "assistant"
        _, body = response(delta, True, index)
        chunks.append(body.split(b"\n\n", 1)[0] + b"\n\n")
    chunks.append(response({"content": "H23_CHAT_ACK"}, True, index)[1])
    return chunks


class Model:
    def __init__(self, stream_foreground=False):
        self.stream_foreground = stream_foreground
        self.foreground_started = threading.Event()
        self.foreground_done = threading.Event()
        self.events = []
        self.failure = None
        self.entered, self.release = threading.Event(), threading.Event()
        self.starts = 0
        self.plan_revision = None
        self.plan_step = 0
        self.kept = threading.Event()
        self.repeat = threading.Event()
        self.selected = threading.Event()
        self.plan_path = None

    def park(self):
        self.starts += 1
        check(self.starts == 1, "duplicate initial worker request")
        self.entered.set()
        check(self.release.wait(90), "worker barrier expired")

    def planner(self, request, tools, event, index):
        event["kind"] = "planner_%d" % self.plan_step
        step = self.plan_step
        self.plan_step += 1
        check(self.plan_revision, "missing graph revision")
        if step == 0:
            return call(advertised(request, "planwrite"),
                        {"slug": "h23-demo", "content": "# Stage proof.txt\n\nPrepare a candidate only."},
                        index)
        check(tools, "planner received no tool result")
        last = tool_text(tools[-1])
        if step == 1:
            self.plan_path = quoted_value(last, "plan_path")
            check(self.plan_path.endswith("h23-demo.md"), "wrong written plan")
        elif step == 2:
            check("H23_KEEP" in last and re.search(r'"approved"\s*:\s*false', last),
                  "Keep Planning feedback not delivered")
            self.kept.set()
            check(self.repeat.wait(20), "Keep Planning barrier timed out")
        elif step == 3:
            check("pending_approval" in last, "no separate approval pending")
            self.selected.set()
            return say("H23 planning turn complete.")
        else:
            raise RuntimeError("unexpected additional planning turn")
        return call(advertised(request, "planexit"), {
            "plan_path": self.plan_path, "work_driver_target": {
                "plan_id": "p-h23", "plan_revision": self.plan_revision}}, index)

    def candidate(self, body, tools, event, index):
        if not tools:
            event["kind"] = "candidate_read"
            self.park()
            return call(advertised(body, "codingread"), {"target_id": "target-0000"}, index)
        last = tool_text(tools[-1])
        if len(tools) == 1:
            event["kind"] = "candidate_replace"
            check(quoted_value(last, "content") == "before", "unexpected candidate preimage")
            return call(advertised(body, "codingreplace"), {
                "target_id": "target-0000", "expected_candidate_digest": quoted_value(last, "digest"),
                "content": "after"}, index)
        event["kind"] = "candidate_final"
        check(len(tools) == 2 and quoted_value(last, "publication") == "blocked",
              "candidate not staged under a publication fence")
        self.candidate_receipt = quoted_value(last, "receipt")
        return say("H23 candidate staged for review.")

    def reply(self, body):
        check(body.get("model") == MODEL, "unexpected model")
        messages = body["messages"]
        prompt = "\n".join(str(m.get("content")) for m in messages if m["role"] == "user")
        tools = [m for m in messages if m["role"] == "tool"]
        report = advertised(body, "driverreport")
        event = {"ms": now(), "stream": bool(body.get("stream")), "kind": "other"}
        self.events.append(event)
        index = len(self.events)
        if self.stream_foreground and "H23_FOREGROUND" in prompt and body.get("stream") is True:
            check(not self.foreground_started.is_set(), "duplicate foreground stream")
            event["kind"] = "foreground"
            self.foreground_started.set()
            return say("H23_CHAT_ACK")
        if advertised(body, "codingread") and advertised(body, "codingreplace"):
            return self.candidate(body, tools, event, index)
        if "H23_PLAN_REQUEST" in prompt and advertised(body, "planwrite") and advertised(body, "planexit"):
            return self.planner(body, tools, event, index)
        if report:
            if tools:
                event["kind"] = "worker_final"
                return say("H23_OK report recorded.")
            event["kind"] = "worker"
            self.park()
            return call(report, {"status": "done", "criteria_addressed": [0],
                                 "changed_paths": [], "summary": "H23_OK"}, index)
        if "Du bist der Bewerter" in prompt or "Worker-Ergebnisse:" in prompt:
            event["kind"] = "judge"
            proof = "H23_OK" in prompt.rpartition("Worker-Ergebnisse:")[-1]
            check(proof, "judge did not receive the specific worker report")
            return say('{"passed":true,"comment":"H23_OK reported."}')
        if "H23_FOREGROUND" in prompt:
            event["kind"] = "foreground"
            return say("H23_CHAT_ACK")
        return say("Local H23 fixture.")


class Handler(BaseHTTPRequestHandler):
    def log_message(self, *args):
        pass

    def do_POST(self):
        model = self.server.model
        try:
            self.connection.settimeout(10)
            check(self.path == "/v1/chat/completions", "unexpected model request path")
            check("Authorization" not in self.headers and "X-API-Key" not in self.headers,
                  "credentials on loopback request")
            size = int(self.headers["Content-Length"])
            check(0 < size <= 512 * 1024, "unexpected request size")
            body = json.loads(self.rfile.read(size))
            index = len(model.events) + 1
            message = model.reply(body)
            streaming = body.get("stream") is True
            mime, payload = response(message, streaming, index)
            foreground = streaming and model.stream_foreground and message == say("H23_CHAT_ACK")
            chunks = foreground_frames(index) if foreground else [payload]
            self.send_response(200)
            self.send_header("Content-Type", mime)
            self.send_header("Content-Length", str(sum(map(len, chunks))))
            self.end_headers()
            for chunk in chunks:
                self.wfile.write(chunk)
                if foreground:
                    self.wfile.flush()
                    if chunk is not chunks[-1]: time.sleep(.125)
            if foreground: model.foreground_done.set()
        except Exception as exc:
            model.failure = "loopback model: " + str(exc)
            self.send_error(400)


class Screen:
    """Small VT grid for ratatui cursor-addressed writes. Never match PTY history."""
    def __init__(self, width, height):
        self.decoder = codecs.getincrementaldecoder("utf-8")("replace")
        self.pending = ""
        self.saved = (0, 0)
        self.resize(width, height)

    def resize(self, width, height):
        self.w, self.h = width, height
        self.reset()

    def reset(self):
        self.grid = [[" "] * self.w for _ in range(self.h)]
        self.x, self.y = 0, 0

    def text(self):
        return "\n".join("".join(row).rstrip() for row in self.grid)

    def csi(self, params, op):
        fields = params.lstrip("?>!").split(";")
        nums = [int(f) if f.isdigit() else 0 for f in fields]
        n = nums[0] or 1
        if op in "Hf":
            self.y, self.x = n-1, (nums[1] or 1)-1 if len(nums) > 1 else 0
        elif op == "A": self.y -= n
        elif op == "B": self.y += n
        elif op == "C": self.x += n
        elif op == "D": self.x -= n
        elif op == "G": self.x = n-1
        elif op == "d": self.y = n-1
        elif op == "s": self.saved = self.x, self.y
        elif op == "u": self.x, self.y = self.saved
        elif op == "J" and nums[0] in (2, 3):
            self.grid = [[" "] * self.w for _ in range(self.h)]
        elif op in "JK":
            a = 0 if nums[0] in (1, 2) else self.x
            b = self.x+1 if nums[0] == 1 else self.w
            self.grid[self.y][a:b] = [" "] * (b-a)
            if op == "J":
                rows = range(self.y) if nums[0] == 1 else range(self.y+1, self.h)
                for r in rows: self.grid[r] = [" "] * self.w
        elif op == "X":
            b = min(self.x+n, self.w)
            self.grid[self.y][self.x:b] = [" "] * (b-self.x)
        elif op == "h" and params == "?1049": self.reset()
        self.x = max(0, min(self.x, self.w-1))
        self.y = max(0, min(self.y, self.h-1))

    def feed(self, data, write):
        s = self.pending + self.decoder.decode(data)
        i = 0
        while i < len(s):
            c = s[i]
            if c == "\033":
                if i+1 == len(s): break
                kind = s[i+1]
                if kind == "[":
                    match = re.match(r"\x1b\[([0-?]*[ -/]*)([@-~])", s[i:i+128])
                    if not match:
                        if len(s)-i < 128: break
                        i += 2
                        continue
                    params, op = match.groups()
                    i += match.end()
                    if op == "n" and params == "6":
                        write(("\033[%d;%dR" % (self.y+1, self.x+1)).encode())
                    elif op == "c" and not params:
                        write(b"\033[?1;2c")
                    else:
                        self.csi(params, op)
                    continue
                if kind in "]P_^":
                    end = re.search(r"\x07|\x1b\\", s[i+2:])
                    if not end: break
                    i += 2 + end.end()
                    continue
                i += 3 if kind in "()" else 2
                continue
            if c == "\r": self.x = 0
            elif c == "\n": self.y = min(self.h-1, self.y+1)
            elif c == "\b": self.x = max(0, self.x-1)
            elif c >= " " and not unicodedata.combining(c) and c not in "\u200d\ufe0f":
                self.grid[self.y][self.x] = c
                self.x = min(self.w-1, self.x + (2 if unicodedata.east_asian_width(c) in "WF" else 1))
            i += 1
        self.pending = s[i:][-65536:]


def setup(root, home, port):
    workspace = root / "workspace"
    workspace.mkdir(mode=0o700)
    (workspace / "Cargo.toml").write_text("[workspace]\n")
    (workspace / "proof.txt").write_text("before")
    profile = home / "profiles" / PROFILE
    files = {
        "config.toml": f'default_provider = "{MODEL}"\ndefault_model = "{MODEL}"\n'
            'active_uia_definition = "harwness.agent.fixture-uia@1"\n\n[tools.plan]\nenabled = true\npersist = true\n',
        "agents/fixture-uia/definition.toml": 'schema = "harwness.agent/v1"\nid = "harwness.agent.fixture-uia@1"\n'
            'version = "1.0.0"\nrole = "user-interface"\nspecialization = "terminal-ui"\n',
        "providers/" + MODEL + ".toml": f'name = "{MODEL}"\napi = "openai-chat"\nbase_url = "http://127.0.0.1:{port}/v1"\n'
            'auth_header = "none"\nenabled = true\n',
        "models/" + MODEL + ".toml": f'id = "{MODEL}"\nprovider = "{MODEL}"\ncontext_window = 32768\n',
    }
    for rel, text in files.items():
        path = profile / rel
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_text(text)
    return workspace, profile / "jobs"


class Tui:
    def __init__(self, base, home, workspace, full=False):
        self.screen = Screen(150, 48)
        self.fd, slave = os.openpty()
        try:
            self._size(slave, 150, 48)
            # Establish the controlling TTY in a fresh interpreter, not a
            # preexec_fn in the thread serving the model.
            shim = "import os,sys,termios,fcntl;fcntl.ioctl(0,termios.TIOCSCTTY,0);os.execv(sys.argv[1],sys.argv[1:])"
            cmd = [sys.executable, "-I", "-c", shim, BIN, "--home", str(home),
                   "--profile", PROFILE, "--mode", "work", "--approval", "full" if full else "ask"]
            env = dict(HOME=str(base), HARW_HOME=str(home), TERM="xterm-256color",
                       LANG="C.UTF-8", LC_ALL="C.UTF-8", PATH="/usr/bin:/bin", TMPDIR=os.environ["TMPDIR"])
            self.process = subprocess.Popen(cmd, cwd=workspace, env=env, stdin=slave, stdout=slave,
                                            stderr=slave, start_new_session=True)
        finally:
            os.close(slave)
        self.closed = False

    @staticmethod
    def _size(fd, width, height):
        fcntl.ioctl(fd, termios.TIOCSWINSZ, struct.pack("HHHH", height, width, 0, 0))

    def resize(self, width, height):
        self.screen.resize(width, height)
        self._size(self.fd, width, height)

    def send(self, data):
        os.write(self.fd, data)

    def pump(self, seconds):
        if self.closed or not select.select([self.fd], [], [], max(0, seconds))[0]:
            return
        try:
            chunk = os.read(self.fd, 65536)
        except OSError as err:
            if err.errno != errno.EIO: raise
            chunk = b""
        if chunk:
            self.screen.feed(chunk, self.send)
        else:
            self.closed = True

    def settle(self, seconds):
        end = clock() + seconds
        while clock() < end and not self.closed:
            self.pump(end - clock())

    def line(self, text):
        # Split the command from its terminator so paste detection cannot
        # silently convert the Enter press into a multiline edit.
        for ch in text:
            self.send(ch.encode())
            self.settle(.012)
        self.settle(.24)
        self.send(b"\r")
        self.settle(.45)

    def exit(self):
        if not self.closed:
            self.line("/exit")
            self.settle(1.5)
            if not self.closed and "› /exit" in self.screen.text():
                self.send(b"\r")
            self.settle(12)
        check(self.closed, "TUI did not exit on /exit")
        status = self.process.wait(timeout=3)
        check(status == 0, "TUI exited with status %d" % status)
        os.close(self.fd)

    def cleanup(self):
        if not self.closed:
            self.process.terminate()
            try: self.process.wait(timeout=2)
            except subprocess.TimeoutExpired:
                self.process.kill()
                self.process.wait(timeout=2)
        os.close(self.fd)


APPROVAL = re.compile(r"An active goal has work ready|Start the exact plan snapshot|The current independent plan has Ready work", re.I)
APPROVAL_TITLE = re.compile(r"Approve tool\?|Werkzeug freigeben\?", re.I)
PLAN_CHOICE = re.compile(r"4\.\s*(Start in WorkDriver|Im WorkDriver starten)", re.I)
LIVE = re.compile(r"LIVE\s*·\s*WorkDriver", re.I)


def live_window(text):
    """Extract the bordered LIVE pane from the current VT grid in both layouts."""
    rows = text.split("\n")
    for top, row in enumerate(rows):
        frame = re.search(r"┌[ ─]*LIVE\b[^┌┐]*┐", row, re.I)
        if not frame:
            continue
        left, right = frame.span()
        bottom = "└" + "─" * (right - left - 2) + "┘"
        body = []
        for line in rows[top + 1:]:
            segment = line[left:right]
            if segment == bottom:
                return frame.group(), body
            if len(segment) != right - left or not segment.startswith("│"):
                break
            # The right border can carry the pane's scrollbar.
            body.append(segment[1:-1].rstrip())
    return "", []


def work_driver_marker(text, state, receipt=None):
    """Require the selected job's phase or terminal footer inside LIVE."""
    title, body = live_window(text)
    if not body:
        return None
    if state != "running" and any(re.search(r"phase:\s*running\b", line, re.I) for line in body):
        return None
    if state == "completed":
        if LIVE.search(title):
            return None
        return re.match(r"WorkDriver\s*·\s*completed\b", body[-1], re.I)
    if not LIVE.search(title):
        return None
    if state == "blocked":
        # The 150x48 landscape frame wraps the exact staged candidate path.
        detail = "".join("".join(body[1:]).split())
        if (not receipt or f"coding-candidates/{receipt}.json" not in detail
                or "Publicationblocked" not in detail):
            return None
    return re.fullmatch(rf"phase:\s*{re.escape(state)}", body[0], re.I)


def short_screen(text):
    return [s[:180] for s in text.splitlines() if s.strip()][-50:]


class Proof:
    def __init__(self, case, model, base, home, workspace, jobs, result):
        self.case, self.model, self.base, self.home = case, model, base, home
        self.workspace, self.jobs, self.result = workspace, jobs, result
        self.tui = None
        self.initial = None
        self.lease = None
        self.binding = None
        self.step = "setup"

    def record(self, name, **details):
        self.result["checks"].append(dict(ms=now(), name=name, **details))

    def wait(self, name, predicate, timeout=16):
        self.step = name
        deadline = clock() + timeout
        while True:
            if self.model.failure: raise RuntimeError(self.model.failure)
            check(not self.tui.closed, "TUI closed during " + name)
            text = self.tui.screen.text()
            if predicate(text): return text
            check(clock() < deadline, "timeout during " + name)
            self.tui.pump(.12)

    def open(self, full=False):
        self.step = "launch TUI"
        self.tui = Tui(self.base, self.home, self.workspace, full)
        self.wait("initial screen", lambda s: len(s.strip()) > 120, timeout=60)
        self.tui.settle(.70)
        self.record("opened", approval="full" if full else "ask")

    def exit(self):
        self.step = "clean TUI exit"
        self.tui.exit()
        self.tui = None
        self.record("TUI exited cleanly")

    def records(self):
        data = []
        for path in sorted((self.jobs / "records").glob("*.json")):
            item = json.loads(path.read_bytes())
            if item["job"]["kind"] == {"custom": "work_driver"}:
                check(item["job"]["id"] == path.stem, "stored job ID mismatch")
                data.append(item)
        return data

    def zero(self, name):
        check(not self.records() and self.model.starts == 0, "premature WorkDriver admission")
        self.record(name, jobs=0, workers=0)

    def declines(self):
        files = list((self.jobs / "work-driver-declines").glob("*.json"))
        if not files: return []
        check(len(files) == 1, "unexpected decline scopes")
        values = json.loads(files[0].read_bytes())
        check(isinstance(values, list) and all(isinstance(item, str) and item for item in values),
              "invalid saved declines")
        return values

    def answer(self, accept):
        text = self.wait("separate WorkDriver approval", lambda s: APPROVAL.search(s) and APPROVAL_TITLE.search(s))
        self.tui.settle(.91)
        text = self.tui.screen.text()
        check(APPROVAL.search(text) and APPROVAL_TITLE.search(text), "approval disappeared before explicit answer")
        expected = "Start the exact plan snapshot" if self.case == "plan" else "An active goal has work ready"
        check(expected in text, "unexpected WorkDriver approval source")
        self.zero("before approval decision")
        self.record("approval", answer="yes" if accept else "no",
                    lines=[line.strip() for line in text.splitlines() if re.search("WorkDriver|work_driver|g-h23|p-h23|Approve tool|Werkzeug freigeben|active goal|exact plan snapshot", line, re.I)])
        self.tui.send(b"y" if accept else b"n")

    def running(self, name):
        rows = self.records()
        check(len(rows) == 1, "expected exactly one WorkDriver job")
        row = rows[0]
        job, pin = row["job"], row["input"]
        check(job["state"] == "running" and row["lease_epoch"] == 1, "not running under first lease")
        check(job["retry"]["max_attempts"] == 1 and job["attempts"] == 0, "wrong attempt policy")
        check(row["lease"]["work_id"] == job["id"] and row["lease"]["epoch"] == 1, "lease target changed")
        check(re.fullmatch(r"[a-f0-9]{64}", pin.get("admitted_launch_digest", "")), "missing immutable launch pin")
        # Ordinary launch sidecars contain one raw 32-byte digest. They are
        # binary even though the generic sidecar path ends in .json.
        binding = (self.jobs / "work-driver-launches" / (job["id"] + ".json")).read_bytes()
        check(len(binding) == 32, "unexpected ordinary launch binding")
        if self.binding is None: self.binding = binding
        check(self.binding == binding, "launch binding changed during held worker")
        if self.case == "goal":
            check(pin["goal_id"] == "g-h23", "wrong Goal")
        if self.case == "plan":
            target = {"plan_id": "p-h23", "plan_revision": self.model.plan_revision}
            check(pin["target"] == target and pin["admitted_plan"]["plan_id"] == "p-h23"
                  and pin["admitted_plan"]["plan_revision"] == self.model.plan_revision,
                  "wrong admitted plan target")
            check(pin["frozen_scope"]["plan_revision"] == self.model.plan_revision and
                  pin["frozen_scope"]["scope_summary"].startswith("Reviewed Markdown digest: ")
                  and pin["admitted_plan"]["snapshot_digest"], "lost reviewed graph or Markdown pin")
        stable = (job["id"], digest(pin), digest(row["scope"]))
        if self.initial is None:
            self.initial, self.lease = stable, row["lease"]["nonce"]
        check(stable == self.initial, "admitted ID, input or scope changed")
        check(self.lease and self.lease == row["lease"]["nonce"], "lease changed")
        check(self.model.starts == 1, "missing or duplicated worker")
        self.record(name, work_id=job["id"], revision=row["revision"], lease_epoch=1,
                    same_lease=True, input_sha256=stable[1], launch_pin=True,
                    binding_sha256=hashlib.sha256(binding).hexdigest(), jobs=1)

    def live(self, name):
        text = self.wait(name, lambda s: work_driver_marker(s, "running"))
        self.running(name)
        title, body = live_window(text)
        self.result["checks"][-1].update(
            columns=self.tui.screen.w, rows=self.tui.screen.h, lines=[title, body[0]])

    def streamed_live(self, name, minimum):
        def counter(text):
            return max([int(n) for n in re.findall(r"H23_F(\d{3})", text)] or [0])
        self.wait(name, lambda s: counter(s) >= minimum and work_driver_marker(s, "running"), 12)
        self.live(name)
        marker = counter(self.tui.screen.text())
        check(self.model.foreground_started.is_set() and not self.model.foreground_done.is_set(),
              "foreground stream not live during measurement")
        self.result["checks"][-1].update(visible_stream_chunk=marker)
        return marker

    def goal(self):
        self.open()
        self.tui.line("/goal set g-h23 Report H23_OK")
        self.zero("empty Goal")
        self.tui.line("/goal criteria Include H23_OK in the worker report")
        if self.case == "decline":
            self.answer(False)
            self.wait("saved decline", lambda s: not APPROVAL.search(s) and
                      len(self.declines()) == 1, 8)
            declined = self.declines()[0]
            self.zero("declined")
            self.exit()
            self.open()
            self.tui.settle(6)
            check(not APPROVAL.search(self.tui.screen.text()), "same revision re-prompted")
            self.zero("same revision suppressed after reopen")
            self.tui.line("/goal refine Report H23_OK once")
            self.answer(False)
            self.wait("second saved decline", lambda s: not APPROVAL.search(s)
                      and len(self.declines()) == 2, 8)
            ids = self.declines()
            check(ids[0] == declined and ids[1] != declined, "refined Goal did not get a distinct proposal")
            self.zero("revised Goal offered and declined")
            self.record("distinct declined proposals", count=2)
            self.exit()
            return
        self.approve_and_observe()

    def plan(self):
        self.open(full=True)
        check((self.workspace / "proof.txt").read_bytes() == b"before", "unexpected plan preimage")
        self.tui.send(b"\033[Z")
        self.tui.settle(.7)
        for command in ("/plan create p-h23 Stage a harmless proof",
                        "/plan add writer coding Stage proof",
                        "/plan patch writer write-scope proof.txt",
                        "/plan evidence writer finding proof.txt preimage is before",
                        "/plan status writer ready"):
            self.tui.line(command)
        revision = re.compile(r"writer['’]?\s+(?:ist jetzt|is now)\s+ready\s*\(Revision (\d+)\)", re.I)
        screen = self.wait("Ready graph revision", lambda s: revision.search(s), 6)
        self.model.plan_revision = int(revision.search(screen).group(1))
        self.record("ready graph", plan="p-h23", revision=self.model.plan_revision)
        self.zero("before written plan")
        self.tui.line("H23_PLAN_REQUEST")
        self.wait("first plan review", lambda s: PLAN_CHOICE.search(s))
        self.tui.settle(.8)
        check(PLAN_CHOICE.search(self.tui.screen.text()), "no first Plan choice")
        self.tui.send(b"3")
        self.tui.settle(.12)
        self.tui.line("H23_KEEP")
        self.wait("Keep Planning feedback", lambda s: self.model.kept.is_set())
        self.zero("Keep Planning")
        self.model.repeat.set()
        self.wait("second plan review", lambda s: PLAN_CHOICE.search(s))
        self.tui.settle(.8)
        check(PLAN_CHOICE.search(self.tui.screen.text()), "no second Plan choice")
        self.tui.send(b"4")
        self.wait("pending_approval at turn end", lambda s: self.model.selected.is_set())
        self.zero("reviewed plan before explicit confirmation")
        self.approve_and_observe()

    def approve_and_observe(self):
        self.answer(True)
        self.wait("worker model barrier", lambda s: self.model.entered.is_set(), 90)
        self.running("detached worker reached barrier")
        self.live("landscape LIVE")
        if self.model.stream_foreground:
            self.tui.line("H23_FOREGROUND")
            seen = self.streamed_live("streaming landscape LIVE", 12)
            self.tui.resize(70, 90)
            self.streamed_live("streaming portrait LIVE", seen + 10)
            self.wait("foreground completed while worker held",
                      lambda s: "H23_CHAT_ACK" in s and self.model.foreground_done.is_set(), 12)
            self.running("chat completed under same detached lease")
        else:
            self.tui.resize(70, 90)
            self.live("portrait LIVE")
        self.exit()
        self.running("active after launcher exit")
        self.open()
        self.live("reopened LIVE")
        check(not APPROVAL.search(self.tui.screen.text()), "duplicate approval on reopen")
        self.model.release.set()
        self.record("worker released")
        self.wait("terminal receipt", lambda s: self.terminal(), 30)
        self.finish()
        self.exit()

    def terminal(self):
        rows = self.records()
        check(len(rows) == 1, "worker count changed")
        return rows[0]["job"]["state"] in ("failed", "cancelled", "completed", "blocked")

    def finish(self):
        row = self.records()[0]
        job = row["job"]
        check((job["id"], digest(row["input"]), digest(row["scope"])) == self.initial, "terminal record changed")
        check(row["lease_epoch"] == 1 and row.get("lease") is None, "incorrect terminal lease")
        outcome = (row.get("completion") or {}).get("outcome", {})
        self.record("terminal receipt", state=job["state"], outcome=outcome.get("kind"),
                    lease_epoch=row["lease_epoch"], attempts=job["attempts"], jobs=1,
                    worker_starts=self.model.starts, input_unchanged=True)
        check(self.model.starts == 1 and job["attempts"] == 0, "unexpected retry")
        if self.case == "plan":
            check(job["state"] == "blocked" and outcome.get("kind") == "blocked", "expected blocked Plan")
            candidates = list((self.jobs / "coding-candidates").glob("*.json"))
            check(len(candidates) == 1, "expected exactly one candidate manifest")
            path = candidates[0]
            receipt = json.loads(path.read_bytes())
            check(receipt["parent_work_id"] == job["id"] and receipt["parent_epoch"] == 1,
                  "wrong candidate owner or epoch")
            check(receipt["targets"] == {"target-0000": "proof.txt"}
                  and receipt["candidates"]["target-0000"]["content"] == "after"
                  and receipt["replacements"] == 1 and receipt["publication"].startswith("blocked"),
                  "incorrect candidate commitment")
            check((self.workspace / "proof.txt").read_bytes() == b"before", "workspace changed")
            reason = outcome["detail"]["reason"]
            check(path.stem == self.model.candidate_receipt and
                  reason.startswith("work_driver:NeedsInput: Candidate staged: coding-candidates/" + path.name)
                  and "Publication blocked" in reason, "blocked reason does not name this staged receipt")
            self.record("candidate review", publication="blocked", workspace_unchanged=True,
                        receipt=path.stem, parent_work_id=job["id"], parent_epoch=1,
                        graph_digest=row["input"]["admitted_plan"]["snapshot_digest"])
            self.after_worker(row)
            self.exit()
            self.open()
            self.after_worker(row, reopened=True)
            check(json.loads(path.read_bytes()) == receipt and
                  (self.workspace / "proof.txt").read_bytes() == b"before",
                  "reopening the blocked Plan changed the candidate or published it")
            return
        check(job["state"] == "completed" and outcome.get("kind") == "succeeded", "missing Goal completion")
        check(any(e["kind"] == "judge" for e in self.model.events), "missing manual criterion verdict")
        result = outcome["detail"]["result"]
        check(result["source"] == "work-driver" and result["job_id"] == job["id"] and
              result["goal_id"] == "g-h23" and result["proposal"]["status"] == "achieved",
              "wrong Goal proposal receipt")
        self.after_worker(row)
        self.goal_refresh(result["goal_revision"])
        check(self.records() == [row] and self.model.starts == 1, "Goal review changed the job")

    def after_worker(self, row, reopened=False):
        state = row["job"]["state"]
        receipt = self.model.candidate_receipt if state == "blocked" else None
        def rendered(text):
            return work_driver_marker(text, state, receipt)
        self.wait("post-worker display", rendered, 30)
        # One complete discovery interval after the fresh render.
        self.tui.settle(5)
        screen = self.tui.screen.text()
        check(rendered(screen) and not APPROVAL.search(screen) and not APPROVAL_TITLE.search(screen),
              "post-worker status lost or replacement approval requested")
        check(self.records() == [row] and self.model.starts == 1, "job changed after worker stopped")
        self.record("post-worker display", state=state, reopened=reopened,
                    visible=rendered(screen).group(), receipt=receipt, no_reprompt=True, jobs=1)

    def goal_refresh(self, revision):
        # A manual verdict is only a proposal. It need not attach evidence.
        root = self.workspace / ".harw" / "goals" / "default"
        history = root / "history.jsonl"
        before = history.read_bytes()
        goal = json.loads((root / f"rev-{revision}.json").read_bytes())
        check(goal["id"] == "g-h23" and goal["status"] == "active" and goal["revision"] == revision,
              "worker declared achievement or reported a stale Goal revision")

        def show(status, rev):
            self.tui.line("/goal show")
            label = re.compile(rf"g-h23\s+\[?{status}\]?\s*\(Revision\s+{rev}\)", re.I)
            text = self.wait("visible Goal " + status, label.search, 25)
            self.record("Goal in original TUI", status=status, revision=rev,
                        visible=label.search(text).group())

        show("active", revision)
        reader, self.tui = self.tui, None
        try:
            # Opening another reader is legal under the shared lock. A
            # competing write must fail promptly without appending an event.
            with (root / ".goal-store.lock").open("rb") as held:
                fcntl.flock(held, fcntl.LOCK_SH | fcntl.LOCK_NB)
                self.open()
                self.tui.line("/goal achieve H23_LOCKED")
                self.wait("Goal write contention", lambda s: re.search(
                    r"Ziel geändert oder belegt|Goal (?:changed or busy|is locked)", s, re.I))
                check(history.read_bytes() == before and not (root / f"rev-{revision+1}.json").exists(),
                      "contended write changed Goal")
                self.record("second TUI opened under shared lock", contended_write_rejected=True)
            self.tui.line("/goal achieve H23_OWNER")
            self.wait("explicit owner decision", lambda s: re.search(
                rf"achieved\s*\(Revision\s+{revision+1}\)", s, re.I), 25)
            self.exit()
        finally:
            if self.tui: self.tui.cleanup()
            self.tui = reader
        changed = history.read_bytes()
        check(changed.startswith(before), "earlier Goal history changed")
        event = json.loads(changed[len(before):])
        check(event["revision"] == revision+1 and event["action"] ==
              {"op": "set_status", "status": "achieved", "reason": "H23_OWNER"},
              "missing or duplicated owner decision")
        show("achieved", revision+1)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--case", choices=["goal", "decline", "plan"], default="goal")
    parser.add_argument("--source", default="unspecified", help="source revision supplied by the outer harness")
    parser.add_argument("--stream-foreground", action="store_true",
                        help="also check LIVE while foreground model text streams across a resize")
    args = parser.parse_args()
    if args.stream_foreground and args.case == "decline":
        parser.error("--stream-foreground requires an approved case")
    model = Model(args.stream_foreground)
    result = {"case": args.case, "source": args.source, "checks": [], "requests": model.events,
              "uid": os.geteuid(), "passed": False, "stream_foreground": args.stream_foreground}
    proof = server = None
    try:
        os.umask(0o077)
        base = Path.home().resolve()
        check(os.geteuid() != 0 and base == Path("/home/fixture"), "requires non-root sandbox HOME=/home/fixture")
        check(base.stat().st_uid == os.geteuid() and base.stat().st_mode & 0o077 == 0, "HOME must be private")
        hasher = hashlib.sha256()
        with open(BIN, "rb") as stream:
            for block in iter(lambda: stream.read(1024 * 1024), b""):
                hasher.update(block)
        result["cli_sha256"] = hasher.hexdigest()
        root = Path(tempfile.mkdtemp(prefix="h23-", dir=str(Path.cwd())))
        home = Path(tempfile.mkdtemp(prefix="h23-", dir=str(base)))
        result.update(workdir=str(root), fixture_home=str(home))
        server = ThreadingHTTPServer(("127.0.0.1", 0), Handler)
        server.model = model
        threading.Thread(target=server.serve_forever, daemon=True).start()
        workspace, jobs = setup(root, home, server.server_port)
        proof = Proof(args.case, model, base, home, workspace, jobs, result)
        if args.case == "plan": proof.plan()
        else: proof.goal()
        check(not model.failure, model.failure)
        result["passed"] = True
    except Exception as exc:
        result["error"] = type(exc).__name__ + ": " + str(exc)
        if proof:
            result["step"] = proof.step
            if proof.tui:
                result["screen"] = short_screen(proof.tui.screen.text())
            try:
                result["jobs"] = [{"id": row["job"]["id"], "state": row["job"]["state"],
                                   "epoch": row["lease_epoch"]} for row in proof.records()]
            except Exception:
                pass
    finally:
        model.repeat.set()
        model.release.set()
        if proof and proof.tui: proof.tui.cleanup()
        if server: server.server_close()
    result["elapsed_ms"] = now()
    print(json.dumps(result, ensure_ascii=True, sort_keys=True))
    return 0 if result["passed"] else 1


if __name__ == "__main__":
    sys.exit(main())
