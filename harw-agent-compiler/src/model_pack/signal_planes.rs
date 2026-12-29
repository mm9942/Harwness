//! Partitioned semantic signal program and explicit directional junctions.
//! Existing SignalGraph V1 remains unchanged. This layer checks separate
//! compiled plane inventories and independently selected transfer contracts.
//! It is not a running message bus, grant, export, or runtime isolation proof.
use super::{ArtifactDigest, canonical_json};
use super::signal_graph::{Budget, CheckedGraph, GraphError, Installed, SignalGraph, StrandKind, Timing};
use serde::{Deserialize,Serialize};
use std::collections::{BTreeMap,BTreeSet};

#[derive(Debug,Clone,Copy,PartialEq,Eq,PartialOrd,Ord,Serialize,Deserialize)]
#[serde(rename_all="kebab-case")]
pub enum Plane { ExternalInformation, InternalInformation, InternalSystem, Cognition }

#[derive(Debug,Clone,Copy,PartialEq,Eq,Serialize,Deserialize)]
pub enum ProgramSchema {
    #[serde(rename="harwness.signal-plane-program/v1")]
    V1,
}
#[derive(Debug,Clone,PartialEq,Eq,Serialize,Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PlaneGraph {
    pub plane:Plane,
    /// Independently reviewed logical execution/state partition. The actual
    /// runtime must enforce its memory, identity, lease and storage separation.
    pub partition:ArtifactDigest,
    pub graph:SignalGraph,
}
#[derive(Debug,Clone,Copy,PartialEq,Eq,PartialOrd,Ord,Serialize,Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Endpoint { pub plane:Plane,pub strand:StrandKind,pub schema:ArtifactDigest }

/// Every direction has its own purpose and policy. A return projection is
/// not an inverse call; a cognitive proposal never confers effect rights.
#[derive(Debug,Clone,Copy,PartialEq,Eq,PartialOrd,Ord,Serialize,Deserialize)]
#[serde(rename_all="kebab-case")]
pub enum JunctionKind {
    ExternalAdmission, InformationProjection, SystemObservation,
    KnowledgeProposal, ActionProposal, OutboundProjection, SystemExportProjection,
}
#[derive(Debug,Clone,Copy,PartialEq,Eq,Serialize,Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Junction {
    pub kind:JunctionKind,pub timing:Timing,pub from:Endpoint,pub to:Endpoint,
    pub owner:ArtifactDigest,pub implementation:ArtifactDigest,pub policy:ArtifactDigest,
    pub budget:Budget,
}
impl Junction {
    fn route_valid(self)->bool {
        use JunctionKind::*;
        use Plane::*;
        match (self.kind,self.from.plane,self.to.plane,self.timing) {
            (ExternalAdmission,ExternalInformation,InternalInformation,_)
            | (InformationProjection,InternalInformation,Cognition,_)
            | (SystemObservation,InternalSystem,Cognition,_)
            | (KnowledgeProposal,Cognition,InternalInformation,Timing::NextCycle)
            | (ActionProposal,Cognition,InternalSystem,Timing::NextCycle)
            | (OutboundProjection,InternalInformation,ExternalInformation,Timing::NextCycle)
            | (SystemExportProjection,InternalSystem,ExternalInformation,Timing::NextCycle)=>true,
            _=>false,
        }
    }
    fn key(self)->(Plane,StrandKind,Plane,StrandKind,JunctionKind) {
        (self.from.plane,self.from.strand,self.to.plane,self.to.strand,self.kind)
    }
}
#[derive(Debug,Clone,PartialEq,Eq,Serialize,Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PlaneProgram {
    pub schema:ProgramSchema,pub product:ArtifactDigest,pub planes:Vec<PlaneGraph>,pub junctions:Vec<Junction>,
}

/// Provided by the trusted compiler selection, not reconstructed from candidate JSON.
pub struct InstalledPlane<'a> {
    pub plane:Plane,pub partition:ArtifactDigest,pub owner:ArtifactDigest,
    pub graph:ArtifactDigest,pub inventory:&'a [Installed],
}
/// Independently compiled junction manifest including endpoint schemas and
/// reviewed policy/owner/implementation/budget. It is not a live transfer permit.
pub struct InstalledJunction { pub binding:Junction }

