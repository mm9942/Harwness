//! Stable host work and operation IDs index the encrypted row across attempts.
//! Storage only. A write is never a dispatch credential.
use super::*;
use harw_app_adapter::private_job::{Charge, Digest, PieceReceipt};
use harw_app_adapter_host::VerifiedOutput;
use harw_job_store::{RecordStore, StoreError, StoreRecord};
use harw_secrets::{CryptoPolicy, DekWrapper, SecretId, SecretRecord, envelope};
use secrecy::ExposeSecret;
use serde::{Deserialize, Serialize};

#[derive(Debug, PartialEq, Eq)]
pub enum Failure {
    Occupied,
    Invalid,
    Uncertain,
}
impl From<StoreError> for Failure {
    fn from(e: StoreError) -> Self {
        match e {
            StoreError::AlreadyExists { .. } | StoreError::Contended { .. } => Self::Occupied,
            _ => Self::Uncertain,
        }
    }
}
#[derive(Serialize, Deserialize)]
struct Row {
    key: String,
    sealed: SecretRecord,
}
impl StoreRecord for Row {
    fn record_id(&self) -> &str {
        &self.key
    }
}

#[derive(Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
struct Binding {
    version: u8,
    principal: [u64; 8],
    package: String,
    signer: Digest,
    manifest: Digest,
    operation: [u64; 8],
    capacity: [u32; 5],
    piece: [u64; 7],
    source: Digest,
    groups: Digest,
    input: Digest,
    dependencies: Digest,
    projection: Digest,
    execution: Digest,
    tokens: u64,
    micros: u64,
}
impl Binding {
    fn new(a: &Admission) -> Result<Self, Failure> {
        let p = &a.principal;
        let r = &a.request;
        let b = &r.budget_reservation;
        let s = &r.piece_ref;
        if p.owner != r.job_ref.owner
            || r.role != Role::Translate
            || b.role != r.role
            || b.operation_id != r.operation_id
            || r.operation_id == 0
            || b.id == 0
            || b.capacity.contains(&0)
            || !b.price_verified
            || a.projection == [0; 32]
        {
            return Err(Failure::Invalid);
        }
        Ok(Self {
            // Fail closed on older rows. Preserve the original marker keys.
            version: 3,
            capacity: b.capacity,
            principal: [
                p.owner,
                p.tenant,
                p.workspace,
                p.device,
                p.installation,
                p.profile,
                p.channel_epoch,
                p.uid.into(),
            ],
            package: p.package.clone(),
            signer: p.signing_lineage,
            manifest: r.job_ref.manifest,
            operation: [
                r.job_ref.job,
                r.operation_id,
                r.claim_epoch,
                b.id,
                b.attempt,
                r.permit_ref,
                a.grant_epoch,
                r.deadline,
            ],
            piece: [
                s.source_revision,
                s.edition_or_work,
                s.chapter_or_spine_occurrence,
                s.paragraph,
                s.utf8_range.0.into(),
                s.utf8_range.1.into(),
                s.chunker_version.into(),
            ],
            source: s.source_hash,
            groups: s.protected_group_digest,
            input: r.input_digest,
            dependencies: r.dependency_stamps,
            projection: a.projection,
            execution: b.resolution,
            tokens: a.ceiling.tokens,
            micros: a.ceiling.micros,
        })
    }
}
#[derive(Serialize, Deserialize, PartialEq, Eq)]
pub enum Status {
    Reserved,
    AckUnknown,
    Settled {
        result: Digest,
        batch_ref: u64,
        // Accounting evidence only. Only the owner may release the difference.
        unused_tokens: u64,
        unused_micros: u64,
        tokens: u64,
        micros: u64,
    },
}
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Entry {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    domain: Option<JournalDomain>,
    key: String,
    binding: Binding,
    status: Status,
}

/// Opaque incarnation and generation from the authenticated owner checkpoint.
/// This value identifies a journal. It is never an authorization credential.
#[derive(Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct JournalDomain {
    pub owner: u64,
    pub incarnation: Digest,
    pub generation: u64,
}

