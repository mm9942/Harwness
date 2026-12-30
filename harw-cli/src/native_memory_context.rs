//! Purpose-specific native Memory/Dream context review. This entry is separate
//! from WorkDriver and does not create an Agent, mount a source or authorize
//! a read. The caller must be an admitted local owner on the isolated runtime.
use harw_agent_artifact::ArtifactDigest;
use harw_agent_compiler::model_pack::{LinkError,
    memory_context_pack::{CheckedMemoryContext, ContextRole, FeatureTag,
        MemoryContextBuild, MemoryContextLayout, assemble_memory_context},
    signal_graph::BoundProfile};
use harw_memory::routing::MemorySpaceRef;
use harw_native_model::{Engine, Error, PackagePin, VerifiedPackage};
use harw_native_model_bridge::session_context::{ContextAdmission, ContextAdvice, ContextRefusal,
    memory_features::{Advisor, FeatureRow, Grant, Layout, Role, Selection, Signal}};

/// Real statically linked factory. The hash is from the independently reviewed
/// build; the interface is compared against the converted native layout.
pub struct MemoryContextFactory<E: Engine<Request = FeatureRow, Response = ContextAdvice>> {
    pub interface: &'static [u8],
    pub implementation: ArtifactDigest,
    pub construct: for<'a> fn(VerifiedPackage<'a>) -> Result<E, Error>,
}

/// The trusted owner must authorize every field for this exact review purpose
/// in addition to the session, turn, mount, selected fact and layout.
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct ReviewBinding {
    pub owner: ArtifactDigest,
    pub role: ContextRole,
    pub release: ArtifactDigest,
    pub profile: ArtifactDigest,
}

pub struct LinkedMemoryContext<E: Engine<Request = FeatureRow, Response = ContextAdvice>> {
    checked: CheckedMemoryContext<'static>,
    layout: Layout,
    pin: PackagePin,
    factory: MemoryContextFactory<E>,
}

fn native_layout(layout: &MemoryContextLayout) -> Layout {
    Layout {
        role: match layout.role { ContextRole::Memory => Role::Memory, ContextRole::Dream => Role::Dream },
        version: layout.version,
        slots: layout.slots.map(|s| match s {
            FeatureTag::Unknown => Signal::Unknown,
            FeatureTag::FactKind => Signal::FactKind,
            FeatureTag::UpdatedUnixNanos => Signal::UpdatedUnixNanos,
            FeatureTag::StoredConfidence => Signal::StoredConfidence,
            FeatureTag::OfferedRecords => Signal::OfferedRecords,
            FeatureTag::OmittedRecords => Signal::OmittedRecords,
            FeatureTag::UsedRecords => Signal::UsedRecords,
        }),
    }
}

impl<E: Engine<Request = FeatureRow, Response = ContextAdvice>> MemoryContextFactory<E> {
    /// This does not construct an engine, or presume that the selected model
    /// is available at runtime. Separate role/layout/pack/factory pins must
    /// agree; no WorkState or RecallMetadataV1 constructor can substitute.
    pub fn link(self, build: MemoryContextBuild<'static>, ir: &[u8], manifest: &[u8],
        declaration: &[u8]) -> Result<LinkedMemoryContext<E>, LinkError> {
        let checked = assemble_memory_context(build, ir, manifest, declaration)?;
        let layout = native_layout(checked.layout());
        if layout.interface() != checked.layout().interface()
            || self.interface != layout.interface().as_slice()
            || ArtifactDigest::of(self.interface) != checked.pack().interface {
            return Err(LinkError::Interface);
        }
        if self.implementation != checked.pack().implementation { return Err(LinkError::Implementation); }
        let pin = PackagePin {
            interface: checked.pack().interface.to_hex().parse().map_err(|_| LinkError::Interface)?,
            weights: checked.pack().weights.digest.to_hex().parse().map_err(|_| LinkError::Weights)?,
        };
        Ok(LinkedMemoryContext { checked, layout, pin, factory: self })
    }
}

impl<E: Engine<Request = FeatureRow, Response = ContextAdvice>> LinkedMemoryContext<E> {
    #[must_use]
    pub fn signal_profile(&self) -> &BoundProfile { self.checked.signal_profile() }

    #[must_use]
    pub fn binding(&self) -> ReviewBinding {
        ReviewBinding { owner: self.checked.owner(), role: self.checked.role(),
            release: self.checked.release(), profile: self.signal_profile().checked().digest() }
    }