#[derive(Debug,Clone,Copy,PartialEq,Eq)]
pub enum ProgramError { Pin,Partition,Graph(GraphError),Direction,Endpoint,Junction,Projection }
impl std::fmt::Display for ProgramError {
    fn fmt(&self,f:&mut std::fmt::Formatter<'_>)->std::fmt::Result { write!(f,"incompatible signal plane program ({self:?})") }
}
impl std::error::Error for ProgramError {}

/// Checked topology only. State isolation, source proof, permissions, actual
/// publication/transfer admission, backpressure and next-cycle execution
/// are obligations of their real owners.
pub struct CheckedProgram {
    digest:ArtifactDigest,order:Vec<(Plane,StrandKind)>,junctions:Vec<Junction>,
    planes:BTreeMap<Plane,PlaneIdentity>,inventory:BTreeMap<(Plane,StrandKind),Installed>,
}
impl CheckedProgram {
    pub fn digest(&self)->ArtifactDigest { self.digest }
    pub fn order(&self)->&[(Plane,StrandKind)] { &self.order }
    pub fn junctions(&self)->&[Junction] { &self.junctions }
}
/// Exact checked composition identity of one plane. No mutable state or grant.
#[derive(Debug,Clone,Copy,PartialEq,Eq)]
pub struct PlaneIdentity { pub plane:Plane,pub partition:ArtifactDigest,pub owner:ArtifactDigest,pub graph:ArtifactDigest }

/// Exact source observation as resolved by the real live owner. Carry
/// original provenance across compartment crossings, even when persisted
/// internally; the current endpoint describes where the record is now.
#[derive(Debug,Clone,Copy,PartialEq,Eq)]
pub struct ObservationPin {
    pub origin:Plane,pub scope:ArtifactDigest,pub record:ArtifactDigest,
    pub provenance:ArtifactDigest,pub payload:ArtifactDigest,pub epoch:u64,pub endpoint:Endpoint,
}
#[derive(Debug,Clone,Copy,PartialEq,Eq)]
pub struct ProjectionPin {
    pub source:ObservationPin,pub destination:Endpoint,pub scope:ArtifactDigest,
    pub payload:ArtifactDigest,pub epoch:u64,
}
/// Correlation only; no authorization, owner receipt or payload transport.
pub struct JunctionCandidate {
    junction:Junction,projection:ProjectionPin,program:ArtifactDigest,
    source_plane:PlaneIdentity,destination_plane:PlaneIdentity,destination_installed:Installed,
}
impl JunctionCandidate {
    pub fn source(&self)->ObservationPin { self.projection.source }
    pub fn projection(&self)->ProjectionPin { self.projection }
    pub fn junction(&self)->Junction { self.junction }
    pub fn program(&self)->ArtifactDigest { self.program }
    pub fn source_plane(&self)->PlaneIdentity { self.source_plane }
    pub fn destination_plane(&self)->PlaneIdentity { self.destination_plane }
    pub fn destination_installed(&self)->Installed { self.destination_installed }
}
impl CheckedProgram {
    /// Match actual source/projection pins against one independently selected
    /// junction. The source and projection owners must separately verify
    /// the records, scope, policy, content, leases, and access. A matching
    /// digest is insufficient for actual transfer, export or execution.
    pub fn correlate(&self,junction:Junction,source:ObservationPin,projection:ProjectionPin)
        ->Result<JunctionCandidate,ProgramError> {
        let target_epoch=match junction.timing {
            Timing::SameCycle=>Some(source.epoch),
            Timing::NextCycle=>source.epoch.checked_add(1),
        };
        if !self.junctions.contains(&junction) || source.endpoint!=junction.from
            || projection.destination!=junction.to || projection.source!=source
            || target_epoch!=Some(projection.epoch)
            || [source.scope,source.record,source.provenance,source.payload,projection.scope,projection.payload]
                .iter().any(|p|!nonzero(*p)) {
            return Err(ProgramError::Projection);
        }
        let source_plane=*self.planes.get(&junction.from.plane).ok_or(ProgramError::Partition)?;
        let destination_plane=*self.planes.get(&junction.to.plane).ok_or(ProgramError::Partition)?;
        let destination_installed=*self.inventory.get(&(junction.to.plane,junction.to.strand)).ok_or(ProgramError::Endpoint)?;
        Ok(JunctionCandidate { junction,projection,program:self.digest,source_plane,destination_plane,destination_installed })
    }
}
fn nonzero(pin:ArtifactDigest)->bool { pin.as_bytes()!=&[0;32] }

impl PlaneProgram {
    pub fn digest(&self)->Result<ArtifactDigest,ProgramError> {
        let v=serde_json::to_value(self).map_err(|_|ProgramError::Pin)?;
        Ok(ArtifactDigest::of(&canonical_json(&v)))
    }
    /// Graph pins for each plane and junction binding pins must be selected
    /// independently of the submitted program. No endpoints are inferred
    /// from a shared semantic name or a shared implementation.
    pub fn check(&self,product:ArtifactDigest,expected:ArtifactDigest,
        installed_planes:&[InstalledPlane<'_>],installed_junctions:&[InstalledJunction])
        ->Result<CheckedProgram,ProgramError> {
        if !nonzero(product) || self.product!=product || !nonzero(expected) || self.digest()?!=expected {
            return Err(ProgramError::Pin);
        }
        let mut installed=BTreeMap::new();
        for p in installed_planes {
            if installed.insert(p.plane,p).is_some() { return Err(ProgramError::Partition); }
        }
        let mut planes=BTreeMap::<Plane,&PlaneGraph>::new();
        let mut checked=BTreeMap::<Plane,CheckedGraph>::new();
        let mut partitions=BTreeSet::new();
        let mut owners=BTreeSet::new();
        let mut identities=BTreeMap::new();
        let mut inventory=BTreeMap::new();
        for p in &self.planes {
            let actual=installed.get(&p.plane).ok_or(ProgramError::Partition)?;
            if planes.insert(p.plane,p).is_some() || !nonzero(p.partition)
                || p.partition!=actual.partition || !partitions.insert(p.partition)
                || !owners.insert(p.graph.owner) {
                return Err(ProgramError::Partition);
            }
            let graph=p.graph.check(actual.owner,actual.graph,actual.inventory).map_err(ProgramError::Graph)?;
            identities.insert(p.plane,PlaneIdentity { plane:p.plane,partition:p.partition,owner:actual.owner,graph:actual.graph });
            for i in actual.inventory { inventory.insert((p.plane,i.kind),*i); }
            checked.insert(p.plane,graph);
        }
        if planes.is_empty() || planes.len()!=installed.len() { return Err(ProgramError::Partition); }
        let mut links=BTreeMap::new();
        for j in installed_junctions {
            if links.insert(j.binding.key(),j.binding).is_some() { return Err(ProgramError::Junction); }
        }
        let mut seen=BTreeSet::new();
        for j in &self.junctions {
            if !j.route_valid() { return Err(ProgramError::Direction); }
            if !seen.insert(j.key()) || links.get(&j.key())!=Some(j)
                || !nonzero(j.owner) || !nonzero(j.policy) || !nonzero(j.implementation)
                || j.budget.max_events_per_cycle==0 || j.budget.max_millis_per_event==0 {
                return Err(ProgramError::Junction);
            }
            let Some(from)=planes.get(&j.from.plane).and_then(|p|
                p.graph.strands.iter().find(|s|s.kind==j.from.strand)) else { return Err(ProgramError::Endpoint) };
            let Some(to)=planes.get(&j.to.plane).and_then(|p|
                p.graph.strands.iter().find(|s|s.kind==j.to.strand)) else { return Err(ProgramError::Endpoint) };
            if from.output_schema!=j.from.schema || to.input_schema!=j.to.schema
                || !checked.get(&j.from.plane).is_some_and(|g|g.order().contains(&j.from.strand))
                || !checked.get(&j.to.plane).is_some_and(|g|g.order().contains(&j.to.strand)) {
                return Err(ProgramError::Endpoint);
            }
        }
        if links.len()!=seen.len() { return Err(ProgramError::Junction); }
        // All allowed immediate transfers increase Plane order. Reverse
        // projections and proposals are explicitly next-cycle edges; the
        // independently checked local graphs provide order within each plane.
        let order=checked.iter().flat_map(|(plane,graph)|graph.order().iter().map(move |kind|(*plane,*kind))).collect();
        Ok(CheckedProgram { digest:expected,order,junctions:self.junctions.clone(),planes:identities,inventory })
    }
}

#[cfg(test)]
mod tests;
