use super::*;
use crate::{page::ReviewedPage, review::tests::{fixture, inputs}};
use harw_app_adapter::{Dialect, Snapshot, SourceRef, TextSlot, translation::Scope as SourceScope};
use harw_protocol::app_adapter::page::{PageProjection, ReaderPiece, source_digest, reader_source_digest};

#[test]
fn shared_request_and_result_compiler() -> Result<()> {
    for dialect in [Dialect::Browser, Dialect::Reader] {
        let (a, mut plan, scope) = inputs();
        plan.permissions = match dialect {
            Dialect::Browser => Access::AuthorizedSnapshot,
            Dialect::Reader => Access::VerifiedImport,
        };
        let request = &a.request;
        let mut snapshot = Snapshot {
            source: SourceRef { dialect, document: 7, revision: 4 },
            slots: vec![
                TextSlot { id: 77, text: "Café".into() },
                TextSlot { id: 18, text: "Yes".into() },
            ],
        };
        let reader = (dialect == Dialect::Reader).then_some(ReaderPiece {
            series: 9, work: 10, edition: 5, spine_occurrence: 1, paragraph: 1,
            utf8_range: (0, 8), chunker_version: 1,
        });
        let originals = match reader {
            Some(ref piece) => reader_source_digest(piece, 7, 4, [(77, "Café"), (18, "Yes")]),
            None => source_digest(7, 4, [(77, "Café"), (18, "Yes")]),
        }.ok_or(Error::Invalid)?;
        let projection = PageProjection {
            document: 7, revision: 4, slot_ids: vec![77, 18], originals,
            manifest: request.job_ref.manifest, source_hash: request.piece_ref.source_hash,
            protected_group: request.piece_ref.protected_group_digest, input: request.input_digest,
            projection: a.projection, route: request.budget_reservation.resolution,
        };
        let reviewed = match reader {
            Some(_) => ReviewedPage::capture_reader(&snapshot, &a, &projection,
                SourceScope::Reader { series: 9, work: 10, edition: 5 })?,
            None => ReviewedPage::capture(&snapshot, &a, &projection)?,
        };
        let mut stage = fixture(&a, &plan, &scope, false);
        stage.page = Some(&reviewed);
        let approved = stage.review_commitment()?;
        let live = LivePage { snapshot: &snapshot, projection: &projection, reader };
        assert!(PreparedTranslation::prepare(&stage, &live, [99; 32], 1).is_err());
        let prepared = PreparedTranslation::prepare(&stage, &live, approved, 1)?;
        let data: serde_json::Value = serde_json::from_str(prepared.input()).map_err(|_| Error::Invalid)?;
        assert_eq!(data, serde_json::json!({"source_locale":"en","target_locale":"de","values":["Café","Yes"]}));
        for invalid in [
            r#"{"values":["Kaffee"]}"#,
            r#"{"values":["Kaffee","Ja"],"slot_ids":[18,77]}"#,
            r#"{"values":["Kaffee","Ja"],"values":["Ja","Kaffee"]}"#,
            r#"{"values":["Kaffee","Ja"]} extra"#,
            r#"{"values":["", "Ja"]}"#,
        ] {
            assert!(prepared.bind_result(&stage, &live, 1, invalid).is_err());
        }
        let result = r#"{"values":["Kaffee","Ja"]}"#;
        let batch = prepared.bind_result(&stage, &live, 1, result)?;
        assert_eq!(batch.slots[0].id, 77);
        assert_eq!(batch.slots[1].id, 18);
        assert_eq!(batch.slots[0].text, "Kaffee");
        assert!(prepared.bind_result(&stage, &live, 100, result).is_err());
        let mut changed_scope = scope.clone();
        changed_scope.target_locale = "fr".into();
        let mut changed = fixture(&a, &plan, &changed_scope, false);
        changed.page = Some(&reviewed);
        assert!(prepared.bind_result(&changed, &live, 1, result).is_err());
        snapshot.slots.swap(0, 1);
        let stale = LivePage { snapshot: &snapshot, projection: &projection, reader };
        assert!(prepared.bind_result(&stage, &stale, 1, result).is_err());
    }
    Ok(())
}

