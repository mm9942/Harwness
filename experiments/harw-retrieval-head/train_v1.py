"""Experimental Harwness retrieval metric + rerank heads; frozen E5.
Source documents are public and each split uses disjoint source-file families.
No calls to tools, actual user sessions, datasets or hosted services.
"""
import argparse,json,hashlib,os,time,re,unicodedata
from pathlib import Path
os.environ.update(HF_HUB_OFFLINE='1',TRANSFORMERS_OFFLINE='1',HF_HUB_DISABLE_TELEMETRY='1',HF_HUB_DISABLE_IMPLICIT_TOKEN='1',TOKENIZERS_PARALLELISM='false')
os.umask(0o077)
import torch
from torch import nn
from torch.nn import functional as F
from transformers import AutoModel,AutoTokenizer
from safetensors.torch import save_file,load_file
from importlib.metadata import version
def sha(p):return hashlib.sha256(Path(p).read_bytes()).hexdigest()
REPO='intfloat/multilingual-e5-small';REV='614241f622f53c4eeff9890bdc4f31cfecc418b3';WIDTH=384
class Metric(nn.Module):
 def __init__(self):
  super().__init__();self.down=nn.Linear(WIDTH,16,bias=False);self.up=nn.Linear(16,WIDTH,bias=False);nn.init.zeros_(self.up.weight);self.alpha=1.0
 def forward(self,x): return F.normalize(x+self.alpha*self.up(self.down(x)),dim=-1)
class Rerank(nn.Module):
 def __init__(self):
  super().__init__();self.linear=nn.Linear(3,1,bias=False);nn.init.zeros_(self.linear.weight);self.alpha=1.0
 def forward(self,q,d,lex):
  return q@d.T+self.alpha*self.linear(lex).squeeze(-1)
def words(s):
 s=re.sub(r'([a-z])([A-Z])',r'\1 \2',s)
 s=''.join(c for c in unicodedata.normalize('NFKD',s.casefold()) if not unicodedata.combining(c))
 return re.findall(r'[a-z0-9]{2,}',s)
def grams(words):
 return {w[i:i+3] for w in words for i in range(len(w)-2)}
def features(qs,pool):
 out=[]
 for text in qs:
  a=set(words(text));ag=grams(a)
  row=[]
  for d in pool:
   body=set(words(d['excerpt']));path=set(words(d['path']));bg=grams(body)
   row.append([len(a&body)/max(1,len(a)),len(a&path)/max(1,len(a)),len(ag&bg)/max(1,len(ag))])
  out.append(row)
 return torch.tensor(out,dtype=torch.float32)
