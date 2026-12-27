use harw_app_adapter::private_job::{Access, Evidence, Frontier, JobPlan, JobRef, PieceRef,
                                    Purpose, Retention};
use harw_secrets::{CryptoPolicy, LocalHpkeDekWrapper};
use harw_translation_memory::*;
use sha2::{Digest as _, Sha256};

fn scope() -> Scope {
    Scope { owner:1, device:2, profile:3, series:Some(4), work:5, edition:6,
        source_revision:1, incarnation:1, source_locale:"ja".into(), target_locale:"de".into() }
}
fn piece(edition: u64, paragraph: u64) -> PieceRef {
    PieceRef { source_revision:1, edition_or_work:edition, chapter_or_spine_occurrence:1,
        paragraph, utf8_range:(0,3), protected_group_digest:[9;32],
        source_hash:Sha256::digest("灯".as_bytes()).into(), chunker_version:1 }
}
fn plan(edition: u64) -> JobPlan {
    JobPlan { owner:1, purpose:Purpose::TranslationOnly, manifest_digest:[1;32],
        ordered_piece_refs:(1..=3).map(|i|piece(edition,i)).collect(), graph_revision:7,
        role_resolutions:Default::default(), limits:[2;32], permissions:Access::VerifiedImport,
        retention:Retention { curated:true, sidecar:false }, expires_at:100 }
}
fn grant<'a>(plan:&'a JobPlan, s:&'a Scope, i:usize) -> Grant<'a> {
    Grant { plan, scope:s, job:JobRef {owner:1,job:42,manifest:[1;32]},
        evidence:Evidence {host_jobs:true, encrypted_store:true,key_lifecycle:true,approved:true},
        opted_in:true, subject:8, sense:9, target:plan.ordered_piece_refs[i],
        graph_revision:7, expires_at:90 }
}
fn decision() -> Decision {
    Decision { subject:8, sense:9, piece:piece(6,2), span:(0,3), expires_at:50, locked:true,
        fact:Fact::Term { surface:"灯".into(), rendering:"Akari".into() } }
}
fn wrapper() -> LocalHpkeDekWrapper {
    LocalHpkeDekWrapper::new("fixture/translation",1,CryptoPolicy::strongest(),
        secrecy::SecretBox::new(vec![7;32].into_boxed_slice())).unwrap()
}

#[test]
fn exact_utf8_cas_spoilers_and_purge() {
    let s=scope();
    let p=plan(6);
    let db=rusqlite::Connection::open_in_memory().unwrap();
    let key=wrapper();
    let mut store=SqliteCustody::attach(&db,[3;32],s.clone()).unwrap();
    let mut m=Memory::new(&mut store,&key,s.clone()).unwrap();
    let g=grant(&p,&s,1);
    let mut bad=decision();
    bad.span=(0,1);
    assert_eq!(m.confirm(&g,Head::EMPTY,1,Review::UserCorrection,bad,"灯"),Err(Error::Invalid));
    let h=m.confirm(&g,Head::EMPTY,1,Review::UserCorrection,decision(),"灯").unwrap();
    assert_eq!(m.confirm(&g,Head::EMPTY,1,Review::UserCorrection,decision(),"灯"),Err(Error::Conflict));
    let mut changed=decision();
    changed.locked=false;
    changed.fact=Fact::AgeAtEvent { years:17,event:2 };
    assert_eq!(m.confirm(&g,h,1,Review::Confirm,changed,"灯"),Err(Error::Conflict));
    let dest=grant(&p,&s,2);
    let read=|m:&Memory<'_,SqliteCustody<'_>>, n, t| {
        m.lookup(&dest,h,t,dest.target,8,9,Frontier::Reader{confirmed:n},None)
    };
    assert!(read(&m,1,1).unwrap().is_none());
    assert!(read(&m,2,1).unwrap().unwrap().locked);
    assert!(read(&m,2,50).unwrap().is_none());
    assert!(m.lookup(&g,h,1,g.target,8,9,Frontier::Reader{confirmed:3},None).unwrap().is_none());
    assert!(m.lookup(&dest,h,1,dest.target,8,9,
        Frontier::Job{validated:2,granted:false},None).is_err());
    let h2=m.purge(h,51).unwrap();
    assert_eq!(h2.revision,2);
    let tomb=m.forget(h2).unwrap();
    assert!(matches!(m.confirm(&g,tomb,52,Review::UserCorrection,
        Decision { expires_at:70,..decision() },"灯"),Err(Error::Stale)));
    assert!(store.load(&s).unwrap().1.is_none());
}

#[test]
fn encrypted_reopen_exact_link_and_tamper_rejection() {
    let s=scope();
    let p=plan(6);
    let db=rusqlite::Connection::open_in_memory().unwrap();
    let key=wrapper();
    let mut store=SqliteCustody::attach(&db,[3;32],s.clone()).unwrap();
    let h=Memory::new(&mut store,&key,s.clone()).unwrap().confirm(
        &grant(&p,&s,1),Head::EMPTY,1,Review::UserCorrection,decision(),"灯").unwrap();
    let payload=store.load(&s).unwrap().1.unwrap();
    assert!(!payload.windows(5).any(|w|w==b"Akari"));
    let mut reopened=SqliteCustody::attach(&db,[3;32],s.clone()).unwrap();
    let m=Memory::new(&mut reopened,&key,s.clone()).unwrap();
    let t=Scope {work:50,edition:60,..s.clone()};
    let next=plan(60);
    let g=grant(&next,&t,0);
    let mut link=Link {source:s.clone(),target:t.clone(),witness:piece(6,2),
        approved_revision:1,destination:g.target,graph_revision:7,approved_prior:true,
        source_opted_in:true,expires_at:30,operation:g.job,confirmed_read:true};
    let lookup=|l:&Link| m.lookup(&g,h,2,g.target,8,9,Frontier::Reader{confirmed:0},Some(l));
    assert!(lookup(&link).unwrap().is_some());
    link.source_opted_in=false;
    assert!(matches!(lookup(&link),Err(Error::Denied)));
    link.source_opted_in=true;
    link.target.series=Some(999);
    assert!(lookup(&link).is_err());
    link.target=t.clone();
    db.execute("UPDATE translation_sealed_v1 SET payload=x'00'",[]).unwrap();
    assert!(matches!(lookup(&link),Err(Error::Custody)));
}
