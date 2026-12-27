//! Pure workflow validation and deterministic reduction. No dispatch loop.
//! The caller owns authorization, live claims, evidence validation and storage.
//! All IDs index an immutable reviewed registry, never paths or credentials.
use std::collections::{BTreeMap, BTreeSet};

use serde::Serialize;

#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd, Serialize)]
pub struct Id(pub u16);

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
pub enum Join {
    All,
    /// Count only successes after every predecessor has settled.
    AtLeast(u16),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
pub enum Guard {
    Always,
    /// Exact match on a trusted, typed observation from a direct predecessor.
    Fact { from: Id, tag: u16 },
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
pub enum Operation {
    Read(u16),
    Verify(u16),
    Child(u16),
    Recipe(u16),
    Build(u16),
    Barrier,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct Rule {
    pub id: Id,
    pub after: Vec<Id>,
    pub join: Join,
    pub guard: Guard,
    pub operation: Operation,
    /// Total tries, including the first. Only effect-free transient reads retry.
    pub attempts: u16,
    /// Per-phase upper bound. Grants no capacity.
    pub width: u16,
    /// Name of the enclosing recipe entry. Its success opens this scope.
    pub parent: Option<Id>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
pub struct Bounds {
    pub transitions: u16,
    pub parallel: u16,
    pub nesting: u16,
    pub conditional_slots: u16,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Error {
    Shape,
    Budget,
    Revision,
    Evidence,
    Overflow,
    Conflict,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Workflow {
    rules: BTreeMap<Id, Rule>,
    order: Vec<Id>,
    bounds: Bounds,
    revision: u64,
    predecessor: Option<[u8; 32]>,
    registry: [u8; 32],
    digest: [u8; 32],
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
pub enum Outcome {
    Success { fact: Option<u16> },
    PermanentFailure,
    TransientNoEffect,
    Cancelled,
    Skipped,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
pub struct Receipt {
    /// Commitment to the authenticated, immutable launch, including scope,
    /// Job identity and attempt. Rebinding a lease alone must not change it.
    pub run: [u8; 32],
    pub definition: [u8; 32],
    pub sequence: u64,
    pub id: Id,
    pub attempt: u16,
    pub outcome: Outcome,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Decision {
    Waiting,
    Skip,
    Eligible { attempt: u16, width: u16 },
    Closed(Outcome),
}

/// Reconstruct only from owner-validated durable events of one run, in order.
/// Never accept this object or a Receipt as client authority.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Replay {
    run: [u8; 32],
    definition: [u8; 32],
    sequence: u64,
    latest: BTreeMap<Id, Receipt>,
}

impl Workflow {
    /// # Errors
    /// Rejects missing or cyclic dependencies, invalid joins, unbounded retry,
    /// malformed scopes, ambiguous guards and excess total transition cost.
    pub fn first(
        rules: Vec<Rule>,
        bounds: Bounds,
        registry: [u8; 32],
    ) -> Result<Self, Error> {
        Self::compile(rules, bounds, registry, 1, None)
    }

    fn compile(
        rules: Vec<Rule>, bounds: Bounds, registry: [u8; 32],
        revision: u64, predecessor: Option<[u8; 32]>,
    ) -> Result<Self, Error> {
        if rules.is_empty() || rules.len() > 63 || bounds.transitions > 64
            || !(1..=8).contains(&bounds.parallel) || bounds.nesting > 8
            || bounds.conditional_slots > 16
        {
            return Err(Error::Budget);
        }
        let mut map = BTreeMap::new();
        let mut total = 1u16; // reserve completion
        let mut slots = 0u16;
        for mut rule in rules {
            if rule.id.0 == 0 || rule.after.len() > 8 || map.contains_key(&rule.id) {
                return Err(Error::Shape);
            }
            rule.after.sort_unstable();
            if rule.after.windows(2).any(|p| p.first() == p.last())
                || rule.after.contains(&rule.id)
                || matches!(rule.join, Join::AtLeast(n) if n == 0
                    || usize::from(n) > rule.after.len())
            {
                return Err(Error::Shape);
            }
            if let Guard::Fact { from, tag } = rule.guard {
                if tag == 0 || !rule.after.contains(&from) {
                    return Err(Error::Shape);
                }
                slots = slots.checked_add(1).ok_or(Error::Overflow)?;
            }
            if rule.attempts == 0 || rule.width == 0 || rule.width > bounds.parallel
                || (rule.attempts > 1 && !matches!(rule.operation, Operation::Read(_)))
                || (matches!(rule.operation, Operation::Build(_) | Operation::Barrier)
                    && rule.width != 1)
            {
                return Err(Error::Budget);
            }
            total = total.checked_add(rule.attempts).ok_or(Error::Overflow)?;
            map.insert(rule.id, rule);
        }
        if total > bounds.transitions || slots > bounds.conditional_slots {
            return Err(Error::Budget);
        }
        let mut visited = BTreeSet::new();
        let mut order = Vec::new();
        while order.len() < map.len() {
            let rule = map.values().find(|r| !visited.contains(&r.id)
                && r.after.iter().all(|d| visited.contains(d))).ok_or(Error::Shape)?;
            if rule.parent.is_some_and(|id| !rule.after.contains(&id)) {
                return Err(Error::Shape);
            }
            let mut cursor = rule.parent;
            let mut depth = 0u16;
            while let Some(parent) = cursor {
                depth = depth.checked_add(1).ok_or(Error::Overflow)?;
                let p = map.get(&parent).ok_or(Error::Shape)?;
                if depth > bounds.nesting || !visited.contains(&parent)
                    || !matches!(p.operation, Operation::Recipe(_))
                {
                    return Err(Error::Shape);
                }
                cursor = p.parent;
            }
            visited.insert(rule.id);
            order.push(rule.id);
        }
        let canonical: Vec<_> = map.values().collect();
        let bytes = serde_json::to_vec(&(
            "harw/cycle/workflow/v1", registry, bounds, revision, predecessor, canonical,
        )).map_err(|_| Error::Shape)?;
        Ok(Self {
            rules: map, order, bounds, revision, predecessor, registry,
            digest: *blake3::hash(&bytes).as_bytes(),
        })
    }

    #[must_use]
    pub fn digest(&self) -> [u8; 32] { self.digest }

    #[must_use]
    pub fn order(&self) -> &[Id] { &self.order }

    #[must_use]
    pub fn rule(&self, id: Id) -> Option<&Rule> { self.rules.get(&id) }

    /// # Errors
    /// Requires the current digest and the same reviewed registry, IDs, scope
    /// and operations. Only untouched rules can change. Owner checks that the
    /// run is parked, quiescent and approved for the full successor digest.
    pub fn replace(
        &self, expected: [u8; 32], rules: Vec<Rule>, replay: &Replay,
    ) -> Result<(Self, Replay), Error> {
        if self.revision >= 16 {
            return Err(Error::Revision);
        }
        if expected != self.digest || replay.definition != expected {
            return Err(Error::Conflict);
        }
        let next = Self::compile(
            rules, self.bounds, self.registry,
            self.revision.checked_add(1).ok_or(Error::Overflow)?, Some(expected),
        )?;
        if next.rules.len() != self.rules.len() || next.rules == self.rules {
            return Err(Error::Revision);
        }
        for (id, before) in &self.rules {
            let after = next.rules.get(id).ok_or(Error::Revision)?;
            if before.operation != after.operation || before.parent != after.parent
                || before.after != after.after || before.join != after.join
                || before.guard != after.guard
                || after.width > before.width || after.attempts > before.attempts
                || (replay.latest.contains_key(id) && before != after)
            {
                return Err(Error::Revision);
            }
        }
        let mut carried = replay.clone();
        carried.definition = next.digest;
        Ok((next, carried))
    }

    /// # Errors
    /// Replay starts only at the first revision. At each replacement event
    /// call replace on the validated prefix and continue folding with record.
    pub fn replay(&self, run: [u8; 32], events: &[Receipt]) -> Result<Replay, Error> {
        if run == [0; 32] {
            return Err(Error::Conflict);
        }
        if self.predecessor.is_some() || events.len() >= usize::from(self.bounds.transitions) {
            return Err(Error::Revision);
        }
        let mut state = Replay {
            run, definition: self.digest, latest: BTreeMap::new(), sequence: 0,
        };
        for event in events {
            self.record(&mut state, *event)?;
        }
        Ok(state)
    }

    fn settled(&self, state: &Replay, id: Id) -> Option<Outcome> {
        let receipt = state.latest.get(&id)?;
        let rule = self.rules.get(&id)?;
        if receipt.outcome == Outcome::TransientNoEffect && receipt.attempt < rule.attempts {
            return None;
        }
        Some(receipt.outcome)
    }

    /// Evaluate only one phase named by the caller.
    ///
    /// # Errors
    /// The replay belongs to a different definition or the phase is absent.
    pub fn inspect(&self, state: &Replay, id: Id) -> Result<Decision, Error> {
        if state.definition != self.digest {
            return Err(Error::Conflict);
        }
        let rule = self.rules.get(&id).ok_or(Error::Shape)?;
        if let Some(result) = self.settled(state, id) {
            return Ok(Decision::Closed(result));
        }
        let mut successes = 0usize;
        for dep in &rule.after {
            match self.settled(state, *dep) {
                None => return Ok(Decision::Waiting),
                Some(Outcome::Success { .. }) => successes += 1,
                _ => {}
            }
        }
        let minimum = match rule.join {
            Join::All => rule.after.len(),
            Join::AtLeast(n) => usize::from(n),
        };
        let open = rule.parent.is_none_or(|parent| {
            matches!(self.settled(state, parent), Some(Outcome::Success { .. }))
        });
        let enabled = match rule.guard {
            Guard::Always => true,
            Guard::Fact { from, tag } => matches!(
                self.settled(state, from), Some(Outcome::Success { fact: Some(t) }) if t == tag
            ),
        };
        if !open || !enabled || successes < minimum {
            return Ok(Decision::Skip);
        }
        let previous = state.latest.get(&id).map_or(0, |event| event.attempt);
        Ok(Decision::Eligible {
            attempt: previous.checked_add(1).ok_or(Error::Overflow)?,
            width: rule.width,
        })
    }

    /// # Errors
    /// Accept exactly the next committed decision. The owner must establish
    /// provenance, same-run binding, live lease and durable effect settlement.
    pub fn record(&self, state: &mut Replay, receipt: Receipt) -> Result<(), Error> {
        if state.run != receipt.run || receipt.definition != self.digest
            || state.sequence.checked_add(1) != Some(receipt.sequence)
            || receipt.sequence >= u64::from(self.bounds.transitions)
        {
            return Err(Error::Conflict);
        }
        if receipt.outcome == (Outcome::Success { fact: Some(0) })
            || (receipt.outcome == Outcome::TransientNoEffect
                && !matches!(self.rules.get(&receipt.id).map(|r| r.operation),
                    Some(Operation::Read(_))))
        {
            return Err(Error::Evidence);
        }
        match self.inspect(state, receipt.id)? {
            Decision::Eligible { attempt, .. } if receipt.attempt == attempt
                && receipt.outcome != Outcome::Skipped => {}
            Decision::Skip if receipt.attempt == 1 && receipt.outcome == Outcome::Skipped => {}
            _ => return Err(Error::Evidence),
        }
        state.latest.insert(receipt.id, receipt);
        state.sequence = receipt.sequence;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const BOUNDS: Bounds = Bounds {
        transitions: 10, parallel: 2, nesting: 1, conditional_slots: 1,
    };

    fn rule(id: u16, deps: &[u16]) -> Rule {
        Rule {
            id: Id(id), after: deps.iter().copied().map(Id).collect(),
            join: Join::All, guard: Guard::Always, operation: Operation::Read(id),
            attempts: 1, width: 1, parent: None,
        }
    }

    fn event(w: &Workflow, sequence: u64, id: u16, outcome: Outcome) -> Receipt {
        Receipt { run: RUN, definition: w.digest(), sequence, id: Id(id), attempt: 1, outcome }
    }

    const RUN: [u8; 32] = [9; 32];
    const OK: Outcome = Outcome::Success { fact: None };

    #[test]
    fn replay_fork_guard_and_settled_join() -> Result<(), Error> {
        let mut branch = rule(3, &[1]);
        branch.guard = Guard::Fact { from: Id(1), tag: 7 };
        let mut join = rule(4, &[3, 2]);
        join.join = Join::AtLeast(1);
        let w = Workflow::first(vec![join, branch, rule(1, &[]), rule(2, &[1])], BOUNDS, [1; 32])?;
        let mut s = w.replay(RUN, &[event(&w, 1, 1, OK), event(&w, 2, 2, OK)])?;
        assert_eq!(w.inspect(&s, Id(3))?, Decision::Skip);
        assert_eq!(w.inspect(&s, Id(4))?, Decision::Waiting);
        let skipped = event(&w, 3, 3, Outcome::Skipped);
        w.record(&mut s, skipped)?;
        assert_eq!(w.record(&mut s, skipped), Err(Error::Conflict));
        assert_eq!(w.inspect(&s, Id(4))?, Decision::Eligible { attempt: 1, width: 1 });
        Ok(())
    }

    #[test]
    fn only_transient_read_can_retry() -> Result<(), Error> {
        let mut r = rule(1, &[]);
        r.attempts = 2;
        let w = Workflow::first(vec![r.clone()], BOUNDS, [2; 32])?;
        let mut s = w.replay(RUN, &[event(&w, 1, 1, Outcome::TransientNoEffect)])?;
        assert_eq!(w.inspect(&s, Id(1))?, Decision::Eligible { attempt: 2, width: 1 });
        let mut second = event(&w, 2, 1, Outcome::TransientNoEffect);
        second.attempt = 2;
        w.record(&mut s, second)?;
        assert_eq!(w.inspect(&s, Id(1))?, Decision::Closed(Outcome::TransientNoEffect));
        r.operation = Operation::Build(4);
        assert_eq!(Workflow::first(vec![r], BOUNDS, [2; 32]), Err(Error::Budget));
        Ok(())
    }

    #[test]
    fn nested_scope_cannot_be_bypassed_by_quorum() -> Result<(), Error> {
        let mut entry = rule(1, &[]);
        entry.operation = Operation::Recipe(7);
        let mut child = rule(3, &[1, 2]);
        child.parent = Some(Id(1));
        child.join = Join::AtLeast(1);
        let w = Workflow::first(vec![entry, rule(2, &[]), child], BOUNDS, [1; 32])?;
        let s = w.replay(RUN, &[event(&w, 1, 1, Outcome::PermanentFailure), event(&w, 2, 2, OK)])?;
        assert_eq!(w.inspect(&s, Id(3))?, Decision::Skip);
        Ok(())
    }

    #[test]
    fn revision_requires_exact_unchanged_prefix() -> Result<(), Error> {
        let mut a = rule(1, &[]);
        a.width = 2;
        let mut b = rule(2, &[1]);
        b.width = 2;
        let w = Workflow::first(vec![a.clone(), b.clone()], BOUNDS, [3; 32])?;
        let s = w.replay(RUN, &[event(&w, 1, 1, OK)])?;
        assert_eq!(w.replace(w.digest(), vec![rule(1, &[]), b.clone()], &s), Err(Error::Revision));
        b.width = 1;
        let (next, mut carried) = w.replace(w.digest(), vec![a, b], &s)?;
        assert_eq!(next.inspect(&s, Id(2)), Err(Error::Conflict));
        assert_eq!(next.record(&mut carried, event(&w, 2, 2, OK)), Err(Error::Conflict));
        next.record(&mut carried, event(&next, 2, 2, OK))?;
        assert_eq!(next.inspect(&carried, Id(2))?, Decision::Closed(OK));
        Ok(())
    }

    #[test]
    fn refuses_foreign_receipt_without_advancing() -> Result<(), Error> {
        let w = Workflow::first(vec![rule(1, &[])], BOUNDS, [2; 32])?;
        let receipt = event(&w, 1, 1, OK);
        let mut state = w.replay([8; 32], &[])?;
        let prior = state.clone();
        assert_eq!(w.record(&mut state, receipt), Err(Error::Conflict));
        assert_eq!(state, prior);
        Ok(())
    }

    #[test]
    fn replacement_cannot_drop_a_dependency() -> Result<(), Error> {
        let w = Workflow::first(vec![rule(1, &[]), rule(2, &[1])], BOUNDS, [2; 32])?;
        let state = w.replay(RUN, &[])?;
        assert_eq!(w.replace(w.digest(), vec![rule(1, &[]), rule(2, &[])], &state),
            Err(Error::Revision));
        Ok(())
    }

    #[test]
    fn rejects_recursion_and_overcommit() {
        let cycle = vec![rule(1, &[2]), rule(2, &[1])];
        assert_eq!(Workflow::first(cycle, BOUNDS, [1; 32]), Err(Error::Shape));
        let mut big = rule(1, &[]);
        big.attempts = BOUNDS.transitions;
        assert_eq!(Workflow::first(vec![big], BOUNDS, [1; 32]), Err(Error::Budget));
    }
}
