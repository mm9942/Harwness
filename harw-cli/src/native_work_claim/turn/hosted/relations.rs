//! Structured local review on the originating host. This path can check a
//! compiled constructor and capture scoped observations. It never loads an
//! engine, publishes a capability, writes a memory or authorizes disclosure.
use super::{HostedTurnOwner, TurnBinding, TurnOwner};
use harw_agent_artifact::ArtifactDigest;
use harw_agent_compiler::model_pack::{
    LinkError, Requirement,
    relation_pack::{CheckedRelations, RelationBuild, assemble_relations, relation_interface},
    relations::{CheckedLayout, Field, FieldName, Mask, Source},
};
use harw_knowledge::{
    ArtifactId, OriginProjectId,
    memory::palace::RelationReadError,
};
use harw_native_model::{Engine, Error, VerifiedPackage};
use harw_native_model_bridge::session_context::ContextAdvice;
use harw_types::ContentDigest;
use std::num::NonZeroU64;

// Wire and navigation ceilings must agree without a compiler -> store edge.
const _: () = assert!(
    harw_agent_compiler::model_pack::relations::MAX_DIRECT_LINKS as usize
        == harw_knowledge::memory::palace::MAX_DIRECT_LINKS
);

/// Independent inputs supplied by a statically compiled host. There is no
/// string-based lookup, type erasure or conversion from a V1 factory.
///
/// A WorkState constructor cannot fulfill the structured review ABI.
///
/// ```compile_fail,E0271
/// use harw_cli::native_work_claim::turn::relations::RelationFactory;
/// use harw_native_model_bridge::work_state::ErasedWorkEngine;
/// fn wrong_input(_: RelationFactory<ErasedWorkEngine>) {}
/// ```
pub struct RelationFactory<E: Engine<Request = RelationRow, Response = ContextAdvice>> {
    pub interface: &'static [u8],
    pub implementation: ArtifactDigest,
    pub construct: fn(VerifiedPackage<'static>) -> Result<E, Error>,
}

/// Passive link. No public activation or access to the constructor through
/// this token. Keep the checked package and constructor together.
pub struct LinkedRelations<E: Engine<Request = RelationRow, Response = ContextAdvice>> {
    checked: CheckedRelations<'static>,
    _factory: RelationFactory<E>,
}

impl<E: Engine<Request = RelationRow, Response = ContextAdvice>> LinkedRelations<E> {
    /// The product's checked default profile is retained with the actual
    /// typed factory. This exposes metadata only; no constructor or grant.
    pub fn signal_profile(&self) -> &harw_agent_compiler::model_pack::signal_graph::BoundProfile {
        self.checked.signal_profile()
    }
}

impl<E: Engine<Request = RelationRow, Response = ContextAdvice>> RelationFactory<E> {
    /// Compare the actual compiled entry to an independently reviewed build.
    /// The caller must derive the implementation digest from that build.
    ///
    /// # Errors
    /// Rejects unreviewed declarations, substituted source, ABI or weights.
    pub fn link(
        self, build: RelationBuild<'static>, ir: &[u8], manifest: &[u8], layout: &[u8],
    ) -> Result<LinkedRelations<E>, LinkError> {
        let checked = assemble_relations(build, ir, manifest, layout)?;
        if self.interface != relation_interface(checked.layout().digest()).as_slice()
            || ArtifactDigest::of(self.interface) != checked.pack().interface
        {
            return Err(LinkError::Interface);
        }
        if self.implementation != checked.pack().implementation {
            return Err(LinkError::Implementation);
        }
        Ok(LinkedRelations { checked, _factory: self })
    }
}

/// One explicit owner selection. A Palace read is local to this exact
/// project, mounted store, selected node and filtered navigation revision.
pub struct PalaceSelection<'a> {
    pub provider: &'a harw_registry_defaults::PalaceToolProvider,
    pub project: &'a OriginProjectId,
    pub node: &'a ArtifactId,
    pub revision: ContentDigest,
}

