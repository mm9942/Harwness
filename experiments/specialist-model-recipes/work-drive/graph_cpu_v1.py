"""Portable, untrained reference/exporter for an explicit WorkStateV1 pack layout.

No default weights, data collection, training, owner admission or activation.
"""
import math
import struct

MAGIC = b"HWGNN001"
LAYERS = ((24, 16), (48, 16), (15, 16), (32, 16), (16, 10))
COUNT = sum((n + 1) * m for n, m in LAYERS)


def encode(weights):
    """Serialize explicitly supplied output-major rows [bias, input weights...]."""
    values = tuple(weights)
    if len(values) != COUNT or any(not math.isfinite(x) or abs(x) > 10000 for x in values):
        raise ValueError("invalid weight count or value")
    return MAGIC + struct.pack(f"<{COUNT}f", *values)


def decode(pack):
    if len(pack) != len(MAGIC) + COUNT * 4 or pack[:8] != MAGIC:
        raise ValueError("invalid pack layout")
    weights = struct.unpack(f"<{COUNT}f", pack[8:])
    if any(not math.isfinite(x) or abs(x) > 10000 for x in weights):
        raise ValueError("invalid weight value")
    return weights


def validate(nodes, edges, present, g):
    if (len(nodes) != 6 or any(len(row) != 24 for row in nodes)
            or len(edges) != 6 or any(len(row) != 6 for row in edges)
            or len(present) != 6 or any(type(x) is not bool for x in present) or not any(present)
            or len(g) != 15):
        raise ValueError("invalid input shape or mask")
    if any(not math.isfinite(x) or abs(x) > 100000 for row in nodes for x in row) or any(
            not math.isfinite(x) or abs(x) > 100000 for x in g):
        raise ValueError("invalid input value")
    for i in range(6):
        if not present[i] and any(nodes[i]):
            raise ValueError("nonzero padded node")
        for j in range(6):
            e = edges[i][j]
            if e not in (0, 1) or (e and (i == j or not present[i] or not present[j])):
                raise ValueError("invalid edge")
    # Remove nodes with no remaining parents; refuse cycles.
    pending = {i for i in range(6) if present[i]}
    while pending:
        ready = {i for i in pending if not any(edges[i][j] for j in pending)}
        if not ready:
            raise ValueError("cycle")
        pending -= ready


def logits(pack, nodes, edges, present, g):
    weights = decode(pack)
    validate(nodes, edges, present, g)
    # Match the wire's f32 features, but use f64 accumulators.
    def f32(x):
        return struct.unpack("<f", struct.pack("<f", x))[0]

    rows = []
    pos = 0
    for n, m in LAYERS:
        rows.append([weights[pos + j * (n + 1):pos + (j + 1) * (n + 1)] for j in range(m)])
        pos += m * (n + 1)

    def layer(i, inputs):
        out = []
        for row in rows[i]:
            value = row[0]
            for weight, x in zip(row[1:], inputs):
                value += weight * x
            out.append(max(0.0, value) if i < 4 else value)
        return out

    ids = [i for i in range(6) if present[i]]
    node = {i: layer(0, [f32(x) for x in nodes[i]]) for i in ids}
    related = []
    for i in ids:
        parents = [sum(node[j][k] for j in ids if edges[i][j]) for k in range(16)]
        children = [sum(node[j][k] for j in ids if edges[j][i]) for k in range(16)]
        related.append(layer(1, node[i] + parents + children))
    pooled = [sum(row[k] for row in related) / len(ids) for k in range(16)]
    return layer(4, layer(3, pooled + layer(2, [f32(x) for x in g])))


def advice(scores):
    """Raw label only; ties abstain, not a calibrated probability or permission."""
    if len(scores) != 10 or any(not math.isfinite(x) for x in scores):
        raise ValueError("invalid scores")
    highest = max(scores)
    winners = [i for i, score in enumerate(scores) if score == highest]
    return winners[0] if len(winners) == 1 else 0
