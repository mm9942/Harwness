//! Paired, foreground-only composition. No owner record is decoded from
//! Android, stored in the renderer or read through a general memory query.
use super::{AppAttribution, Decision, InstallationService, MobileAppOwnerVisit, MobileCore};
use crate::{AdapterCapability, AdapterManifest, AppAdapterSession, ContentSource,
    LocalPageFrame, ProviderStore, SeriesOwner, SeriesValue};
use harw_app_paired_ffi::registry::ApprovedAction;
use harw_protocol::app_adapter::{
    page::{Digest, PageProjection, ReaderPiece},
    series::{Access, Document, OwnerSelection},
};
use std::sync::{Arc, Weak, atomic::{AtomicU8, Ordering}};

/// Native session issuance. Pin the actual store object, not a path or a
/// preference key. Reader occurrence and capabilities come from review.
#[derive(Clone, PartialEq, Eq)]
pub(crate) struct Enrollment {
    pub selection: OwnerSelection,
    pub association: Digest,
    /// Independently issued login incarnation. A second login to the same
    /// named account must invalidate every previously registered projection.
    pub login_epoch: u64,
    pub reader: Option<ReaderPiece>,
    pub capabilities: Vec<AdapterCapability>,
}

/// Protected projection of the installed native owner. No foreign constructor.
/// Access appears only after the exact role review. The evidence reader
/// returns its own access stamp and cannot accept a name, slot or query.
#[derive(Clone)]
pub(crate) struct Snapshot {
    pub enrollment: Enrollment,
    pub store: Weak<ProviderStore>,
    pub access: Option<Access>,
    pub evidence: Option<Arc<dyn Fn() -> Option<(Access, Vec<SeriesValue>)> + Send + Sync>>,
}

/// Borrow only the producer's current review. Its owner must clear the
/// record synchronously on revocation and before replacing the login,
/// work, review or provider. A weak pointer never keeps that owner alive.
pub(super) struct JobReview {
    journal: Weak<std::sync::RwLock<Option<Snapshot>>>,
    registration: Enrollment,
    store: Weak<ProviderStore>,
    first_access: std::sync::OnceLock<Access>,
    retired: std::sync::atomic::AtomicBool,
}

impl JobReview {
    pub(super) fn pin(
        store: &Arc<ProviderStore>, journal: &Arc<std::sync::RwLock<Option<Snapshot>>>,
        attachment: &super::Attachment, observe: &super::ObservePage,
    ) -> Option<Self> {
        let registration = journal.try_read().ok()?.as_ref()?.enrollment.clone();
        let reader = match observe {
            super::ObservePage::Browser(_) => None,
            super::ObservePage::Reader { approved, .. } => Some(*approved),
        };
        if registration.reader != reader || !permits_roles(&registration.capabilities)
            || registration.selection.allow_retention { return None; }
        let review = Self {
            journal: Arc::downgrade(journal), registration, store: Arc::downgrade(store),
            first_access: std::sync::OnceLock::new(),
            retired: std::sync::atomic::AtomicBool::new(false),
        };
        review.current(attachment)?;
        Some(review)
    }

    pub(super) fn current(&self, attachment: &super::Attachment) -> Option<Snapshot> {
        if self.retired.load(Ordering::Acquire) { return None; }
        let read = || {
            let journal = self.journal.upgrade()?;
            let s = journal.try_read().ok()?.as_ref()?.clone();
            let d = &attachment.decision;
            let ApprovedAction::Job { first_issue: true, page: Some(page), rights } = &d.action
                else { return None; };
            if !rights.result || !rights.resolve || rights.single_literal_slot.is_some()
                || !same_registration(&self.registration, Some(&s.enrollment))
                || self.registration.association != attachment.association
                || self.registration.selection.binding != d.issued.binding
                || !s.store.ptr_eq(&self.store) || self.store.upgrade().is_none()
            { return None; }
            // The role review can arrive after registration. Once observed,
            // bind all subsequent reads to that exact receipt and frontier.
            if !self.matches_access(page, s.access) { return None; }
            Some(s)
        };
        let snapshot = read();
        if snapshot.is_none() { self.retired.store(true, Ordering::Release); }
        snapshot.filter(|_| !self.retired.load(Ordering::Acquire))
    }

