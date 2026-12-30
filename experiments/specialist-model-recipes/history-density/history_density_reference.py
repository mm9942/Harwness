"""Independent CPU arithmetic reference for the three exact v1 packages.
Synthetic coefficients only. No training, private data or Rust invocation."""
import math
import struct

LAYOUTS = {
    "goal": (b"HWGOAL01", (3, 14, 9, 36)),
    "plan": (b"HWPLAN01", (4, 13, 64, 64)),
    "job": (b"HWJOBH01", (6, 18, 38, 38)),
}
WIDTH = 8

def size(kind):
    _, widths = LAYOUTS[kind]
    return WIDTH * sum(n + 1 for n in (*widths, 32))

def decode(kind, package):
    magic, _ = LAYOUTS[kind]
    n = size(kind)
    if len(package) != 8 + n * 4 or package[:8] != magic:
        raise ValueError("package shape/interface mismatch")
    values = struct.unpack("<" + "f" * n, package[8:])
    if any(not math.isfinite(x) or abs(x) > 10_000 for x in values):
        raise ValueError("invalid coefficient")
    return values

def relu(weights, values):
    n = len(values)
    return tuple(max(0.0, weights[i*(n+1)] +
                     sum(a*x for a, x in zip(weights[i*(n+1)+1:(i+1)*(n+1)], values)))
                 for i in range(WIDTH))

def infer(kind, package, branches, cancelled=lambda: False):
    _, widths = LAYOUTS[kind]
    if len(branches) != 4:
        raise ValueError("four branches required")
    weights = decode(kind, package)
    offsets = 0
    outputs = []
    allowed_missing = {"goal": set(), "plan": {3}, "job": {2,3}}[kind]
    for i, (n, data) in enumerate(zip(widths, branches)):
        if cancelled():
            raise InterruptedError()
        if data is None:
            if i not in allowed_missing:
                raise ValueError("required observation missing")
            output = (0.0,) * WIDTH
        else:
            if len(data) != n or any(not math.isfinite(x) for x in data):
                raise ValueError("invalid branch")
            output = relu(weights[offsets:offsets+(n+1)*WIDTH], data)
        outputs.append(output)
        offsets += (n+1)*WIDTH
    if cancelled():
        raise InterruptedError()
    return tuple(outputs), relu(weights[offsets:], tuple(x for branch in outputs for x in branch))
