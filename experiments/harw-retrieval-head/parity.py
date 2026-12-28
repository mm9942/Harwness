"""Generate private parity data using actual pinned encoder and trained heads."""
import argparse,json,struct,hashlib,os
from pathlib import Path
os.environ.update(HF_HUB_OFFLINE='1',TRANSFORMERS_OFFLINE='1',HF_HUB_DISABLE_TELEMETRY='1',TOKENIZERS_PARALLELISM='false')
import torch
from torch.nn import functional as F
from transformers import AutoModel,AutoTokenizer
from safetensors.torch import load_file
from train_v1 import Metric,Rerank,features
p=argparse.ArgumentParser()
for k in ('snapshot','manifest','artifact','corpus','out'):p.add_argument('--'+k,type=Path,required=True)
a=p.parse_args()
a.out.mkdir(mode=0o700,parents=True,exist_ok=True)
receipt=json.loads((a.artifact/'receipt.json').read_text())
weights=a.artifact/'retrieval-heads.safetensors'
assert hashlib.sha256(weights.read_bytes()).hexdigest()==receipt['weights_sha256']
assert hashlib.sha256(a.corpus.read_bytes()).hexdigest()==receipt['corpus_sha256']
assert hashlib.sha256(a.manifest.read_bytes()).hexdigest()==receipt['base_manifest_sha256']
base_manifest=json.loads(a.manifest.read_text())
assert base_manifest['repo']==receipt['base'] and base_manifest['revision']==receipt['revision']
for name,d in base_manifest['files'].items():assert hashlib.sha256((a.snapshot/name).read_bytes()).hexdigest()==d
torch.set_num_threads(3);torch.set_num_interop_threads(1)
tok=AutoTokenizer.from_pretrained(a.snapshot,local_files_only=True,trust_remote_code=False)
base=AutoModel.from_pretrained(a.snapshot,local_files_only=True,trust_remote_code=False,use_safetensors=True,dtype=torch.float32).eval()
m=Metric();rr=Rerank();m.alpha=receipt['metric_alpha'];rr.alpha=receipt['rerank_alpha'];w=load_file(str(weights));m.load_state_dict({k.removeprefix('metric.'):v for k,v in w.items() if k.startswith('metric.')});rr.load_state_dict({k.removeprefix('rerank.'):v for k,v in w.items() if k.startswith('rerank.')})
pool=[d for d in json.loads(a.corpus.read_text())['documents'] if d['split']=='test']
queries=[q for d in pool for family in d['queries'] for q in family]
def encode(ts,prefix):
 ret=[]
 with torch.inference_mode():
  for i in range(0,len(ts),8):
   x=tok([prefix+s for s in ts[i:i+8]],padding=True,truncation=True,max_length=512,return_tensors='pt');mask=x['attention_mask'].unsqueeze(-1)
   ret.append(F.normalize((base(**x).last_hidden_state*mask).sum(1)/mask.sum(1),dim=-1))
 return torch.cat(ret).clone()
q=encode(queries,'query: ');d=encode([x['path']+'\n'+x['excerpt'] for x in pool],'passage: ')
with torch.inference_mode():
 zq=m(q);zd=m(d);s=zq@zd.T;lex=features(queries,pool);r=rr(zq,zd,lex)
out=a.out/'parity.bin'
with out.open('wb') as f:
 def floats(x):
  if isinstance(x,torch.Tensor):x=x.detach().flatten().tolist()
  f.write(struct.pack('<'+'f'*len(x),*x))
 f.write(b'HRWRET01');floats([m.alpha,rr.alpha]);floats(m.down.weight);floats(m.up.weight);floats(rr.linear.weight)
 f.write(struct.pack('<II',len(q),len(d)))
 floats(q);floats(d);floats(zq);floats(zd);floats(lex);floats(s);floats(r)
print('fixture',out.stat().st_size,hashlib.sha256(out.read_bytes()).hexdigest(),len(q),len(d))
wire={'schema':'harwness.retrieval.metric-rerank/v1','base':receipt['base'],'revision':receipt['revision'],'width':384,'rank':16,'metric_alpha':m.alpha,'rerank_alpha':rr.alpha,'down':m.down.weight.detach().flatten().tolist(),'up':m.up.weight.detach().flatten().tolist(),'lexical_weights':rr.linear.weight.detach().flatten().tolist(),'enabled':False,'advisory_only':True,'weights_sha256':receipt['weights_sha256']}
(a.out/'retrieval-heads.json').write_text(json.dumps(wire,separators=(',',':'),allow_nan=False)+'\n')