    fn matches_access(&self, page: &PageProjection, access: Option<Access>) -> bool {
        let Some(a) = access else { return self.first_access.get().is_none(); };
        let s = self.registration.selection;
        if !s.permits(&a) || a.retain_reviewed || a.source_revision != page.revision
            || a.manifest != page.manifest || a.projection != page.projection
            || a.execution != page.route || self.registration.reader.is_some_and(|piece|
                piece.series != s.series || piece.work != s.work || piece.edition != s.edition)
        { return false; }
        *self.first_access.get_or_init(|| a) == a
    }
}

fn same_registration(expected: &Enrollment, live: Option<&Enrollment>) -> bool {
    live.is_some_and(|s| s == expected && s.selection.opted_in && s.login_epoch != 0
        && s.association != [0;32] && s.selection.binding != [0;32] && s.selection.account != [0;32])
}

fn permits_roles(grants: &[AdapterCapability]) -> bool {
    use AdapterCapability::{AnalyzeContent, ExternalAnalysis, ExternalDocument, TranslateDocument};
    grants.contains(&AnalyzeContent)
        && (grants.contains(&TranslateDocument) ^ grants.contains(&ExternalDocument))
        && grants.iter().enumerate().all(|(i,g)| !grants[..i].contains(g)
            && matches!(g, AnalyzeContent | ExternalAnalysis | TranslateDocument | ExternalDocument))
}

/// Nonblocking, local reads of the authenticated owner journal only.
/// Resolve the actual account, route and opt-in on each call. No caller
/// document is supplied to echo. Lack of an authenticated host projection,
/// expiry, contention, loss of focus or revoked access must return None.
trait Journal: Send + Sync {
    fn enrollment(&self, reference: u64) -> Option<(Enrollment, Arc<ProviderStore>)>;
    /// Atomically consume this foreground registration. Failure after claim
    /// never re-arms a grant. It does not consume the underlying page job.
    fn claim(&self, reference: u64, approved: &Enrollment) -> bool;
    /// Independently approved native series_document and job scope, including
    /// the current context revision, progress and translation destination.
    fn access(&self, binding: Digest) -> Option<Access>;
    /// Read only the bounded, authenticated Stage::series_hint projection
    /// for this exact review. Neither a query string nor a fallback cache.
    fn reviewed(&self, binding: Digest) -> Option<(Access, Vec<SeriesValue>)>;
}

const OFFERED: u8 = 0;
const PRESENTED: u8 = 1;
const ACCEPTED: u8 = 2;
const CLOSED: u8 = 3;

pub(crate) struct Choice {
    reference: u64,
    enrollment: Enrollment,
    decision: Decision,
    store: Weak<ProviderStore>,
    state: AtomicU8,
}

fn answer_once(state: &AtomicU8, accept: bool, current: impl Fn() -> bool) -> bool {
    if !accept {
        state.store(CLOSED, Ordering::Release);
        return false;
    }
    if !current() {
        state.store(CLOSED, Ordering::Release);
        return false;
    }
    if state.compare_exchange(PRESENTED, ACCEPTED, Ordering::AcqRel, Ordering::Acquire).is_err() {
        return false;
    }
    if !current() {
        state.store(CLOSED, Ordering::Release);
        return false;
    }
    state.load(Ordering::Acquire) == ACCEPTED
}

pub(super) fn offer_read(pin: &MobileAppOwnerVisit, reference: u64, decision: &Decision) {
    let Some(service) = pin.series_service.get() else { return; };
    let Some(s) = service.source.series_snapshot(reference) else { return; };
    if !permits_roles(&s.enrollment.capabilities) || s.enrollment.selection.allow_retention
        || !same_registration(&s.enrollment, Some(&s.enrollment))
        || s.enrollment.selection.binding != decision.issued.binding { return; }
    let choice = Choice {
        reference, enrollment: s.enrollment, decision: decision.clone(),
        store: s.store, state: AtomicU8::new(OFFERED),
    };
    if choice.current(pin).is_some() { let _ = pin.series_choice.set(choice); }
}

