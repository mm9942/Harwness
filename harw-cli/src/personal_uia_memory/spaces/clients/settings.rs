//! Learning, retention and review of the spaces of this approval, listed,
//! previewed and set from a client. Only an exact preview can be confirmed. A
//! space outside the approval is never named, and a record is named only if
//! this device may read it. The numbers also cover the others.

use harw_protocol::uia::{
    ASSISTANT_MEMORY_REVIEW_NAMES, AssistantMemorySettingsAction as Tuning,
    AssistantMemorySettingsResult as View, AssistantMemorySettingsRow as Row,
    AssistantMemorySpaceSettings as Rules,
};

use super::{
    super::settings::{Command as Operation, Days},
    *,
};
use crate::personal_uia_workbench::setup::Source;

impl Enrollment {
    fn settings_apply_to(&self, state: &State, space: &str) -> bool {
        self.includes(space)
            && state
                .spaces
                .get(space)
                .is_some_and(|row| row.external.is_none())
    }

    /// The selection right changes settings. Ending records earlier than
    /// before is a deletion and needs that right as well.
    fn admit_settings(&self, state: &State, space: &str, rules: &Rules) -> Result<(), HostError> {
        let current = state.rules(space);
        if !self.settings_apply_to(state, space)
            || !self.access.select
            || !rules.valid()
            || *rules == current
            || (rules.shortens(&current) && !self.access.forget)
        {
            return Err(unavailable());
        }
        Ok(())
    }

    /// Names the exact terms and every record that they remove at once. A
    /// record that becomes due later needs a new preview. The time itself is
    /// no part, so an unchanged effect keeps its proof.
    fn settings_proof(
        &self,
        state: &State,
        context: &Context<'_>,
        space: &str,
        expected: u64,
        rules: &Rules,
    ) -> Result<(usize, ContentDigest), HostError> {
        let due = state.due_after(space, *rules, context.now);
        let mut records = Vec::with_capacity(due.len());
        for selector in &due {
            let record = state
                .spaces
                .get(&selector.space)
                .and_then(|row| row.records.get(&selector.fact))
                .ok_or_else(unavailable)?;
            records.push((selector, record.revision));
        }
        let proof = digest(&(
            "uia-space-settings/v1",
            &state.namespace,
            &context.identity,
            self.revision,
            space,
            expected,
            rules,
            &records,
        ))?;
        Ok((records.len(), proof))
    }

    pub(super) fn view_settings(
        &self,
        state: &State,
        context: &Context<'_>,
        action: &Tuning,
        deadline: &mut Timestamp,
    ) -> Result<ResultView, HostError> {
        let result = match action {
            Tuning::List => self.settings_rows(state, context, deadline)?,
            Tuning::Preview {
                space,
                expected,
                settings,
            } => {
                self.admit_settings(state, space, settings)?;
                if state.settings_revision(space) != *expected {
                    return Err(unavailable());
                }
                let (count, proof) =
                    self.settings_proof(state, context, space, *expected, settings)?;
                View::Preview {
                    space: space.clone(),
                    settings: *settings,
                    revision: *expected,
                    removes: u32::try_from(count).map_err(|_| unavailable())?,
                    proof,
                }
            }
            Tuning::Configure { .. } => return Err(unavailable()),
        };
        Ok(ResultView::Settings {
            result: Box::new(result),
        })
    }

    fn settings_rows(
        &self,
        state: &State,
        context: &Context<'_>,
        deadline: &mut Timestamp,
    ) -> Result<View, HostError> {
        let removed = state.due(context.now);
        let mut rows = Vec::with_capacity(self.spaces.len());
        for name in &self.spaces {
            let space = state
                .spaces
                .get(name)
                .filter(|row| row.external.is_none())
                .ok_or_else(unavailable)?;
            let due = state.reviews(name, &removed, context.now);
            let mut review = Vec::new();
            for selector in &due {
                if review.len() == ASSISTANT_MEMORY_REVIEW_NAMES {
                    break;
                }
                // The name is shown under the same rights as in a search, and
                // only as long as they last.
                let mut until = *deadline;
                if self.row(state, context, selector, &mut until).is_ok() {
                    *deadline = until;
                    review.push(selector.fact.clone());
                }
            }
            rows.push(Row {
                space: name.clone(),
                shared: space.shared,
                settings: state.rules(name),
                revision: state.settings_revision(name),
                review_due: u32::try_from(due.len()).map_err(|_| unavailable())?,
                review,
            });
        }
        Ok(View::List { rows })
    }

