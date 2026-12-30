"""Untrained, fixed-layout command-evidence embedding reference.

Raw inputs must come from a separately authorized owner, not inferred from
an engine or copied from private production traces. This code only tests
encoding and export on synthetic counts; it adjudicates no evidence.
"""
import math
import struct

MAGIC = b"HWCEV001"
LAYERS = ((14, 8), (14, 8), (18, 8))
COUNT = sum((n + 1) * m for n, m in LAYERS)


def encode(weights):
    v = tuple(weights)
    if len(v) != COUNT or any(not math.isfinite(x) or abs(x) > 10000 for x in v):
        raise ValueError("invalid weight count or value")
    return MAGIC + struct.pack(f"<{COUNT}f", *v)


def decode(pack):
    if len(pack) != 8 + 4 * COUNT or pack[:8] != MAGIC:
        raise ValueError("invalid pack layout")
    v = struct.unpack(f"<{COUNT}f", pack[8:])
    if any(not math.isfinite(x) or abs(x) > 10000 for x in v):
        raise ValueError("invalid weight value")
    return v


def project(counts):
    if len(counts) != 6 or any(type(x) is not int or not 0 <= x <= 4096 for x in counts):
        raise ValueError("invalid channel counts")
    support, contradiction, succeeded, failed, truncated, unavailable = counts
    retained = support + contradiction
    if retained != succeeded + failed or truncated > retained or retained + unavailable > 4096:
        raise ValueError("inconsistent channel counts")
    relation = (3 if support and contradiction else 1 if support else 2 if contradiction else 0)
    coverage = (2 if retained and unavailable else 1 if retained else 3 if unavailable else 0)
    return list(counts) + [int(i == relation) for i in range(4)] + [int(i == coverage) for i in range(4)]


def embed(pack, rows):
    w = decode(pack)
    if len(rows) > 512:
        raise ValueError("too many obligations")
    output = []
    total = 0

    def layer(start, inputs):
        n = len(inputs) + 1
        result = []
        for j in range(8):
            row = w[start + j*n:start+(j+1)*n]
            value = row[0]
            for a, b in zip(row[1:], inputs):
                value += a * b
            result.append(max(0.0, value))
        return result

    for kind, current, prior in rows:
        if type(kind) is not int or kind not in (0, 1):
            raise ValueError("unknown obligation kind")
        now = layer(0, project(current))
        before = layer(120, project(prior))
        total += current[0]+current[1]+current[5]+prior[0]+prior[1]+prior[5]
        if total > 4096:
            raise ValueError("too many observations")
        output.append((now, before, layer(240, now+before+[int(kind == 0), int(kind == 1)])))
    return output
