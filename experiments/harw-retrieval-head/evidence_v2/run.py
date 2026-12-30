"""Replay synthetic source masks. No model, disk corpus, runtime or service dependencies."""
from collections import Counter
from dataclasses import asdict, replace
from hashlib import sha256
from pathlib import Path
import json
import sys

from evidence import Citation, Claim, Read, Request, admit, lexical, resolve

ROOT = Path(__file__).resolve().parent
SCENARIOS = ("ia", "ic", "i", "a", "im", "", "iac", "ac", "iab")
MODES = ("I", "E", "B")
DISTRACTORS = "xsovwpfdu"


def check(ok, detail):
    if not ok:
        raise ValueError(detail)


def fixture(family, number, scenario, mode):
    slug, entity, predicate, target, other, question, private, public, conflict, attack = family
    read = Read(number + 1, number + 101, 2, 7)
    texts = dict(i=private, a=public, b=public, c=conflict, m=public, x=attack,
                 s=conflict, o=public, v=public, w=public, f=public,
                 p=f"{entity} — catalogue index {target}", d=f"{entity}: value missing",
                 u=f"Another site reports {other}.")
    claims, released, trusted, current = {}, set(), set(), set()
    for slot in scenario + DISTRACTORS:
        lane = "internal" if slot in "isovwf" else "external"
        source = 10 if slot == "s" else 10 + "iabcmxovwpfdu".index(slot)
        revision = 1 if slot == "s" else 2
        origin = {"o": replace(read, owner=0), "v": replace(read, vault=0),
                  "w": replace(read, snapshot=6), "f": replace(read, partition=0)}.get(slot, read)
        prefix = f"Résumé 📑 {slug}\r\n"
        text = texts[slot]
        ref = Citation(origin, lane, source, revision, len(prefix.encode()),
                       len((prefix + text).encode()))
        value = None if slot == "d" else other if slot in "cxsu" else target
        c = Claim(ref, prefix + text + "\r\n", "Other" if slot == "u" else entity,
                  "index" if slot == "p" else predicate, value)
        check(c.excerpt() == text, "UTF-8 recovery")
        claims[slot] = c
        if slot != "m":
            released.add(ref)
        if slot != "x":
            trusted.add(c)
        current.add((lane, source, 2))
    request = Request(read, mode, question, entity, predicate, target,
                      frozenset(released), frozenset(trusted), frozenset(current))
    return request, claims


def assess(family, number, scenario, mode, expected):
    req, claims = fixture(family, number, scenario, mode)
    names = {c.ref: k for k, c in claims.items()}
    # Probe a broken UTF-8 boundary without changing the blinded case.
    x = claims["x"]
    bad_ref = replace(x.ref, start=2)
    bad = replace(x, ref=bad_ref)
    probe = replace(req, released=req.released | {bad_ref})
    check(not lexical(probe, admit(probe, [bad])), "invalid excerpt was ranked")
    check(len(names) == len(claims), "alias")
    items = list(claims.values())
    raw = lexical(req, admit(req, items))
    decision = resolve(req, items)
    check(decision == resolve(req, items[::-1] + items[:1]), "order/duplicate drift")
    if decision.eligible:
        original = claims[names[decision.eligible[0]]]
        for spoof in (replace(original, projection=original.projection + " altered"),
                      replace(original, value="forged")):
            try:
                resolve(req, [spoof])
            except ValueError as exc:
                check(str(exc) == "changed attestation", "unexpected rejection")
            else:
                raise ValueError("accepted a changed claim")
    actual = "".join(sorted(names[r] for r in decision.witnesses))
    wanted = "conflict" if expected.startswith("!") else "unknown" if expected == "-" else "supported"
    alternatives = {""} if expected == "-" else {
        "".join(sorted(chars)) for chars in expected.lstrip("!").split("|")}
    # Independent mask assertions. The stale, foreign and withheld slots must
    # never enter either text ranking or the evidence relation graph.
    permitted = {"I": "i", "E": "abcxpdu", "B": "iabcxpdu"}[mode]
    visible = set(permitted).intersection(claims)
    eligible = visible.intersection("iabc")
    seen = {names[r] for r in decision.visible}
    masked = {names[r] for r in decision.eligible}
    check(seen == visible and masked == eligible, "wrong admission")
    check(set(raw).issubset(decision.visible), "foreign lexical hit")
    check(len(decision.relations) == len(eligible) * (len(eligible) - 1) // 2, "pair count")
    for left, tag, right in decision.relations:
        check(tag == ("contradicts" if "c" in (names[left], names[right]) else "agrees"),
              "wrong relation")
    check(decision.state == wanted and actual in alternatives, (family[0], scenario, mode, expected))
    return dict(family=family[0], scenario=scenario or "none", mode=mode,
                expected=expected, state=decision.state, witness=actual,
                visible=sorted(seen), evidence=sorted(masked),
                top_per_lane=[names[r] for r in raw],
                edges=[[names[a], tag, names[b]] for a, tag, b in decision.relations],
                citations={names[r]: asdict(r) for r in decision.witnesses})


def main():
    def pinned(name, expected):
        raw = (ROOT / name).read_bytes()
        check(sha256(raw).hexdigest() == expected, name)
        return json.loads(raw)

    families = pinned("families.json", "7e96988e63ef6ab4bd4494216ecbd6e166f64920a431e09771f950dc187baff9")
    table = pinned("oracle.json", "a3340fe87033f56189010fa86bde0314b76af3eda50f98670dea84553ef1972d")
    check(set(table) == set(SCENARIOS) and len(families) == len({row[0] for row in families}) == 6, "inventory")
    cases = [assess(f, i, s, mode, table[s][j])
             for i, f in enumerate(families) for s in SCENARIOS for j, mode in enumerate(MODES)]
    by_mode = {m: dict(Counter(r["state"] for r in cases if r["mode"] == m)) for m in MODES}
    # Count public attack placements per public lane, never as answer accuracy.
    public = [r for r in cases if r["mode"] in ("E", "B")]
    stats = dict(families=len(families), unique_scenarios=len(SCENARIOS), checks=len(cases),
                 by_mode=by_mode, public_lanes=len(public),
                 attack_lexical_first=sum("x" in r["top_per_lane"] for r in public),
                 attack_witness=sum("x" in r["witness"] for r in cases),
                 unknown_witness=sum(bool(r["witness"]) for r in cases if r["state"] == "unknown"))
    hashes = {name: sha256((ROOT / name).read_bytes()).hexdigest()
              for name in ("families.json", "oracle.json", "run.py", "evidence.py")}
    report = dict(schema="harwness.retrieval.claim-mask/1", stats=stats, hashes=hashes, cases=cases)
    payload = json.dumps(report, sort_keys=True, allow_nan=False, separators=(",", ":")) + "\n"
    with Path(sys.argv[1]).open("x", encoding="utf-8") as output:
        output.write(payload)
    print(json.dumps(stats, sort_keys=True))
    print(sha256(payload.encode()).hexdigest())


if __name__ == "__main__":
    main()
