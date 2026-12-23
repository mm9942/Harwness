#!/usr/bin/env python3
"""Regenerate the PR 180 path ledger from complete local Git objects."""

import argparse
from collections import Counter
import csv
from io import StringIO
from pathlib import Path
import re
import subprocess

HERE = Path(__file__).resolve().parent
LEDGER = HERE / "integration-paths.tsv"
BASE = "530c0bda9a365e1bcaef6aa211656a522ecd0c0f"
LEFT = "e56e29568b8061f046cb1df63a7d0faf78e4720c"
RIGHT = "bd234d170a3c954be53828e905aa33d5faa4134f"
MERGE = "e4ad06eeac8dbc4e69afd581284c4ce5008eb200"
REVIEW = "3d5200d1995caf57f15e8cf0c68ab80dd451bf35"
PR177 = "6066f611e657aa2255490c3cec7cdcc481623427"
PR178 = "cbb0dcce7fddcccd93abc597c90fd3091d4b0d11"
OWNER = "85f8ce9b2e56906b0c3827f808799c9129e2d4dc"
DEV = "42b85317b15bc2baef362ebd00b51239d7c89324"
ADD_ADD = "add/add"
RANGES = {
    "177": ("a6da2591d5f6de605b2a994f6061d95d794c90d9", PR177),
    "178": (PR177, PR178),
    "179": (OWNER, RIGHT),
    "owner-mobile52": (BASE, OWNER),
    "left": (BASE, LEFT),
    "right": (BASE, RIGHT),
}


def git(*args, expected=0):
    result = subprocess.run(["git", *args], cwd=HERE.parents[2], stdout=subprocess.PIPE, check=False)
    if result.returncode != expected:
        raise RuntimeError(f"git {args[0]} returned {result.returncode}, expected {expected}")
    return result.stdout.decode("utf-8")


def check_remote(remote):
    """Compare the live GitHub refs to the reviewed ranges without changing local refs."""
    if remote.startswith("-") or remote not in git("remote").splitlines():
        raise ValueError("Select an existing Git remote by name")
    pinned = {
        "refs/heads/dev": DEV,
        "refs/heads/feature/onion-cloud-files": RANGES["177"][0],
        "refs/heads/feature/dod-onion-terminal": PR177,
        "refs/heads/feature/owner-mobile52": OWNER,
        **{f"refs/pull/{n}/head": RANGES[n][1] for n in ("177", "178", "179")},
    }
    candidate = "refs/pull/180/head"
    branch = "refs/heads/feature/pr180-persistent-uia-integration"
    refs = git("ls-remote", "--refs", remote, *pinned, candidate, branch)
    actual = {}
    for line in refs.splitlines():
        sha, name = line.split("\t")
        if name in actual or not re.fullmatch(r"[a-f0-9]{40}", sha):
            raise ValueError("Invalid or duplicate Git ref")
        actual[name] = sha
    for name, expected in pinned.items():
        if actual.get(name) != expected:
            raise ValueError(f"{name} moved or disappeared. Review the source range before continuing")
    tip = actual.get(candidate)
    if not tip or tip != actual.get(branch):
        raise ValueError("PR 180 and its published branch must have the same head")
    # REVIEW descends from both merges, already checked during generation.
    # A missing object requires a fetch. Never resolve a stale tracking branch.
    git("merge-base", "--is-ancestor", REVIEW, tip)
    git("merge-base", "--is-ancestor", tip, "HEAD")
    print(f"PR 177–179 heads and baseline refs match. Published PR 180 {tip} is included locally.")


def tree(rev):
    objects = {}
    for entry in git("ls-tree", "-r", "-z", rev).split("\0")[:-1]:
        fields, path = entry.split("\t", 1)
        mode, _, oid = fields.split()
        objects[path] = mode + ":" + oid
    return objects


def changes(base, tip):
    fields = iter(git("diff", "--no-ext-diff", "--name-status", "-z", "-M", base, tip).split("\0")[:-1])
    paths = {}
    for status in fields:
        path = next(fields)
        # These frozen ranges contain only additions and modifications. Stop
        # on any future rename, deletion, or type change for explicit review.
        if status not in {"A", "M"} or path in paths:
            raise ValueError(f"Unexpected path transition {status} {path}")
        paths[path] = status
    return paths


def preview():
    parts = git("merge-tree", "--write-tree", "--messages", "-z", LEFT, RIGHT, expected=1).split("\0")
    i = parts.index("", 1)
    stages = {}
    for record in parts[1:i]:
        fields, path = record.split("\t", 1)
        stages.setdefault(path, set()).add(int(fields.split()[-1]))
    automatic = set()
    i += 1
    while parts[i]:
        n = int(parts[i])
        paths, action = parts[i + 1 : i + n + 1], parts[i + n + 1]
        if action == "Auto-merging":
            automatic.update(paths)
        elif not action.startswith("CONFLICT") or not set(paths) <= stages.keys():
            raise ValueError(f"Unclassified Git merge message {action}")
        i += n + 3
    conflicts = {}
    for path, present in stages.items():
        conflicts[path] = {frozenset({1, 2, 3}): "content", frozenset({2, 3}): ADD_ADD}[frozenset(present)]
    return tree(parts[0]), conflicts, automatic - stages.keys()