impl Choice {
    fn current(&self, pin: &MobileAppOwnerVisit) -> Option<Snapshot> {
        let service = pin.series_service.get()?;
        if !std::ptr::eq(service.active()?.as_ref(), pin) { return None; }
        let s = service.source.series_snapshot(self.reference)?;
        let auth = InstallationService::current(service.as_ref(), &self.enrollment.selection.binding)?;
        if !same_registration(&self.enrollment, Some(&s.enrollment))
            || auth.association != self.enrollment.association || auth.decision != self.decision
            || !s.store.ptr_eq(&self.store) || s.store.upgrade().is_none()
            || !pin.enrollment.get()?.current_series_page(self.reference, &self.decision)
            || s.access.is_some_and(|a| !self.enrollment.selection.permits(&a))
        {
            return None;
        }
        service.active()?;
        Some(s)
    }

    pub(crate) fn present(&self, pin: &MobileAppOwnerVisit) -> Option<String> {
        self.current(pin)?;
        self.state.compare_exchange(OFFERED, PRESENTED, Ordering::AcqRel, Ordering::Acquire).ok()?;
        let s = self.enrollment.selection;
        Some(format!(
            "{} · Instanz {} · Projekt {}\nSerie {} · Werk {} · Ausgabe {}\n\nFür diese Übersetzung geprüfte Begriffe und Beziehungen bis zum bestätigten Lesestand verwenden? Der freigegebene Übersetzungsanbieter kann passende Hinweise erhalten. Es werden keine neuen Fakten gespeichert.",
            pin.caller_package, s.instance, s.project, s.series, s.work, s.edition,
        ))
    }

    pub(crate) fn answer(&self, pin: &MobileAppOwnerVisit, accept: bool) -> bool {
        answer_once(&self.state, accept, || self.current(pin).is_some())
    }

    fn snapshot(&self, pin: &MobileAppOwnerVisit, reference: u64) -> Option<Snapshot> {
        if self.reference != reference || self.state.load(Ordering::Acquire) != ACCEPTED {
            return None;
        }
        let result = self.current(pin);
        if result.is_none() { self.state.store(CLOSED, Ordering::Release); }
        result.filter(|_| self.state.load(Ordering::Acquire) == ACCEPTED)
    }
}

struct PairedOwner {
    service: Arc<AppAttribution>,
    reference: u64,
    approved: Enrollment,
    store: Weak<ProviderStore>,
    decision: Decision,
}

impl Journal for PairedOwner {
    fn enrollment(&self, reference: u64) -> Option<(Enrollment, Arc<ProviderStore>)> {
        if self.reference != reference { return None; }
        let snapshot = self.snapshot()?;
        Some((snapshot.enrollment, snapshot.store.upgrade()?))
    }

    fn claim(&self, reference: u64, approved: &Enrollment) -> bool {
        if self.reference != reference || !same_registration(approved, Some(&self.approved))
            || self.active().is_none() { return false; }
        self.service.active().is_some_and(|pin| pin.enrollment.get().is_some_and(|node|
            node.claim_series_page(reference, &self.decision))) && self.active().is_some()
    }

    fn access(&self, binding: Digest) -> Option<Access> {
        let s = self.snapshot()?;
        let a = s.access?;
        (s.enrollment.selection.binding == binding && s.enrollment.selection.permits(&a))
            .then_some(a)
    }

    fn reviewed(&self, binding: Digest) -> Option<(Access, Vec<SeriesValue>)> {
        let s = self.snapshot()?;
        let a = s.access?;
        if a.session != binding || !s.enrollment.selection.permits(&a) { return None; }
        let reader = s.evidence?;
        let (stamp, values) = reader()?;
        if stamp != a || values.len() > 8 || self.access(binding)? != stamp { return None; }
        Some((stamp, values))
    }
}