/// Opaque references are meaningful only in this turn, job and grant.
/// Raw paths, IDs, revisions and bodies are excluded from model features.
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct Endpoint {
    pub identity: ContentDigest,
    pub revision: ContentDigest,
}

#[derive(PartialEq, Eq)]
pub enum Observation {
    Direct { source: Endpoint, targets: Vec<Endpoint> },
    Records(u32),
    Unknown,
    Conflicting,
    Absent,
}

impl Observation {
    fn shape(&self) -> (Mask, usize) {
        match self {
            Self::Direct { targets, .. } => (Mask::Known, targets.len()),
            Self::Records(_) => (Mask::Known, 1),
            Self::Unknown => (Mask::Unknown, 0),
            Self::Conflicting => (Mask::Conflicting, 0),
            Self::Absent => (Mask::Absent, 0),
        }
    }
}

/// No Deserialize or public constructor. Observation order is the reviewed
/// layout order, independent of file iteration and model ranking.
#[derive(PartialEq, Eq)]
pub struct RelationRow {
    layout: ArtifactDigest,
    // Commit to the host evidence without exporting its constituents.
    provenance: ContentDigest,
    fields: Vec<(FieldName, Observation)>,
}

impl RelationRow {
    pub fn layout(&self) -> ArtifactDigest { self.layout }
    pub fn provenance(&self) -> ContentDigest { self.provenance }
    pub fn fields(&self) -> &[(FieldName, Observation)] { &self.fields }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CaptureError {
    Denied,
    Stale,
    Unavailable,
    Bounds,
    Missing(FieldName, Mask),
}

fn endpoint(
    scope: ContentDigest, project: &OriginProjectId, id: &ArtifactId, revision: ContentDigest,
) -> Endpoint {
    let mut bytes = b"harw/direct-context/identity/v1\0".to_vec();
    bytes.extend_from_slice(scope.as_bytes());
    bytes.extend_from_slice(project.as_str().as_bytes()); // fixed 32 hex digits
    bytes.extend_from_slice(id.as_str().as_bytes());
    let identity = ContentDigest::of(&bytes);
    let mut version = b"harw/direct-context/revision/v1\0".to_vec();
    version.extend_from_slice(identity.as_bytes());
    version.extend_from_slice(revision.as_bytes());
    Endpoint { identity, revision: ContentDigest::of(&version) }
}

fn direct(
    selected: &PalaceSelection<'_>, scope: ContentDigest,
) -> Result<Observation, CaptureError> {
    use RelationReadError::{Conflicting, Denied, Overflow, Stale, Unavailable, Unknown};
    let targets = match selected.provider.native_project_links(
        selected.project, selected.node, &selected.revision.to_string(),
    ) {
        Ok(targets) => targets,
        Err(Unknown) => return Ok(Observation::Unknown),
        Err(Conflicting) => return Ok(Observation::Conflicting),
        Err(Stale) => return Err(CaptureError::Stale),
        Err(Denied) => return Err(CaptureError::Denied),
        Err(Unavailable) => return Err(CaptureError::Unavailable),
        Err(Overflow) => return Err(CaptureError::Bounds),
    };
    let source = endpoint(scope, selected.project, selected.node, selected.revision);
    let targets = targets.into_iter().map(|(id, revision)| {
        let revision = revision.parse().map_err(|_| CaptureError::Unavailable)?;
        Ok(endpoint(scope, selected.project, &id, revision))
    }).collect::<Result<Vec<_>, CaptureError>>()?;
    Ok(Observation::Direct { source, targets })
}

fn project(
    layout: &CheckedLayout,
    provenance: ContentDigest,
    mut read_links: impl FnMut() -> Result<Observation, CaptureError>,
    mut read_counts: impl FnMut() -> Result<(u32, u32, u32), CaptureError>,
) -> Result<RelationRow, CaptureError> {
    let mut fields = Vec::with_capacity(layout.fields().len());
    let mut counts = None;
    for field in layout.fields() {
        let value = match field {
            Field { requirement: Requirement::Forbidden, .. } => Observation::Absent,
            Field { name: FieldName::PalaceLinks, .. } => read_links()?,
            _ => {
                let (offered, omitted, used) = match counts {
                    Some(row) => row,
                    None => {
                        let row = read_counts()?;
                        counts = Some(row);
                        row
                    }
                };
                Observation::Records(match field.name {
                    FieldName::OfferedRecords => offered,
                    FieldName::OmittedRecords => omitted,
                    FieldName::UsedRecords => used,
                    FieldName::PalaceLinks => return Err(CaptureError::Denied),
                })
            }
        };
        let (mask, count) = value.shape();
        if matches!(&value, Observation::Records(_)) && field.name == FieldName::PalaceLinks {
            return Err(CaptureError::Denied);
        }
        if !field.accepts(mask, count) {
            return Err(if mask == Mask::Known { CaptureError::Bounds }
                else { CaptureError::Missing(field.name, mask) });
        }
        fields.push((field.name, value));
    }
    Ok(RelationRow { layout: layout.digest(), provenance, fields })
}

impl HostedTurnOwner<'_> {
    /// Capture for local advisory review only. The caller must independently
    /// authenticate this purpose, exact release, layout, job, session and
    /// selected mount. Return the live grant generation on every check and
    /// None on denial or ambiguity. A WorkAdvice approval does not grant this
    /// purpose. The result is a historical observation, never a reusable grant.
    ///
    /// # Errors
    /// Rejects a foreign owner, expired attempt, changed selection or missing
    /// mandatory signal. An unavailable or stale source cannot become a zero.
    pub fn capture_relations<E: Engine<Request = RelationRow, Response = ContextAdvice>>(
        &self,
        product: &LinkedRelations<E>,
        expected: &TurnBinding,
        selection: Option<&PalaceSelection<'_>>,
        mut authorize: impl FnMut(
            &TurnBinding, ArtifactDigest, &CheckedLayout, Option<&PalaceSelection<'_>>,
        ) -> Option<NonZeroU64>,
    ) -> Result<RelationRow, CaptureError> {
        let checked = &product.checked;
        let layout = checked.layout();
        let reads_links = layout.fields().iter().any(|field| {
            field.source == Source::ReviewedProjectPalace && field.requirement != Requirement::Forbidden
        });
        if reads_links != selection.is_some() {
            return Err(CaptureError::Denied);
        }
        let check = || {
            if self.artifact() != Some(checked.owner()) || self.current().as_ref() != Some(expected) {
                return Err(CaptureError::Stale);
            }
            Ok(())
        };
        let mut grant = || {
            check()?;
            let generation = authorize(expected, checked.release(), layout, selection)
                .ok_or(CaptureError::Denied)?;
            check()?;
            Ok::<_, CaptureError>(generation)
        };
        let generation = grant()?;
        let mut seed = b"harw/direct-context/capture/v1\0".to_vec();
        seed.extend_from_slice(expected.admission.scope().as_bytes());
        seed.extend_from_slice(expected.turn_revision.as_bytes());
        seed.extend_from_slice(checked.release().as_bytes());
        seed.extend_from_slice(&generation.get().to_be_bytes());
        let scope = ContentDigest::of(&seed);
        if let Some(selected) = selection {
            seed.extend_from_slice(selected.project.as_str().as_bytes());
            seed.extend_from_slice(selected.revision.as_bytes());
            seed.extend_from_slice(selected.node.as_str().as_bytes());
        }
        let provenance = ContentDigest::of(&seed);
        let capture = || project(layout, provenance, || {
            direct(selection.ok_or(CaptureError::Denied)?, scope)
        }, || {
            let (activity, revision) = self.session.native_context_snapshot(self.handle)
                .ok_or(CaptureError::Unavailable)?;
            let (_, _, admitted, _) = self.work.observation::<harw_ops::work_driver::ApprovedWork>(self.session,self.handle)
                .ok_or(CaptureError::Denied)?;
            if revision != admitted {
                return Err(CaptureError::Stale);
            }
            Ok((activity.offered_records, activity.omitted_records, activity.used_records))
        });
        readback(generation, capture, grant)
    }
}

