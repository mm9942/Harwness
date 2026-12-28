"""Independent no-tool gate stress: context intentionally indistinguishable from some tool traces."""
from pathlib import Path
import json,sys,torch
from safetensors.torch import load_file
from train import DATA,FAMILIES,Model,TOKEN,MAXLEN,ngram,calibration,NAMES
out=Path(sys.argv[1]);r=json.loads((out/"receipt.json").read_text())
model=Model();model.load_state_dict(load_file(str(out/"sequence-head.safetensors")));model.eval()
# Distinct synthetic no-tool prompts collapse to these two observable prefixes;
# do not count repetitions as independent evidence.
prefixes=[(TOKEN["user"],),(TOKEN["user"],TOKEN["assistant"])]
x=torch.tensor([[0]*(MAXLEN-len(p))+list(p) for p in prefixes])
with torch.no_grad(): probs=model(x).softmax(1)
base=ngram(DATA["train"],r["baseline"]["order"],r["baseline"]["alpha"])
base_threshold=calibration(base(DATA["validation"]),DATA["validation"])
bp=base([(p,0,"unused",0) for p in prefixes])
def evaluate(p,t):
    conf,labels=p.max(1);return {"threshold":t,"false_suggestions":int((conf>=t).sum()) if t is not None else 0,
        "distinct_no_tool_prefixes":len(prefixes),"ungated_suggestions":[{"class":NAMES[int(k)],"confidence":float(c)} for c,k in zip(conf,labels)]}
result={"candidate":evaluate(probs,r["selective_test"]["threshold"]),"baseline":evaluate(bp,base_threshold),"limitation":"No-tool cases share the same metadata-only prefix with some tool cases; no candidate admission at all is not evidence of useful no-tool classification."}
(out/"no-tool-eval.json").write_text(json.dumps(result,indent=2)+"\n")
print(json.dumps(result,indent=2))