    /// The caller supplies the actual independently verified consuming owner
    /// and a fresh live authorization callback on the existing isolated model
    /// runtime. The callback must bind resource admission and current grants
    /// to the product proof, including the reserved deadline and stop signal;
    /// a matching owner digest alone never permits read
    /// or load. No context or model output is persisted by this entry.
    pub fn review<'store, 'turn>(&self, actual_owner: ArtifactDigest,
        selection: &Selection<'_, 'store>,
        deadline: std::time::Instant,
        owner_abort: impl Fn() -> bool + Send + Sync + 'static,
        mut current: impl FnMut(&ReviewBinding, &ContextAdmission,
            MemorySpaceRef<'store>, &str, &Layout) -> Option<Grant<'turn>>,
    ) -> Result<Option<ContextAdvice>, ContextRefusal> {
        let binding = self.binding();
        if binding.owner != actual_owner { return Err(ContextRefusal::Denied); }
        let turn = selection.session.native_turn_abort_probe(selection.handle)
            .ok_or(ContextRefusal::Denied)?;
        // The owner supplies a reservation deadline, not a model-selected
        // timeout. This predicate carries no source bytes or permission.
        Advisor::<E>::review_selected_cancellable(self.layout, self.pin, self.checked.weights(), selection,
            |admission, source, name, layout| current(&binding, admission, source, name, layout),
            self.factory.construct, move || std::time::Instant::now() >= deadline || turn() || owner_abort())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use harw_agent_compiler::model_pack::{Requirement, Storage, Weights,
        memory_context_pack::{IrSchema, LayoutSchema, MemoryContextIr, MemoryContextPack, PackSchema, WIDTH},
        signal_graph::StrandKind};
    use harw_native_model::Cancellation;
    use std::num::NonZeroU32;

    struct NeverRun;
    impl Engine for NeverRun {
        type Request = FeatureRow;
        type Response = ContextAdvice;
        fn infer(&self, _: FeatureRow, _: &Cancellation) -> Result<ContextAdvice, Error> {
            panic!("link must not infer")
        }
    }

    #[test]
    fn both_roles_link_only_their_actual_native_layout() -> Result<(), Box<dyn std::error::Error>> {
        let owner = ArtifactDigest::of(b"fixture owner");
        let source = b"fixture feature source";
        let weights = b"fixture weights";
        let target = "fixture-target";
        let mut slots = [FeatureTag::Unknown; WIDTH];
        slots[1] = FeatureTag::FactKind;
        slots[4] = FeatureTag::UpdatedUnixNanos;
        slots[7] = FeatureTag::StoredConfidence;
        slots[8] = FeatureTag::OfferedRecords;
        slots[10] = FeatureTag::OmittedRecords;
        slots[25] = FeatureTag::UsedRecords;
        for (role, strand) in [(ContextRole::Memory, StrandKind::MemoryContextReview),
                               (ContextRole::Dream, StrandKind::DreamContextReview)] {
            let layout = MemoryContextLayout { schema: LayoutSchema::V1, role, version: NonZeroU32::MIN, slots };
            assert_eq!(native_layout(&layout).interface(), layout.interface());
            let interface: &'static [u8] = layout.interface().leak();
            let pack = MemoryContextPack { schema: PackSchema::V1,
                product: harw_agent_dsl::ids::DefinitionId::parse("fixture.model.context@1")?,
                version: serde_json::from_str(r#""1.0.0""#)?, target: target.into(),
                interface: ArtifactDigest::of(interface), implementation: ArtifactDigest::of(source),
                weights: Weights { storage: Storage::Embedded, digest: ArtifactDigest::of(weights) },
            };
            let ir = MemoryContextIr { schema: IrSchema::V1, owner, role, layout: layout.digest()?,
                pack: pack.digest()?, review: Requirement::Required };
            let release = ir.digest()?;
            let layout_pin = ir.layout;
            let build = || MemoryContextBuild { role, owner, release, layout: layout_pin,
                target, implementation: source, weights, storage: Storage::Embedded };
            let provider = |interface| MemoryContextFactory::<NeverRun> {
                interface, implementation: ArtifactDigest::of(source),
                construct: |_| panic!("link must not load"),
            };
            let (i,p,l) = (serde_json::to_vec(&ir)?, serde_json::to_vec(&pack)?, serde_json::to_vec(&layout)?);
            let linked = provider(interface).link(build(), &i, &p, &l)?;
            assert_eq!(linked.binding().role, role);
            assert_eq!(linked.signal_profile().checked().order(), &[strand]);
            assert_eq!(provider(b"wrong interface").link(build(), &i, &p, &l).err(), Some(LinkError::Interface));
        }
        Ok(())
    }
}
