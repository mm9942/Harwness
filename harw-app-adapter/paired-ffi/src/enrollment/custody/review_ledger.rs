//! Durable, app-private native owner review for the independent wrapping-key
//! creation step. Only commitments and lifecycle state are persisted. The
//! protected owner must supply current OS/channel facts and an independently
//! approved, expiring review; this store is not an approval issuer or a
//! transport. Corrupt/missing/revoked/uncertain state never auto-rearms.
use super::{
    CurrentWrappingOwner, InstallationKeyHandle, InstallationKeyScope, InstallationWrappingContext,
    PreparedInstallationWrapper, WrappingOwnerState, store,
};
use harw_job_store::{RecordStore, StoreError, StoreRecord};
use serde::{Deserialize, Serialize};
use std::{
    path::{Path, PathBuf},
    sync::Arc,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

#[derive(Clone, PartialEq, Eq)]
pub struct WrappingCreateApproval {
    pub binding: String,
    pub review: [u8; 32],
    pub expires: SystemTime,
}

/// Must be implemented by the existing authenticated native owner. The
/// approval is a current separately approved human decision (not a pending
/// display token, Binder extra or model result). It may remain readable after
/// consumption for the exact readback, but must never represent another role.
pub trait CurrentWrappingReviewSource: Send + Sync {
    fn context(&self) -> Option<InstallationWrappingContext>;
    fn approved_create(&self) -> Option<WrappingCreateApproval>;
    fn approved_installation_create(&self) -> Option<InstallationCreateApproval> {
        None
    }
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct ApprovalStamp {
    review: [u8; 32],
    expiry_secs: u64,
    expiry_nanos: u32,
}
impl WrappingCreateApproval {
    fn stamp(&self, binding: &str) -> Option<ApprovalStamp> {
        let remaining = self.expires.duration_since(SystemTime::now()).ok()?;
        if self.binding != binding
            || self.review == [0; 32]
            || remaining.is_zero()
            || remaining > Duration::from_secs(30)
        {
            return None;
        }
        let epoch = self.expires.duration_since(UNIX_EPOCH).ok()?;
        Some(ApprovalStamp {
            review: self.review,
            expiry_secs: epoch.as_secs(),
            expiry_nanos: epoch.subsec_nanos(),
        })
    }
}
#[derive(Clone, PartialEq, Eq)]
pub struct InstallationCreateApproval {
    pub binding: String,
    pub wrap_pin: [u8; 32],
    pub review: [u8; 32],
    pub expires: SystemTime,
}
impl InstallationCreateApproval {
    fn stamp(&self, binding: &str, wrap_pin: [u8; 32]) -> Option<ApprovalStamp> {
        if self.wrap_pin != wrap_pin || wrap_pin == [0; 32] {
            return None;
        }
        WrappingCreateApproval {
            binding: self.binding.clone(),
            review: self.review,
            expires: self.expires,
        }
        .stamp(binding)
    }
}
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case", deny_unknown_fields)]
enum InstallationPhase {
    Unprepared,
    Claimed { approval: ApprovalStamp },
    Ready { pin: [u8; 32] },
}
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "phase", rename_all = "snake_case", deny_unknown_fields)]
enum Phase {
    Ready,
    Claimed,
    Pinned {
        wrap_pin: [u8; 32],
        installation: InstallationPhase,
    },
    Retired,
}
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct LedgerRow {
    id: String,
    binding: String,
    approval: ApprovalStamp,
    phase: Phase,
}
impl StoreRecord for LedgerRow {
    fn record_id(&self) -> &str {
        &self.id
    }
}
struct Denied;
impl From<StoreError> for Denied {
    fn from(_: StoreError) -> Self {
        Self
    }
}