def main():
 p=argparse.ArgumentParser()
 for k in ('snapshot','manifest','corpus','out'):p.add_argument('--'+k,type=Path,required=True)
 p.add_argument('--manifest-sha',required=True);a=p.parse_args()
 if a.out.exists():raise ValueError('fresh output required')
 m=json.loads(a.manifest.read_text())
 if sha(a.manifest)!=a.manifest_sha or m['repo']!=REPO or m['revision']!=REV:raise ValueError('manifest')
 actual={p.name:sha(p) for p in a.snapshot.iterdir() if p.is_file() and not p.is_symlink()}
 if actual!=m['files'] or len(list(a.snapshot.iterdir()))!=len(actual):raise ValueError('manifest files')
 corpus=json.loads(a.corpus.read_text());docs=corpus['documents'];assert len({d['path'] for d in docs})==len(docs)
 assert all(hashlib.sha256(d['excerpt'].encode()).hexdigest()==d['excerpt_sha256'] for d in docs)
 torch.set_num_threads(3);torch.set_num_interop_threads(1);torch.manual_seed(47)
 tok=AutoTokenizer.from_pretrained(a.snapshot,local_files_only=True,trust_remote_code=False);base=AutoModel.from_pretrained(a.snapshot,local_files_only=True,trust_remote_code=False,use_safetensors=True,dtype=torch.float32).eval()
 for v in base.parameters():v.requires_grad_(False)
 def embed(texts,prefix):
  results=[];trunc=0
  with torch.inference_mode():
   for i in range(0,len(texts),8):
    batch=[prefix+s for s in texts[i:i+8]]
    sizes=[len(tok.encode(t,add_special_tokens=True,verbose=False)) for t in batch];trunc+=sum(n>512 for n in sizes)
    x=tok(batch,return_tensors='pt',padding=True,truncation=True,max_length=512)
    h=base(**x).last_hidden_state;mask=x['attention_mask'].unsqueeze(-1)
    results.append(F.normalize((h*mask).sum(1)/mask.sum(1),dim=-1))
  return torch.cat(results).clone(),trunc
 data={}
 for split in ('train','dev','diagnostic','test'):
  pool=[d for d in docs if d['split']==split]
  q=[];y=[];ql=[]
  for i,d in enumerate(pool):
   for j,group in enumerate(d['queries']):
    for lang,text in zip(('en','de','es'),group,strict=True):q.append(text);y.append(i);ql.append((d['path'],j,lang))
  # Source path is context, not a label. All split documents are candidates.
  qe,tq=embed(q,'query: ');de,td=embed([d['path']+'\n'+d['excerpt'] for d in pool],'passage: ')
  data[split]=(qe,de,torch.tensor(y),ql,[d['path'] for d in pool],tq+td,features(q,pool))
 def metrics(s,y):
  idx=s.argsort(dim=-1,descending=True,stable=True);rank=(idx==y[:,None]).nonzero()[:,1]+1
  return {'n':len(y),'top1':int((rank==1).sum()),'recall_at_3':int((rank<=3).sum()),'mrr':float((1/rank.float()).mean()),'ndcg_at3':float(torch.where(rank<=3,1/torch.log2(rank.float()+1),0).mean())}
 def rank(metric,rerank,data_,mode):
  q,d,y,*_=data_
  if mode=='baseline':return q@d.T
  with torch.no_grad():
   q=metric(q);d=metric(d)
   if mode=='metric':return q@d.T
   # Only rerank the initial prefix, never alter candidates outside it.
   s=q@d.T; order=s.argsort(dim=-1,descending=True,stable=True);r=rerank(q,d,data_[-1]);out=s.clone()
   k=min(3,s.shape[1])
   top=order[:,:k];vals=r.gather(1,top);perm=vals.argsort(dim=-1,descending=True,stable=True)
   # Map original prefix rank scores to reranked order; preserve suffix.
   new=top.gather(1,perm);out.scatter_(1,new,s.gather(1,top));return out
 train=data['train'];dev=data['dev'];tq,td,ty,*_=train
 options={}
 for reg in (.001,.01,.1):
  torch.manual_seed(47);metric=Metric();opt=torch.optim.AdamW(metric.parameters(),lr=.008)
  for t in range(100):
   opt.zero_grad();q=metric(tq);d=metric(td);loss=F.cross_entropy((q@d.T)/.05,ty)+reg*metric.up.weight.square().mean();loss.backward();opt.step()
  for alpha in (0.,.01,.025,.05,.1,.25,.5,1.):
   metric.alpha=alpha
   met=metrics(rank(metric,None,dev,'metric'),dev[2]);options[(reg,alpha)]=(met,metric)
  metric.alpha=1.0
 strength=max(options,key=lambda k:(options[k][0]['mrr'],-k[1],k[0]));metric=options[strength][1];metric.alpha=strength[1]
 with torch.no_grad():eq=metric(tq).clone();ed=metric(td).clone()
 opts={}
 for reg in (.001,.01,.1):
  rr=Rerank();op=torch.optim.AdamW(rr.parameters(),lr=.01)
  for i in range(100):
   op.zero_grad();loss=F.cross_entropy(rr(eq,ed,train[-1])/.05,ty)+reg*rr.linear.weight.square().sum();loss.backward();op.step()
  for alpha in (0.,.025,.05,.1,.25,.5,1.):
   rr.alpha=alpha;opts[(reg,alpha)]=(metrics(rank(metric,rr,dev,'rerank'),dev[2]),rr)
  rr.alpha=1.0
 strength_rr=max(opts,key=lambda k:(opts[k][0]['mrr'],-k[1],k[0]));rr=opts[strength_rr][1];rr.alpha=strength_rr[1]
 a.out.mkdir(mode=0o700)
 weights=a.out/'retrieval-heads.safetensors';save_file({'metric.'+k:v.detach().contiguous() for k,v in metric.state_dict().items()}|{'rerank.'+k:v.detach().contiguous() for k,v in rr.state_dict().items()},str(weights))
 m2=Metric();m2.alpha=metric.alpha;r2=Rerank();r2.alpha=rr.alpha;re=load_file(str(weights));m2.load_state_dict({k.removeprefix('metric.'):v for k,v in re.items() if k.startswith('metric.')});r2.load_state_dict({k.removeprefix('rerank.'):v for k,v in re.items() if k.startswith('rerank.')});assert torch.allclose(rank(metric,rr,dev,'rerank'),rank(m2,r2,dev,'rerank'),atol=1e-6)
 report={'schema':'harwness.retrieval.metric-rerank/v1','corpus_sha256':sha(a.corpus),'harwness_revision':corpus['revision'],'base':REPO,'revision':REV,'license':'mit','base_manifest_sha256':a.manifest_sha,'source_sha256':sha(__file__),'weights_sha256':sha(weights),'metric_parameters':sum(v.numel() for v in metric.parameters()),'rerank_parameters':sum(v.numel() for v in rr.parameters()),'metric_dev':{str(k):x[0] for k,x in options.items()},'rerank_dev':{str(k):x[0] for k,x in opts.items()},'metric_reg':strength[0],'metric_alpha':strength[1],'rerank_reg':strength_rr[0],'rerank_alpha':strength_rr[1],'scores':{split:{mode:metrics(rank(metric,rr,x,mode),x[2]) for mode in ('baseline','metric','rerank')}|{'document_count':len(x[4]),'truncated_inputs':x[5]} for split,x in data.items()},'versions':{k:version(k) for k in ('torch','transformers','safetensors')},'enabled':False,'limitations':'30 public Harwness file families, 180 synthetic multilingual queries. Separate candidate pools by family; one manually designated target per query, not exhaustive relevance judgments. Frozen E5 plus dev-constrained residual metric and bounded top-3 lexical pair reranker; code- and query-distribution shift, no production claim or external transmission.'}
 (a.out/'receipt.json').write_text(json.dumps(report,indent=2)+'\n');print(json.dumps(report['scores']));print(json.dumps({k:report[k] for k in ('metric_parameters','rerank_parameters','weights_sha256')}))
if __name__=='__main__':main()
