//! Text-free, revision-bound projections for local memory and Dream advice.
//! Run on the existing isolated model worker. The owner must supply the real
//! layout from its reviewed model manifest and resolve permissions live.
//! This module never opens a transcript, executes an action or writes a fact.

use std::num::{NonZeroU32, NonZeroU64};

use harw_memory::{
    FactType,
    routing::{
        MemorySpaceRef,
        mounted_facts::{CurrentFactAccess, MountedFactSource, NativeRecallMetadata},
    },
};
use harw_native_model::{PackagePin, VerifiedPackage};

use super::{
    AgentSession, ContentDigest, ContextAdmission, ContextAdvice, ContextRefusal, Engine,
    ModelError, NativeModel, TurnActivity, TurnHandle,
};

pub const WIDTH: usize = 26;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Role {
    Memory,
    Dream,
}

/// Stable wire tags for the bridge interface. Slot order is model-specific.
/// An ungrounded feature, including an unavailable episode signal, stays Unknown.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum Signal {
    Unknown = 0,
    FactKind = 1,
    UpdatedUnixNanos = 2,
    StoredConfidence = 3,
    OfferedRecords = 4,
    OmittedRecords = 5,
    UsedRecords = 6,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Layout {
    pub role: Role,
    pub version: NonZeroU32,
    pub slots: [Signal; WIDTH],
}

impl Layout {
    /// Canonical interface bytes for the trusted PackagePin. Changing the
    /// role, feature version or any slot requires a different interface pin.
    pub fn interface(&self) -> Vec<u8> {
        let mut bytes = b"harw/native/memory-context/1\0".to_vec();
        bytes.push(match self.role {
            Role::Memory => 1,
            Role::Dream => 2,
        });
        bytes.extend_from_slice(&self.version.get().to_le_bytes());
        bytes.extend(self.slots.iter().map(|signal| *signal as u8));
        bytes
    }

