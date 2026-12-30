#!/usr/bin/env python3
"""Opt-in paired Rust compiler probe, never a runtime or permission receipt."""
from __future__ import annotations

import argparse
import json
from pathlib import Path
import re
import secrets
import subprocess
import sys
import time

from verify_history_lanes import prepare_environment, checkout_unchanged

EXAMPLE = "hosted_claim_type_probe"
FIXTURE = f"harw-cli/examples/{EXAMPLE}.rs"
MARKER = "// HARW_CLAIM_PROBE_CALL"
TYPE_ERROR = "E0308"


def command_for(raw: bool, nonce: str) -> list[str]:
    return [
        "cargo", "rustc", "--locked", "--offline", "-p", "harw-cli",
        "--example", EXAMPLE, "--features", "native-work-advice",
        "--message-format=json", "--",
        "--cfg", "harw_raw_claim_probe" if raw else "harw_issued_claim_probe",
        "--cfg", f'harw_claim_probe_nonce="{nonce}"',
    ]


class CompilerEvidence:
    """Only exact target, compiler code, primary location and named types.

    Cargo diagnostics for dependencies, absent features, missing paths or
    syntax errors cannot demonstrate the expected public API type mismatch.
    Raw compiler output stays local and is not embedded in the receipt.
    """
    def __init__(self, root: Path, call_line: int):
        self.root = root
        self.call_line = call_line
        self.errors = 0
        self.expected_errors = 0
        self.artifacts = 0
        self.fresh_artifacts = 0
        self.finished: list[bool] = []
        self.malformed = 0

    def fixture_path(self, value: str) -> bool:
        if not isinstance(value, str) or not value:
            return False
        path = Path(value)
        if path.is_absolute():
            return path.resolve() == (self.root / FIXTURE).resolve()
        return path.as_posix() in (FIXTURE, f"examples/{EXAMPLE}.rs")

    def target(self, record: dict) -> bool:
        target = record.get("target")
        if not isinstance(target, dict):
            return False
        return (target.get("name") == EXAMPLE and target.get("kind") == ["example"]
                and self.fixture_path(target.get("src_path") or ""))

    def feed(self, line: str) -> None:
        try:
            record = json.loads(line)
        except (ValueError, TypeError):
            return
        if not isinstance(record, dict):
            return
        reason = record.get("reason")
        if reason == "build-finished" and isinstance(record.get("success"), bool):
            self.finished.append(record["success"])
        elif reason == "compiler-artifact" and self.target(record):
            self.artifacts += 1
            if record.get("fresh") is False:
                self.fresh_artifacts += 1
        elif reason == "compiler-message":
            diagnostic = record.get("message")
            if not isinstance(diagnostic, dict):
                self.malformed += 1
                return
            if diagnostic.get("level") != "error":
                return
            # rustc can emit a final "aborting due to ... previous error"
            # without a code or primary span; it is not a second root error.
            if (not diagnostic.get("code") and not diagnostic.get("spans")
                    and isinstance(diagnostic.get("message"), str)
                    and re.fullmatch(r"aborting due to \d+ previous errors?", diagnostic["message"])):
                return
            self.errors += 1
            code = diagnostic.get("code")
            spans = diagnostic.get("spans")
            children = diagnostic.get("children")
            if (not self.target(record) or not isinstance(code, dict)
                    or code.get("code") != TYPE_ERROR):
                return
            if (not isinstance(spans, list) or not all(isinstance(span, dict) for span in spans)
                    or not isinstance(children, list) or not all(isinstance(child, dict) for child in children)):
                self.malformed += 1
                return
            primary = [span for span in spans
                       if span.get("is_primary") is True
                       and self.fixture_path(span.get("file_name") or "")
                       and span.get("line_start") == self.call_line
                       and span.get("line_end") == self.call_line]
            if not primary:
                return
            labels = " ".join(span["label"] for span in primary if isinstance(span.get("label"), str))
            # Some rustc versions place expected/found detail in a child
            # note rather than the primary label. It must still be this
            # E0308 diagnostic at the exact public call.
            text = labels + " " + " ".join(
                child["message"] for child in children if isinstance(child.get("message"), str))
            if (re.search(r"\bexpected.{0,100}IssuedWorkerClaim", text, re.S)
                    and re.search(r"\bfound.{0,100}\bJobClaim\b", text, re.S)):
                self.expected_errors += 1

    def verdict(self, raw: bool, exit_code: int) -> str:
        if self.malformed:
            return "not_verified"
        if raw:
            if (exit_code != 0 and self.finished == [False] and self.errors == 1
                    and self.expected_errors == 1 and self.artifacts == 0):
                return "expected_type_rejection"
        elif (exit_code == 0 and self.finished == [True] and self.errors == 0
              and self.artifacts == 1 and self.fresh_artifacts == 1):
            return "issued_type_compiled"
        return "not_verified"

    def receipt(self, raw: bool, exit_code: int) -> dict:
        return {"exit_code": exit_code, "outcome": self.verdict(raw, exit_code),
                "compiler_errors": self.errors, "expected_type_errors": self.expected_errors,
                "example_artifacts": self.artifacts, "fresh_artifacts": self.fresh_artifacts,
                "build_finished": self.finished, "malformed_diagnostics": self.malformed}


