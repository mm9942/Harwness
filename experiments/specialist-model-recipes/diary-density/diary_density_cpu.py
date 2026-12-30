"""Synthetic reference for the HWDARY01 format. No training or Diary read."""
import math
import struct

MAGIC = b"HWDARY01"
COUNT = 432

def encode(weights):
    if len(weights) != COUNT or any(not math.isfinite(x) or abs(x)>10000 for x in weights):
        raise ValueError("weights")
    return MAGIC + struct.pack("<432f", *weights)

def decode(data):
    if len(data) != 8 + COUNT*4 or data[:8] != MAGIC:
        raise ValueError("format")
    weights = struct.unpack("<432f", data[8:])
    if any(not math.isfinite(x) or abs(x)>10000 for x in weights):
        raise ValueError("weights")
    return weights

def layer(weights, values):
    n = len(values)+1
    return tuple(max(0., weights[i*n]+sum(w*x for w,x in zip(weights[i*n+1:(i+1)*n],values))) for i in range(8))

def evaluate(data, rows, triggers, transitions, gaps):
    if not 1<=rows<=256 or len(triggers)!=4 or len(transitions)!=4 or any(len(row)!=4 for row in transitions) or len(gaps)!=5:
        raise ValueError("shape")
    if any(type(x) is not int or x<0 for x in (*triggers, *(v for row in transitions for v in row), *gaps)):
        raise ValueError("counts")
    if sum(triggers)!=rows or sum(map(sum,transitions))!=rows-1 or sum(gaps)!=rows-1:
        raise ValueError("counts")
    if any(sum(transitions[i])>triggers[i] or sum(row[i] for row in transitions)>triggers[i] for i in range(4)):
        raise ValueError("degree")
    reached={next(i for i,n in enumerate(triggers) if n)}
    for _ in range(4):
        reached |= {j for i in reached for j in range(4) if transitions[i][j] or transitions[j][i]}
    if any(n and i not in reached for i,n in enumerate(triggers)):
        raise ValueError("disconnected")
    w=decode(data)
    t=layer(w[:48], tuple(map(math.log1p,(rows,*triggers))))
    e=layer(w[48:184],tuple(math.log1p(v) for row in transitions for v in row))
    g=layer(w[184:232],tuple(map(math.log1p,gaps)))
    return t,e,g,layer(w[232:],t+e+g)
