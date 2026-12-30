"""Portable untrained Memory feature encoder reference.

No identifiers, private records, learned weights, truth labels or admission.
Only explicitly supplied bounded synthetic feature observations and weights.
"""
import math
import struct

MAGIC=b"HWMEM001"
LAYERS=((8,8),(10,8),(4,8),(24,8))
COUNT=sum((n+1)*m for n,m in LAYERS)
FEEDBACK_STATES=("not_selected","file_missing","no_revision_row","observed","unavailable")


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


def count(x,bits):
    if type(x) is not int or not 0<=x<(1<<bits):
        raise ValueError("invalid count")
    return math.log1p(x)


def project(kind,confidence,age,status,feedback,context):
    if type(kind) is not int or not 0<=kind<5:
        raise ValueError("invalid fact type")
    if not math.isfinite(confidence) or not 0<=confidence<=1:
        raise ValueError("invalid stored confidence")
    confidence=struct.unpack("<f",struct.pack("<f",confidence))[0]
    fact=[float(i==kind) for i in range(5)]+[confidence,float(age is not None),count(age,64) if age is not None else 0.]
    if status not in FEEDBACK_STATES:
        raise ValueError("invalid feedback status")
    if status=="observed":
        if feedback is None or len(feedback)!=5 or feedback[0]==0:
            raise ValueError("invalid observed feedback")
        values=[count(n,64) for n in feedback]
    else:
        if feedback is not None:
            raise ValueError("counts without observation")
        values=[0.]*5
    fb=values+[float(state==status) for state in FEEDBACK_STATES]
    if context is None:
        ct=[0.]*4
    else:
        if len(context)!=3:
            raise ValueError("invalid context")
        ct=[count(n,32) for n in context]+[1.]
    return fact,fb,ct


def embed(pack,kind,confidence,age,status,feedback,context):
    w=decode(pack)
    f,b,c=project(kind,confidence,age,status,feedback,context)

    def layer(start,inputs):
        rowlen=len(inputs)+1
        output=[]
        for j in range(8):
            row=w[start+j*rowlen:start+(j+1)*rowlen]
            value=row[0]
            for a,x in zip(row[1:],inputs):
                value+=a*x
            output.append(max(0.,value))
        return output

    fact=layer(0,f)
    feedback=layer(72,b)
    context=layer(160,c)
    return fact,feedback,context,layer(200,fact+feedback+context)
