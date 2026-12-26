//! Device mutations reuse the local CAS, grant retirement, provenance cleanup,
//! tombstones and receipts. Nothing here can grant access to a private
//! record. Only `grants` does that, after its own switch and exact proposal.
//! Rights between assistants are reviewed in `assistants`, texts that wait for
//! the owner in `candidates`.

use super::*;

pub(super) struct Change<'a> {
    pub(super) operation: Action,
    pub(super) body: Option<&'a str>,
    pub(super) expected: u64,
    pub(super) current: Option<u64>,
}

impl Enrollment {
    pub(super) fn prepare<'a>(
        &self,
        context: &Context<'_>,
        state: &State,
        request: &'a Request,
        deadline: &mut Timestamp,
    ) -> Result<Change<'a>, HostError> {
        let selector = |space: &str, fact: &str| Selector {
            space: space.to_owned(),
            fact: fact.to_owned(),
        };
        match request {
            Request::Select {
                read,
                write,
                expected,
            } => {
                let profile = state.profiles.get(&context.identity.slot()?);
                if !self.covers_profile(profile) || read.iter().any(|space| !self.includes(space)) {
                    return Err(unavailable());
                }
                if let Some(space) = write {
                    let until = self
                        .write_expiry(state, context, space)
                        .ok_or_else(unavailable)?;
                    *deadline = (*deadline).min(until);
                }
                Ok(Change {
                    operation: Action::Select {
                        expected_revision: *expected,
                        read: read.clone(),
                        write: write.clone(),
                    },
                    body: None,
                    expected: *expected,
                    current: profile.map(|row| row.revision.get()),
                })
            }
            Request::Profile {
                action:
                    ProfileRequest::Select {
                        expected,
                        preset,
                        automatic_recall,
                        narrowed,
                    },
            } => {
                profile::admit(state.namespace.mode, *preset, *automatic_recall)?;
                let selected = state.profiles.get(&context.identity.slot()?);
                let (read, write) = narrowed
                    .as_ref()
                    .map(|limit| (limit.read.clone(), limit.write.clone()))
                    .unwrap_or_default();
                if !self.covers_profile(selected) || read.iter().any(|space| !self.includes(space))
                {
                    return Err(unavailable());
                }
                if let Some(space) = &write {
                    let until = self
                        .write_expiry(state, context, space)
                        .ok_or_else(unavailable)?;
                    *deadline = (*deadline).min(until);
                }
                let pin = state.pin(&context.identity, profile::Conversation::Canonical)?;
                Ok(Change {
                    operation: Action::Profile(profile::Command::Pin {
                        preset: (*preset).into(),
                        expected_revision: *expected,
                        thread: None,
                        no_memory: narrowed.is_some() && read.is_empty() && write.is_none(),
                        read,
                        write,
                        automatic_recall: *automatic_recall,
                    }),
                    body: None,
                    expected: *expected,
                    current: pin.map(|row| row.revision.get()),
                })
            }
            Request::Save {
                space,
                fact,
                expected,
                text,
            } => {
                if !super::super::super::valid_fact_body(text)
                    || state.profile(&context.identity)?.write.as_ref() != Some(space)
                {
                    return Err(unavailable());
                }
                let until = self
                    .write_expiry(state, context, space)
                    .ok_or_else(unavailable)?;
                *deadline = (*deadline).min(until);
                let target = selector(space, fact);
                let current = if state.online(space)?.records.contains_key(fact) {
                    // Neither tombstones nor hidden values can be overwritten
                    // or disclosed by guessing an old revision.
                    let row = self.row(state, context, &target.checked()?, deadline)?;
                    if !row.can_save {
                        return Err(unavailable());
                    }
                    Some(row.revision)
                } else {
                    None
                };
                Ok(Change {
                    operation: Action::Write {
                        selector: target,
                        expected_revision: *expected,
                        derived_from: None,
                    },
                    body: Some(text),
                    expected: *expected,
                    current,
                })
            }
            Request::Forget {
                space,
                fact,
                expected,
            } => {
                if !self.includes(space) {
                    return Err(unavailable());
                }
                let target = selector(space, fact);
                let row = self.row(state, context, &target.checked()?, deadline)?;
                Ok(Change {
                    operation: Action::Forget {
                        selector: target,
                        expected_revision: *expected,
                    },
                    body: None,
                    expected: *expected,
                    current: Some(row.revision),
                })
            }
            Request::Revoke {
                space,
                fact,
                expected,
                right,
            } => {
                if !self.includes(space) {
                    return Err(unavailable());
                }
                let selected = selector(space, fact).checked()?;
                let row = self.row(state, context, &selected, deadline)?;
                let (scope, current) = match right {
                    AssistantMemoryRight::Read => (Right::Read, Some(row.read_revision)),
                    AssistantMemoryRight::Inference => (Right::Inference, row.inference_revision),
                    AssistantMemoryRight::Outreach => (Right::Outreach, row.outreach_revision),
                };
                Ok(Change {
                    operation: Action::Revoke(GrantScope::record(scope, &selected)),
                    body: None,
                    expected: *expected,
                    current,
                })
            }
            Request::Settings {
                action:
                    SettingsRequest::Configure {
                        space,
                        expected,
                        settings,
                        ..
                    },
            } => {
                let (operation, current) = self.configure(state, space, *expected, settings)?;
                Ok(Change {
                    operation,
                    body: None,
                    expected: *expected,
                    current,
                })
            }
            _ => Err(unavailable()),
        }
    }

    /// Apply one prepared change with what belongs to it: a new text keeps the
    /// terms of its fact, and rights that ended are noted. The caller has made
    /// room and adds the receipt.
    pub(super) fn carry_out(
        &self,
        context: &Context<'_>,
        state: &mut State,
        change: &Change<'_>,
        next: NonZeroU64,
        deadline: &mut Timestamp,
    ) -> Result<mutations::Outcome, HostError> {
        let ending = self.ending_rights(context, state, &change.operation, change.expected)?;
        let outcome = state.apply(context, &change.operation, change.body, next, true, None)?;
        *deadline = (*deadline).min(outcome.deadline);
        if self.grant
            && let Some(enrollment) = state.clients.get_mut(&context.identity.slot()?)
        {
            enrollment.note_ended(&change.operation, ending, outcome.record_revision)?;
        }
        Ok(outcome)
    }

    /// The caller validates the reply and commits under the same ordered
    /// authority. A lost acknowledgement can only produce a metadata receipt.
    pub(super) fn stage(
        &self,
        context: &Context<'_>,
        state: &mut State,
        request: &AssistantMemoryRequest,
        previous: Option<ContentDigest>,
        deadline: &mut Timestamp,
        review: &candidates::ReviewGuard<'_>,
    ) -> Result<(ResultView, bool), HostError> {
        if !request.action.writes()
            || !self.access.admits(&request.action)
            || request.sharing_revision != Some(self.revision)
        {
            return Err(HostError::Revoked);
        }
        if matches!(request.action, Request::Candidates { .. }) {
            return self.stage_candidate(context, state, request, review, previous, deadline);
        }
        let fingerprint = digest(&(
            "uia-memory-client-request/v1",
            &state.namespace,
            &context.identity,
            request,
        ))?;
        let key = digest(&("uia-memory-client-receipt/v1", fingerprint))?.to_string();
        if let Some(receipt) = state.receipts.get(&key) {
            if receipt.request != fingerprint {
                return Err(unavailable());
            }
            return Ok((
                ResultView::Changed {
                    revision: receipt.record_revision.ok_or_else(unavailable)?.get(),
                    replay: true,
                },
                false,
            ));
        }

        let change = self.prepare(context, state, &request.action, deadline)?;
        if change.current.unwrap_or_default() != change.expected
            || !self.settings_stand(state, context, &request.action)?
        {
            return Ok((
                ResultView::Conflict {
                    current_revision: change.current,
                },
                false,
            ));
        }
        let cleaning = matches!(change.operation, Action::Forget { .. } | Action::Revoke(_));
        if !state.make_room(1, cleaning) || Timestamp::now() >= *deadline {
            return Err(unavailable());
        }
        let next = state
            .revision
            .checked_add(1)
            .and_then(NonZeroU64::new)
            .ok_or_else(unavailable)?;
        let outcome = self.carry_out(context, state, &change, next, deadline)?;
        let revision = match change.operation {
            Action::Select { .. } => state.profile(&context.identity)?.revision,
            Action::Revoke(_) => next,
            _ => outcome.record_revision.ok_or_else(unavailable)?,
        };
        state.revision = next.get();
        state.previous = previous;
        state.receipts.insert(
            key,
            model::Receipt {
                request: fingerprint,
                confirmation: fingerprint.to_string(),
                revision: next,
                record_revision: Some(revision),
            },
        );
        Ok((
            ResultView::Changed {
                revision: revision.get(),
                replay: false,
            },
            true,
        ))
    }
}
