"""Experimental, one sparse FFN layer in an actual pinned SmolLM2 checkpoint.
No external calls. Synthetic tool-selection tasks, CPU only. No deployment.
"""
import argparse, copy, hashlib, json, os, time
from pathlib import Path
os.environ.update(HF_HUB_OFFLINE='1',TRANSFORMERS_OFFLINE='1',HF_HUB_DISABLE_TELEMETRY='1',HF_HUB_DISABLE_IMPLICIT_TOKEN='1',TOKENIZERS_PARALLELISM='false')
os.umask(0o077)
import torch
from torch import nn
from torch.nn import functional as F
from transformers import AutoModelForCausalLM, AutoTokenizer
from safetensors.torch import save_file, load_file
from importlib.metadata import version
def sha(p): return hashlib.sha256(Path(p).read_bytes()).hexdigest()
REPO='HuggingFaceTB/SmolLM2-135M-Instruct'
REV='12fd25f77366fa6b3b4b768ec3050bf629380bac'
EXPERTS=4
LAYER=20
GROUPS={'fs.read':0,'fs.list':0,'fs.grep':0,'fs.glob':0,'git.status':1,'git.diff':1,'git.log':1,'job.status':2,'job.list':2,'skills.search':3,'tool.index':3,'none':3}
class SparseFFN(nn.Module):
 def __init__(self, dense, width):
  super().__init__()
  self.experts=nn.ModuleList(copy.deepcopy(dense) for _ in range(EXPERTS))
  self.router=nn.Linear(width,EXPERTS,bias=False);nn.init.zeros_(self.router.weight)
  self.teacher=None;self.route_logits=None;self.counts=None
  for p in self.parameters(): p.requires_grad_(True)
 def forward(self,x):
  shape=x.shape;flat=x.reshape(-1,shape[-1])
  logits=self.router(flat); self.route_logits=logits.reshape(*shape[:-1],EXPERTS)
  # Normalized top-1 weight is 1, so duplicate experts preserve the source
  # FFN at initialization. Router gets a separate supervised auxiliary loss.
  idx=logits.argmax(-1)
  if self.teacher is not None:
   idx=self.teacher[:,None].expand(shape[0],shape[1]).reshape(-1).to(x.device)
  y=torch.zeros_like(flat);counts=[]
  for i,expert in enumerate(self.experts):
   chosen=(idx==i).nonzero(as_tuple=True)[0];counts.append(int(chosen.numel()))
   if chosen.numel(): y=y.index_copy(0,chosen,expert(flat.index_select(0,chosen)))
  self.counts=counts
  return y.reshape(shape)
