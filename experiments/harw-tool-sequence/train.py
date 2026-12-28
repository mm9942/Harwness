"""Experimental next-observed-tool-class GRU, synthetic family-level traces only.
No private text, hidden reasoning, tool authority, or live sessions."""
from pathlib import Path
import collections, hashlib, json, math, random, sys
import torch
from torch import nn
from safetensors.torch import save_file, load_file

CLASSES=list("RSETPDO") # read/search/edit/test/plan/delegate/other
NAMES=["read","search","edit","test","plan","delegate","other"]
# Fixed before fitting; family variants must never cross split boundaries.
FAMILIES={
"train":[
"RSRPETR","RSPET","SRRPEET","PRSET","PSRDET","RSRDRT",
"RERTR","RRETT","SRERR","PDRSET","RSPDT","SDRPR",
"PRDTR","ORSET","RSPOR","PRRDETT","RDSRET","SRSRPR",
"RPEROT","RTETR","PRTET","ODRSET","SROPR","RDPRET",
"PDSRER","RSRPRD","RTORR","SDPRET","RPSRDT","OPRSET"],
"validation":[
"RSRPERT","PRSDER","SRPDRT","REROTT","RDSRPT",
"OPSRER","SPRETR","RTPRDT","PDRORT","ORSPDT"],
"test":[
"RSPRTER","PRDEROT","SRRDET","RETRPT","RDPST",
"OSRPET","PORSRT","RSPDDT","SRORPT","DRSPET",
"RTPERD","PDRSOT"]
}
assert len({x for rows in FAMILIES.values() for x in rows})==sum(map(len,FAMILIES.values()))
TOKENS=["PAD","user","assistant"]+[f"request:{c}" for c in NAMES]+[f"result:{c}:{s}" for c in NAMES for s in ("ok","fail")]
TOKEN={v:i for i,v in enumerate(TOKENS)}
MAXLEN=32
def rows(split):
    out=[]
    for fam,seq in enumerate(FAMILIES[split]):
        for variant in range(3):
            prefix=[TOKEN["user"]]
            for i,c in enumerate(seq):
                label=CLASSES.index(c)
                if variant==2 and i%2==1: prefix.append(TOKEN["assistant"])
                out.append((tuple(prefix),label,f"{split}:{fam}",variant))
                prefix.append(TOKEN[f"request:{NAMES[label]}"])
                status="fail" if variant==1 and i==len(seq)//2 else "ok"
                prefix.append(TOKEN[f"result:{NAMES[label]}:{status}"])
    return out
DATA={k:rows(k) for k in FAMILIES}
def tensors(rows):
    x=torch.tensor([[0]*(MAXLEN-len(p))+list(p) for p,_,_,_ in rows],dtype=torch.long)
    y=torch.tensor([y for _,y,_,_ in rows],dtype=torch.long)
    return x,y
class Model(nn.Module):
    def __init__(self):
        super().__init__()
        self.emb=nn.Embedding(len(TOKENS),12,padding_idx=0)
        self.gru=nn.GRU(12,24,batch_first=True)
        self.out=nn.Linear(24,len(CLASSES))
    def forward(self,x):
        h,_=self.gru(self.emb(x)); return self.out(h[:,-1])
def metrics(probs,rows):
    y=torch.tensor([r[1] for r in rows]); pred=probs.argmax(1)
    f=[]
    for k in range(len(CLASSES)):
        tp=((pred==k)&(y==k)).sum().item(); fp=((pred==k)&(y!=k)).sum().item(); fn=((pred!=k)&(y==k)).sum().item()
        f.append(2*tp/(2*tp+fp+fn) if 2*tp+fp+fn else 0)
    return {"n":len(rows),"top1":float((pred==y).float().mean()),"macro_f1":sum(f)/len(f),"nll":float(-probs[range(len(y)),y].clamp_min(1e-8).log().mean())}
def ngram(train,order,alpha):
    tab=collections.defaultdict(collections.Counter)
    for p,y,_,_ in train:
        for n in range(order+1):
            tab[p[-n:] if n else ()][y]+=1
    def predict(rows):
        out=[]
        for p,_,_,_ in rows:
            for n in range(min(order,len(p)),-1,-1):
                key=p[-n:] if n else ()
                if key in tab:
                    counts=tab[key];total=sum(counts.values())+alpha*len(CLASSES)
                    out.append([(counts[k]+alpha)/total for k in range(len(CLASSES))]);break
        return torch.tensor(out)
    return predict
