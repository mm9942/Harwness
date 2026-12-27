//! Use of one fact by one model of the asking device, in a conversation that
//! runs there. The read right and the view of a text admit no model. Each
//! approval names one exact record revision and one exact destination, needs
//! the operator's `--grant` and the proof of its proposal, and holds until the
//! owner withdraws it or the read right below it ends. Only the text itself is
//! short-lived. The host cannot see what the device does with it.

use harw_protocol::uia::{
    ASSISTANT_MEMORY_BYTES, ASSISTANT_MEMORY_RELEASE_SECONDS,
    AssistantMemoryGrantState as Standing, AssistantMemoryReleaseAction as Release,
    AssistantMemoryReleaseOffer as Offer, AssistantMemoryReleaseProcessor as Processor,
    AssistantMemoryReleaseResult as View, AssistantMemoryReleaseRow as Row,
};
use jiff::SignedDuration;

use super::{
    super::model::Grant,
    grants::{dated, standing},
    provider::Snapshot,
    *,
};

/// One admitted record with its text. No `Debug`, because both are private.
struct Subject {
    selector: RecordSelector,
    row: AssistantMemoryRow,
    /// Set exactly for a project fact.
    pin: Option<project::Project>,
    text: Zeroizing<String>,
}

fn record(space: &str, fact: &str) -> RecordSelector {
    RecordSelector {
        space: space.to_owned(),
        fact: fact.to_owned(),
    }
}

impl Enrollment {
    fn pinned(&self, selector: &RecordSelector) -> Option<&project::Project> {
        self.projects.iter().find(|pin| &pin.selector == selector)
    }

    /// Whether this approval may name the record at all.
    fn covers(&self, selector: &RecordSelector) -> bool {
        self.includes(&selector.space) || self.pinned(selector).is_some()
    }

    /// The exact record of an offer, resolved again for every single request.
    /// A project fact also needs its unchanged pin, which refuses a project
    /// with a separate or unverifiable memory.
    fn subject(
        &self,
        state: &State,
        context: &Context<'_>,
        offer: &Offer,
        deadline: &mut Timestamp,
    ) -> Result<Subject, HostError> {
        let selector = record(&offer.space, &offer.fact);
        let row = self.row(state, context, &selector, deadline)?;
        if row.revision != offer.expected {
            return Err(unavailable());
        }
        let pin = if row.project {
            let pin = self
                .pinned(&selector)
                .filter(|pin| pin.current(state, context, self.expires_at))
                .ok_or(HostError::Revoked)?;
            Some(pin.clone())
        } else {
            None
        };
        let text = state.open_body(context, &selector)?;
        if text.len() > ASSISTANT_MEMORY_BYTES {
            return Err(unavailable());
        }
        Ok(Subject {
            selector,
            row,
            pin,
            text,
        })
    }

    /// Contains no time. Any change of the store, enrollment, device grant,
    /// text or project gives another value.
    fn release_proof(
        &self,
        context: &Context<'_>,
        state: &State,
        head: Option<ContentDigest>,
        request: &AssistantMemoryRequest,
        offer: &Offer,
        subject: &Subject,
    ) -> Result<ContentDigest, HostError> {
        digest(&(
            "uia-memory-release-proof/v1",
            (&state.namespace, state.revision, head),
            (&context.identity, self.revision, context.device_grant),
            &request.instance,
            offer,
            ContentDigest::of(subject.text.as_bytes()),
            subject.row.read_revision,
            &subject.pin,
        ))
    }