def main():
 p=argparse.ArgumentParser()
 for k in ('snapshot','manifest','corpus','out'): p.add_argument('--'+k,type=Path,required=True)
 p.add_argument('--manifest-sha',required=True);a=p.parse_args()
 if a.out.exists():raise ValueError('fresh output required')
 m=json.loads(a.manifest.read_text())
 if sha(a.manifest)!=a.manifest_sha or m['repo']!=REPO or m['revision']!=REV:raise ValueError('manifest identity')
 actual={x.name:sha(x) for x in a.snapshot.iterdir() if x.is_file() and not x.is_symlink()}
 if actual!=m['files'] or len(list(a.snapshot.iterdir()))!=len(actual):raise ValueError('manifest files')
 torch.set_num_threads(3);torch.set_num_interop_threads(1);torch.manual_seed(29)
 tok=AutoTokenizer.from_pretrained(a.snapshot,local_files_only=True,trust_remote_code=False)
 model=AutoModelForCausalLM.from_pretrained(a.snapshot,local_files_only=True,trust_remote_code=False,use_safetensors=True,dtype=torch.float32).eval()
 assert model.config.hidden_size==576 and model.config.num_hidden_layers==30
 original=sum(p.numel() for p in model.parameters())
 for p in model.parameters():p.requires_grad_(False)
 layer=model.model.layers[LAYER]
 dense=layer.mlp
 dense_n=sum(p.numel() for p in dense.parameters())
 probe=tok('Read the text from a file.',return_tensors='pt')
 with torch.no_grad():baseline=model(**probe,use_cache=False).logits.detach().clone()
 sparse=SparseFFN(dense,model.config.hidden_size)
 layer.mlp=sparse
 with torch.no_grad():unchanged=model(**probe,use_cache=False).logits
 err=float((baseline-unchanged).abs().max()); assert torch.allclose(baseline,unchanged,atol=2e-4,rtol=2e-4),(err,'upcycle parity')
 count=sum(p.numel() for p in model.parameters())
 corpus=json.loads(a.corpus.read_text());assert set(corpus)==set(GROUPS)
 weights0={k:v.detach().clone() for k,v in sparse.state_dict().items() if k.endswith('weight')}
 train=[];hold=[]
 for tool,rows in corpus.items():
  train.extend((rows[i][0],tool) for i in range(4))
  hold.extend((rows[i][0],tool) for i in (4,5))
 def formulate(rows):
  ids=[];labels=[];groups=[]
  for text,tool in rows:
   prompt=tok.encode('Request: '+text+'\nAdvisory next tool: ',add_special_tokens=True)
   target=tok.encode(json.dumps({'tool':None if tool=='none' else tool}),add_special_tokens=False)+[tok.eos_token_id]
   ids.append(prompt+target);labels.append([-100]*len(prompt)+target);groups.append(GROUPS[tool])
  n=max(map(len,ids));pad=tok.pad_token_id if tok.pad_token_id is not None else tok.eos_token_id
  attention=[[1]*len(x)+[0]*(n-len(x)) for x in ids]
  return torch.tensor([x+[pad]*(n-len(x)) for x in ids]),torch.tensor(attention),torch.tensor([x+[-100]*(n-len(x)) for x in labels]),torch.tensor(groups)
 def evaluate(rows):
  x,mask,labels,groups=formulate(rows);sparse.teacher=None
  with torch.no_grad():
   out=model(input_ids=x,attention_mask=mask,labels=labels,use_cache=False)
   gate=sparse.route_logits.argmax(-1); valid=mask.bool()
   acc=int(((gate==groups[:,None])&valid).sum());den=int(valid.sum())
   routing=sparse.counts
   del out
  return {'route_correct':acc,'route_tokens':den,'expert_token_counts':routing}
 diagnostic=[x for g in range(EXPERTS) for x in [v for v in hold if GROUPS[v[1]]==g][:2]]
 initial=evaluate(diagnostic)
 opt=torch.optim.AdamW(sparse.parameters(),lr=1e-4)
 losses=[];start=time.perf_counter()
 # Four distinct expert groups in each step; 3 tiny steps, all separate training
 # family from holdout. Teacher supervision is only a warmup, not runtime routing.
 buckets={g:[v for v in train if GROUPS[v[1]]==g] for g in range(EXPERTS)}
 for step in range(3):
  rows=[buckets[g][step] for g in range(EXPERTS)]
  x,mask,labels,groups=formulate(rows);sparse.teacher=groups
  opt.zero_grad(set_to_none=True)
  out=model(input_ids=x,attention_mask=mask,labels=labels,use_cache=False)
  logits=sparse.route_logits;valid=mask.bool()
  routing=F.cross_entropy(logits[valid],groups[:,None].expand_as(mask)[valid])
  loss=out.loss+.25*routing;loss.backward();opt.step()
  losses.append({'lm':float(out.loss.detach()),'router':float(routing.detach()),'total':float(loss.detach()),'forced_counts':sparse.counts})
 sparse.teacher=None
 post=evaluate(diagnostic)
 a.out.mkdir(mode=0o700)
 weights=a.out/'moe-layer.safetensors'
 save_file({k:v.detach().contiguous() for k,v in sparse.state_dict().items()},str(weights))
 changed={k:float((v.detach()-weights0[k]).abs().max()) for k,v in sparse.state_dict().items() if k in weights0}
 assert all(any(v>0 for k,v in changed.items() if k.startswith(f'experts.{g}.')) for g in range(EXPERTS))
 assert changed['router.weight']>0
 with torch.no_grad():before=model(**probe,use_cache=False).logits.detach().clone()
 new=SparseFFN(dense,model.config.hidden_size);new.load_state_dict(load_file(str(weights)),strict=True);layer.mlp=new
 with torch.no_grad():after=model(**probe,use_cache=False).logits
 assert torch.allclose(before,after,atol=1e-6,rtol=1e-6)
 receipt={'schema':'harwness.moe.sparse-upcycle-pilot.v1','base':REPO,'revision':REV,'license':'apache-2.0','manifest_sha256':a.manifest_sha,'corpus_sha256':sha(a.corpus),'source_sha256':sha(__file__),'layer':LAYER,'routed_experts':EXPERTS,'top_k':1,'original_parameters':original,'total_parameters':count,'active_parameters_approx':original+model.config.hidden_size*EXPERTS,'original_ffn_parameters':dense_n,'trainable_parameters':sum(p.numel() for p in sparse.parameters()),'warm_start_max_abs_error':err,'training_steps':len(losses),'losses':losses,'max_parameter_changes':changed,'initial_router_diagnostic':initial,'post_router_diagnostic':post,'train_seconds':time.perf_counter()-start,'weights_sha256':sha(weights),'reload_max_abs_error':float((before-after).abs().max()),'versions':{k:version(k) for k in ('torch','transformers','safetensors')},'enabled':False,'quality_claim':False,'limitations':'Three teacher-routed steps, one FFN layer with four real weight copies, not a fully trained MoE. Heldout router diagnostic only, eight examples balanced by expert family; no task accuracy or production inference claim. Base checkpoint required. No runtime permission from expert.'}
 (a.out/'receipt.json').write_text(json.dumps(receipt,indent=2)+'\n');print(json.dumps({k:receipt[k] for k in ('total_parameters','active_parameters_approx','trainable_parameters','warm_start_max_abs_error','training_steps','losses','reload_max_abs_error','weights_sha256','initial_router_diagnostic','post_router_diagnostic')}))
if __name__=='__main__':main()