pub struct Journal<'a> {
    pub(super) domain: Option<JournalDomain>,
    rows: RecordStore<Row>,
    wrapper: &'a dyn DekWrapper,
}
impl<'a> Journal<'a> {
    #[cfg(test)]
    pub(super) fn records(&self) -> &RecordStore<impl StoreRecord> {
        &self.rows
    }

    // No in-place upgrade. A v2 operation marker cannot attest that a
    // different operation did not spend the allocation. Only the owner can
    // reconcile legacy history and provision a fresh, isolated key domain.
    const FORMAT: &'static str = "private-translation-allocation-v3";

    pub fn open(path: &std::path::Path, wrapper: &'a dyn DekWrapper) -> Result<Self, Failure> {
        // Check before create_ambient so legacy stores remain untouched.
        let bytes = std::fs::read(path.join(Self::FORMAT)).map_err(|_| Failure::Invalid)?;
        let marker: SecretRecord = serde_json::from_slice(&bytes).map_err(|_| Failure::Invalid)?;
        let clear = envelope::open_v3(wrapper, &marker).map_err(|_| Failure::Invalid)?;
        if &clear.expose_secret()[..] != Self::FORMAT.as_bytes() {
            return Err(Failure::Invalid);
        }
        Ok(Self {
            domain: None,
            rows: RecordStore::create_ambient(path)?,
            wrapper,
        })
    }

    const OWNER_FORMAT: &'static str = "private-translation-owner-v4";

    fn header(domain: JournalDomain) -> Result<Vec<u8>, Failure> {
        if domain.owner == 0 || domain.incarnation == [0; 32] || domain.generation == 0 {
            return Err(Failure::Invalid);
        }
        serde_json::to_vec(&(Self::OWNER_FORMAT, domain)).map_err(|_| Failure::Invalid)
    }

    /// Provision only a fresh child of the owner's private storage directory
    /// using its dedicated wrapping key. This cannot adopt or reset a journal.
    /// Publish the new domain in the owner ledger only after reconciliation,
    /// durable provisioning and successful open. Never retry by deleting rows.
    pub fn provision_owner(path: &std::path::Path, wrapper: &dyn DekWrapper,
        domain: JournalDomain) -> Result<(), Failure> {
        use std::io::Write;
        let parent = path.parent().filter(|p| p.is_absolute()).ok_or(Failure::Invalid)?;
        let marker = envelope::seal_v3(wrapper, &CryptoPolicy::strongest(),
            SecretId::new(), &Self::header(domain)?).map_err(|_| Failure::Uncertain)?;
        let bytes = serde_json::to_vec(&marker).map_err(|_| Failure::Invalid)?;
        let mut directory = std::fs::DirBuilder::new();
        #[cfg(unix)]
        std::os::unix::fs::DirBuilderExt::mode(&mut directory, 0o700);
        directory.create(path).map_err(|e| match e.kind() {
            std::io::ErrorKind::AlreadyExists => Failure::Occupied,
            _ => Failure::Uncertain,
        })?;
        let mut file = std::fs::File::create_new(path.join(Self::OWNER_FORMAT))
            .map_err(|_| Failure::Uncertain)?;
        file.write_all(&bytes).and_then(|_| file.sync_all())
            .and_then(|_| std::fs::File::open(path)?.sync_all())
            .and_then(|_| std::fs::File::open(parent)?.sync_all())
            .map_err(|_| Failure::Uncertain)
    }