def calibration(probs,rows):
    y=torch.tensor([r[1] for r in rows]); conf,pred=probs.max(1)
    thresholds=[0.5,0.6,0.7,0.75,0.8,0.85,0.9,0.95,0.975]
    for t in thresholds:
        m=conf>=t;n=int(m.sum())
        if n>=10 and float((pred[m]==y[m]).float().mean())>=0.9:return t
    return None
def selective(probs,rows,t):
    y=torch.tensor([r[1] for r in rows]);conf,pred=probs.max(1)
    m=conf>=t if t is not None else torch.zeros_like(conf,dtype=torch.bool);n=int(m.sum())
    return {"threshold":t,"accepted":n,"correct":int((pred[m]==y[m]).sum()),"coverage":n/len(rows),"accuracy":float((pred[m]==y[m]).float().mean()) if n else None}
def main(output):
    torch.manual_seed(2701);random.seed(2701);torch.set_num_threads(2)
    torch.use_deterministic_algorithms(True)
    output.mkdir(parents=True,exist_ok=True)
    corpus=json.dumps({"families":FAMILIES,"classes":NAMES,"tokens":TOKENS,"variants":["success","one synthetic failed result","assistant markers"],"source":"self-authored synthetic traces"},sort_keys=True,separators=(",",":")).encode()
    (output/"corpus.json").write_bytes(corpus)
    tx,ty=tensors(DATA["train"]);vx,vy=tensors(DATA["validation"])
    model=Model();opt=torch.optim.AdamW(model.parameters(),lr=0.005,weight_decay=0.01)
    best=math.inf;state=None;best_epoch=None
    for epoch in range(60):
        model.train()
        order=torch.randperm(len(tx))
        for batch in order.split(64):
            opt.zero_grad();loss=nn.functional.cross_entropy(model(tx[batch]),ty[batch]);loss.backward();opt.step()
        model.eval()
        with torch.no_grad(): loss=float(nn.functional.cross_entropy(model(vx),vy))
        if loss<best:
            best=loss;state={k:v.detach().clone() for k,v in model.state_dict().items()};best_epoch=epoch+1
    model.load_state_dict(state);model.eval()
    with torch.no_grad():
        vp=model(vx).softmax(1); ex,ey=tensors(DATA["test"]);ep=model(ex).softmax(1)
    candidates=[]
    for order in range(6):
        for alpha in (0.25,1.0,2.0):
            pred=ngram(DATA["train"],order,alpha);m=metrics(pred(DATA["validation"]),DATA["validation"])
            candidates.append((m["top1"],m["macro_f1"],-m["nll"],order,alpha,pred))
    _,_,_,order,alpha,base=max(candidates,key=lambda x:x[:3])
    bv=base(DATA["validation"]);bt=base(DATA["test"])
    valid=metrics(vp,DATA["validation"]);test=metrics(ep,DATA["test"]);base_valid=metrics(bv,DATA["validation"]);base_test=metrics(bt,DATA["test"])
    t=calibration(vp,DATA["validation"]);sel=selective(ep,DATA["test"],t)
    qualified=test["top1"]>=base_test["top1"]+0.03 and test["macro_f1"]>=base_test["macro_f1"] and sel["accepted"]>=10 and sel["accuracy"]>=0.9
    path=output/"sequence-head.safetensors";save_file(state,str(path))
    restored=Model();restored.load_state_dict(load_file(str(path)));restored.eval()
    with torch.no_grad(): reload_error=float((restored(ex).softmax(1)-ep).abs().max())
    receipt={"status":"experimental_candidate" if qualified and reload_error==0 else "rejected","seed":2701,"parameters":sum(p.numel() for p in model.parameters()),"families":{k:len(v) for k,v in FAMILIES.items()},"examples":{k:len(v) for k,v in DATA.items()},"best_epoch":best_epoch,"validation":valid,"test":test,"baseline":{"order":order,"alpha":alpha,"validation":base_valid,"test":base_test},"selective_test":sel,"reload_max_error":reload_error,"corpus_sha256":hashlib.sha256(corpus).hexdigest(),"weights_sha256":hashlib.sha256(path.read_bytes()).hexdigest(),"torch":torch.__version__,"limitations":"Synthetic observed next classes only, no prompt content, policy, optimality, authorization, real session or actual tool effect labels. No publication or deployment."}
    (output/"receipt.json").write_text(json.dumps(receipt,indent=2)+"\n")
    print(json.dumps(receipt,indent=2))
if __name__=="__main__":main(Path(sys.argv[1]))
