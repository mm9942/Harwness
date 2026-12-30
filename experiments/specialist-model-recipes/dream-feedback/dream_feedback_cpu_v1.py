"""Portable untrained Dream-feedback cohort encoder, not a Memory turn.

Only exact anonymous counts and explicitly supplied finite FP32 weights.
No fact identity, text, truth, trained parameters or model admission.
"""
import math
import struct

MAGIC=b"HWDREAM1"
WIDTH=8
LAYERS=((8,WIDTH),)+((6,WIDTH),)*5+((48,WIDTH),)
COUNT=sum((n+1)*m for n,m in LAYERS)


def encode(weights):
    w=tuple(weights)
    if len(w)!=COUNT or any(not math.isfinite(x) or abs(x)>10000 for x in w):
        raise ValueError("invalid weights")
    return MAGIC+struct.pack(f"<{COUNT}f",*w)


def decode(pack):
    if len(pack)!=8+COUNT*4 or pack[:8]!=MAGIC:
        raise ValueError("invalid pack")
    w=struct.unpack(f"<{COUNT}f",pack[8:])
    if any(not math.isfinite(x) or abs(x)>10000 for x in w):
        raise ValueError("invalid weights")
    return w


def count(x):
    if type(x) is not int or not 0<=x<(1<<64):
        raise ValueError("invalid count")
    return math.log1p(x)


def project(file_present,coverage,categories):
    if type(file_present) is not bool or len(coverage)!=7 or len(categories)!=5 or any(len(row)!=6 for row in categories):
        raise ValueError("invalid layout")
    cov=tuple(map(count,coverage))
    rows=tuple(tuple(map(count,row)) for row in categories)
    if coverage[0]>256 or sum(coverage[1:6])!=coverage[0] or coverage[6]>coverage[2]:
        raise ValueError("invalid coverage")
    if sum(row[0] for row in categories)!=coverage[1] or any(
        row[1]<row[0] or (row[0]==0 and any(row[1:])) for row in categories):
        raise ValueError("invalid category counts")
    if not file_present and (any(coverage) or any(any(row) for row in categories)):
        raise ValueError("counts without file")
    return (float(file_present),)+cov,rows


def embed(pack,file_present,coverage,categories):
    w=decode(pack)
    cov,rows=project(file_present,coverage,categories)
    def layer(start,inputs):
        rowlen=len(inputs)+1
        output=[]
        for j in range(WIDTH):
            row=w[start+j*rowlen:start+(j+1)*rowlen]
            value=row[0]
            for a,x in zip(row[1:],inputs):
                value+=a*x
            output.append(max(0.,value))
        return tuple(output)
    coverage_embedding=layer(0,cov)
    category_embeddings=tuple(layer(72+i*56,row) for i,row in enumerate(rows))
    return coverage_embedding,category_embeddings,layer(352,coverage_embedding+sum(category_embeddings,()))