    /// The operation of a confirmed preview and the current revision, None
    /// while the settings were never changed.
    pub(super) fn configure(
        &self,
        state: &State,
        space: &str,
        expected: u64,
        rules: &Rules,
    ) -> Result<(Action, Option<u64>), HostError> {
        if !self.settings_apply_to(state, space) {
            return Err(unavailable());
        }
        let current = state.settings_revision(space);
        // An outdated revision is a conflict, whatever it asks for.
        if current == expected {
            self.admit_settings(state, space, rules)?;
        }
        let operation = Action::Settings(Operation::Space {
            space: space.to_owned(),
            learning: Some(rules.learning.into()),
            retain_days: Some(Days(rules.retain_days)),
            review_days: Some(Days(rules.review_days)),
            expected_revision: expected,
        });
        Ok((operation, (current != 0).then_some(current)))
    }

    /// Whether the effect is still the previewed one. Any other request has
    /// nothing to compare.
    pub(super) fn settings_stand(
        &self,
        state: &State,
        context: &Context<'_>,
        action: &Request,
    ) -> Result<bool, HostError> {
        let Request::Settings {
            action:
                Tuning::Configure {
                    space,
                    expected,
                    settings,
                    proof,
                },
        } = action
        else {
            return Ok(true);
        };
        let (_, current) = self.settings_proof(state, context, space, *expected, settings)?;
        Ok(&current == proof)
    }
}

/// Remove what reached its end while no change of the store did it. Works for
/// a paused assistant too. The answer counts records, not the candidates that
/// ended. The caller treats every failure as nothing done.
pub(super) fn maintain(source: &Source) -> Result<usize, HostError> {
    let catalog = projection::catalog_at(&source.remote)?;
    let instance = &source.instance;
    let record = catalog.read(&instance.key)?.ok_or(HostError::Revoked)?;
    if record.instance != instance.key
        || record.coordinator_node != instance.coordinator.node
        || record.coordinator_key != instance.coordinator.key_fingerprint
        || !crate::personal_uia_lifecycle::hosted_here(&source.home, &record)
    {
        return Err(HostError::Revoked);
    }
    source.current()?;
    catalog.with_exact_records(&[&record], || {
        expire_store(&source.directory, &record, || source.current())
    })
}

pub(super) fn expire_store(
    directory: &File,
    record: &PersonalUiaRecord,
    recheck: impl FnOnce() -> Result<(), HostError>,
) -> Result<usize, HostError> {
    let namespace = Namespace::hosted(record)?;
    // Reading first takes no write lock and creates neither a store nor a key.
    {
        let mut store = store::Store::open(directory, &namespace, false)?;
        let state = store.read()?;
        let now = Timestamp::now();
        let idle = state.due(now).is_empty() && !state.candidates_due(now);
        store.current()?;
        if idle {
            return Ok(0);
        }
    }
    let mut store = store::Store::existing(directory, &namespace, true)?;
    let mut state = store.read()?;
    if !state.make_room(1, true) {
        return Err(HostError::Busy("Belegspeicher voll.".into()));
    }
    let next = mutations::increment(state.revision)?;
    let now = Timestamp::now();
    let due = state.due(now);
    let lapsed = state.candidates_due(now);
    let removed = state.expire(now)?;
    if removed.is_empty() && !lapsed {
        return Ok(0);
    }
    state.expire_candidates(now);
    let request = digest(&("uia-space-maintenance/v1", &namespace, &due, next))?;
    state.revision = next.get();
    state.previous = store.head();
    state.receipts.insert(
        request.to_string(),
        model::Receipt {
            request,
            confirmation: request.to_string(),
            revision: next,
            record_revision: None,
        },
    );
    store.commit(&state, Timestamp::MAX, recheck)?;
    Ok(removed.records)
}
