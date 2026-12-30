"""Pure, synthetic, claim-level retrieval. Host metadata is never parsed from prose."""
from dataclasses import dataclass
from itertools import combinations
import re
import unicodedata


@dataclass(frozen=True, order=True)
class Read:
    owner: int
    vault: int
    partition: int
    snapshot: int


@dataclass(frozen=True, order=True)
class Citation:
    read: Read
    channel: str
    source: int
    revision: int
    start: int
    end: int


@dataclass(frozen=True)
class Claim:
    ref: Citation
    projection: str
    subject: str
    predicate: str  # Includes the event time and unit.
    value: str | None

    def excerpt(self):
        start, end = self.ref.start, self.ref.end
        raw = self.projection.encode("utf-8")
        if not 0 <= start < end <= len(raw):
            raise ValueError("invalid byte bounds")
        return raw[start:end].decode("utf-8")


@dataclass(frozen=True)
class Request:
    read: Read
    mode: str
    text: str
    subject: str
    predicate: str
    proposed: str
    # Independently supplied by the synthetic fixture host.
    released: frozenset[Citation]
    # Attest the exact projection, normalized relation and citation together.
    trusted: frozenset[Claim]
    current: frozenset[tuple[str, int, int]]


@dataclass(frozen=True)
class Result:
    state: str
    witnesses: tuple[Citation, ...]
    visible: tuple[Citation, ...]
    eligible: tuple[Citation, ...]
    relations: tuple[tuple[Citation, str, Citation], ...]


CHANNELS = {"I": ("internal",), "E": ("external",), "B": ("internal", "external")}


def admit(request, claims):
    """Separate read and channel gates before any text access or lexical counts."""
    if not request.proposed or request.mode not in CHANNELS:
        raise ValueError("invalid request")
    allowed = CHANNELS[request.mode]
    groups = {channel: {} for channel in allowed}
    trusted_refs = {c.ref for c in request.trusted}
    for c in claims:
        r = c.ref
        if (r.read != request.read or r.channel not in groups or r not in request.released
                or (r.channel, r.source, r.revision) not in request.current):
            continue
        group = groups[r.channel]
        if r in trusted_refs and c not in request.trusted:
            raise ValueError("changed attestation")
        if group.setdefault(r, c) != c:
            raise ValueError("conflicting occurrence")
    return {k: tuple(rows[r] for r in sorted(rows)) for k, rows in groups.items()}


def terms(text):
    return set(re.findall(r"[^\W_]+", unicodedata.normalize("NFC", text).casefold()))


def lexical(request, groups):
    """Diagnostic within-channel top ones. Untrusted mentions are not evidence."""
    query = terms(request.text)
    tops = []
    for rows in groups.values():
        scores = []
        for c in rows:
            try:
                text = c.excerpt()
            except ValueError:
                # Malformed untrusted data is ineligible for this diagnostic.
                # Never allow damaged authoritative input to hide a conflict.
                if c in request.trusted:
                    raise
                continue
            scores.append((len(terms(text) & query), c.ref))
        if scores:
            score, ref = min(scores, key=lambda pair: (-pair[0], pair[1]))
            if score:
                tops.append(ref)
    return tuple(tops)


def resolve(request, claims):
    groups = admit(request, claims)
    visible = tuple(c.ref for rows in groups.values() for c in rows)
    selected = []
    for rows in groups.values():
        for c in rows:
            if (c in request.trusted and c.subject == request.subject
                    and c.predicate == request.predicate and c.value and c.value.strip()):
                c.excerpt()  # Validate the precise citation before allowing it.
                selected.append(c)
    selected.sort(key=lambda c: c.ref)
    eligible = tuple(c.ref for c in selected)
    pairs = tuple((a.ref, "agrees" if a.value == b.value else "contradicts", b.ref)
                  for a, b in combinations(selected, 2))
    # A visible disagreement takes precedence over any positive combination.
    for left, relation, right in pairs:
        if relation == "contradicts":
            return Result("conflict", (left, right), visible, eligible, pairs)
    supporting = {}
    for c in selected:
        if c.value == request.proposed:
            supporting.setdefault(c.ref.channel, c.ref)
    if all(k in supporting for k in groups):
        return Result("supported", tuple(supporting[k] for k in groups), visible, eligible, pairs)
    return Result("unknown", (), visible, eligible, pairs)
