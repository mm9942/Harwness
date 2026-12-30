"""Synthetic reference for HWWBEN01. No real Workbench access or training."""
import math
import struct
MAGIC = b"HWWBEN01"
COUNT = 296

def encode(weights):
    if len(weights)!=COUNT or any(not math.isfinite(x) or abs(x)>10000 for x in weights):
        raise ValueError("weights")
    return MAGIC+struct.pack("<296f",*weights)

def decode(data):
    if len(data)!=8+COUNT*4 or data[:8]!=MAGIC:
        raise ValueError("format")
    weights=struct.unpack("<296f",data[8:])
    if any(not math.isfinite(x) or abs(x)>10000 for x in weights):
        raise ValueError("weights")
    return weights

def layer(weights,values):
    n=len(values)+1
    return tuple(max(0.,weights[i*n]+sum(w*x for w,x in zip(weights[i*n+1:(i+1)*n],values))) for i in range(8))

def evaluate(data,presence,pins,hypotheses):
    if len(presence)!=2 or any(type(x) is not bool for x in presence) or not any(presence) or len(pins)!=4 or len(hypotheses)!=3:
        raise ValueError("shape")
    if any(type(x) is not int or x<0 for x in (*pins,*hypotheses)):
        raise ValueError("counts")
    if (not presence[0] and any(pins)) or (not presence[1] and any(hypotheses)):
        raise ValueError("absent source")
    if pins[1]>pins[0] or pins[2]+pins[3]!=pins[0] or pins[0]+sum(hypotheses)>256:
        raise ValueError("counts")
    w=decode(data)
    p=layer(w[:24],tuple(map(float,presence)))
    f=layer(w[24:64],tuple(map(math.log1p,pins))) if presence[0] else (0.,)*8
    h=layer(w[64:96],tuple(map(math.log1p,hypotheses))) if presence[1] else (0.,)*8
    return p,f,h,layer(w[96:],p+f+h)