fn matches_page(
    page: &PageProjection, reader: Option<ReaderPiece>, access: &Access,
    source: ContentSource, frame: &LocalPageFrame,
) -> bool {
    if access.source_revision != page.revision || access.manifest != page.manifest
        || access.projection != page.projection || access.execution != page.route
        || frame.revision != page.revision || frame.literals.len() != page.slot_ids.len()
    {
        return false;
    }
    let slots = frame.literals.iter().map(|row| (row.id, row.text.as_str()));
    match (source, reader) {
        (ContentSource::Page, None) =>
            page.matches_source(page.document, frame.revision, slots),
        (ContentSource::Passage, Some(piece)) =>
            piece.series == access.series && piece.work == access.work
                && piece.edition == access.edition
                && page.matches_reader_source(&piece, page.document, frame.revision, slots),
        _ => false,
    }
}

impl PairedOwner {
    fn snapshot(&self) -> Option<Snapshot> {
        let pin = self.service.active()?;
        let s = pin.series_choice.get()?.snapshot(&pin, self.reference)?;
        if !same_registration(&self.approved, Some(&s.enrollment))
            || !s.store.ptr_eq(&self.store) || s.store.upgrade().is_none() { return None; }
        Some(s)
    }

    fn active(&self) -> Option<&dyn Journal> {
        let pin = self.service.active()?;
        let journal: &dyn Journal = self;
        let (live, store) = journal.enrollment(self.reference)?;
        let binding = live.selection.binding;
        if !live.selection.opted_in || live != self.approved
            || !self.store.ptr_eq(&Arc::downgrade(&store)) { return None; }
        let attachment = InstallationService::current(self.service.as_ref(), &binding)?;
        if attachment.association != live.association || attachment.decision != self.decision
            || !pin.enrollment.get()?.current_series_page(self.reference, &self.decision)
        {
            return None;
        }
        self.service.active()?;
        Some(journal)
    }

    fn page(&self) -> Option<&PageProjection> {
        match &self.decision.action {
            ApprovedAction::Job { first_issue: true, page: Some(page), .. } => Some(page),
            _ => None,
        }
    }
}

impl SeriesOwner for PairedOwner {
    fn current(&self, expected: &Document) -> Option<Access> {
        let selection = self.approved.selection;
        let access = self.active()?.access(selection.binding)?;
        let page = self.page()?;
        if !selection.permits(&access) || !access.matches(expected)
            || page.manifest != access.manifest || page.projection != access.projection
            || page.route != access.execution || page.revision != access.source_revision
        {
            return None;
        }
        (self.active()?.access(selection.binding)? == access).then_some(access)
    }

    fn permits_frame(&self, access: &Access, source: ContentSource, frame: &LocalPageFrame) -> bool {
        self.page().is_some_and(|page|
            matches_page(page, self.approved.reader, access, source, frame))
            && self.current(&access.document) == Some(*access)
    }

    fn reviewed(&self, access: &Access) -> Option<Vec<SeriesValue>> {
        if self.current(&access.document)? != *access { return None; }
        let (proof, values) = self.active()?.reviewed(self.approved.selection.binding)?;
        if proof != *access || values.len() > 8 || self.current(&access.document)? != *access {
            return None;
        }
        Some(values)
    }
}

