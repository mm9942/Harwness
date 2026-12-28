//! Local experimental parity harness using actual Harwness rank functions.
//! Input is the private fixed fixture generated from the pinned E5/weights.
#[path="../../harw-lens-rank/src/rerank.rs"]
mod rerank;
pub use rerank::rerank_prefix;
#[path="../../harw-lens-rank/src/adaptive.rs"]
mod adaptive;
use adaptive::{ResidualMetric,LexicalReranker,E5_WIDTH,RESIDUAL_RANK};
use std::io::{Cursor,Read};
fn u32(c:&mut Cursor<Vec<u8>>)->u32 {let mut b=[0;4];c.read_exact(&mut b).unwrap();u32::from_le_bytes(b)}
fn floats(c:&mut Cursor<Vec<u8>>,n:usize)->Vec<f32>{(0..n).map(|_|f32::from_bits(u32(c))).collect()}
fn main(){
 let p=std::env::args().nth(1).expect("fixture path");
 assert!(std::fs::metadata(&p).unwrap().len()<1_000_000);
 let mut c=Cursor::new(std::fs::read(p).unwrap());let mut magic=[0;8];c.read_exact(&mut magic).unwrap();assert_eq!(&magic,b"HRWRET01");
 let alpha=floats(&mut c,2);let n=E5_WIDTH*RESIDUAL_RANK;
 let m=ResidualMetric::new(floats(&mut c,n),floats(&mut c,n),alpha[0]).expect("weights");
 let r=LexicalReranker::new(floats(&mut c,3).try_into().unwrap(),alpha[1]).expect("reranker");
 let nq=u32(&mut c) as usize;let nd=u32(&mut c) as usize;assert_eq!((nq,nd),(36,6));
 let q=floats(&mut c,nq*E5_WIDTH);let d=floats(&mut c,nd*E5_WIDTH);let zq=floats(&mut c,nq*E5_WIDTH);let zd=floats(&mut c,nd*E5_WIDTH);
 let lex=floats(&mut c,nq*nd*3);let s=floats(&mut c,nq*nd);let rs=floats(&mut c,nq*nd);
 assert_eq!(c.position(),c.get_ref().len() as u64);
 let mut max_vec=0_f32; let mut max_score=0_f32;
 let transform=|rows:&[f32]| rows.chunks_exact(E5_WIDTH).map(|x|m.transform(x).unwrap()).collect::<Vec<_>>();
 let aq=transform(&q);let ad=transform(&d);
 for (a,b) in aq.iter().flatten().zip(&zq).chain(ad.iter().flatten().zip(&zd)){max_vec=max_vec.max((a-b).abs());}
 assert!(max_vec<2e-5);
 let mut matched=0;
 for i in 0..nq {
  let mut scores=Vec::new();
  for j in 0..nd {
   let cosine=aq[i].iter().zip(ad[j]).map(|(&x,y)|f64::from(x)*f64::from(y)).sum::<f64>() as f32;
   let ix=i*nd+j;let actual=r.score(cosine,lex[ix*3..ix*3+3].try_into().unwrap()).unwrap();
   max_score=max_score.max((cosine-s[ix]).abs()).max((actual-rs[ix]).abs());
   scores.push((j,cosine,lex[ix*3..ix*3+3].try_into().unwrap()));
  }
  scores.sort_by(|x,y|y.1.total_cmp(&x.1));let mut prefix=scores[..3].iter().map(|x|x.0).collect::<Vec<_>>();
  let f=scores[..3].iter().map(|x|(x.1,x.2)).collect::<Vec<_>>();
  assert!(r.rerank(&mut prefix,&f));
  let mut expected=(0..nd).collect::<Vec<_>>();expected.sort_by(|&x,&y|s[i*nd+y].total_cmp(&s[i*nd+x]));expected.truncate(3);expected.sort_by(|&x,&y|rs[i*nd+y].total_cmp(&rs[i*nd+x]));
  assert_eq!(prefix,expected);
  matched+=1;
 }
 assert!(max_score<2e-5);
 println!("actual trained model parity: vectors={} pairs={} ordered prefixes={} max_vector_error={} max_score_error={}",nq+nd,nq*nd,matched,max_vec,max_score);
}
