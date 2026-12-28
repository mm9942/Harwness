//! Local comparison of the reviewed translation with the worker assignment.
//! This is not proof of consent. Only the live owner effect can issue a permit.
use super::Stage;
use harw_app_adapter::private_job::{Access, Digest, Purpose, Role};
use harw_translation_memory::{Error, Result};

/// permits_prior uses manifest positions, while check_stage only verifies
/// membership. Bind every piece in order, including pieces other than the
/// target. Fixed-width fields avoid allocating a second copy of the book.
fn piece_order(pieces: &[harw_app_adapter::private_job::PieceRef]) -> Digest {
    let mut hash = blake3::Hasher::new_derive_key("harwness.app-adapter.piece-order.v1");
    for piece in pieces {
        hash.update(&piece.source_revision.to_le_bytes());
        hash.update(&piece.edition_or_work.to_le_bytes());
        hash.update(&piece.chapter_or_spine_occurrence.to_le_bytes());
        hash.update(&piece.paragraph.to_le_bytes());
        hash.update(&piece.utf8_range.0.to_le_bytes());
        hash.update(&piece.utf8_range.1.to_le_bytes());
        hash.update(&piece.protected_group_digest);
        hash.update(&piece.source_hash);
        hash.update(&piece.chunker_version.to_le_bytes());
    }
    *hash.finalize().as_bytes()
}