    /// No in-place stamp or fallback to the legacy fixture format. Even a
    /// valid header needs the matching current owner CAS on every transaction.
    pub fn open_owner(path: &std::path::Path, wrapper: &'a dyn DekWrapper,
        domain: JournalDomain) -> Result<Self, Failure> {
        if !path.is_absolute() || path.join(Self::FORMAT).try_exists().map_err(|_| Failure::Invalid)? {
            return Err(Failure::Invalid);
        }
        let bytes = std::fs::read(path.join(Self::OWNER_FORMAT)).map_err(|_| Failure::Invalid)?;
        let marker: SecretRecord = serde_json::from_slice(&bytes).map_err(|_| Failure::Invalid)?;
        let clear = envelope::open_v3(wrapper, &marker).map_err(|_| Failure::Invalid)?;
        if &clear.expose_secret()[..] != Self::header(domain)?.as_slice() {
            return Err(Failure::Invalid);
        }
        Ok(Self { domain: Some(domain), rows: RecordStore::create_ambient(path)?, wrapper })
    }

    // Legacy fixtures must never stamp an existing directory.
    #[cfg(test)]
    pub(super) fn provision_fixture(path: &std::path::Path, wrapper: &dyn DekWrapper) -> Result<(), Failure> {
        use std::io::Write;
        std::fs::create_dir(path).map_err(|_| Failure::Invalid)?;
        let marker = envelope::seal_v3(wrapper, &CryptoPolicy::strongest(),
            SecretId::new(), Self::FORMAT.as_bytes()).map_err(|_| Failure::Uncertain)?;
        let bytes = serde_json::to_vec(&marker).map_err(|_| Failure::Uncertain)?;
        let mut file = std::fs::File::create_new(path.join(Self::FORMAT))
            .map_err(|_| Failure::Uncertain)?;
        file.write_all(&bytes).and_then(|_| file.sync_all()).map_err(|_| Failure::Uncertain)
    }
    fn seal(&self, id: SecretId, entry: &Entry) -> Result<Row, Failure> {
        let bytes =
            secrecy::SecretVec::new(serde_json::to_vec(entry).map_err(|_| Failure::Invalid)?);
        let sealed = envelope::seal_v3(
            self.wrapper,
            &CryptoPolicy::strongest(),
            id,
            bytes.expose_secret(),
        )
        .map_err(|_| Failure::Uncertain)?;
        Ok(Row {
            key: entry.key.clone(),
            sealed,
        })
    }
    fn decode(&self, id: &str, a: &Admission, row: &Row) -> Result<Entry, Failure> {
        if row.key != id {
            return Err(Failure::Invalid);
        }
        let bytes = envelope::open_v3(self.wrapper, &row.sealed).map_err(|_| Failure::Uncertain)?;
        let entry: Entry =
            serde_json::from_slice(bytes.expose_secret()).map_err(|_| Failure::Invalid)?;
        if entry.domain != self.domain || entry.key != id || entry.binding != Binding::new(a)? {
            return Err(Failure::Invalid);
        }
        Ok(entry)
    }
    // This marker is created once, never passed to update_locked_checked.
    // A quarantined mutable row must not make a previous send replayable.
    fn require_marker(&self, id: &str, a: &Admission) -> Result<(), Failure> {
        for key in [format!("used-{id}"), Self::allocation_key(a)] {
            let marker = self.decode(&key, a, &self.rows.load(&key)?)?;
            if marker.status != Status::Reserved {
                return Err(Failure::Invalid);
            }
        }
        Ok(())
    }

    // Reservation IDs must be opaque, owner-issued and unique across this
    // journal, even across worker restarts. Never namespace by operation:
    // two distinct operations must not spend the same allowance.
    fn allocation_key(a: &Admission) -> String {
        format!("allocation-{:016x}", a.request.budget_reservation.id)
    }

