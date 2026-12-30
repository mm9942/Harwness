"""Synthetic reference for HWCCOG01; no model package or user data loaded."""
import math
import struct

MAGIC = b"HWCCOG01"
WIDTH = 8
CHANNEL_SIZE = 23 * WIDTH
CROSS_START = 2 * CHANNEL_SIZE
HEAD_START = CROSS_START + 35 * WIDTH
COUNT = HEAD_START + 9 * 6

def layer(weights, values, n, relu=True):
    size = len(values) + 1
    assert len(weights) == size * n
    out = [weights[j*size] + sum(w*x for w,x in zip(weights[j*size+1:(j+1)*size], values))
           for j in range(n)]
    return [max(0.,x) for x in out] if relu else out

def features(counts):
    support, contradiction, _, _, _, missing = counts
    relation = 3 if support and contradiction else 1 if support else 2 if contradiction else 0
    verified = support or contradiction
    coverage = 2 if verified and missing else 1 if verified else 3 if missing else 0
    return list(counts) + [float(relation == k) for k in range(4)] + [float(coverage == k) for k in range(4)], relation, coverage

def decode(blob):
    if len(blob) != 8 + COUNT*4 or blob[:8] != MAGIC:
        raise ValueError("package")
    weights = struct.unpack(f"<{COUNT}f", blob[8:])
    if any(not math.isfinite(x) or abs(x)>10000 for x in weights):
        raise ValueError("weights")
    return weights

def softsign(x):
    return x/(1+abs(x))

def infer(weights, current, prior, kind, current_embedding, prior_embedding, fused):
    if kind not in (0,1) or any(len(x)!=WIDTH for x in (current_embedding,prior_embedding,fused)):
        raise ValueError("shape")
    if any(not math.isfinite(x) for seq in (current_embedding,prior_embedding,fused) for x in seq):
        raise ValueError("nonfinite")
    c, a, ac = features(current)
    p, b, bc = features(prior)
    now = layer(weights[:CHANNEL_SIZE],c+[softsign(x) for x in current_embedding],WIDTH)
    before = layer(weights[CHANNEL_SIZE:CROSS_START],p+[softsign(x) for x in prior_embedding],WIDTH)
    cross = now+before+[x-y for x,y in zip(now,before)]+[softsign(x) for x in fused]+[float(kind==k) for k in range(2)]
    related = layer(weights[CROSS_START:HEAD_START],cross,WIDTH)
    scores = layer(weights[HEAD_START:],related,6,False)
    eligible = [True,ac!=1 or bc!=1,a in (2,3) or b in (2,3),bool(current[4] or prior[4]),
                a!=0 and b!=0 and a!=b,bool(current[3] or prior[3])]
    return [score if keep else None for score,keep in zip(scores,eligible)]
