use harw_frontend_ir::{document::{compile_document,Limits,Measure},live::{Snapshot,DocumentRevision,Slot,Role,Error}};
fn doc(n:usize)->Snapshot{Snapshot{document:DocumentRevision{surface:"tab".into(),navigation:"visit".into(),epoch:1,revision:1},slots:(1..=n).map(|id|Slot{id:id as u64,group:id as u64,role:Role::Prose,source_digest:[(id%255+1) as u8;32]}).collect()}}
#[test]
fn ordinary_document_is_one_model_call_not_16_slot_chunks(){
 let d=doc(96);let sizes=vec![Measure{input:20,output:22};96];let p=compile_document(d.clone(),&sizes,Limits::from_model(Some(64_000),Some(8_000))).unwrap();
 assert_eq!(p.batches().len(),1);assert_eq!(p.batches()[0].range,0..96);
 assert_eq!(p.compile(&d,vec!["Deutsch".into();96]).unwrap().literals.len(),96);
}
#[test]
fn actual_budget_partitions_without_breaking_group(){
 let mut d=doc(8);d.slots[2].group=2;d.slots[3].group=2;
 let sizes=vec![Measure{input:100,output:100};8];let p=compile_document(d.clone(),&sizes,Limits::from_model(Some(8_000),Some(400))).unwrap();
 assert_eq!(p.batches().iter().map(|b|b.range.clone()).collect::<Vec<_>>(),[0..1,1..4,4..7,7..8]);
 let mut changed=d.clone();changed.slots[0].source_digest=[8;32];assert_eq!(p.compile(&changed,vec!["A".into();8]),Err(Error::Stale));
 assert_eq!(p.compile(&d,vec!["A".into();7]),Err(Error::Coverage));
}
#[test]
fn insufficient_model_window_or_single_group_is_denied_not_silently_truncated(){
 let mut d=doc(2);d.slots[1].group=1;
 let sizes=vec![Measure{input:100,output:200};2];
 assert!(compile_document(d.clone(),&sizes,Limits::from_model(Some(8_000),Some(400))).is_err());
 assert!(compile_document(d,&sizes,Limits::from_model(Some(400),Some(100))).is_err());
}