    pub(super) fn reserve(&self, id: &str, a: &Admission) -> Result<(), Failure> {
        let allocation = self.seal(
            SecretId::new(),
            &Entry {
                domain: self.domain,
                key: Self::allocation_key(a),
                binding: Binding::new(a)?,
                status: Status::Reserved,
            },
        )?;
        let marker = self.seal(
            SecretId::new(),
            &Entry {
                domain: self.domain,
                key: format!("used-{id}"),
                binding: Binding::new(a)?,
                status: Status::Reserved,
            },
        )?;
        let row = self.seal(
            SecretId::new(),
            &Entry {
                domain: self.domain,
                key: id.to_owned(),
                binding: Binding::new(a)?,
                status: Status::Reserved,
            },
        )?;
        // A crash between writes consumes each published ID. A listing may
        // quarantine any of the three rows, including the allocation marker.
        self.rows.create_once(&marker)?;
        self.rows.create_once(&allocation)?;
        Ok(self.rows.create_once(&row)?)
    }
    pub(super) fn status(&self, id: &str, a: &Admission) -> Result<Status, Failure> {
        self.require_marker(id, a)?;
        Ok(self.decode(id, a, &self.rows.load(id)?)?.status)
    }
    fn transition(
        &self,
        id: &str,
        a: &Admission,
        next: Status,
        check: impl FnOnce() -> Result<(), Failure>,
    ) -> Result<(), Failure> {
        self.require_marker(id, a)?;
        self.rows.update_locked_checked(
            id,
            |row| {
                let mut entry = self.decode(id, a, row)?;
                if entry.status != Status::Reserved {
                    return Err(Failure::Occupied);
                }
                entry.status = next;
                *row = self.seal(row.sealed.id, &entry)?;
                Ok(())
            },
            check,
        )
    }
    // The fixture exercises an explicit ambiguous receipt. Live recovery
    // derives AckUnknown from the retained reservation and owner settlement.
    #[cfg(test)]
    pub(super) fn unknown(&self, id: &str, a: &Admission) -> Result<(), Failure> {
        self.transition(id, a, Status::AckUnknown, || Ok(()))
    }
    pub(super) fn settle(
        &self,
        id: &str,
        a: &Admission,
        r: &PieceReceipt,
        output: &VerifiedOutput,
        check: impl FnOnce() -> Result<(), Failure>,
    ) -> Result<(), Failure> {
        self.transition(id, a, Self::validated_status(a, r, output)?, check)
    }

    pub(super) fn validated_status(
        a: &Admission, r: &PieceReceipt, output: &VerifiedOutput,
    ) -> Result<Status, Failure> {
        r.check_commit(&a.request, a.projection)
            .map_err(|_| Failure::Invalid)?;
        output.result.validate(&a.request).map_err(|_| Failure::Invalid)?;
        let harw_app_adapter::private_job::Value::ValidatedBatchRef(batch_ref) =
            &output.result.bounded_value
        else {
            return Err(Failure::Invalid);
        };
        let tokens = output.actual.tokens;
        let micros = output.actual.micros;
        if *batch_ref == 0 || output.digest == [0; 32]
            || r.charge_state != Charge::Reported
            || output.result.charge_state != Charge::Reported
            || output.digest != r.result_digest
            || output.result.usage != Some(tokens)
            || r.usage != Some(tokens)
            || tokens > a.ceiling.tokens
            || micros > a.ceiling.micros
        {
            return Err(Failure::Invalid);
        }
        Ok(Status::Settled {
            result: r.result_digest,
            batch_ref: *batch_ref,
            unused_tokens: a.ceiling.tokens.checked_sub(tokens).ok_or(Failure::Invalid)?,
            unused_micros: a.ceiling.micros.checked_sub(micros).ok_or(Failure::Invalid)?,
            tokens,
            micros,
        })
    }
}
// The work ID must be opaque and the operation stable across attempts.
// RecordStore validates the full component. No app or model supplies a path.
pub(super) fn operation_key(claim: &JobClaim, a: &Admission) -> String {
    format!("op-{}-{:016x}", claim.job.id.as_str(), a.request.operation_id)
}

pub(super) enum Mutation<'a> {
    Reserve,
    AckUnknown,
    Settle {
        receipt: &'a PieceReceipt,
        output: &'a VerifiedOutput,
    },
}