# Each gate ID resolves to an acceptance row in 04, 04b or 04c. Tests name
# required checks. A matching blob alone never implies feature acceptance.
def scope(path):
    package = path.split("/")[0]
    name = path.lower()
    if name.startswith("docs/") or path == "follow.diff":
        return "integration", "design and source history", "I0 source and link review"
    if path.endswith(("Cargo.lock", "Cargo.toml")) or package in {".github", "Makefile", "xtask", "scripts"}:
        return "integration", "dependency and packaging contracts", "I1 locked builds and architecture"
    if any(fragment in name for fragment in ("approval", "ask_user", "question")):
        return "session", "one bound request per parked turn and independent replay", "U04 approval replay and expiry"
    if "operator_command" in name or "operator_shell" in name:
        return "integration", "operator identity and exact command receipts", "C1 ambiguous receipt"
    if "terminal" in name or package in {"harw-job-exec", "harw-mobile-term"}:
        return "integration", "one PTY writer and exact input acknowledgement", "T1-T3 PTY and ROT-10 VM"
    if "dod" in name or package in {"deploy", "harw-netsec", "harw-install"}:
        return "defense", "read-only audit scope and separated privileged enforcement", "D1-D4 U1 O10 M1-M8"
    if any(fragment in name for fragment in ("work_driver", "workdriver", "plan_dialog")):
        return "tui", "explicit approval and durable detached work", "H23 live PTY"
    if any(fragment in name for fragment in ("hub", "rollover", "onion")):
        return "transport", "independent route pins and signed succession", "DON-01 to DON-03 ROT-01 to ROT-10"
    return package_scope(package)


def package_scope(package):
    if package in {"mobile", "harw-mobile-core"}:
        return "android", "native and Kotlin parity with retained local and remote state", "179 JVM ARM64 OTA and handset"
    if package in {"harw-protocol", "harw-session-ws", "harw-types"}:
        return "wire", "bounded negotiated compatibility and explicit grants", "U03 U04 OCH protocol and WS"
    if package == "harw-node-listener":
        return "integration", "pinned listener and channel admission", "DON OCH listener identity"
    if package in {"harw-node-transport", "harw-session-remote", "harw-session-client"}:
        return "transport", "independent channel lifetime and stale-route fencing", "OCH ROT reconnect"
    if package in {"harwness-sdk", "harw-cloud", "harw-cloud-files"}:
        return "sdk", "scoped clients and exact receipt recovery", "R1 R2 EE channel parity"
    if package == "harw-tui":
        return "tui", "hosted view parity and terminal geometry", "U01 U04 H23"
    if package in {"harw", "harw-cli", "harw-command", "harw-provider-http", "harw-llama", "harw-config", "harw-home"}:
        return "cli", "selected provider or operator scope and entry policy", "C01-C08 R1 R2 CLI and provider"
    return "runtime", "session and job ownership plus bounded context", "C01-C08 U01-U05 V01"


def resolution(merged, left, right, base):
    if left == right == merged:
        return "shared"
    if merged == left:
        return "first-parent"
    if merged == right:
        return "android-parent"
    if merged == base:
        return "base"
    return "synthesized"


def merge_class(path, origins, conflicts, automatic):
    if path in conflicts:
        return conflicts[path]
    if path in automatic:
        return "auto-merge"
    sides = {"left", "right"}.intersection(origins)
    if not sides:
        return "earlier-range"
    return "same-change" if len(sides) == 2 else "single-side"


def generate():
    if git("show", "-s", "--format=%P", MERGE).split() != [LEFT, RIGHT]:
        raise ValueError("Unexpected merge parents")
    if git("merge-base", LEFT, RIGHT).strip() != BASE:
        raise ValueError("Unexpected common ancestor")
    for start, end in [(PR177, PR178), (PR178, LEFT), (MERGE, REVIEW)]:
        git("merge-base", "--is-ancestor", start, end)
    ranges = {key: changes(*refs) for key, refs in RANGES.items()}
    paths = sorted(set.union(*(set(data) for data in ranges.values())))
    direct = (ranges["177"].keys() | ranges["178"].keys()) & ranges["179"].keys()
    base, left, right, merged, reviewed = map(tree, (BASE, LEFT, RIGHT, MERGE, REVIEW))
    preview_tree, conflicts, auto = preview()
    if not (conflicts.keys() | auto) <= set(paths):
        raise ValueError("Missing merge path")
    counts = Counter(conflicts.values())
    if (list(map(len, ranges.values())), len(direct), counts, len(paths)) != (
        [392, 178, 156, 792, 479, 873], 66, {"content": 110, ADD_ADD: 75}, 1059
    ):
        raise ValueError("Frozen inventory changed, re-evaluate the source pins")
    out = StringIO()
    write = csv.writer(out, delimiter="\t", lineterminator="\n").writerow
    write(["path", "source_heads", "range_status", "direct_overlap", "merge_class",
           "choice", "merge_entry", "review_entry", "owner", "reason", "tests", "status"])
    for path in paths:
        origins = [key for key, data in ranges.items() if path in data]
        heads = dict.fromkeys(RANGES[key][1] for key in origins)
        choice = resolution(merged.get(path), left.get(path), right.get(path), base.get(path))
        changed = reviewed.get(path) != merged.get(path)
        kind = merge_class(path, origins, conflicts, auto)
        if path not in conflicts and preview_tree.get(path) != merged.get(path):
            kind += "+adjustment"
        owner, reason, tests = scope(path)
        write([path, ",".join(heads), ",".join(k + ":" + ranges[k][path] for k in origins),
               int(path in direct), kind, choice, merged.get(path, "-"), reviewed.get(path, "-"),
               owner, reason, tests, "changed-review-open" if changed else "mapped-review-open"])
    print(f"{len(paths)} unique paths, {len(direct)} overlaps, {len(conflicts)} conflicts, {len(auto)} clean auto-merges")
    return out.getvalue()