/// No secret seed or raw key is stored here. Integrity relies on the existing
/// protected native owner partition; the OS-sealed seed/native key still check
/// their independent public fingerprints. The ledger ID is partition-bound,
/// so a changed OS incarnation cannot reuse old creation approval in that
/// same partition. A tombstone, interrupted claim or corrupt row is final
/// until a separate reviewed recovery protocol is provided.
pub struct DurableWrappingOwner {
    rows: RecordStore<LedgerRow>,
    root: PathBuf,
    source: Arc<dyn CurrentWrappingReviewSource>,
    context: InstallationWrappingContext,
    id: String,
    binding: String,
}
impl DurableWrappingOwner {
    fn build(
        root: &Path,
        source: Arc<dyn CurrentWrappingReviewSource>,
        create: bool,
    ) -> Option<Self> {
        let context = source.context()?;
        let binding = context.binding_hex()?;
        let id = blake3::Hash::from_bytes(blake3::derive_key(
            "harwness.companion.wrapping-review.record.v1",
            &context.partition,
        ))
        .to_hex()
        .to_string();
        let rows = store::<LedgerRow>(root, create)?;
        Some(Self {
            rows,
            root: root.to_owned(),
            source,
            context,
            id,
            binding,
        })
    }
    fn live(&self) -> bool {
        self.root_current() && self.source.context().as_ref() == Some(&self.context)
    }
    #[cfg(unix)]
    fn root_current(&self) -> bool {
        use std::os::unix::fs::MetadataExt;
        (|| {
            if self.root.canonicalize().ok()?.as_path() != self.root.as_path() {
                return None;
            }
            let disk = self.root.metadata().ok()?;
            let handle = self
                .rows
                .root_dir()
                .try_clone()
                .ok()?
                .into_std_file()
                .metadata()
                .ok()?;
            Some(
                disk.is_dir()
                    && handle.is_dir()
                    && disk.mode() & 0o077 == 0
                    && handle.mode() & 0o077 == 0
                    && (disk.dev(), disk.ino()) == (handle.dev(), handle.ino()),
            )
        })()
        .unwrap_or(false)
    }
    #[cfg(not(unix))]
    fn root_current(&self) -> bool {
        false
    }
    fn installation_stamp(&self, wrap_pin: [u8; 32]) -> Option<ApprovalStamp> {
        if !self.live() {
            return None;
        }
        let stamp = self
            .source
            .approved_installation_create()?
            .stamp(&self.binding, wrap_pin)?;
        self.live().then_some(stamp)
    }
    fn stamp(&self) -> Option<ApprovalStamp> {
        if !self.live() {
            return None;
        }
        let stamp = self.source.approved_create()?.stamp(&self.binding)?;
        self.live().then_some(stamp)
    }
    fn matches(&self, row: &LedgerRow) -> bool {
        row.id == self.id && row.binding == self.binding && row.approval.review != [0; 32]
    }
    fn row(&self) -> Option<LedgerRow> {
        let row = self.rows.load(&self.id).ok()?;
        self.matches(&row).then_some(row)
    }

    /// First durable record, only from an independently approved live review.
    /// A failed create/readback never regenerates or replaces an existing row.
    pub fn begin_reviewed(
        root: &Path,
        source: Arc<dyn CurrentWrappingReviewSource>,
    ) -> Option<Self> {
        let owner = Self::build(root, source, true)?;
        let stamp = owner.stamp()?;
        owner
            .rows
            .create_once(&LedgerRow {
                id: owner.id.clone(),
                binding: owner.binding.clone(),
                approval: stamp.clone(),
                phase: Phase::Ready,
            })
            .ok()?;
        let row = owner.row()?;
        (row.phase == Phase::Ready && row.approval == stamp && owner.stamp() == Some(stamp))
            .then_some(owner)
    }

    /// Read-only open of existing exact custody state. No auto-create.
    pub fn open_existing(
        root: &Path,
        source: Arc<dyn CurrentWrappingReviewSource>,
    ) -> Option<Self> {
        let owner = Self::build(root, source, false)?;
        owner.current()?;
        Some(owner)
    }

    /// Record the independently retained resulting public pin only after the
    /// exact creation review was durably consumed and the actual native
    /// wrapper was prepared. There is deliberately no raw pin input method.
    pub fn commit_wrapper(&self, prepared: &PreparedInstallationWrapper) -> bool {
        let scope = prepared.scope();
        if InstallationWrappingContext::from_scope(scope) != self.context
            || scope.wrap_pin == [0; 32]
        {
            return false;
        }
        let Some(stamp) = self.stamp() else {
            return false;
        };
        let result = self.rows.update_locked_checked(
            &self.id,
            |row| {
                if !self.matches(row) || row.phase != Phase::Claimed || row.approval != stamp {
                    return Err(Denied);
                }
                row.phase = Phase::Pinned {
                    wrap_pin: scope.wrap_pin,
                    installation: InstallationPhase::Unprepared,
                };
                Ok(())
            },
            || {
                if self.stamp() == Some(stamp.clone()) {
                    Ok(())
                } else {
                    Err(Denied)
                }
            },
        );
        result.is_ok()
            && self
                .current()
                .is_some_and(|s| s.expected_wrap_pin == Some(scope.wrap_pin))
    }

