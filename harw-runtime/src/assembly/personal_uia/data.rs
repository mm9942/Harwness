//! Further bounded data sections of one personal foreground turn.

use std::sync::Arc;

use harw_context::{Fragment, FragmentLabel, FragmentOrigin, SectionName, Stability, TrustClass};
use harw_core::turn_loop::TurnControl;
use harw_lens_types::CostEstimate;
use harw_types::ContentDigest;

use super::{
    DisclosureCommit, PersonalTurnCheck,
    recall::{BoundPersonalRecall, PersonalRecallCommitGate, recall_commit_denied},
};
use crate::{RuntimeError, RuntimeResult};

pub type PersonalDataSendCheck = Arc<dyn Fn() -> bool + Send + Sync>;

/// One section already approved by its feature for this exact turn and
/// processor route. The approval includes that the reply can repeat the data
/// to the authorized readers of the canonical conversation.
pub struct PersonalDataSection {
    /// Unique in one turn, only `a-z` and `-`.
    pub name: &'static str,
    pub body: String,
    /// Checked again immediately before sending and before the reply is used.
    /// It can block.
    pub current: PersonalDataSendCheck,
    /// Checks the source and its approval again and holds both through the
    /// assistant append. The gates of persona and recall run inside it, and the
    /// writer already holds sender admission, so it must not take their locks.
    pub commit: PersonalRecallCommitGate,
    /// Exclusive end of the approval.
    pub expires_at: jiff::Timestamp,
}

/// Prepared sections are consumed only by their original foreground turn.
pub struct PreparedPersonalData {
    turn: BoundPersonalRecall,
    fragments: Vec<Fragment>,
    current: PersonalDataSendCheck,
    commits: Vec<DisclosureCommit>,
}

impl PreparedPersonalData {
    /// Blocking, because the currentness checks can read files.
    pub(super) fn prepare(
        turn: BoundPersonalRecall,
        sections: Vec<PersonalDataSection>,
    ) -> RuntimeResult<Self> {
        if sections.is_empty() {
            return Err(denied());
        }
        let section = TurnControl::PERSONAL_DATA_SECTION;
        let mut fragments = Vec::with_capacity(sections.len());
        let mut checks = Vec::with_capacity(sections.len());
        let mut commits = Vec::with_capacity(sections.len());
        for data in sections {
            if !is_live(&data.current, data.expires_at) {
                return Err(denied());
            }
            fragments.push(Fragment {
                label: FragmentLabel::try_new(format!("{section}.{}", data.name))
                    .map_err(|_| denied())?,
                section: SectionName::try_new(section).map_err(|_| denied())?,
                trust: TrustClass::Data,
                stability: Stability::Fresh,
                origin: FragmentOrigin {
                    provider: "runtime.personal-data".to_owned(),
                    namespace: turn.binding.instance.key.instance_id.as_str().to_owned(),
                    produced_at: jiff::Timestamp::now(),
                },
                cost: CostEstimate((data.body.len() as u32).div_ceil(4)),
                digest: ContentDigest::of(data.body.as_bytes()),
                body: data.body,
            });
            checks.push((data.current, data.expires_at));
            commits.push((data.commit, data.expires_at));
        }
        Ok(Self {
            turn,
            fragments,
            current: Arc::new(move || checks.iter().all(|(check, until)| is_live(check, *until))),
            commits,
        })
    }

    pub(super) fn for_turn(
        self,
        turn: &PersonalTurnCheck<'_>,
        processor_route: &str,
        held: Option<DisclosureCommit>,
    ) -> RuntimeResult<(
        Vec<Fragment>,
        PersonalDataSendCheck,
        Option<DisclosureCommit>,
    )> {
        let bound = &self.turn;
        if &bound.binding != turn.binding
            || bound.expected_head != turn.expected_head
            || &bound.message_id != turn.message_id
            || bound.message_digest != turn.message_digest
            || &bound.provider != turn.provider
            || &bound.model != turn.model
            || bound.purpose != turn.purpose
            || bound.processor_route != processor_route
        {
            return Err(denied());
        }
        let commit = self.commits.into_iter().fold(held, |inner, (gate, until)| {
            Some(nested(gate, until, inner))
        });
        Ok((self.fragments, self.current, commit))
    }
}

/// Read the clock last, because the check itself can block.
fn is_live(check: &PersonalDataSendCheck, until: jiff::Timestamp) -> bool {
    check() && jiff::Timestamp::now() < until
}

/// Run the held gates inside this one, under the earliest deadline of all.
fn nested(
    outer: PersonalRecallCommitGate,
    until: jiff::Timestamp,
    held: Option<DisclosureCommit>,
) -> DisclosureCommit {
    let expires_at = held.as_ref().map_or(until, |(_, first)| until.min(*first));
    let commit: PersonalRecallCommitGate = Arc::new(move |append| {
        outer(&mut || {
            let mut publish = || {
                if jiff::Timestamp::now() >= expires_at {
                    return Err(recall_commit_denied());
                }
                append()
            };
            match &held {
                Some((gate, _)) => gate(&mut publish),
                None => publish(),
            }
        })
    });
    (commit, expires_at)
}

fn denied() -> RuntimeError {
    RuntimeError::Trust {
        detail: "personal data disclosure unavailable".to_owned(),
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{Mutex, PoisonError};

    use super::*;

    type Order = Arc<Mutex<Vec<&'static str>>>;

    fn recording(order: &Order, name: &'static str) -> PersonalRecallCommitGate {
        let order = Arc::clone(order);
        Arc::new(move |append| {
            order
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .push(name);
            append()
        })
    }

    #[test]
    fn a_data_gate_holds_the_earlier_gates_until_the_earliest_deadline()
    -> Result<(), Box<dyn std::error::Error>> {
        let order = Order::default();
        let earlier = jiff::Timestamp::MAX.checked_sub(jiff::SignedDuration::from_secs(1))?;
        let mut writes = 0;
        let mut append = || {
            writes += 1;
            Ok(())
        };

        let persona = (recording(&order, "persona"), jiff::Timestamp::MAX);
        let (commit, until) = nested(recording(&order, "data"), earlier, Some(persona));
        assert_eq!(until, earlier);
        commit(&mut append)?;
        assert_eq!(
            *order.lock().unwrap_or_else(PoisonError::into_inner),
            ["data", "persona"]
        );

        // An expired inner approval also ends the outer one.
        let expired = (recording(&order, "persona"), jiff::Timestamp::UNIX_EPOCH);
        let (commit, until) = nested(
            recording(&order, "data"),
            jiff::Timestamp::MAX,
            Some(expired),
        );
        assert_eq!(until, jiff::Timestamp::UNIX_EPOCH);
        assert!(commit(&mut append).is_err());

        let withdrawn: PersonalRecallCommitGate = Arc::new(|_| Err(recall_commit_denied()));
        let (commit, _) = nested(
            recording(&order, "data"),
            jiff::Timestamp::MAX,
            Some((withdrawn, jiff::Timestamp::MAX)),
        );
        assert!(commit(&mut append).is_err());
        assert_eq!(writes, 1);
        Ok(())
    }
}
