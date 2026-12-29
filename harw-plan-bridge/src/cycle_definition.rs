//! Structural compiler for the read-only, all-of subset. No dispatch or grant.
use std::collections::{BTreeMap, BTreeSet};

use harw_types::ContentDigest;
use serde::Serialize;

use crate::cycle_spec::ReadOnlyCycleSpec;

/// Local to a definition lineage. Zero is reserved.
#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd, Serialize)]
pub struct PhaseId(pub u16);

/// A target is a registry key. Verification references a read, never a path.
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Descriptor {
    Read { target: String },
    Verify { read: PhaseId },
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct Phase {
    pub id: PhaseId,
    pub after: Vec<PhaseId>,
    pub operation: Descriptor,
}

#[derive(Debug, Eq, PartialEq)]
pub enum Invalid {
    Spec,
    Limit,
    Id,
    DuplicateEdge,
    Dependency,
    Cycle,
    Target,
    Verification,
    Coverage,
    Encoding,
}

/// Sorted predecessors and stable topological order, independent of input order.
/// This value is never deserialized. Recompile from the reviewed inputs.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct CycleDefinition {
    digest: ContentDigest,
    spec: ReadOnlyCycleSpec,
    order: Vec<Phase>,
}

impl CycleDefinition {
    #[must_use]
    pub fn digest(&self) -> ContentDigest {
        self.digest
    }

    #[must_use]
    pub fn spec(&self) -> &ReadOnlyCycleSpec {
        &self.spec
    }

    #[must_use]
    pub fn phases(&self) -> &[Phase] {
        &self.order
    }
}

pub struct Builder<'a> {
    spec: &'a ReadOnlyCycleSpec,
    nodes: BTreeMap<PhaseId, Phase>,
}

impl<'a> Builder<'a> {
    #[must_use]
    pub fn new(spec: &'a ReadOnlyCycleSpec) -> Self {
        Self { spec, nodes: BTreeMap::new() }
    }

    /// # Errors
    /// Rejects invalid IDs, repeated edges and excess input before insertion.
    pub fn phase(mut self, mut phase: Phase) -> Result<Self, Invalid> {
        if self.nodes.len() >= 63 || phase.after.len() > 8 {
            return Err(Invalid::Limit);
        }
        if phase.id.0 == 0 || self.nodes.contains_key(&phase.id) {
            return Err(Invalid::Id);
        }
        phase.after.sort_unstable();
        if phase.after.windows(2).any(|p| p.first() == p.last()) {
            return Err(Invalid::DuplicateEdge);
        }
        if let Descriptor::Read { target } = &phase.operation
            && target.len() > 256
        {
            return Err(Invalid::Target);
        }
        self.nodes.insert(phase.id, phase);
        Ok(self)
    }