impl Journal<'_> {
    /// RunnerAuthority alone cannot prove the owner's durable settlement.
    pub fn recover<A: RunnerAuthority>(
        &self, _host: &mut A, _store: &harw_job_store::FsJobRecordStore,
        _caller: &A::Caller, _grant: &A::Grant,
    ) -> Result<Status, Error> {
        Err(Error::Unsupported)
    }

    #[cfg(test)]
    pub(super) fn recover_for<A: dispatch::ManagedWorker>(
        &self, host: &mut A, store: &harw_job_store::FsJobRecordStore,
        caller: &A::Caller, grant: &A::Grant,
        pin: &dispatch::Assignment<'_>,
    ) -> Result<Status, Error> {
        let (a, claim) = preflight(host, store, caller, grant)?;
        pin.check(&a, &claim)?;
        host.check_assignment(pin)?;
        let status = self.status(&operation_key(&claim, &a), &a).map_err(|_| Error::Unknown)?;
        if matches!(&status, Status::Settled { .. }) && host.owner_settlement(pin)? != status {
            return Err(Error::Stale);
        }
        let (current, live) = preflight(host, store, caller, grant)?;
        pin.check(&current, &live)?;
        host.check_assignment(pin)?;
        Ok(match status {
            Status::Reserved => Status::AckUnknown,
            other => other,
        })
    }

    /// Lock order: existing Harw job, then journal record. No scheduling or
    /// provider work inside this critical section. Authorizers must be local.
    #[cfg(test)]
    pub(super) fn record<A: RunnerAuthority>(
        &self,
        host: &mut A,
        store: &harw_job_store::FsJobRecordStore,
        caller: &A::Caller,
        grant: &A::Grant,
        mutation: Mutation<'_>,
    ) -> Result<(), Error> {
        self.record_for(host, store, caller, grant, mutation, None)
    }

    pub(super) fn record_for<A: RunnerAuthority>(
        &self,
        host: &mut A,
        store: &harw_job_store::FsJobRecordStore,
        caller: &A::Caller,
        grant: &A::Grant,
        mutation: Mutation<'_>,
        expected: Option<&dispatch::Assignment<'_>>,
    ) -> Result<(), Error> {
        let (a, claim) = preflight(host, store, caller, grant)?;
        #[cfg(not(test))]
        if expected.is_none() {
            return Err(Error::Denied);
        }
        if let Some(pin) = expected {
            pin.check(&a, &claim)?;
        }
        let key = operation_key(&claim, &a);
        let id = key.as_str();
        let lock = store
            .records()
            .lock(claim.job.id.as_str())
            .map_err(|e| match e {
                StoreError::Contended { .. } => Error::Busy,
                _ => Error::Unknown,
            })?;
        let mut check = || {
            let current = store.load(&claim.job.id).map_err(|_| Failure::Uncertain)?;
            if current.job.id != claim.job.id
                || current.scope != claim.scope
                || !current.lease.as_ref().is_some_and(|l| {
                    l.holder == claim.lease.holder && l.matches_token(&claim.token)
                })
                || reauthorize(host, caller, grant, &a, &claim).is_err()
                || host.now() >= a.request.deadline
                || !current.admits_endpoint_attempt(
                    claim.job.attempts.checked_add(1).ok_or(Failure::Invalid)?,
                    a.request.claim_epoch,
                    claim.token.endpoint_commitment(),
                    jiff::Timestamp::now(),
                )
            {
                return Err(Failure::Invalid);
            }
            Ok(())
        };
        let result = check().and_then(|()| match mutation {
            Mutation::Reserve => self.reserve(id, &a),
            Mutation::AckUnknown => self.transition(id, &a, Status::AckUnknown, check),
            Mutation::Settle { receipt, output } => {
                self.settle(id, &a, receipt, output, check)
            }
        });
        lock.release().map_err(|_| Error::Unknown)?;
        result.map_err(|e| match e {
            Failure::Occupied => Error::Conflict,
            Failure::Invalid => Error::Stale,
            Failure::Uncertain => Error::Unknown,
        })
    }
}