#[test]
fn authenticated_browser_offer_is_bound_to_owner_source_locale_and_stage_review() -> Result<()> {
    use crate::page::ReviewedBrowserSource;
    use harw_protocol::app_adapter::page::offer::BrowserSourceOffer;
    let (a,mut plan,mut scope)=inputs();
    plan.permissions=Access::AuthorizedSnapshot;
    scope.source_locale="und".into();
    let r=&a.request;
    let projection=PageProjection{
        document:7,revision:4,slot_ids:vec![77,18],
        originals:source_digest(7,4,[(77,"Café"),(18,"Yes")]).ok_or(Error::Invalid)?,
        manifest:r.job_ref.manifest,source_hash:r.piece_ref.source_hash,
        protected_group:r.piece_ref.protected_group_digest,input:r.input_digest,
        projection:a.projection,route:r.budget_reservation.resolution,
    };
    let offer=||BrowserSourceOffer::capture(7,4,"de",[(77,"Café"),(18,"Yes")]).ok_or(Error::Invalid);
    let commitment=offer()?.commitment();
    assert!(ReviewedBrowserSource::capture(offer()?,[99;32],&scope,&a,&projection).is_err());
    let mut foreign_scope=scope.clone();foreign_scope.target_locale="fr".into();
    assert!(ReviewedBrowserSource::capture(offer()?,commitment,&foreign_scope,&a,&projection).is_err());
    foreign_scope=scope.clone();foreign_scope.source_locale="en".into();
    assert!(ReviewedBrowserSource::capture(offer()?,commitment,&foreign_scope,&a,&projection).is_err());
    let reordered=BrowserSourceOffer::capture(7,4,"de",[(18,"Yes"),(77,"Café")]).ok_or(Error::Invalid)?;
    let reordered_commitment=reordered.commitment();
    assert!(ReviewedBrowserSource::capture(reordered,reordered_commitment,&scope,&a,&projection).is_err());

    let source=ReviewedBrowserSource::capture(offer()?,commitment,&scope,&a,&projection)?;
    let snapshot=source.snapshot();
    let review=source.reviewed_page();
    let live=LivePage{snapshot,projection:&projection,reader:None};
    let mut stage=fixture(&a,&plan,&scope,false);stage.page=Some(review);
    let approved=stage.review_commitment()?;
    let old=ReviewedPage::capture(snapshot,&a,&projection)?;
    let mut legacy=fixture(&a,&plan,&scope,false);legacy.page=Some(&old);
    let old_commitment=legacy.review_commitment()?;
    assert_ne!(approved,old_commitment,"offer and legacy approvals must not be interchangeable");
    assert!(PreparedTranslation::prepare(&stage,&live,old_commitment,1).is_err());
    let prepared=PreparedTranslation::prepare(&stage,&live,approved,1)?;
    let data:serde_json::Value=serde_json::from_str(prepared.input()).map_err(|_|Error::Invalid)?;
    assert_eq!(data,serde_json::json!({"source_locale":"und","target_locale":"de","values":["Café","Yes"]}));
    let batch=prepared.bind_result(&stage,&live,1,r#"{"values":["Kaffee","Ja"]}"#)?;
    assert_eq!(batch.slots.iter().map(|slot|slot.id).collect::<Vec<_>>(),vec![77,18]);
    let mut changed_scope=scope.clone();changed_scope.target_locale="fr".into();
    let mut changed=fixture(&a,&plan,&changed_scope,false);changed.page=Some(review);
    assert!(PreparedTranslation::prepare(&changed,&live,approved,1).is_err());
    Ok(())
}

#[test]
fn browser_offer_transport_requires_exact_owner_scope_and_single_use() -> Result<()> {
    use crate::offer_custody::{OwnerOfferScope, PendingOffer, seal_candidate};
    use harw_protocol::app_adapter::page::offer::BrowserSourceOffer;
    use harw_secrets::{CryptoPolicy, DekWrapper, LocalHpkeDekWrapper, PublicHpkeDekWrapper};
    use secrecy::SecretBox;
    use aws_lc_rs::signature::{KeyPair, ML_DSA_65_SIGNING, PqdsaKeyPair};
    use harw_protocol::app_adapter::page::offer_transport::SealedBrowserOffer;
    use harw_protocol::app_adapter::companion::Association;
    let key=PqdsaKeyPair::from_seed(&ML_DSA_65_SIGNING,&[9;32]).map_err(|_|Error::Invalid)?;
    let other=PqdsaKeyPair::from_seed(&ML_DSA_65_SIGNING,&[8;32]).map_err(|_|Error::Invalid)?;
    let wrapper=LocalHpkeDekWrapper::new("fixture/owner",1,CryptoPolicy::strongest(),SecretBox::new(vec![6;32].into_boxed_slice())).map_err(|_|Error::Custody)?;
    let association=Association{gateway:"gateway".into(),gateway_key:[1;32],profile:"default".into(),host_epoch:1,
        tenant:"tenant".into(),user:"owner".into(),member_node:"phone".into(),member_key:[2;32],device:"device".into(),membership_revision:2,
        package:"test.browser".into(),uid:10001,android_user:0,instance:[3;32],current_certificate:[4;32],signer:[5;32],
        installation_key:harw_node_transport::node_key_fingerprint(key.public_key().as_ref()).ok_or(Error::Invalid)?,partition:[6;32],revision:3,intent_pin:[7;32],recipient_pin:[8;32]};
    let recipient=crate::delivery::recipient(&wrapper)?;
    let owner_pin=wrapper.public_wrap_pin().ok_or(Error::Custody)?;
    let public=PublicHpkeDekWrapper::from_pinned(wrapper.key_id(),wrapper.key_generation(),wrapper.policy(),wrapper.public_key_bytes().to_vec(),owner_pin).map_err(|_|Error::Custody)?;
    assert!(OwnerOfferScope::from_registered(&association,[2;32],association.recipient_pin,owner_pin).is_none());
    assert!(OwnerOfferScope::from_registered(&association,[2;32],recipient,[0;32]).is_none());
    let scope=OwnerOfferScope::from_registered(&association,[2;32],recipient,owner_pin).ok_or(Error::Invalid)?;
    let offer=||BrowserSourceOffer::capture(7,4,"de",[(77,"Café"),(18,"Yes")]).ok_or(Error::Invalid);
    let build=|pending:&PendingOffer, signing:&PqdsaKeyPair|->Result<SealedBrowserOffer>{
        let cipher=seal_candidate(pending.challenge(),&offer()?,&public)?;
        let mut signature=vec![0;3309];
        signing.sign(&cipher.signing_bytes(pending.challenge()).ok_or(Error::Invalid)?,&mut signature).map_err(|_|Error::Invalid)?;
        SealedBrowserOffer::new(pending.challenge(),cipher,signature).ok_or(Error::Invalid)
    };
    let pending=PendingOffer::issue(scope,key.public_key().as_ref().to_vec(),||Some(scope))?;
    assert_eq!(pending.challenge().recipient,owner_pin);
    let wire=build(&pending,&key)?.encode().ok_or(Error::Invalid)?;
    assert!(!wire.windows("Café".len()).any(|x|x=="Café".as_bytes()));
    let result=pending.open(SealedBrowserOffer::decode(&wire).ok_or(Error::Invalid)?,&wrapper,||Some(scope))?;
    assert_eq!(result.commitment(),offer()?.commitment());
    let next=PendingOffer::issue(scope,key.public_key().as_ref().to_vec(),||Some(scope))?;
    assert!(next.open(SealedBrowserOffer::decode(&wire).unwrap(),&wrapper,||Some(scope)).is_err());
    let pending=PendingOffer::issue(scope,key.public_key().as_ref().to_vec(),||Some(scope))?;
    let wrong=build(&pending,&other)?;
    assert!(pending.open(wrong,&wrapper,||Some(scope)).is_err());
    let pending=PendingOffer::issue(scope,key.public_key().as_ref().to_vec(),||Some(scope))?;
    let signed=build(&pending,&key)?;
    let stale=OwnerOfferScope::from_registered(&association,[3;32],recipient,owner_pin).ok_or(Error::Invalid)?;
    assert!(pending.open(signed,&wrapper,||Some(stale)).is_err());
    let pending=PendingOffer::issue(scope,key.public_key().as_ref().to_vec(),||Some(scope))?;
    let mut tampered=build(&pending,&key)?.encode().ok_or(Error::Invalid)?;
    let mut trailing=tampered.clone();trailing.push(0);assert!(SealedBrowserOffer::decode(&trailing).is_none());
    assert!(SealedBrowserOffer::decode(&tampered[..tampered.len()-1]).is_none());
    tampered[140]^=1;
    assert!(pending.open(SealedBrowserOffer::decode(&tampered).unwrap(),&wrapper,||Some(scope)).is_err());
    let pending=PendingOffer::issue(scope,key.public_key().as_ref().to_vec(),||Some(scope))?;
    let other_wrapper=LocalHpkeDekWrapper::new("fixture/owner",1,CryptoPolicy::strongest(),SecretBox::new(vec![5;32].into_boxed_slice())).map_err(|_|Error::Custody)?;
    assert_eq!(crate::delivery::recipient(&other_wrapper)?,recipient);
    let other_pin=other_wrapper.public_wrap_pin().ok_or(Error::Custody)?;
    assert_ne!(other_pin,owner_pin);
    let wrong_public=PublicHpkeDekWrapper::from_pinned(other_wrapper.key_id(),other_wrapper.key_generation(),other_wrapper.policy(),other_wrapper.public_key_bytes().to_vec(),other_pin).map_err(|_|Error::Custody)?;
    assert!(seal_candidate(pending.challenge(),&offer()?,&wrong_public).is_err(),"same label but substituted key must be denied before sealing");
    assert!(!scope.recipient_matches(&other_wrapper));
    assert!(scope.recipient_matches(&wrapper));
    let signed=build(&pending,&key)?;
    assert!(pending.open(signed,&other_wrapper,||Some(scope)).is_err());
    let pending=PendingOffer::issue(scope,key.public_key().as_ref().to_vec(),||Some(scope))?;
    let signed=build(&pending,&key)?;let calls=std::cell::Cell::new(0);
    assert!(pending.open(signed,&wrapper,||{let n=calls.get();calls.set(n+1);(n==0).then_some(scope)}).is_err());
    Ok(())
}