    fn uses_context(&self) -> bool {
        self.slots.iter().any(|signal| {
            matches!(
                signal,
                Signal::OfferedRecords | Signal::OmittedRecords | Signal::UsedRecords
            )
        })
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Value {
    Missing,
    Kind(FactType),
    UnixNanos(i128),
    Confidence(f32),
    Records(u32),
}

/// Only typed observations reach the engine. No source identifiers, grants,
/// evidence labels, mount names, scope digests or revision tokens are included.
pub struct FeatureRow {
    pub layout: Layout,
    pub values: [Value; WIDTH],
}

impl FeatureRow {
    fn project(
        layout: Layout,
        fact: &NativeRecallMetadata,
        activity: Option<TurnActivity>,
    ) -> Option<Self> {
        let values = layout.slots.map(|signal| match signal {
            Signal::Unknown => Value::Missing,
            Signal::FactKind => Value::Kind(fact.fact_type),
            Signal::UpdatedUnixNanos => Value::UnixNanos(fact.updated.unix_timestamp_nanos()),
            Signal::StoredConfidence => Value::Confidence(fact.confidence),
            Signal::OfferedRecords => activity
                .map(|a| Value::Records(a.offered_records))
                .unwrap_or(Value::Missing),
            Signal::OmittedRecords => activity
                .map(|a| Value::Records(a.omitted_records))
                .unwrap_or(Value::Missing),
            Signal::UsedRecords => activity
                .map(|a| Value::Records(a.used_records))
                .unwrap_or(Value::Missing),
        });
        values.iter().any(|v| *v != Value::Missing).then_some(Self { layout, values })
    }
}

/// Host-selected observation fences. A missing context revision disables
/// reading the ledger. Equal counters never substitute for a revision.
/// The owner generation must change on revocation, regrant or reassignment.
/// A context revision must identify this exact session, turn and ledger epoch.
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct Revisions {
    pub owner_generation: NonZeroU64,
    pub fact: ContentDigest,
    pub context: Option<ContentDigest>,
}

/// Return only for current joint permission to use this fact and any selected
/// context in this precise role, version, slot layout and authenticated turn.
/// Return None on a failed, unknown or ambiguous authorization check.
/// With a context revision the owner must bind these counts and that revision
/// in one authorized snapshot, e.g. under its existing writer fence. If the
/// owner cannot do so it must omit both. The bridge checks the observation
/// independently against the actual running turn's ledger.
pub struct Grant<'turn> {
    pub access: CurrentFactAccess<'turn>,
    pub revisions: Revisions,
    pub activity: Option<TurnActivity>,
}

pub struct Selection<'a, 'store> {
    pub session: &'a AgentSession,
    pub handle: &'a TurnHandle,
    pub admission: &'a ContextAdmission,
    pub mount: &'a MountedFactSource<'store>,
    /// From the trusted mount resolver for this owner and session.
    pub source: MemorySpaceRef<'store>,
    pub name: &'a str,
    pub execution_node: &'a str,
    pub expected: Revisions,
}

#[derive(PartialEq)]
struct Snapshot {
    fact: NativeRecallMetadata,
    // Host-only sequence. A replay after eviction can have identical counts.
    activity: Option<(TurnActivity, NonZeroU64)>,
}

impl<'store> Selection<'_, 'store> {
    fn snapshot<'turn>(
        &self,
        layout: &Layout,
        current: &mut impl FnMut(
            &ContextAdmission,
            MemorySpaceRef<'store>,
            &str,
            &Layout,
        ) -> Option<Grant<'turn>>,
    ) -> Result<Snapshot, ContextRefusal> {
        let mut authorized_activity = None;
        let mut admit = |source: MemorySpaceRef<'store>, name: &str| {
            if source != self.source
                || name != self.name
                || !self.admission.matches(self.session, self.handle)
            {
                return Err(ContextRefusal::Denied);
            }
            let grant = current(self.admission, source, name, layout)
                .ok_or(ContextRefusal::Denied)?;
            if grant.revisions != self.expected {
                return Err(ContextRefusal::Stale);
            }
            if grant.activity.is_some() != grant.revisions.context.is_some() {
                return Err(ContextRefusal::Denied);
            }
            if let Some(activity) = grant.activity {
                if authorized_activity.replace(activity).is_some_and(|old| old != activity) {
                    return Err(ContextRefusal::Stale);
                }
            }
            Ok(grant.access)
        };
        // The mount invokes this check on both sides of the exact bounded read.
        let mut refusal = ContextRefusal::Denied;
        let fact = self
            .mount
            .read_native_metadata(self.name, self.execution_node, |source, name| {
                admit(source, name).map_err(|e| refusal = e).ok()
            })
            .map_err(|_| refusal)?
            .ok_or(ContextRefusal::Stale)?;
        if fact.revision != self.expected.fact {
            return Err(ContextRefusal::Stale);
        }
        let activity = if layout.uses_context() && self.expected.context.is_some() {
            let row = self.session.native_context_snapshot(self.handle)
                .ok_or(ContextRefusal::Stale)?;
            admit(self.source, self.name)?;
            if Some(row.0) != authorized_activity
                || self.session.native_context_snapshot(self.handle) != Some(row)
            {
                return Err(ContextRefusal::Stale);
            }
            Some(row)
        } else {
            None
        };
        Ok(Snapshot { fact, activity })
    }
}

/// One immutable layout and execution scope per verified model instance.
/// The native lifecycle provides exclusive inference and cancellation.
pub struct Advisor<E> {
    model: NativeModel<E>,
    layout: Layout,
    scope: ContentDigest,
    pin: PackagePin,
}