def run(args: argparse.Namespace) -> dict:
    receipt = {"schema": "harwness.hosted-claim-compiler-receipt/v1",
               "expected_head": args.expect_head, "outcome": "not_verified",
               "fixture": FIXTURE, "feature": "native-work-advice"}
    prepared = prepare_environment(args.checkout, args.expect_head, FIXTURE, receipt)
    if prepared is None:
        return receipt
    root, env = prepared
    try:
        lines = (root / FIXTURE).read_text(encoding="utf-8").splitlines()
    except (OSError, UnicodeError):
        return receipt | {"blocker": "probe_source_unavailable"}
    markers = [i for i, line in enumerate(lines, 1) if MARKER in line]
    if len(markers) != 1:
        return receipt | {"blocker": "missing_or_ambiguous_probe_call"}
    call_line = markers[0]
    receipt["call_line"] = call_line
    nonce = secrets.token_hex(16)
    for raw, key in [(False, "issued"), (True, "raw")]:
        if not checkout_unchanged(root, receipt["head"], receipt):
            return receipt
        command = command_for(raw, nonce)
        evidence = CompilerEvidence(root, call_line)
        start = time.monotonic()
        try:
            proc = subprocess.Popen(command, cwd=root, env=env, text=True,
                                    stdout=subprocess.PIPE, stderr=subprocess.STDOUT,
                                    errors="replace", bufsize=1)
            assert proc.stdout is not None
            for line in proc.stdout:
                evidence.feed(line)
                # Full local diagnostic output is visible only to the invoker.
                sys.stderr.write(line)
            code = proc.wait()
        except OSError:
            return receipt | {"blocker": "cargo_could_not_start"}
        receipt[key] = {"command": command, "elapsed_seconds": round(time.monotonic() - start, 3),
                        **evidence.receipt(raw, code)}
        if not checkout_unchanged(root, receipt["head"], receipt):
            return receipt
        if receipt[key]["outcome"] != ("expected_type_rejection" if raw else "issued_type_compiled"):
            return receipt | {"blocker": f"{key}_probe_not_verified"}
    receipt["outcome"] = "passed"
    return receipt


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--checkout", default=".")
    parser.add_argument("--expect-head", required=True)
    parser.add_argument("--receipt", type=Path)
    args = parser.parse_args()
    if args.receipt is not None:
        with args.receipt.open("x", encoding="utf-8") as output:
            result = run(args)
            output.write(json.dumps(result, indent=2) + "\n")
    else:
        result = run(args)
    print(json.dumps(result, indent=2))
    return 0 if result["outcome"] == "passed" else 1


if __name__ == "__main__":
    raise SystemExit(main())
