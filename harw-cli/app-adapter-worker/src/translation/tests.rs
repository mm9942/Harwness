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