    fn current_scope(
        &self,
        prepared: &PreparedInstallationWrapper,
    ) -> Option<InstallationKeyScope> {
        let scope = prepared.scope();
        let current = self.current()?;
        (current.context == InstallationWrappingContext::from_scope(scope)
            && current.expected_wrap_pin == Some(scope.wrap_pin))
        .then(|| scope.clone())
    }
    fn claim_installation_create(&self, prepared: &PreparedInstallationWrapper) -> bool {
        let Some(scope) = self.current_scope(prepared) else {
            return false;
        };
        let Some(stamp) = self.installation_stamp(scope.wrap_pin) else {
            return false;
        };
        let result = self.rows.update_locked_checked(
            &self.id,
            |row| {
                if !self.matches(row) || row.approval.review == stamp.review {
                    return Err(Denied);
                }
                match &mut row.phase {
                    Phase::Pinned {
                        wrap_pin,
                        installation,
                    } if *wrap_pin == scope.wrap_pin
                        && *installation == InstallationPhase::Unprepared =>
                    {
                        *installation = InstallationPhase::Claimed {
                            approval: stamp.clone(),
                        };
                        Ok(())
                    }
                    _ => Err(Denied),
                }
            },
            || {
                if self.installation_stamp(scope.wrap_pin) == Some(stamp.clone()) {
                    Ok(())
                } else {
                    Err(Denied)
                }
            },
        );
        result.is_ok()
            && self.current_scope(prepared).is_some()
            && self.installation_stamp(scope.wrap_pin) == Some(stamp)
    }
    /// A separately approved, immutable installation key creation. The
    /// distinct one-use creation review is consumed before native keygen.
    /// The exact real public fingerprint is persisted after durable readback.
    pub fn create_installation(
        &self,
        prepared: &PreparedInstallationWrapper,
    ) -> Option<InstallationKeyHandle> {
        let scope = self.current_scope(prepared)?;
        let stamp = self.installation_stamp(scope.wrap_pin)?;
        let key = prepared.create_installation(
            &self.root,
            || self.current_scope(prepared),
            || self.claim_installation_create(prepared),
        )?;
        let pin = key.fingerprint();
        if key.scope != scope || pin == [0; 32] {
            return None;
        }
        self.rows
            .update_locked_checked(
                &self.id,
                |row| {
                    if !self.matches(row) {
                        return Err(Denied);
                    }
                    match &mut row.phase {
                        Phase::Pinned {
                            wrap_pin,
                            installation,
                        } if *wrap_pin == scope.wrap_pin
                            && *installation
                                == (InstallationPhase::Claimed {
                                    approval: stamp.clone(),
                                }) =>
                        {
                            *installation = InstallationPhase::Ready { pin };
                            Ok(())
                        }
                        _ => Err(Denied),
                    }
                },
                || {
                    if self.current_scope(prepared).is_some()
                        && self.installation_stamp(scope.wrap_pin) == Some(stamp.clone())
                    {
                        Ok(())
                    } else {
                        Err(Denied)
                    }
                },
            )
            .ok()?;
        (self.expected_installation_pin(prepared) == Some(pin)).then_some(key)
    }
    pub fn expected_installation_pin(
        &self,
        prepared: &PreparedInstallationWrapper,
    ) -> Option<[u8; 32]> {
        let scope = self.current_scope(prepared)?;
        let Phase::Pinned {
            wrap_pin,
            installation: InstallationPhase::Ready { pin },
        } = self.row()?.phase
        else {
            return None;
        };
        (wrap_pin == scope.wrap_pin && pin != [0; 32] && self.current_scope(prepared).is_some())
            .then_some(pin)
    }
    /// Restore the exact independently recorded native installation key; no
    /// call accepts an external fingerprint or repairs an interrupted claim.
    pub fn open_installation(
        &self,
        prepared: &PreparedInstallationWrapper,
    ) -> Option<InstallationKeyHandle> {
        let pin = self.expected_installation_pin(prepared)?;
        let key = prepared.open_installation(&self.root, pin, || self.current_scope(prepared))?;
        (self.expected_installation_pin(prepared) == Some(pin)).then_some(key)
    }

    /// Retire the exact old slot even after its OS/connection authority has
    /// vanished. This only narrows authority; it never erases or rearms keys.
    pub fn retire(&self) -> bool {
        let result = self.rows.update_locked::<_, Denied, _>(&self.id, |row| {
            if !self.matches(row) {
                return Err(Denied);
            }
            row.phase = Phase::Retired;
            Ok(())
        });
        result.is_ok() && self.row().is_some_and(|r| r.phase == Phase::Retired)
    }
}
impl CurrentWrappingOwner for DurableWrappingOwner {
    fn current(&self) -> Option<WrappingOwnerState> {
        if !self.live() {
            return None;
        }
        let row = self.row()?;
        let expected_wrap_pin = match row.phase {
            Phase::Ready | Phase::Claimed => {
                if self.stamp().as_ref() != Some(&row.approval) {
                    return None;
                }
                None
            }
            Phase::Pinned { wrap_pin, .. } if wrap_pin != [0; 32] => Some(wrap_pin),
            _ => return None,
        };
        self.live().then(|| WrappingOwnerState {
            context: self.context.clone(),
            expected_wrap_pin,
        })
    }
    fn claim_create(&self, context: &InstallationWrappingContext) -> bool {
        if context != &self.context {
            return false;
        }
        let Some(stamp) = self.stamp() else {
            return false;
        };
        let result = self.rows.update_locked_checked(
            &self.id,
            |row| {
                if !self.matches(row) || row.phase != Phase::Ready || row.approval != stamp {
                    return Err(Denied);
                }
                row.phase = Phase::Claimed;
                Ok(())
            },
            || {
                if self.stamp() == Some(stamp.clone()) {
                    Ok(())
                } else {
                    Err(Denied)
                }
            },
        );
        result.is_ok()
            && self
                .row()
                .is_some_and(|r| r.phase == Phase::Claimed && r.approval == stamp)
            && self.stamp() == Some(stamp)
    }
}