fn readback(
    generation: NonZeroU64,
    mut capture: impl FnMut() -> Result<RelationRow, CaptureError>,
    mut grant: impl FnMut() -> Result<NonZeroU64, CaptureError>,
) -> Result<RelationRow, CaptureError> {
    let row = capture()?;
    if grant()? != generation || capture()? != row || grant()? != generation {
        return Err(CaptureError::Stale);
    }
    Ok(row)
}

#[cfg(test)]
mod tests {
    use super::*;
    use harw_agent_compiler::model_pack::relations::{MaskPolicy, RelationLayout};

    fn declaration() -> Result<RelationLayout, LinkError> {
        RelationLayout::decode(include_bytes!(concat!(
            env!("CARGO_MANIFEST_DIR"), "/../harw-agent-compiler/tests/fixtures/direct-context-layout.json"
        )))
    }

    #[test]
    fn linked_relation_factory_retains_exact_default_profile_without_activation()
        -> Result<(), Box<dyn std::error::Error>> {
        use harw_agent_compiler::model_pack::{
            Storage, Weights, relation_pack::{RelationAbi, RelationIr, RelationPack, RelationSchema},
            signal_graph::StrandKind,
        };
        use harw_native_model::Cancellation;
        struct NeverRun;
        impl Engine for NeverRun {
            type Request = RelationRow;
            type Response = ContextAdvice;
            fn infer(&self, _: RelationRow, _: &Cancellation) -> Result<ContextAdvice, Error> {
                panic!("link must never infer")
            }
        }
        let source = b"fixture relation implementation";
        let weights = b"fixture relation payload";
        let layout = declaration()?;
        let layout_pin = layout.digest()?;
        let interface: &'static [u8] = relation_interface(layout_pin).leak();
        let owner = ArtifactDigest::of(b"fixture owner");
        let target = "fixture-target";
        let pack = RelationPack {
            abi: RelationAbi::DirectContextV1,
            product: harw_agent_dsl::ids::DefinitionId::parse("fixture.model.relation@1")?,
            version: serde_json::from_str(r#""1.0.0""#)?,
            target: target.into(), interface: ArtifactDigest::of(interface),
            implementation: ArtifactDigest::of(source),
            weights: Weights { storage: Storage::Embedded, digest: ArtifactDigest::of(weights) },
        };
        let ir = RelationIr { schema: RelationSchema::V1, owner, layout: layout_pin,
            pack: pack.digest()?, review: Requirement::Required };
        let release = ir.digest()?;
        let build = || RelationBuild { owner, release, reviewed_layout: layout_pin, target,
            implementation: source, storage: Storage::Embedded, weights };
        let provider = |interface| RelationFactory::<NeverRun> {
            interface, implementation: ArtifactDigest::of(source),
            construct: |_| panic!("link must never construct"),
        };
        let (ir, pack, layout) = (serde_json::to_vec(&ir)?, serde_json::to_vec(&pack)?, serde_json::to_vec(&layout)?);
        let linked = provider(interface).link(build(), &ir, &pack, &layout)?;
        assert_eq!(linked.signal_profile().checked().order(), &[StrandKind::Relevance]);
        assert!(linked.signal_profile().verify(linked.signal_profile().checked().digest(),
            linked.signal_profile().bytes()).is_ok());
        assert_eq!(provider(b"other ABI").link(build(), &ir, &pack, &layout).err(),
            Some(LinkError::Interface));
        Ok(())
    }

    #[test]
    fn ordered_projection_keeps_zero_empty_unknown_and_forbidden_distinct() -> Result<(), LinkError> {
        let mut layout = declaration()?;
        let pin = layout.compile(layout.digest()?)?;
        let scope = ContentDigest::of(b"fixture scope");
        let a = Endpoint { identity: scope, revision: ContentDigest::of(b"a") };
        let row = project(&pin, scope, || Ok(Observation::Direct { source: a, targets: vec![] }),
            || Ok((0, 7, 3))).map_err(|_| LinkError::Contract)?;
        assert_eq!(row.layout(), pin.digest());
        assert_eq!(row.provenance(), scope);
        assert!(matches!(row.fields(), [
            (FieldName::PalaceLinks, Observation::Direct { targets, .. }),
            (FieldName::OfferedRecords, Observation::Records(0)),
            (FieldName::OmittedRecords, Observation::Absent),
            (FieldName::UsedRecords, Observation::Records(3)),
        ] if targets.is_empty()));
        for mask in [Mask::Unknown, Mask::Conflicting] {
            let links = || Ok(if mask == Mask::Unknown { Observation::Unknown } else { Observation::Conflicting });
            let required = project(&pin, scope, links, || Err(CaptureError::Denied));
            assert_eq!(required.err(), Some(CaptureError::Missing(FieldName::PalaceLinks, mask)));
            layout.fields[0].requirement = Requirement::Optional;
            layout.fields[0].masks = MaskPolicy::KnownUnknownConflicting;
            let permitted = layout.compile(layout.digest()?)?;
            let projected = project(&permitted, scope, links, || Ok((0, 0, 0)))
                .map_err(|_| LinkError::Contract)?;
            assert_eq!(projected.fields()[0].1.shape(), (mask, 0));
        }
        layout.fields[0].requirement = Requirement::Forbidden;
        layout.fields[0].masks = MaskPolicy::AbsentOnly;
        let counts = layout.compile(layout.digest()?)?;
        assert!(project(&counts, scope, || Err(CaptureError::Denied), || Ok((1, 0, 0))).is_ok());
        assert_eq!(project(&counts, scope, || Err(CaptureError::Denied),
            || Err(CaptureError::Stale)).err(), Some(CaptureError::Stale));
        Ok(())
    }

    #[test]
    fn same_source_with_new_target_revision_or_grant_cannot_replay() -> Result<(), LinkError> {
        let layout = declaration()?;
        let pin = layout.compile(layout.digest()?)?;
        let scope = ContentDigest::of(b"turn");
        let project_id = OriginProjectId::parse(&"a".repeat(32)).ok_or(LinkError::Product)?;
        let key = ArtifactId::new("palace/fixture");
        let other = ContentDigest::of(b"other");
        let source = endpoint(scope, &project_id, &ArtifactId::new("palace/source"), scope);
        let target = endpoint(scope, &project_id, &key, scope);
        let changed = endpoint(scope, &project_id, &key, other);
        assert_eq!(changed.identity, target.identity);
        assert_ne!(changed.revision, target.revision);
        assert_ne!(endpoint(other, &project_id, &key, scope).identity, target.identity);
        let row = |to| project(&pin, scope, || Ok(Observation::Direct {
            source, targets: vec![to],
        }), || Ok((1, 0, 0)));
        let generation = NonZeroU64::MIN;
        let mut first = true;
        let stale = readback(generation, || row(if std::mem::take(&mut first) {
            target
        } else { changed }), || Ok(generation));
        assert_eq!(stale.err(), Some(CaptureError::Stale));
        let replaced = NonZeroU64::new(2).ok_or(LinkError::Contract)?;
        assert_eq!(readback(generation, || row(target), || Ok(replaced)).err(),
            Some(CaptureError::Stale));
        let mut allowed = true;
        let revoked = readback(generation, || row(target), || {
            std::mem::take(&mut allowed).then_some(generation).ok_or(CaptureError::Denied)
        });
        assert_eq!(revoked.err(), Some(CaptureError::Denied));
        assert!(readback(generation, || row(target), || Ok(generation)).is_ok());
        Ok(())
    }
}