    /// The caller holds the store of this enrollment and has checked it.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn review_release(
        &self,
        context: &Context<'_>,
        until: Timestamp,
        request: &AssistantMemoryRequest,
        action: &Release,
        store: store::Store<'_>,
        mut state: State,
        recheck: impl Fn() -> Result<(), HostError>,
    ) -> Result<(AssistantMemoryReply, Snapshot), HostError> {
        let permitted = match action {
            Release::List { .. } => true,
            Release::Take { .. } => self.access.view,
            Release::Propose { .. } | Release::Approve { .. } => self.grant && self.access.view,
            Release::Withdraw { .. } => self.access.revoke,
        };
        if !permitted || (action.writes() && request.sharing_revision != Some(self.revision)) {
            return Err(HostError::Revoked);
        }
        let mut deadline = self.deadline(context, until)?;
        // Project facts that this reply depends on until its frame is out.
        let mut pins = Vec::new();
        let (result, commit) = match action {
            Release::List { offset } => {
                let list = self.release_list(context, &state, *offset, &mut deadline, &mut pins)?;
                (release_result(list), false)
            }
            Release::Propose { offer } => {
                let subject = self.subject(&state, context, offer, &mut deadline)?;
                let next = mutations::increment(state.revision)?;
                let (key, grant) =
                    state.review_release(context, &subject.selector, &offer.processor, next)?;
                deadline = deadline.min(grant.expires_at);
                let proof =
                    self.release_proof(context, &state, store.head(), request, offer, &subject)?;
                let result = View::Proposal {
                    offer: offer.clone(),
                    project: subject.row.project,
                    shared: state.online(&offer.space)?.shared,
                    expires_at: dated(grant.expires_at),
                    replaces: state.grants.get(&key).map(|old| old.revision.get()),
                    proof,
                };
                pins.extend(subject.pin);
                (release_result(result), false)
            }
            Release::Take { offer } => {
                let subject = self.subject(&state, context, offer, &mut deadline)?;
                let scope = GrantScope::release(&subject.selector, &offer.processor)?;
                let grant = state.grant(context, &scope)?;
                if grant.read_revision.map(NonZeroU64::get) != Some(subject.row.read_revision)
                    || grant.release.as_ref() != Some(&offer.processor)
                {
                    return Err(unavailable());
                }
                let longest = context
                    .now
                    .checked_add(SignedDuration::from_secs(ASSISTANT_MEMORY_RELEASE_SECONDS))
                    .map_err(|_| unavailable())?;
                deadline = deadline.min(grant.expires_at).min(longest);
                let result = View::Released {
                    row: subject.row,
                    grant_revision: grant.revision.get(),
                    text: subject.text.as_str().to_owned(),
                    expires_at: deadline,
                };
                pins.extend(subject.pin);
                (release_result(result), false)
            }
            Release::Approve { .. } | Release::Withdraw { .. } => self.stage_release(
                context,
                &mut state,
                request,
                action,
                store.head(),
                &mut pins,
                &mut deadline,
            )?,
        };
        // The snapshot below describes exactly what is committed.
        if commit {
            state.expire(context.now)?;
        }
        let reply = self.reply(context, request, deadline, false, result);
        reply.validate_for(request).map_err(|_| unavailable())?;
        let scope = digest(&state)?;
        let current = || {
            if pins
                .iter()
                .any(|pin| !pin.current(&state, context, self.expires_at))
            {
                return Err(HostError::Revoked);
            }
            recheck()
        };
        if commit {
            store.commit(&state, deadline, current)?;
        } else {
            store.current()?;
            current()?;
        }
        if Timestamp::now() >= deadline {
            return Err(HostError::Revoked);
        }
        let snapshot = Snapshot {
            reviewed: Vec::new(),
            scope,
            projects: pins,
            shared: None,
            expiry: self.expires_at,
        };
        Ok((reply, snapshot))
    }

    /// What a release is worth now, and the end of its record if that has one.
    fn release_standing(
        &self,
        context: &Context<'_>,
        state: &State,
        selector: &RecordSelector,
        grant: &Grant,
    ) -> (Standing, Option<Timestamp>) {
        let own = state
            .spaces
            .get(&selector.space)
            .and_then(|space| space.records.get(&selector.fact))
            .and_then(|record| record.value.as_ref())
            .and_then(|value| state.fact_ends(selector, value));
        let end = state.record_end(selector).into_iter().chain(own).min();
        let standing = standing(context, state, grant, None);
        if standing != Standing::Active {
            return (standing, end);
        }
        // A record past its end is gone, also before its removal.
        let gone = end.is_some_and(|end| end <= context.now.max(Timestamp::now()))
            || state.online(&selector.space).is_ok() && state.live_record(selector).is_err();
        let moved = self
            .pinned(selector)
            .is_some_and(|pin| !pin.current(state, context, self.expires_at));
        if gone || moved {
            (Standing::Ended, end)
        } else {
            (Standing::Active, end)
        }
    }

    /// Releases of this device on the records of this approval. One on any
    /// other record is not named.
    fn release_list(
        &self,
        context: &Context<'_>,
        state: &State,
        offset: u16,
        deadline: &mut Timestamp,
        pins: &mut Vec<project::Project>,
    ) -> Result<View, HostError> {
        let mut held: Vec<(RecordSelector, &Grant, &Processor)> = state
            .grants
            .values()
            .filter(|grant| grant.identity == context.identity)
            .filter_map(|grant| {
                let selector = record(&grant.scope.space, grant.scope.fact.as_deref()?);
                let processor = grant.release.as_ref()?;
                self.covers(&selector)
                    .then_some((selector, grant, processor))
            })
            .collect();
        held.sort_by(|(left, one, _), (right, other, _)| {
            (left, &one.scope.destination).cmp(&(right, &other.scope.destination))
        });
        let start = usize::from(offset);
        let mut rows = Vec::with_capacity(ASSISTANT_MEMORY_PAGE);
        for (selector, grant, processor) in held.iter().skip(start).take(ASSISTANT_MEMORY_PAGE) {
            let pin = self.pinned(selector);
            let (standing, end) = self.release_standing(context, state, selector, grant);
            if standing == Standing::Active {
                *deadline = end
                    .into_iter()
                    .fold((*deadline).min(grant.expires_at), Timestamp::min);
                if let Some(pin) = pin
                    && !pins.contains(pin)
                {
                    pins.push(pin.clone());
                }
            }
            rows.push(Row {
                offer: Offer {
                    space: selector.space.clone(),
                    fact: selector.fact.clone(),
                    expected: grant.record_revision.ok_or_else(unavailable)?.get(),
                    processor: (*processor).clone(),
                },
                project: pin.is_some(),
                revision: grant.revision.get(),
                expires_at: dated(grant.expires_at),
                state: standing,
            });
        }
        let next = start.saturating_add(rows.len());
        Ok(View::List {
            can_release: self.grant && self.access.view,
            next_offset: (next < held.len())
                .then(|| u16::try_from(next).map_err(|_| unavailable()))
                .transpose()?,
            rows,
        })
    }

    /// One right per commit. A lost acknowledgement can only produce the
    /// receipt of the first change, which grants nothing again.
    #[allow(clippy::too_many_arguments)]
    fn stage_release(
        &self,
        context: &Context<'_>,
        state: &mut State,
        request: &AssistantMemoryRequest,
        action: &Release,
        previous: Option<ContentDigest>,
        pins: &mut Vec<project::Project>,
        deadline: &mut Timestamp,
    ) -> Result<(ResultView, bool), HostError> {
        let fingerprint = digest(&(
            "uia-memory-release-request/v1",
            &state.namespace,
            &context.identity,
            request,
        ))?;
        let key = digest(&("uia-memory-release-receipt/v1", fingerprint))?.to_string();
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
        let conflict = |current: Option<NonZeroU64>| {
            Ok((
                ResultView::Conflict {
                    current_revision: current.map(NonZeroU64::get),
                },
                false,
            ))
        };
        let next = mutations::increment(state.revision)?;
        match action {
            Release::Approve { offer, proof, .. } => {
                let subject = self.subject(state, context, offer, deadline)?;
                let (slot, grant) =
                    state.review_release(context, &subject.selector, &offer.processor, next)?;
                let expected =
                    self.release_proof(context, state, previous, request, offer, &subject)?;
                if proof != &expected {
                    return conflict(state.grants.get(&slot).map(|old| old.revision));
                }
                if !state.make_room(1, false) {
                    return Err(unavailable());
                }
                *deadline = (*deadline).min(grant.expires_at);
                state.grants.insert(slot, grant);
                pins.extend(subject.pin);
            }
            Release::Withdraw {
                space,
                fact,
                processor,
                expected,
            } => {
                // Neither an ended right, an offline space nor a changed
                // project may keep the owner from taking a right back.
                let selector = record(space, fact);
                if !self.covers(&selector) {
                    return Err(unavailable());
                }
                let scope = GrantScope::release(&selector, processor)?;
                let current = state
                    .grants
                    .get(&scope.key(&context.identity)?)
                    .map(|grant| grant.revision);
                if current.map(NonZeroU64::get) != Some(*expected) {
                    return conflict(current);
                }
                if !state.make_room(1, true) {
                    return Err(unavailable());
                }
                state.apply(context, &Action::Revoke(scope), None, next, true, None)?;
            }
            Release::List { .. } | Release::Propose { .. } | Release::Take { .. } => {
                return Err(unavailable());
            }
        }
        if Timestamp::now() >= *deadline {
            return Err(unavailable());
        }
        state.settle_shared(key, fingerprint, next, next, previous);
        Ok((
            ResultView::Changed {
                revision: next.get(),
                replay: false,
            },
            true,
        ))
    }
}

fn release_result(result: View) -> ResultView {
    ResultView::Release {
        result: Box::new(result),
    }
}