    /// # Errors
    /// Rejects invalid specs, graphs or verification bindings. One transition
    /// is reserved for Complete. The runtime still enforces the stall budget.
    pub fn build(mut self) -> Result<CycleDefinition, Invalid> {
        if self.spec.acceptance.keys().any(|key| key.len() > 128) {
            return Err(Invalid::Limit);
        }
        let plan = self.spec.plan("cycle-preview").map_err(|_| Invalid::Spec)?;
        let limit = self.spec.limits.max_transitions;
        if self.nodes.is_empty()
            || u32::try_from(self.nodes.len()).map_err(|_| Invalid::Limit)? >= limit
        {
            return Err(Invalid::Limit);
        }
        let required: BTreeSet<&str> = self.spec.acceptance.values()
            .map(|check| check.target.as_str()).collect();
        let mut verified = BTreeSet::new();
        let mut read_once = BTreeSet::new();
        let mut locators = BTreeSet::new();
        for path in self.spec.read_targets.values() {
            if !locators.insert(crate::cycle_explorer::normalized(path)) {
                return Err(Invalid::Target);
            }
        }
        for phase in self.nodes.values() {
            if phase.after.iter().any(|id| id == &phase.id || !self.nodes.contains_key(id)) {
                return Err(Invalid::Dependency);
            }
            match &phase.operation {
                Descriptor::Read { target } => {
                    if !plan.admission.allowed_read_targets().contains(target)
                        || !read_once.insert(target.clone())
                    {
                        return Err(Invalid::Target);
                    }
                }
                Descriptor::Verify { read } => {
                    let Some(Phase { operation: Descriptor::Read { target }, .. }) =
                        self.nodes.get(read) else {
                            return Err(Invalid::Verification);
                        };
                    if !phase.after.contains(read) || !required.contains(target.as_str()) {
                        return Err(Invalid::Verification);
                    }
                    if !verified.insert(target.clone()) {
                        return Err(Invalid::Verification);
                    }
                }
            }
        }
        if !required.iter().all(|target| verified.contains(*target)) {
            return Err(Invalid::Coverage);
        }
        use harw_agent_dsl::cycle::{Bounds, Guard, Id, Join, Operation, Rule, Workflow};
        let registry_bytes = serde_json::to_vec(&(
            "harw/cycle/descriptors/v1", self.spec, self.nodes.values().collect::<Vec<_>>(),
        )).map_err(|_| Invalid::Encoding)?;
        let registry = ContentDigest::of(&registry_bytes);
        let rules = self.nodes.values().map(|p| Rule {
            id: Id(p.id.0),
            after: p.after.iter().map(|d| Id(d.0)).collect(),
            join: Join::All,
            guard: Guard::Always,
            operation: match &p.operation {
                Descriptor::Read { .. } => Operation::Read(p.id.0),
                Descriptor::Verify { .. } => Operation::Verify(p.id.0),
            },
            attempts: 1,
            width: 1,
            parent: None,
        }).collect();
        let bounds = Bounds {
            transitions: u16::try_from(limit).map_err(|_| Invalid::Limit)?,
            parallel: self.spec.limits.max_parallel_segments,
            nesting: 0,
            conditional_slots: 0,
        };
        let graph = Workflow::first(rules, bounds, *registry.as_bytes())
            .map_err(|_| Invalid::Cycle)?;
        let mut order = Vec::with_capacity(self.nodes.len());
        for id in graph.order() {
            order.push(self.nodes.remove(&PhaseId(id.0)).ok_or(Invalid::Dependency)?);
        }
        let bytes = serde_json::to_vec(&("harw/cycle/read-definition/v1", self.spec, &order))
            .map_err(|_| Invalid::Encoding)?;
        Ok(CycleDefinition { digest: ContentDigest::of(&bytes), spec: self.spec.clone(), order })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cycle_verifier::ContentCheck;

    fn spec() -> ReadOnlyCycleSpec {
        ReadOnlyCycleSpec::new(
            "check marker".into(),
            BTreeMap::from([("a".into(), "src/a.rs".into())]),
            BTreeMap::from([("marker".into(), ContentCheck {
                target: "a".into(),
                must_contain: vec!["fn marker".into()],
                must_not_contain: Vec::new(),
            })]),
            None,
        )
    }

    fn read(id: u16, deps: &[u16]) -> Phase {
        Phase {
            id: PhaseId(id),
            after: deps.iter().copied().map(PhaseId).collect(),
            operation: Descriptor::Read { target: "a".into() },
        }
    }

    fn verify(deps: &[u16]) -> Phase {
        Phase {
            operation: Descriptor::Verify { read: PhaseId(1) },
            ..read(3, deps)
        }
    }

    fn compile(s: &ReadOnlyCycleSpec, list: Vec<Phase>) -> Result<CycleDefinition, Invalid> {
        list.into_iter().try_fold(Builder::new(s), Builder::phase)?.build()
    }

    #[test]
    fn stable_under_input_and_edge_permutation() -> Result<(), Invalid> {
        let mut s = spec();
        s.read_targets.insert("b".into(), "src/b.rs".into());
        let other = Phase {
            operation: Descriptor::Read { target: "b".into() },
            ..read(2, &[])
        };
        let a = compile(&s, vec![verify(&[2, 1]), other.clone(), read(1, &[])])?;
        let b = compile(&s, vec![read(1, &[]), other, verify(&[1, 2])])?;
        assert_eq!(a, b);
        assert_eq!(a.phases().first().map(|p| p.id), Some(PhaseId(1)));
        let mut revised = s;
        revised.objective.push('!');
        let c = compile(&revised, b.phases().to_vec())?;
        assert_ne!(a.digest(), c.digest());
        Ok(())
    }

    #[test]
    fn rejects_bad_edges_and_cycles() {
        let s = spec();
        assert_eq!(compile(&s, vec![read(1, &[]), read(1, &[])]), Err(Invalid::Id));
        assert_eq!(compile(&s, vec![verify(&[1, 1])]), Err(Invalid::DuplicateEdge));
        assert_eq!(compile(&s, vec![read(1, &[9])]), Err(Invalid::Dependency));
        assert_eq!(compile(&s, vec![read(1, &[3]), verify(&[1])]), Err(Invalid::Cycle));
    }

    #[test]
    fn verification_needs_direct_admitted_read() {
        let s = spec();
        let mut unknown = read(1, &[]);
        unknown.operation = Descriptor::Read { target: "other".into() };
        assert_eq!(compile(&s, vec![unknown]), Err(Invalid::Target));
        assert_eq!(compile(&s, vec![read(1, &[])]), Err(Invalid::Coverage));
        assert_eq!(compile(&s, vec![read(1, &[]), verify(&[])]), Err(Invalid::Verification));
    }

    #[test]
    fn read_after_verification_cannot_shadow_the_checked_version() {
        let s = spec();
        let phases = vec![read(1, &[]), verify(&[1]), read(2, &[3])];
        assert_eq!(compile(&s, phases), Err(Invalid::Target));
    }

    #[test]
    fn reserves_completion_and_checks_host_ceiling() {
        let mut s = spec();
        s.limits.max_transitions = 2;
        assert_eq!(compile(&s, vec![read(1, &[]), verify(&[1])]), Err(Invalid::Limit));
        s.limits.max_spawn_depth = 1;
        assert_eq!(compile(&s, vec![read(1, &[]), verify(&[1])]), Err(Invalid::Spec));
    }
}
