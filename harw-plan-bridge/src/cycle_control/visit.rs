//! Coherence filter for two samples obtained by an already authorized host.
//! No lookup, permission check, transport, action dispatch or grant issuance.
use harw_protocol::channel::{JobCursor, JobProgress};
use harw_protocol::cycle_control::SnapshotV1;
use harw_types::{ContentDigest, WorkId};

/// Host-only identity. Never accept these fields from chat or an app.
/// Scope commits the admitted chat anchor and the current audience and rights.
#[derive(Clone, Eq, PartialEq)]
pub struct Binding {
    pub visit: u128,
    pub scope: ContentDigest,
    pub local: WorkId,
    pub wire: WorkId,
    pub source: ContentDigest,
    pub definition: ContentDigest,
    pub definition_revision: u64,
}

/// A coherent, authorized job and cycle view. Detail covers the complete
/// authorized attempt/task graph and interactions, excluding ticking clocks.
#[derive(Clone, Eq, PartialEq)]
pub struct Sample {
    pub binding: Binding,
    pub job: JobCursor,
    pub cycle: SnapshotV1,
    pub detail: ContentDigest,
}

impl Sample {
    fn coherent(&self) -> bool {
        self.binding.wire == self.job.work_id
            && self.binding.source == self.job.source
            && self.binding.local == self.cycle.work_id
            && self.binding.definition == self.cycle.definition_digest
            && self.binding.definition_revision == self.cycle.definition_revision
            && self.cycle.job_revision == self.job.revision
            && self.cycle.lease_epoch == self.job.lease_epoch
            && self.cycle.checkpoint_epoch == self.job.lease_epoch
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Change {
    Unchanged,
    Updated,
}

/// A gap always discards the baseline. The caller must clear the card and
/// obtain a fresh authorized selection before creating another Visit.
pub struct Visit {
    current: Sample,
    generation: u64,
    valid: bool,
}

/// Local and single-use. The host must also clear pending dialogs on refusal.
pub struct Selection {
    sample: Sample,
    generation: u64,
}

impl Visit {
    /// Start after host selection, never by scanning accessible jobs.
    #[must_use]
    pub fn selected(current: Sample) -> Option<Self> {
        current.coherent().then_some(Self { current, generation: 1, valid: true })
    }

    /// The caller rechecks authorization before and after the joined read.
    /// On None retire this visit, including any selections.
    pub fn refresh(&mut self, next: Sample) -> Option<Change> {
        let old = &self.current;
        let was_valid = self.valid;
        self.valid = false;
        if !was_valid || !next.coherent() || old.binding != next.binding
            || !matches!(next.job.progress(Some(&old.job))?,
                JobProgress::Next | JobProgress::Unchanged)
            || next.cycle.sequence < old.cycle.sequence
            || next.cycle.control_revision < old.cycle.control_revision
            || next.cycle.sequence - old.cycle.sequence > 1
            || next.cycle.control_revision - old.cycle.control_revision > 1
        {
            return None;
        }
        let change = if old == &next {
            Change::Unchanged
        } else {
            self.generation = self.generation.checked_add(1)?;
            self.current = next;
            Change::Updated
        };
        self.valid = true;
        Some(change)
    }

    /// Supply to the visualizer as Detail.revision only within this visit.
    #[must_use]
    pub fn generation(&self) -> Option<u64> {
        self.valid.then_some(self.generation)
    }

    #[must_use]
    pub fn select(&self) -> Option<Selection> {
        self.valid.then(|| Selection {
            sample: self.current.clone(),
            generation: self.generation,
        })
    }

    /// Compare a fresh authorized read, including checkpoint-only changes.
    /// A match means current display only. Dispatch must repeat the check
    /// inside the owner's exact Job and cycle transaction.
    #[must_use]
    pub fn matches_display(&self, selected: Selection, fresh: &Sample) -> bool {
        self.valid && self.generation == selected.generation
            && self.current == selected.sample && &self.current == fresh
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use harw_protocol::cycle_control::RunState;

    fn sample() -> Sample {
        let local = WorkId::from_str("job-local");
        let wire = WorkId::from_str("job-wire");
        let source = ContentDigest::of(b"audience");
        let definition = ContentDigest::of(b"definition");
        Sample {
            binding: Binding {
                visit: 3, scope: ContentDigest::of(b"chat"), local: local.clone(),
                wire: wire.clone(), source, definition, definition_revision: 1,
            },
            job: JobCursor { work_id: wire, source, attempt: 1, lease_epoch: 2, revision: 6 },
            cycle: SnapshotV1 {
                work_id: local, definition_digest: definition, definition_revision: 1,
                job_revision: 6, lease_epoch: 2, checkpoint_epoch: 2, sequence: 4,
                control_revision: 1, state: RunState::Running, in_flight: false,
                transitions_used: 4, verified_criteria: 0,
            },
            detail: ContentDigest::of(b"detail"),
        }
    }

    #[test]
    fn unchanged_job_does_not_preserve_a_changed_checkpoint() -> Result<(), &'static str> {
        let mut next = sample();
        let mut visit = Visit::selected(next.clone()).ok_or("selection")?;
        let old = visit.select().ok_or("dialog")?;
        next.cycle.sequence += 1;
        next.cycle.transitions_used += 1;
        assert_eq!(visit.refresh(next.clone()), Some(Change::Updated));
        assert_eq!(visit.generation(), Some(2));
        assert!(!visit.matches_display(old, &next));
        Ok(())
    }

    #[test]
    fn gap_or_visit_change_retires_selection() -> Result<(), &'static str> {
        let mut next = sample();
        let mut visit = Visit::selected(next.clone()).ok_or("selection")?;
        next.job.revision += 2;
        next.cycle.job_revision += 2;
        assert_eq!(visit.refresh(next), None);
        assert!(visit.select().is_none());
        assert_eq!(visit.refresh(sample()), None);
        let mut other = sample();
        let mut visit = Visit::selected(other.clone()).ok_or("fresh")?;
        other.binding.visit += 1;
        assert_eq!(visit.refresh(other), None);
        Ok(())
    }

    #[test]
    fn wrong_local_or_pending_rebind_has_no_detail() {
        let mut bad = sample();
        bad.cycle.work_id = bad.job.work_id.clone();
        assert!(Visit::selected(bad).is_none());
        let mut old = sample();
        old.cycle.checkpoint_epoch = 1;
        assert!(Visit::selected(old).is_none());
    }
}