#[uniffi::export]
impl MobileCore {
    /// Only a native, already installed and reviewed operation can be
    /// selected. The caller must already hold that same provider store.
    /// Neither store identity nor an opaque reference authorizes a read.
    pub fn register_paired_series_adapter(
        &self, pin: Arc<MobileAppOwnerVisit>, reference: u64, store: Arc<ProviderStore>,
    ) -> Option<Arc<AppAdapterSession>> {
        if reference == 0 || !Arc::ptr_eq(&self.app_owner_for_review()?, &pin) { return None; }
        let service = pin.series_service.get()?.clone();
        if !Arc::ptr_eq(&service.active()?, &pin) { return None; }
        let snapshot = pin.series_choice.get()?.snapshot(&pin, reference)?;
        let approved = snapshot.enrollment;
        if !Arc::ptr_eq(&snapshot.store.upgrade()?, &store)
            || !same_registration(&approved, Some(&approved))
            || !permits_roles(&approved.capabilities) { return None; }
        let grants = approved.capabilities.clone();
        let decision = InstallationService::current(service.as_ref(), &approved.selection.binding)?.decision;
        let owner = PairedOwner {
            service, reference, approved, store: Arc::downgrade(&store), decision,
        };
        let manifest = AdapterManifest {
            contract_version: 1, app_id: pin.caller_package.clone(), requested: grants.clone(),
        };
        if !owner.active()?.claim(reference, &owner.approved) { return None; }
        owner.active()?;
        store.register_app_adapter_with_series(manifest, grants, Box::new(owner)).ok()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{LocalPageLiteral, LocalPageRole};
    use harw_protocol::app_adapter::page::{reader_source_digest, source_digest};

    #[test]
    fn series_choice_requires_presentation_and_both_live_checks() {
        let state = AtomicU8::new(OFFERED);
        assert!(!answer_once(&state, true, || true));
        state.store(PRESENTED, Ordering::Release);
        assert!(!answer_once(&state, false, || true));
        assert!(!answer_once(&state, true, || true));
        state.store(PRESENTED, Ordering::Release);
        let first = std::cell::Cell::new(true);
        assert!(!answer_once(&state, true, || first.replace(false)));
        assert_eq!(state.load(Ordering::Acquire), CLOSED);
        state.store(PRESENTED, Ordering::Release);
        assert!(answer_once(&state, true, || true));
        assert!(!answer_once(&state, true, || true));
        assert!(!answer_once(&state, false, || true));
        assert_eq!(state.load(Ordering::Acquire), CLOSED);
    }

    #[test]
    fn series_revocation_logout_repair_and_route_rights() {
        use AdapterCapability::{AnalyzeContent, ExternalDocument, TranslateDocument, Chat};
        let pinned = Enrollment {
            selection: OwnerSelection {
                binding: [1;32], account: [2;32], owner: 1, device: 2, profile: 3,
                tenant: 4, workspace: 5, installation: 6, channel_epoch: 1, instance: 7,
                project: 8, series: 9, work: 10, edition: 11, incarnation: 1, grant_epoch: 1,
                opted_in: true, allow_retention: false,
            },
            association: [3;32], login_epoch: 1, reader: None,
            capabilities: vec![AnalyzeContent, ExternalDocument],
        };
        assert!(permits_roles(&pinned.capabilities));
        assert!(permits_roles(&[AnalyzeContent, TranslateDocument]));
        assert!(!permits_roles(&[AnalyzeContent, ExternalDocument, TranslateDocument]));
        assert!(!permits_roles(&[AnalyzeContent, ExternalDocument, Chat]));
        assert!(same_registration(&pinned, Some(&pinned)));
        assert!(!same_registration(&pinned, None));
        let mut live = pinned.clone();
        live.login_epoch += 1;
        assert!(!same_registration(&pinned, Some(&live)));
        live = pinned.clone();
        live.association[0] ^= 1;
        assert!(!same_registration(&pinned, Some(&live)));
        for changed in [
            OwnerSelection { opted_in: false, ..pinned.selection },
            OwnerSelection { device: 42, ..pinned.selection },
            OwnerSelection { project: 42, ..pinned.selection },
            OwnerSelection { installation: 42, ..pinned.selection },
            OwnerSelection { channel_epoch: 42, ..pinned.selection },
        ] {
            live = pinned.clone();
            live.selection = changed;
            assert!(!same_registration(&pinned, Some(&live)));
        }
    }

    #[test]
    fn series_owner_binds_enrollment_role_and_exact_reader_occurrence() {
        let mut frame = LocalPageFrame {
            surface: "fixture".into(), navigation: "selection".into(), epoch: 1, revision: 2,
            literals: vec![LocalPageLiteral {
                id: 41, group: 1, role: LocalPageRole::Prose, text: "abc".into(),
            }],
        };
        let mut page = PageProjection {
            document: 1, revision: 2, slot_ids: vec![41],
            originals: source_digest(1, 2, [(41, "abc")]).unwrap(),
            manifest: [3;32], source_hash: [7;32], protected_group: [8;32],
            input: [9;32], projection: [4;32], route: [5;32],
        };
        let access = Access {
            document: Document { review_id: 1, source: [1;32], roles: [2;32], recipient: [3;32] },
            session: [1;32], account: [2;32], owner: 1, device: 2, profile: 3,
            tenant: 4, workspace: 5, installation: 6, channel_epoch: 1, instance: 7,
            project: 8, series: 9, work: 10, edition: 11, incarnation: 1, source_revision: 2,
            graph_revision: 1, grant_epoch: 1, job: 3, operation: 4, claim_epoch: 1,
            permit_ref: 5, manifest: [3;32], projection: [4;32], execution: [5;32],
            context: [6;32], read_reviewed: true, retain_reviewed: false,
        };
        let selected = OwnerSelection {
            binding: [1;32], account: [2;32], owner: 1, device: 2, profile: 3,
            tenant: 4, workspace: 5, installation: 6, channel_epoch: 1, instance: 7,
            project: 8, series: 9, work: 10, edition: 11, incarnation: 1, grant_epoch: 1,
            opted_in: true, allow_retention: false,
        };
        assert!(selected.permits(&access));
        let review = JobReview {
            journal: Weak::new(), store: Weak::new(),
            registration: Enrollment {
                selection: selected, association: [3; 32], login_epoch: 1, reader: None,
                capabilities: vec![AdapterCapability::AnalyzeContent, AdapterCapability::TranslateDocument],
            },
            first_access: std::sync::OnceLock::new(),
            retired: std::sync::atomic::AtomicBool::new(false),
        };
        assert!(review.matches_access(&page, None));
        assert!(!review.matches_access(&page, Some(Access { source_revision: 3, ..access })));
        assert!(review.matches_access(&page, Some(access)));
        assert!(review.matches_access(&page, Some(access)));
        assert!(!review.matches_access(&page, None));
        for changed in [
            Access { claim_epoch: 2, ..access }, Access { context: [42; 32], ..access },
            Access { session: [42; 32], ..access }, Access { project: 11, ..access },
            Access { execution: [42; 32], ..access }, Access { retain_reviewed: true, ..access },
        ] { assert!(!review.matches_access(&page, Some(changed))); }
        for wrong in [
            OwnerSelection { opted_in: false, ..selected },
            OwnerSelection { instance: 2, ..selected },
            OwnerSelection { project: 2, ..selected },
            OwnerSelection { device: 3, ..selected },
            OwnerSelection { profile: 4, ..selected },
            OwnerSelection { account: [4;32], ..selected },
            OwnerSelection { grant_epoch: 2, ..selected },
            OwnerSelection { binding: [2;32], ..selected },
            OwnerSelection { series: 10, ..selected },
        ] { assert!(!wrong.permits(&access)); }
        assert!(!selected.permits(&Access { retain_reviewed: true, ..access }));
        assert!(!access.matches(&Document { roles: [7;32], ..access.document }));
        assert!(matches_page(&page, None, &access, ContentSource::Page, &frame));
        let piece = ReaderPiece {
            series: 9, work: 10, edition: 11, spine_occurrence: 1, paragraph: 2,
            utf8_range: (0, 3), chunker_version: 1,
        };
        let reader = |page: &PageProjection, piece, frame: &LocalPageFrame|
            matches_page(page, Some(piece), &access, ContentSource::Passage, frame);
        assert!(!reader(&page, piece, &frame));
        page.originals = reader_source_digest(&piece, 1, 2, [(41, "abc")]).unwrap();
        assert!(reader(&page, piece, &frame));
        assert!(!reader(&page, ReaderPiece { paragraph: 3, ..piece }, &frame));
        assert!(!matches_page(&page, None, &access, ContentSource::Page, &frame));
        page.route[0] ^= 1;
        assert!(!reader(&page, piece, &frame));
        page.route[0] ^= 1;
        frame.literals[0].text = "xyz".into();
        assert!(!reader(&page, piece, &frame));
    }
}