impl<E: Engine<Request = FeatureRow, Response = ContextAdvice>> Advisor<E> {
    /// Supply the independently approved pin, never one derived from an
    /// untrusted package. Only synthetic fixtures compute pins in tests.
    pub fn start(
        layout: Layout,
        scope: ContentDigest,
        pin: PackagePin,
        weights: &[u8],
        load: impl FnOnce(VerifiedPackage<'_>) -> Result<E, ModelError>,
    ) -> Result<Self, ModelError> {
        let model = NativeModel::default();
        model.start(pin, &layout.interface(), weights, scope, load)?;
        Ok(Self {
            model,
            layout,
            scope,
            pin,
        })
    }

    /// The owner callback must resolve fresh grants for the joint source
    /// selection. Even abstention is discarded after a binding change.
    /// Ok(None) means that no configured slot had an observation.
    pub fn infer<'store, 'turn>(
        &self,
        selection: &Selection<'_, 'store>,
        mut current: impl FnMut(
            &ContextAdmission,
            MemorySpaceRef<'store>,
            &str,
            &Layout,
        ) -> Option<Grant<'turn>>,
    ) -> Result<Option<ContextAdvice>, ContextRefusal> {
        if selection.admission.scope() != self.scope
            || (!self.layout.uses_context() && selection.expected.context.is_some())
        {
            return Err(ContextRefusal::Denied);
        }
        let before = selection.snapshot(&self.layout, &mut current)?;
        let Some(row) = FeatureRow::project(self.layout, &before.fact, before.activity.map(|row| row.0)) else {
            return Ok(None);
        };
        let turn = selection.session.native_turn_abort_probe(selection.handle);
        let advice = self.model.infer_pinned_cancellable(self.scope, self.pin, row,
            move || turn.as_ref().is_some_and(|probe| probe()))
            .map_err(ContextRefusal::Model)?;
        if selection.snapshot(&self.layout, &mut current)? != before {
            return Err(ContextRefusal::Stale);
        }
        Ok(Some(advice))
    }

    /// One product-selected review of the actual admitted source. Do not
    /// start the model for missing or denied observations. Keep the same
    /// independently pinned package and source snapshot across load, inference
    /// and teardown; even a returned abstention is discarded on change.
    /// The caller still owns the live permission, execution isolation and
    /// resource budget. This is not a new background worker or an effect.
    pub fn review_selected<'store, 'turn>(
        layout: Layout,
        pin: PackagePin,
        weights: &[u8],
        selection: &Selection<'_, 'store>,
        current: impl FnMut(
            &ContextAdmission, MemorySpaceRef<'store>, &str, &Layout,
        ) -> Option<Grant<'turn>>,
        load: impl FnOnce(VerifiedPackage<'_>) -> Result<E, ModelError>,
    ) -> Result<Option<ContextAdvice>, ContextRefusal> {
        let turn = selection.session.native_turn_abort_probe(selection.handle);
        Self::review_selected_cancellable(layout, pin, weights, selection, current, load,
            move || turn.as_ref().is_some_and(|probe| probe()))
    }

    /// The real owner also supplies its independently reserved cancellation
    /// and deadline. It is not a permission check; grants and both snapshots
    /// must still be revalidated around every model phase.
    pub fn review_selected_cancellable<'store, 'turn>(
        layout: Layout,
        pin: PackagePin,
        weights: &[u8],
        selection: &Selection<'_, 'store>,
        mut current: impl FnMut(
            &ContextAdmission, MemorySpaceRef<'store>, &str, &Layout,
        ) -> Option<Grant<'turn>>,
        load: impl FnOnce(VerifiedPackage<'_>) -> Result<E, ModelError>,
        abort: impl Fn() -> bool + Send + Sync + 'static,
    ) -> Result<Option<ContextAdvice>, ContextRefusal> {
        let abort = std::sync::Arc::new(abort);
        let check = || if abort() { Err(ContextRefusal::Model(ModelError::Cancelled)) } else { Ok(()) };
        check()?;
        if !layout.uses_context() && selection.expected.context.is_some() {
            return Err(ContextRefusal::Denied);
        }
        let before = selection.snapshot(&layout, &mut current)?;
        check()?;
        let Some(row) = FeatureRow::project(layout, &before.fact, before.activity.map(|r| r.0))
            else { return Ok(None); };
        let scope = selection.admission.scope();
        let model = NativeModel::default();
        model.start(pin, &layout.interface(), weights, scope, |package| {
            if abort() { return Err(ModelError::Cancelled); }
            let engine = load(package)?;
            if abort() { return Err(ModelError::Cancelled); }
            Ok(engine)
        }).map_err(ContextRefusal::Model)?;
        let result = (|| {
            check()?;
            if selection.snapshot(&layout, &mut current)? != before {
                return Err(ContextRefusal::Stale);
            }
            check()?;
            let engine_abort = abort.clone();
            let advice = model.infer_pinned_cancellable(scope, pin, row, move || engine_abort())
                .map_err(ContextRefusal::Model)?;
            check()?;
            if selection.snapshot(&layout, &mut current)? != before {
                return Err(ContextRefusal::Stale);
            }
            check()?;
            Ok(advice)
        })();
        // Always stop a successfully loaded one-shot worker, including denied
        // or failed reviews. A stop failure can never publish advice.
        model.stop().map_err(ContextRefusal::Model)?;
        let advice = result?;
        check()?;
        if selection.snapshot(&layout, &mut current)? != before {
            return Err(ContextRefusal::Stale);
        }
        check()?;
        Ok(Some(advice))
    }

    pub fn cancel(&self) -> Result<(), ModelError> {
        self.model.cancel()
    }

    pub fn stop(&self) -> Result<(), ModelError> {
        self.model.stop()
    }
}

#[cfg(test)]
mod tests;