impl Stage<'_> {
    /// The authenticated owner freezes this digest when the user reviews one
    /// assertion. An approval for the stage alone cannot authorize a fact.
    /// The slot's source hash plus its absolute subrange identifies the quote.
    pub fn fact_commitment(
        &self,
        receipt: &harw_app_adapter::private_job::PieceReceipt,
        slot: &harw_translation_memory::review::SourceSlot,
        review: &harw_translation_memory::Review,
        decision: &harw_translation_memory::Decision,
    ) -> Result<Digest> {
        let page = self.page.ok_or(Error::Denied)?;
        crate::delivery::check_receipt(self.admission, receipt)?;
        let piece = self.admission.request.piece_ref;
        if !self.grant.opted_in || !page.projection().slot_ids.contains(&slot.id)
            || slot.source_hash == [0; 32] || decision.piece != piece
            || decision.subject != self.grant.subject || decision.sense != self.grant.sense
            || slot.span.0 < piece.utf8_range.0 || slot.span.1 > piece.utf8_range.1
            || decision.span.0 < slot.span.0 || decision.span.1 > slot.span.1
            || decision.span.0 >= decision.span.1
        {
            return Err(Error::Denied);
        }
        let mode = match review {
            harw_translation_memory::Review::Confirm => 1_u8,
            harw_translation_memory::Review::UserCorrection => 2,
        };
        let assertion = (
            self.review_commitment()?, receipt.claim_epoch, receipt.result_digest, receipt.usage,
            slot, mode, decision.subject, decision.sense, &decision.fact, decision.span,
            decision.expires_at, decision.locked,
        );
        let bytes = zeroize::Zeroizing::new(
            serde_json::to_vec(&assertion).map_err(|_| Error::Invalid)?,
        );
        Ok(blake3::derive_key("harwness.app-adapter.reviewed-fact.v1", &bytes))
    }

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
            piece_order(&plan.ordered_piece_refs),
            (access, plan.graph_revision, plan.limits, plan.expires_at,
                plan.retention.curated, plan.retention.sidecar),
            (g.scope, g.opted_in, g.subject, g.sense, g.expires_at),
        );
        let bytes = zeroize::Zeroizing::new(
            serde_json::to_vec(&reviewed).map_err(|_| Error::Invalid)?,
        );
        let original=blake3::derive_key("harwness.app-adapter.reviewed-translation.v2", &bytes);
        // Retain the exact old v2 commitment for pre-offer Browser/Reader
        // paths. A new authenticated offer cannot inherit a legacy grant.
        if let Some(offer)=self.page.and_then(|page|page.offer_commitment()){
            let mut input=[0u8;64];
            input[..32].copy_from_slice(&original);input[32..].copy_from_slice(&offer);
            Ok(blake3::derive_key("harwness.app-adapter.reviewed-browser-offer.v3",&input))
        }else{Ok(original)}
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use harw_app_adapter::private_job::{
        Evidence, JobPlan, JobRef, PieceRef, Reservation, Retention, StageRequest,
    };
    use harw_app_adapter_host::{Admission, Cost, Principal};
    use harw_translation_memory::{Grant, Scope};

    pub(crate) fn inputs() -> (Admission, JobPlan, Scope) {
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
        let admission = Admission {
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
        (admission, plan, scope)
    }

    pub(crate) fn fixture<'a>(
        a: &'a Admission, plan: &'a JobPlan, scope: &'a Scope, opted_in: bool,
    ) -> Stage<'a> {
        let job = a.request.job_ref;
        Stage {
            page: None, admission: a, job, claim_epoch: 1, scope,
            grant: Grant {
                plan, job, scope, target: a.request.piece_ref, graph_revision: 1,
                expires_at: 80, opted_in, subject: 1, sense: 1,
                evidence: Evidence {
                    host_jobs: true, encrypted_store: true, key_lifecycle: true, approved: true,
                },
            },
        }
    }

    #[test]
    fn review_binds_prior_context_even_with_unchanged_manifest_and_graph() -> Result<()> {
        use harw_app_adapter::private_job::Frontier;
        let (mut admission, mut plan, scope) = inputs();
        admission.request.piece_ref.paragraph = 2;
        let target = admission.request.piece_ref;
        plan.ordered_piece_refs[0] = target;
        let other = PieceRef { paragraph: 1, source_hash: [20; 32], ..target };
        plan.ordered_piece_refs.push(other);
        let prior = |plan: &JobPlan| plan.permits_prior(
            Purpose::TranslationOnly, &other, &target, Frontier::Reader { confirmed: 1 },
        );
        let digest = |plan: &JobPlan| {
            let stage = fixture(&admission, plan, &scope, true);
            stage.check_translation(1)?;
            stage.review_commitment()
        };
        let original = digest(&plan)?;
        assert!(!prior(&plan));
        plan.ordered_piece_refs.swap(0, 1);
        assert!(prior(&plan));
        assert_ne!(original, digest(&plan)?);
        plan.ordered_piece_refs.swap(0, 1);
        assert_eq!(original, digest(&plan)?);
        // Even with the same positions and target, another source at the
        // same paragraph must not inherit this approval.
        plan.ordered_piece_refs[1].source_hash = [21; 32];
        assert_ne!(original, digest(&plan)?);
        Ok(())
    }

    #[test]
    fn reviewed_facts_share_the_settled_graph_and_source_order() -> Result<()> {
        let (admission, mut root_plan, scope) = inputs();
        let (_, mut plan, _) = inputs();
        let other = PieceRef { paragraph: 2, ..admission.request.piece_ref };
        root_plan.ordered_piece_refs.push(other);
        plan.ordered_piece_refs.push(other);
        let root = fixture(&admission, &root_plan, &scope, true);
        root.check(1)?;
        let check = |plan: &JobPlan| {
            let mut fact = fixture(&admission, plan, &scope, true);
            fact.grant.graph_revision = plan.graph_revision;
            fact.grant.subject = 2;
            fact.grant.sense = 3;
            fact.grant.expires_at = 60;
            // Each fact is valid on its own, including under the other
            // graph. Only the association with the root can reject it.
            assert_eq!(fact.check(1), Ok(()));
            root.check_fact_stage(&fact, 1)
        };
        check(&plan)?;
        plan.graph_revision += 1;
        assert_eq!(check(&plan), Err(Error::Denied));
        plan.graph_revision -= 1;
        plan.ordered_piece_refs.swap(0, 1);
        assert_eq!(check(&plan), Err(Error::Denied));
        plan.ordered_piece_refs.swap(0, 1);
        check(&plan)
    }

    #[test]
    fn reviewed_values_cannot_be_replaced_under_a_live_claim() -> Result<()> {
        let (mut admission, plan, scope) = inputs();
        let digest = |a: &Admission, opted_in| fixture(a, &plan, &scope, opted_in).review_commitment();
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

    // Exercise the real Bridge, including both re-authorizations after the
    // owner's invocation. The fixture has no transport or provider.
    #[test]
    fn disconnect_prevents_invoke_but_preserves_authorized_settlement() -> Result<()> {
        use crate::execution::Boundary;
        use harw_app_adapter::Error as AppError;
        use harw_app_adapter::private_job::{Charge, PieceReceipt, StageResult, State, Value};
        use harw_app_adapter_host::{Authority, VerifiedOutput};
        use crate::execution::settlement::{Dispatch, Opened, Readback};
        use harw_job_core::{Budget, Job, JobKind, JobScope, RetryPolicy, StoredJob, WorkId};
        use harw_types::{ApprovalActor, TenantId, WorkspaceId};
        use jiff::{SignedDuration, Timestamp};
        use std::cell::Cell;
        type Call<T> = std::result::Result<T, AppError>;

        struct Owner<'a> {
            approved: &'a Admission,
            tick: &'a Cell<u64>,
            reserved: &'a Cell<bool>,
            calls: &'a Cell<u8>,
            settlements: u8,
        }
        impl Authority for Owner<'_> {
            type Caller = ();
            type Grant = ();
            fn now(&self) -> u64 { self.tick.get() }
            fn bind(&mut self, _: &()) -> Call<(Principal, JobRef, Cost)> {
                let a = self.approved;
                Ok((a.principal.clone(), a.request.job_ref, a.ceiling))
            }
            fn authorize(&mut self, _: &(), _: &()) -> Call<Admission> {
                Ok(self.approved.clone())
            }
            fn reserve(&mut self, _: &Admission) -> Call<()> {
                assert!(!self.reserved.replace(true));
                Ok(())
            }
            fn invoke_once(&mut self, a: &Admission) -> Call<VerifiedOutput> {
                assert!(self.reserved.get());
                self.calls.set(self.calls.get() + 1);
                Ok(VerifiedOutput {
                    actual: Cost { tokens: 2, micros: 1 }, digest: *blake3::hash(b"result").as_bytes(),
                    result: StageResult {
                        operation_id: a.request.operation_id, status: State::Verified,
                        bounded_value: Value::ValidatedBatchRef(42),
                        witnesses: vec![a.request.piece_ref],
                        actual_resolution_stamp: Some(a.request.budget_reservation.resolution),
                        usage: Some(2), charge_state: Charge::Reported,
                    },
                })
            }
            fn settle(&mut self, _: &Admission, r: &PieceReceipt, _: &VerifiedOutput) -> Call<()> {
                assert_eq!(r.usage, Some(2));
                self.settlements += 1;
                Ok(())
            }
        }

        let (admission, plan, scope) = inputs();
        let mut stage = fixture(&admission, &plan, &scope, false);
        stage.grant.expires_at = 30; // Before the request and plan deadlines.
        let ordinary = [
            (true, true, 0), (false, false, 0), (false, true, 0),
            (false, true, 1), (false, true, 2), (false, true, 3), (false, true, 4), (false, true, 5), (false, true, 6),
        ];
        // Dispatch checks 2 and 4 are the final reserve and invoke guards.
        // The host lease remains valid even when the owner clock changes.
        let interrupted = [(2, 30), (4, 30), (4, 0)];
        let cases = ordinary.into_iter().map(|case| (case, None))
            .chain(interrupted.into_iter().map(|at| ((false, true, 0), Some(at))));
        for ((lose_after_reserve, owner_current, change), interrupt) in cases {
            let now = Timestamp::now();
            let mut job = Job::new(
                WorkId::new(), JobKind::Custom("app-adapter.private-translate.v1".into()),
                Budget { max_tokens: Some(64), max_tool_calls: Some(0),
                    max_wall: Some(SignedDuration::from_secs(30)) },
                RetryPolicy::try_new(1, SignedDuration::ZERO, 1.0, SignedDuration::ZERO)
                    .map_err(|_| Error::Invalid)?, now,
            );
            job.mark_ready(now).map_err(|_| Error::Invalid)?;
            let mut row = StoredJob {
                job,
                scope: JobScope::new(TenantId::from_str("tenant"), WorkspaceId::from_str("work"),
                    ApprovalActor::Operator { id: "device:phone".into() }),
                input: serde_json::json!({}), submitted_at: now, not_before: now,
                lease: None, lease_epoch: 0, completion: None, cancellation: None,
                revision: 1, trace: None,
            };
            let claim = harw_job_store::mechanics::claim(
                &mut row, "worker", SignedDuration::from_secs(10), now, "one".into(),
            ).map_err(|_| Error::Invalid)?;
            let reserved = Cell::new(false);
            let calls = Cell::new(0);
            let tick = Cell::new(1);
            let mut dispatch_checks = 0;
            let mut owner = Owner {
                approved: stage.admission, tick: &tick, reserved: &reserved, calls: &calls, settlements: 0,
            };
            let mut settlement_checks = 0;
            let outcome = stage.execute_managed(&claim, &mut owner, &(), &(), |boundary| {
                let connected = calls.get() == 0 && !(lose_after_reserve && reserved.get());
                match boundary {
                    Boundary::Dispatch if connected => {
                        dispatch_checks += 1;
                        if let Some((at, value)) = interrupt {
                            if at == dispatch_checks { tick.set(value); }
                        }
                        Ok(Timestamp::MAX)
                    }
                    Boundary::Settlement if owner_current && calls.get() == 1 => {
                        // Reauthorization after the provider, at settlement,
                        // and once more after the owner has committed.
                        settlement_checks += 1;
                        if change == 6 && settlement_checks == 3 {
                            return Err(AppError::Revoked);
                        }
                        Ok(Timestamp::MAX)
                    }
                    _ => Err(AppError::Revoked),
                }
            });
            if let Some((at, _)) = interrupt {
                assert_eq!(dispatch_checks, at);
                assert_eq!(calls.get(), 0);
                assert_eq!(owner.settlements, 0);
                assert_eq!(reserved.get(), at == 4);
                if reserved.get() {
                    assert!(matches!(outcome, Dispatch::Reconcile));
                } else {
                    assert!(matches!(outcome, Dispatch::Refused));
                }
                continue;
            }
            assert_eq!(calls.get(), u8::from(!lose_after_reserve));
            let committed = !lose_after_reserve && owner_current;
            assert_eq!(owner.settlements, u8::from(committed));
            if !committed || change == 6 {
                assert!(matches!(outcome, Dispatch::Reconcile));
                continue;
            }
            let Dispatch::Committed(commit) = outcome else { return Err(Error::Denied); };
            let mut receipt = *commit.receipt();
            if change == 3 { receipt.operation_id += 1; }
            let output = VerifiedOutput {
                actual: Cost { tokens: 2, micros: if change == 1 { 2 } else { 1 } },
                digest: *blake3::hash(b"result").as_bytes(),
                result: StageResult {
                    operation_id: admission.request.operation_id, status: State::Verified,
                    bounded_value: Value::ValidatedBatchRef(if change == 2 { 43 } else { 42 }),
                    witnesses: vec![admission.request.piece_ref],
                    actual_resolution_stamp: Some(admission.request.budget_reservation.resolution),
                    usage: Some(2), charge_state: Charge::Reported,
                },
            };
            let text = if change == 4 { "changed" } else { "result" };
            let read = Readback {
                receipt, output, value: Opened::Literal(zeroize::Zeroizing::new(text.to_owned())),
            };
            let mut delivered = false;
            let mut delivery_claim = claim.clone();
            if change == 5 { delivery_claim.job.attempts += 1; }
            let result = commit.deliver(&stage, &delivery_claim, [3; 32], [4; 32], read, |delivery| {
                assert!(delivery.claim.token == claim.token);
                delivered = true;
                Ok(())
            });
            assert_eq!(result.is_ok(), change == 0);
            assert_eq!(delivered, change == 0);
            assert_eq!(calls.get(), 1);
        }
        Ok(())
    }

    #[test]
    fn equal_literals_cannot_exchange_approved_memory_facts() -> Result<()> {
        use crate::page::{LivePage, ReviewedPage};
        use harw_app_adapter::{Dialect, Snapshot, SourceRef, TextSlot};
        use harw_app_adapter::private_job::{Charge, PieceReceipt, State};
        use harw_protocol::app_adapter::page::{PageProjection, source_digest};
        use harw_translation_memory::{Decision, Fact, Review, review::SourceSlot};
        let (a, plan, scope) = inputs();
        let r = &a.request;
        let snapshot = Snapshot {
            source: SourceRef { dialect: Dialect::Browser, document: 7, revision: 4 },
            slots: vec![
                TextSlot { id: 77, text: "Test".into() },
                TextSlot { id: 18, text: "Test".into() },
            ],
        };
        let projection = PageProjection {
            document: 7, revision: 4, slot_ids: vec![77, 18],
            originals: source_digest(7, 4, [(77, "Test"), (18, "Test")]).ok_or(Error::Invalid)?,
            manifest: r.job_ref.manifest, source_hash: r.piece_ref.source_hash,
            protected_group: r.piece_ref.protected_group_digest, input: r.input_digest,
            projection: a.projection, route: r.budget_reservation.resolution,
        };
        let page = ReviewedPage::capture(&snapshot, &a, &projection)?;
        let live = LivePage { snapshot: &snapshot, projection: &projection, reader: None };
        let first = SourceSlot { id: 77, span: (0, 4), source_hash: [21; 32] };
        let second = SourceSlot { id: 18, span: (4, 8), ..first };
        page.check_memory_source(&live, &[first, second], "TestTest")?;
        let swapped = [SourceSlot { id: 18, ..first }, SourceSlot { id: 77, ..second }];
        assert!(page.check_memory_source(&live, &swapped, "TestTest").is_err());
        assert!(page.check_memory_source(&live, &[first, second], "TestRest").is_err());
        let mut stage = fixture(&a, &plan, &scope, true);
        stage.page = Some(&page);
        let mut receipt = PieceReceipt {
            job_ref: r.job_ref, piece_ref: r.piece_ref, operation_id: r.operation_id,
            attempt_id: r.budget_reservation.attempt, claim_epoch: r.claim_epoch,
            dependency_digest: r.dependency_stamps,
            execution_digest: r.budget_reservation.resolution,
            projection_digest: a.projection, result_digest: [20; 32],
            usage: Some(1), charge_state: Charge::Reported, state: State::Committed,
        };
        let mut decision = Decision {
            subject: 1, sense: 1, piece: r.piece_ref, span: (0, 4),
            fact: Fact::Alias { name: "Test".into() }, expires_at: 40, locked: false,
        };
        let original = stage.fact_commitment(&receipt, &first, &Review::Confirm, &decision)?;
        assert_ne!(original, stage.fact_commitment(&receipt, &first, &Review::UserCorrection, &decision)?);
        assert!(stage.fact_commitment(&receipt, &second, &Review::Confirm, &decision).is_err());
        decision.span = (4, 8);
        assert_ne!(original, stage.fact_commitment(&receipt, &second, &Review::Confirm, &decision)?);
        decision.span = (0, 4);
        decision.locked = true;
        assert_ne!(original, stage.fact_commitment(&receipt, &first, &Review::Confirm, &decision)?);
        decision.locked = false;
        receipt.result_digest = [22; 32];
        assert_ne!(original, stage.fact_commitment(&receipt, &first, &Review::Confirm, &decision)?);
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
        {
            use crate::page::LivePage;
            use harw_translation_memory::review::SourceSlot;
            let mut live = LivePage { snapshot: &snapshot, projection: &reader, reader: Some(piece) };
            let slots = [
                SourceSlot { id: 77, span: (0, 3), source_hash: [21; 32] },
                SourceSlot { id: 18, span: (3, 6), source_hash: [21; 32] },
            ];
            capture.check_memory_source(&live, &slots, "YesYes")?;
            live.reader = Some(ReaderPiece { spine_occurrence: 2, ..piece });
            assert!(capture.check_memory_source(&live, &slots, "YesYes").is_err());
            live.reader = None;
            assert!(capture.check_memory_source(&live, &slots, "YesYes").is_err());
        }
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