def check_decisions(rendered):
    choices = {"first-parent": "P1", "android-parent": "P2", "synthesized": "combined"}
    expected = {
        row["path"]: (row["merge_class"], choices[row["choice"]])
        for row in csv.DictReader(StringIO(rendered), delimiter="\t")
        if row["merge_class"] in {"content", ADD_ADD}
    }
    matrix = (HERE / "01a-merge-decisions.md").read_text(encoding="utf-8")
    definitions, _, mapping = matrix.partition("## Repairs and explicit gaps")
    decisions = re.findall(r"^\| (M\d\d) \|", definitions, re.M)
    if decisions != [f"M{i:02d}" for i in range(1, 21)]:
        raise ValueError("Check the twenty merge decisions")
    rows = re.findall(
        r"^\| `([^`]+)` \| (M\d\d) \| (content|add/add) \| (P1|P2|combined) \|", mapping, re.M
    )
    mapped = {path: (kind, choice) for path, _, kind, choice in rows}
    if mapped != expected or len(rows) != len(expected) or {r[1] for r in rows} != set(decisions):
        raise ValueError("Each Git conflict must map once to its resolution and a defined decision")


def section_ids(document):
    text = document.read_text(encoding="utf-8")
    # These plans use unique ATX headings and explicit acceptance anchors.
    explicit = set(re.findall(r'<a id="([^"]+)"></a>', text))
    headings = re.findall(r"^#{1,6} (.+)$", text, re.M)
    return explicit | {re.sub(r"[^\w -]", "", title.lower()).replace(" ", "-") for title in headings}


def check_links(document):
    for target in re.findall(r"\]\(([^)\s]+)\)", document.read_text(encoding="utf-8")):
        if "://" in target:
            continue
        name, _, fragment = target.partition("#")
        linked = document.parent / name if name else document
        if not linked.exists():
            raise ValueError(f"{document.name} links to missing {name}")
        if fragment and linked.suffix == ".md" and fragment not in section_ids(linked):
            raise ValueError(f"{document.name} links to missing section {target}")


def check_acceptance():
    source = (HERE / "20a-acceptance.md").read_text(encoding="utf-8")
    numbers = [f"{i:02d}" for i in range(1, 30)]
    anchors = re.findall(r'^<a id="ac-(\d\d)"></a>$', source, re.M)
    headings = re.findall(r"^### AC-(\d\d) — .+$", source, re.M)
    rows = re.findall(
        r'^<a id="ac-(\d\d)"></a>\n### AC-\1 — .+\n\n\*\*(OPEN|PASSED|DEFERRED) · ', source, re.M
    )
    if anchors != numbers or headings != numbers or [r[0] for r in rows] != numbers:
        raise ValueError("Each of the 29 acceptance chains needs a unique anchor, heading and status")
    matrix = re.findall(r"^\| \[AC-(\d\d)\]\(#ac-\1\) \|", source, re.M)
    if matrix != numbers:
        raise ValueError("Each acceptance chain needs its own matching evidence matrix row")
    for doc in HERE.glob("*.md"):
        check_links(doc)
    print("20 merge decisions, 29 acceptance chains and local document paths verified")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--check", action="store_true", help="compare against the committed inventory")
    parser.add_argument("--remote", help="with --check, also compare live GitHub refs on this Git remote")
    args = parser.parse_args()
    if args.remote is not None and not args.check:
        parser.error("--remote requires --check")
    rendered = generate()
    if args.check:
        if LEDGER.read_bytes() != rendered.encode("utf-8"):
            raise SystemExit("Integration paths differ from the pinned snapshots")
        check_decisions(rendered)
        check_acceptance()
        if args.remote is not None:
            check_remote(args.remote)
    else:
        LEDGER.write_bytes(rendered.encode("utf-8"))
