//! Local comparison of the reviewed translation with the worker assignment.
//! This is not proof of consent. Only the live owner effect can issue a permit.
use super::Stage;
use harw_app_adapter::private_job::{Access, Digest, Purpose, Role};
use harw_translation_memory::{Error, Result};

impl Stage<'_> {
    /// Bind the reviewed values independently of the later store lease.
    /// The coordinator checks the actual job ID, epoch and token separately.
    pub fn review_commitment(&self) -> Result<Digest> {
        let a = self.admission;
        let p = &a.principal;
        let r = &a.request;
        let s = &r.piece_ref;
        let b = &r.budget_reservation;
        let g = &self.grant;
        let plan = g.plan;
        let access = match plan.permissions {
            Access::AuthorizedSnapshot => 1_u8,
            Access::VerifiedImport => 2,
            Access::Denied => return Err(Error::Denied),
        };
        if plan.purpose != Purpose::TranslationOnly || r.role != Role::Translate
            || b.role != r.role || !b.price_verified || b.operation_id != r.operation_id
            || r.job_ref != self.job || g.job != self.job || g.target != *s
            || g.scope != self.scope || g.graph_revision != plan.graph_revision
            || p.owner != self.job.owner || plan.owner != p.owner
            || plan.manifest_digest != self.job.manifest
            || plan.role_resolutions.get(&r.role) != Some(&b.resolution)
            || g.opted_in && !plan.retention.curated
        {
            return Err(Error::Denied);
        }
        // Fixed-order tuples avoid hashing Rust layout, map order or Debug strings.
        if let Some(page) = self.page { page.check_scope(a, self.scope)?; }
        let reviewed = (
            self.page.map(|p| p.projection()),
            (&p.package, p.signing_lineage, p.uid, p.tenant, p.workspace, p.device,
                p.installation, p.profile, p.owner, p.channel_epoch, a.grant_epoch),
            (self.job.job, self.job.manifest, r.operation_id, r.input_digest,
                r.dependency_stamps, r.permit_ref, r.deadline, a.projection),
            (s.source_revision, s.edition_or_work, s.chapter_or_spine_occurrence,
                s.paragraph, s.utf8_range, s.protected_group_digest, s.source_hash,
                s.chunker_version),
            (b.id, b.resolution, b.attempt, b.capacity, a.ceiling.tokens, a.ceiling.micros),
            (access, plan.graph_revision, plan.limits, plan.expires_at,
                plan.retention.curated, plan.retention.sidecar),
            (g.scope, g.opted_in, g.subject, g.sense, g.expires_at),
        );
        let bytes = zeroize::Zeroizing::new(
            serde_json::to_vec(&reviewed).map_err(|_| Error::Invalid)?,
        );
        Ok(blake3::derive_key("harwness.app-adapter.reviewed-translation.v1", &bytes))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use harw_app_adapter::private_job::{
        Evidence, JobPlan, JobRef, PieceRef, Reservation, Retention, StageRequest,
    };
    use harw_app_adapter_host::{Admission, Cost, Principal};
    use harw_translation_memory::{Grant, Scope};

    #[test]
    fn reviewed_values_cannot_be_replaced_under_a_live_claim() -> Result<()> {
        let job = JobRef { owner: 1, job: 2, manifest: [3; 32] };
        let piece = PieceRef {
            source_revision: 4, edition_or_work: 5, chapter_or_spine_occurrence: 1,
            paragraph: 1, utf8_range: (0, 8), protected_group_digest: [6; 32],
            source_hash: [7; 32], chunker_version: 1,
        };
        let scope = Scope {
            owner: 1, device: 8, profile: 9, series: None, work: 10, edition: 5,
            source_revision: 4, incarnation: 1, source_locale: "en".into(),
            target_locale: "de".into(),
        };
        let plan = JobPlan {
            owner: 1, purpose: Purpose::TranslationOnly, manifest_digest: job.manifest,
            ordered_piece_refs: vec![piece], graph_revision: 1,
            role_resolutions: [(Role::Translate, [11; 32])].into(), limits: [12; 32],
            permissions: Access::VerifiedImport,
            retention: Retention { curated: true, sidecar: false }, expires_at: 100,
        };
        let mut admission = Admission {
            principal: Principal {
                package: "test.reader".into(), signing_lineage: [13; 32], uid: 1,
                tenant: 1, workspace: 1, device: 8, installation: 1, profile: 9,
                owner: 1, channel_epoch: 1,
            },
            request: StageRequest {
                job_ref: job, claim_epoch: 1, piece_ref: piece, role: Role::Translate,
                operation_id: 1, input_digest: [14; 32], dependency_stamps: [15; 32],
                permit_ref: 1, deadline: 50,
                budget_reservation: Reservation {
                    id: 1, role: Role::Translate, resolution: [11; 32],
                    operation_id: 1, attempt: 1, capacity: [1; 5], price_verified: true,
                },
            },
            projection: [16; 32], grant_epoch: 1, ceiling: Cost { tokens: 64, micros: 10 },
        };
        let digest = |a: &Admission, opted_in| Stage {
            page: None, admission: a, job, claim_epoch: 1, scope: &scope,
            grant: Grant {
                plan: &plan, job, scope: &scope, target: piece, graph_revision: 1,
                expires_at: 80, opted_in, subject: 1, sense: 1,
                evidence: Evidence {
                    host_jobs: true, encrypted_store: true, key_lifecycle: true, approved: true,
                },
            },
        }.review_commitment();
        check_settlement_guards(&admission)?;
        check_page_result(&admission, &scope)?;
        let reviewed = digest(&admission, false)?;
        assert_ne!(reviewed, digest(&admission, true)?);
        admission.ceiling.micros += 1;
        assert_ne!(reviewed, digest(&admission, false)?);
        admission.ceiling.micros -= 1;
        admission.projection = [17; 32];
        assert_ne!(reviewed, digest(&admission, false)?);
        admission.projection = [16; 32];
        admission.request.budget_reservation.resolution = [18; 32];
        assert_eq!(digest(&admission, false), Err(Error::Denied));
        Ok(())
    }

    fn check_settlement_guards(admission: &Admission) -> Result<()> {
        use crate::delivery::check_receipt;
        use harw_app_adapter::private_job::{Charge, PieceReceipt, State};
        let r = &admission.request;
        let mut receipt = PieceReceipt {
            job_ref: r.job_ref, piece_ref: r.piece_ref, operation_id: r.operation_id,
            attempt_id: r.budget_reservation.attempt, claim_epoch: r.claim_epoch,
            dependency_digest: r.dependency_stamps,
            execution_digest: r.budget_reservation.resolution,
            projection_digest: admission.projection, result_digest: [20; 32],
            usage: Some(0), charge_state: Charge::Reported, state: State::Committed,
        };
        check_receipt(admission, &receipt)?;
        receipt.usage = Some(admission.ceiling.tokens);
        check_receipt(admission, &receipt)?;
        receipt.usage = None;
        assert_eq!(check_receipt(admission, &receipt), Err(Error::Denied));
        receipt.usage = Some(admission.ceiling.tokens + 1);
        assert_eq!(check_receipt(admission, &receipt), Err(Error::Denied));
        receipt.usage = Some(1);
        receipt.charge_state = Charge::NotSent;
        assert_eq!(check_receipt(admission, &receipt), Err(Error::Denied));
        receipt.charge_state = Charge::Reported;
        receipt.result_digest = [0; 32];
        assert_eq!(check_receipt(admission, &receipt), Err(Error::Denied));
        Ok(())
    }

    fn check_page_result(a: &Admission, memory: &Scope) -> Result<()> {
        use crate::page::ReviewedPage;
        use harw_app_adapter::{Dialect, Snapshot, SourceRef, TextSlot,
            private_job::{Charge, StageResult, State, Value}};
        use harw_app_adapter_host::VerifiedOutput;
        let mut snapshot = Snapshot {
            source: SourceRef { dialect: Dialect::Browser, document: 7, revision: 4 },
            slots: vec![
                TextSlot { id: 77, text: "Yes".into() },
                TextSlot { id: 18, text: "Yes".into() },
            ],
        };
        use harw_protocol::app_adapter::page::{PageProjection, source_digest};
        let request = &a.request;
        let approved = PageProjection {
            document: 7, revision: 4, slot_ids: vec![77, 18],
            originals: source_digest(7, 4, [(77, "Yes"), (18, "Yes")]).ok_or(Error::Invalid)?,
            manifest: request.job_ref.manifest, source_hash: request.piece_ref.source_hash,
            protected_group: request.piece_ref.protected_group_digest, input: request.input_digest,
            projection: a.projection, route: request.budget_reservation.resolution,
        };
        let page = ReviewedPage::capture(&snapshot, a, &approved)?;
        snapshot.source.document = 8;
        assert!(ReviewedPage::capture(&snapshot, a, &approved).is_err());
        snapshot.source.document = 7;
        snapshot.slots[1].text = "No".into();
        assert!(ReviewedPage::capture(&snapshot, a, &approved).is_err());
        snapshot.slots[1].text = "Yes".into();
        let mut wrong_route = approved.clone();
        wrong_route.route = [99; 32];
        assert!(ReviewedPage::capture(&snapshot, a, &wrong_route).is_err());
        assert!(page.bind_literals(vec!["Ja".into()]).is_err());
        let batch = page.bind_literals(vec!["Ja".into(), "Doch".into()])?;
        assert_eq!(batch.slots[0].id, 77);
        assert_eq!(batch.slots[1].id, 18);
        let output = VerifiedOutput {
            actual: Cost { tokens: 2, micros: 1 },
            digest: batch.digest().ok_or(Error::Invalid)?,
            result: StageResult {
                operation_id: a.request.operation_id, status: State::Verified,
                bounded_value: Value::ValidatedBatchRef(42),
                witnesses: vec![a.request.piece_ref],
                actual_resolution_stamp: Some(a.request.budget_reservation.resolution),
                usage: Some(2), charge_state: Charge::Reported,
            },
        };
        let _settled = page.open_settled(a, &output, |id| {
            assert_eq!(id, 42);
            Ok(batch)
        })?;
        assert!(page.open_settled(a, &output, |_| {
            page.bind_literals(vec!["Doch".into(), "Ja".into()])
        }).is_err());
        snapshot.source.revision += 1;
        assert!(ReviewedPage::capture(&snapshot, a, &approved).is_err());
        snapshot.source.revision -= 1;
        use harw_app_adapter::translation::Scope as SourceScope;
        use harw_protocol::app_adapter::page::{ReaderPiece, reader_source_digest};
        let scope = SourceScope::Reader { series: 9, work: 10, edition: 5 };
        let piece = ReaderPiece {
            series: 9, work: 10, edition: 5, spine_occurrence: 1, paragraph: 1,
            utf8_range: (0, 8), chunker_version: 1,
        };
        let reader = PageProjection {
            originals: reader_source_digest(&piece, 7, 4, [(77, "Yes"), (18, "Yes")])
                .ok_or(Error::Invalid)?,
            ..approved.clone()
        };
        assert!(ReviewedPage::capture_reader(&snapshot, a, &reader, scope).is_err());
        snapshot.source.dialect = Dialect::Reader;
        assert!(ReviewedPage::capture(&snapshot, a, &approved).is_err());
        assert!(ReviewedPage::capture_reader(&snapshot, a, &approved, scope).is_err());
        let capture = ReviewedPage::capture_reader(&snapshot, a, &reader, scope)?;
        capture.check_scope(a, memory)?;
        let mut changed = memory.clone();
        changed.work += 1;
        assert!(capture.check_scope(a, &changed).is_err());
        assert!(ReviewedPage::capture_reader(&snapshot, a, &reader,
            SourceScope::Reader { series: 9, work: 10, edition: 6 }).is_err());
        let batch = capture.bind_literals(vec!["Ja".into(), "Doch".into()])?;
        assert!(capture.open_settled(a, &output, |_| Ok(batch)).is_err());
        let batch = capture.bind_literals(vec!["Ja".into(), "Doch".into()])?;
        let reader_output = VerifiedOutput {
            digest: batch.digest().ok_or(Error::Invalid)?, ..output
        };
        let _settled = capture.open_settled(a, &reader_output, |_| Ok(batch))?;
        snapshot.slots.swap(0, 1);
        assert!(ReviewedPage::capture_reader(&snapshot, a, &reader, scope).is_err());
        Ok(())
    }
}
