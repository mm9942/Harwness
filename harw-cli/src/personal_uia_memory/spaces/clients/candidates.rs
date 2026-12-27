//! Texts that wait for the owner, shown and decided from a client. A device
//! only sees its own, and only with the right to save. A confirmation goes
//! through the same preparation as an ordinary save, into exactly the space
//! that the client showed.
//!
//! The message that a request names is attribution and keeps a repeat from
//! storing twice. The host never takes it as proof of who wrote the text, so
//! nothing here is saved without the confirmation in the request itself.

use harw_protocol::uia::{
    ASSISTANT_MEMORY_CANDIDATE_PAGE, ASSISTANT_MEMORY_CANDIDATE_RECEIPTS,
    AssistantMemoryCandidateDraft as Draft, AssistantMemoryCandidateOrigin as ShownOrigin,
    AssistantMemoryCandidateReason as Reason, AssistantMemoryCandidateReceipt as Receipt,
    AssistantMemoryCandidateResult as View, AssistantMemoryCandidateRow as Row,
    AssistantMemoryCandidateSource as Source, AssistantMemoryCandidateTarget as Target,
    AssistantSensitivity,
};

use super::{
    super::learning::{self, Candidate, Fence, Notice, Origin, ReviewSource, Saved},
    *,
};
use crate::personal_uia_persona::learning::may_remember;

/// What the parts of one change share.
struct Step<'a> {
    context: &'a Context<'a>,
    request: &'a AssistantMemoryRequest,
    previous: Option<ContentDigest>,
    review: &'a ReviewGuard<'a>,
}

/// Keep the original proof across an edit or a save, including after the
/// staged mutation removed its candidate. Replays and dismissals need none.
pub(super) struct ReviewGuard<'a> {
    check: &'a dyn Fn(&ReviewSource) -> Result<(), HostError>,
    checked: std::cell::OnceCell<ReviewSource>,
    /// Only the page going on the wire, never other candidates or their text.
    pub(super) shown: Vec<ReviewSource>,
}

impl<'a> ReviewGuard<'a> {
    pub(super) fn new(check: &'a dyn Fn(&ReviewSource) -> Result<(), HostError>) -> Self {
        Self {
            check,
            checked: std::cell::OnceCell::new(),
            shown: Vec::new(),
        }
    }

    pub(super) fn recheck(&self) -> Result<(), HostError> {
        if let Some(source) = self.checked.get() {
            (self.check)(source)?;
        }
        Ok(())
    }
}

impl Step<'_> {
    fn check_candidate(
        &self,
        enrollment: &Enrollment,
        state: &State,
        row: &Candidate,
        deadline: &mut Timestamp,
    ) -> Result<(), HostError> {
        if let Origin::ChatReview { source } = &row.origin {
            let target = rescan::approved_target(enrollment, state, self.context)?;
            if row.space.is_none() || row.space != target.space || row.selection != target.selection
            {
                return Err(HostError::Revoked);
            }
            *deadline = (*deadline)
                .min(target.until)
                .min(learning::waits_until(row.created).ok_or(HostError::Revoked)?);
            (self.review.check)(source)?;
            self.review
                .checked
                .set(source.clone())
                .map_err(|_| HostError::Revoked)?;
        }
        Ok(())
    }
}

fn conflict(current_revision: Option<u64>) -> (ResultView, bool) {
    (ResultView::Conflict { current_revision }, false)
}

fn changed(revision: NonZeroU64, replay: bool) -> (ResultView, bool) {
    (
        ResultView::Changed {
            revision: revision.get(),
            replay,
        },
        !replay,
    )
}

fn remembers(context: &Context<'_>) -> bool {
    context
        .installed()
        .is_ok_and(|own| may_remember(own.instance, &own.catalog.canonical_session))
}

/// Whether the text can be kept at all, by the owner as well.
fn admitted(context: &Context<'_>, draft: &Draft) -> bool {
    learning::screened(draft) && draft.valid_until.is_none_or(|end| end > context.now)
}

/// The revision that an earlier request with this fence reached, as a repeat
/// or as a conflict. None if there was none.
fn repeated(state: &State, key: &str, expected: u64) -> Option<(ResultView, bool)> {
    let receipt = state.receipts.get(key)?;
    Some(
        receipt
            .record_revision
            .filter(|revision| expected.checked_add(1) == Some(revision.get()))
            .map_or_else(|| conflict(None), |revision| changed(revision, true)),
    )
}

fn shown_origin(origin: &Origin) -> ShownOrigin {
    match origin {
        Origin::Message { item, role } => ShownOrigin::Message {
            item: item.clone(),
            role: *role,
        },
        Origin::LookBack | Origin::ChatReview { .. } => ShownOrigin::LookBack,
    }
}

/// Why a text of this client still waits. It only explains, the confirmation
/// checks everything again.
fn reason(target: Option<&WriteTarget>, draft: &Draft) -> Reason {
    if let Some(reason) = learning::text_reason(&draft.text) {
        return reason;
    }
    if draft.sensitivity == AssistantSensitivity::Sensitive {
        return Reason::Sensitive;
    }
    match target.map(|target| target.state) {
        None => Reason::NoTarget,
        Some(TargetState::Offline) => Reason::Offline,
        Some(TargetState::NoRight) => Reason::NoRight,
        Some(TargetState::Ready) => Reason::Review,
    }
}

/// Room for one more receipt and the next revision, before any effect.
fn proceed(
    state: &mut State,
    cleaning: bool,
    deadline: Timestamp,
) -> Result<NonZeroU64, HostError> {
    if !state.make_room(1, cleaning) || Timestamp::now() >= deadline {
        return Err(unavailable());
    }
    mutations::increment(state.revision)
}

impl Enrollment {
    pub(super) fn view_candidates(
        &self,
        state: &State,
        context: &Context<'_>,
        action: &CandidateRequest,
        deadline: &mut Timestamp,
        review: &mut ReviewGuard<'_>,
    ) -> Result<ResultView, HostError> {
        let CandidateRequest::List { offset } = action else {
            return Err(unavailable());
        };
        let target = self.write_target(state, context)?;
        if let Some(target) = &target
            && target.state == TargetState::Ready
        {
            *deadline = (*deadline).min(target.until);
        }
        // An excluded conversation shows no text of it, also none kept before.
        let remembers = remembers(context);
        let mut waiting: Vec<&Candidate> = Vec::new();
        if remembers {
            waiting.extend(
                state
                    .candidates
                    .values()
                    .filter_map(|row| state.waiting(&context.identity, &row.id, context.now)),
            );
        }
        waiting.sort_unstable_by(|a, b| b.created.cmp(&a.created).then(a.id.cmp(&b.id)));
        let offset = usize::from(*offset);
        let mut rows = Vec::with_capacity(ASSISTANT_MEMORY_CANDIDATE_PAGE);
        // The source may have opted out, moved into a project or stopped
        // belonging to this device after staging. Filter before pagination
        // so hidden texts cannot consume a page or leak through its offsets.
        let check = review.check;
        let mut visible = waiting
            .into_iter()
            .filter(|row| match &row.origin {
                Origin::ChatReview { source } => check(source).is_ok(),
                _ => true,
            })
            .skip(offset);
        for row in visible.by_ref().take(ASSISTANT_MEMORY_CANDIDATE_PAGE) {
            if let Origin::ChatReview { source } = &row.origin {
                review.shown.push(source.clone());
            }
            let expires_at = learning::waits_until(row.created).ok_or_else(unavailable)?;
            *deadline = (*deadline).min(expires_at);
            rows.push(Row {
                id: row.id,
                origin: shown_origin(&row.origin),
                space: row.space.clone().filter(|space| self.includes(space)),
                draft: state.open_candidate(context, row)?,
                revision: row.revision.get(),
                reason: row.reason,
                created: row.created.min(context.now),
                expires_at,
            });
        }
        let next = offset + rows.len();
        let next_offset = visible
            .next()
            .is_some()
            .then(|| u16::try_from(next).map_err(|_| unavailable()))
            .transpose()?;
        Ok(ResultView::Candidates {
            result: Box::new(View {
                target: target.and_then(|target| {
                    let space = target.space?;
                    Some(Target {
                        shared: state.spaces.get(&space).is_some_and(|row| row.shared),
                        space,
                        selection: target.selection,
                        learning: target.learning,
                        state: target.state,
                    })
                }),
                remembers,
                rows,
                next_offset,
                saved: self.saved_receipts(state, context),
            }),
        })
    }

    /// The newest facts that this device saved from here, without any text.
    fn saved_receipts(&self, state: &State, context: &Context<'_>) -> Vec<Receipt> {
        let mut saved: Vec<&Saved> = state
            .saved
            .values()
            .filter_map(|row| state.saved_row(&context.identity, &row.id, context.now))
            .filter(|row| self.includes(&row.space))
            .collect();
        saved.sort_unstable_by(|a, b| b.at.cmp(&a.at).then(a.id.cmp(&b.id)));
        saved
            .into_iter()
            .take(ASSISTANT_MEMORY_CANDIDATE_RECEIPTS)
            .map(|row| Receipt {
                id: row.id,
                item: row.item.clone(),
                space: row.space.clone(),
                fact: row.fact.clone(),
                revision: row.revision.get(),
                automatic: row.automatic,
                at: row.at.min(context.now),
                undo: state.undoable(row),
            })
            .collect()
    }

    /// Settle one request of the client. A conflict or a repeat leaves the
    /// state exactly as it was read, because the reply is checked against it.
    pub(super) fn stage_candidate(
        &self,
        context: &Context<'_>,
        state: &mut State,
        request: &AssistantMemoryRequest,
        review: &ReviewGuard<'_>,
        previous: Option<ContentDigest>,
        deadline: &mut Timestamp,
    ) -> Result<(ResultView, bool), HostError> {
        let Request::Candidates { action } = &request.action else {
            return Err(unavailable());
        };
        let step = Step {
            context,
            request,
            previous,
            review,
        };
        match action {
            CandidateRequest::Keep {
                source,
                expected,
                draft,
            } => self.keep(&step, state, (source, *expected), draft, deadline),
            CandidateRequest::Remember {
                source,
                space,
                selection,
                expected,
                draft,
            } => self.remember(
                &step,
                state,
                source,
                (space.as_str(), *selection, *expected),
                draft,
                deadline,
            ),
            CandidateRequest::Dismiss { id, expected } => {
                Self::dismiss(&step, state, id, *expected, *deadline)
            }
            CandidateRequest::Undo { id, expected } => {
                self.undo(&step, state, id, *expected, deadline)
            }
            CandidateRequest::List { .. } => Err(unavailable()),
        }
    }

    fn keep(
        &self,
        step: &Step<'_>,
        state: &mut State,
        (source, expected): (&Source, u64),
        draft: &Draft,
        deadline: &mut Timestamp,
    ) -> Result<(ResultView, bool), HostError> {
        let context = step.context;
        let identity = &context.identity;
        let fingerprint = digest(&(
            "uia-memory-client-request/v1",
            &state.namespace,
            identity,
            step.request,
        ))?;
        let key = digest(&("uia-memory-client-receipt/v1", fingerprint))?.to_string();
        let id = match source {
            Source::Message { item, .. } => learning::message_id(&state.namespace, identity, item)?,
            Source::Candidate { id } => *id,
        };
        let waiting = state.waiting(identity, &id, context.now);
        let current = waiting.map(|row| row.revision);
        if let Some(receipt) = state.receipts.get(&key) {
            return Ok(match current {
                Some(revision) if receipt.record_revision == Some(revision) => {
                    changed(revision, true)
                }
                current => conflict(current.map(NonZeroU64::get)),
            });
        }
        let target = self.write_target(state, context)?;
        if !remembers(context)
            || target
                .as_ref()
                .is_some_and(|target| target.learning == AssistantMemoryLearning::Off)
            || !admitted(context, draft)
        {
            return Err(unavailable());
        }
        // What the owner decided about once does not come back by itself.
        if state.settled(identity, &id)? {
            return Ok(conflict(None));
        }
        if current.map_or(0, NonZeroU64::get) != expected {
            return Ok(conflict(current.map(NonZeroU64::get)));
        }
        let (origin, created) = match (waiting, source) {
            (Some(row), _) => {
                step.check_candidate(self, state, row, deadline)?;
                (row.origin.clone(), row.created)
            }
            (None, Source::Message { item, role }) => (
                Origin::Message {
                    item: item.clone(),
                    role: *role,
                },
                context.now,
            ),
            (None, Source::Candidate { .. }) => return Err(unavailable()),
        };
        let revision = mutations::increment(expected)?;
        let notice = Notice {
            id,
            reason: match origin {
                Origin::LookBack | Origin::ChatReview { .. } => Reason::LookBack,
                Origin::Message { .. } => reason(target.as_ref(), draft),
            },
            origin,
            selection: target.as_ref().map_or(0, |target| target.selection),
            space: target.and_then(|target| target.space),
            created,
            revision,
        };
        state.expire_candidates(context.now);
        let next = proceed(state, false, *deadline)?;
        state.hold(context, notice, draft)?;
        state.settle_candidate(key, fingerprint, next, revision, step.previous)?;
        Ok(changed(revision, false))
    }

    /// The owner confirmed this exact text. The fact, its terms, the end of
    /// the candidate and the receipt are one commit.
    fn remember(
        &self,
        step: &Step<'_>,
        state: &mut State,
        source: &Source,
        (space, selection, expected): (&str, u64, u64),
        draft: &Draft,
        deadline: &mut Timestamp,
    ) -> Result<(ResultView, bool), HostError> {
        let context = step.context;
        let identity = &context.identity;
        let id = match source {
            Source::Message { item, .. } => learning::message_id(&state.namespace, identity, item)?,
            Source::Candidate { id } => *id,
        };
        let selector = Selector {
            space: space.to_owned(),
            fact: draft.fact.clone(),
        };
        let key = state.fence_key(Fence::Saved, identity, &id)?;
        let confirmation = state.confirmation(identity, &id, (space, expected), draft)?;
        if let Some(receipt) = state.receipts.get(&key) {
            // Saved once. Another text for the same message is another fact
            // and needs an ordinary edit.
            let stands = receipt.request == confirmation
                && state
                    .live_record(&selector.checked()?)
                    .is_ok_and(|(record, _)| receipt.record_revision == Some(record.revision));
            return Ok(if stands {
                repeated(state, &key, expected).unwrap_or_else(|| conflict(None))
            } else {
                conflict(None)
            });
        }
        let item = match source {
            Source::Message { item, .. } => Some(item.clone()),
            Source::Candidate { .. } => {
                let row = state
                    .waiting(identity, &id, context.now)
                    .ok_or_else(unavailable)?;
                step.check_candidate(self, state, row, deadline)?;
                row.origin.item().cloned()
            }
        };
        let target = self.write_target(state, context)?;
        if !remembers(context)
            || target
                .as_ref()
                .is_some_and(|target| target.learning == AssistantMemoryLearning::Off)
            || !admitted(context, draft)
            || mutations::check_text(&draft.text).is_err()
        {
            return Err(unavailable());
        }
        // The client showed another target than the one that counts now.
        if !target.is_some_and(|target| {
            target.space.as_deref() == Some(space) && target.selection == selection
        }) {
            return Ok(conflict(None));
        }
        let save = Request::Save {
            space: space.to_owned(),
            fact: draft.fact.clone(),
            expected,
            text: draft.text.clone(),
        };
        let change = self.prepare(context, state, &save, deadline)?;
        if change.current.unwrap_or_default() != expected {
            return Ok(conflict(change.current));
        }
        state.expire_candidates(context.now);
        let next = proceed(state, false, *deadline)?;
        let outcome = self.carry_out(context, state, &change, next, deadline)?;
        let revision = outcome.record_revision.ok_or_else(unavailable)?;
        state.set_terms(&selector.checked()?, draft.sensitivity, draft.valid_until)?;
        state.candidates.remove(&id.to_string());
        state.note_saved(Saved {
            identity: identity.clone(),
            id,
            item,
            space: selector.space,
            fact: selector.fact,
            revision,
            created_new: expected == 0,
            automatic: false,
            at: context.now,
        });
        state.settle_candidate(key, confirmation, next, revision, step.previous)?;
        Ok(changed(revision, false))
    }

    /// Possible at any time, also while learning is off or the conversation is
    /// excluded, because it only removes.
    fn dismiss(
        step: &Step<'_>,
        state: &mut State,
        id: &ContentDigest,
        expected: u64,
        deadline: Timestamp,
    ) -> Result<(ResultView, bool), HostError> {
        let context = step.context;
        let identity = &context.identity;
        let key = state.fence_key(Fence::Dismissed, identity, id)?;
        if let Some(answer) = repeated(state, &key, expected) {
            return Ok(answer);
        }
        let current = state
            .waiting(identity, id, context.now)
            .map(|row| row.revision.get());
        if current != Some(expected) {
            return Ok(conflict(current));
        }
        let revision = mutations::increment(expected)?;
        let next = proceed(state, true, deadline)?;
        state.candidates.remove(&id.to_string());
        let request = digest(&(&key, expected))?;
        state.settle_candidate(key, request, next, revision, step.previous)?;
        Ok(changed(revision, false))
    }

    /// Forget a fact that this device saved from here. It needs no read right,
    /// because a fresh fact has none, and it removes nothing but that fact.
    fn undo(
        &self,
        step: &Step<'_>,
        state: &mut State,
        id: &ContentDigest,
        expected: u64,
        deadline: &mut Timestamp,
    ) -> Result<(ResultView, bool), HostError> {
        let context = step.context;
        let identity = &context.identity;
        let key = state.fence_key(Fence::Undone, identity, id)?;
        // The request does not say which of two saves it means.
        if state.saved_after_undo(identity, id)? {
            return Ok(conflict(None));
        }
        if let Some(answer) = repeated(state, &key, expected) {
            return Ok(answer);
        }
        let Some(row) = state.saved_row(identity, id, context.now) else {
            return Ok(conflict(None));
        };
        if !row.created_new || !self.includes(&row.space) {
            return Err(unavailable());
        }
        let selector = Selector {
            space: row.space.clone(),
            fact: row.fact.clone(),
        };
        if row.revision.get() != expected || !state.undoable(row) {
            let current = state
                .spaces
                .get(&row.space)
                .and_then(|space| space.records.get(&row.fact))
                .map(|record| record.revision.get());
            return Ok(conflict(current));
        }
        let change = mutation::Change {
            operation: Action::Forget {
                selector,
                expected_revision: expected,
            },
            body: None,
            expected,
            current: Some(expected),
        };
        let next = proceed(state, true, *deadline)?;
        let outcome = self.carry_out(context, state, &change, next, deadline)?;
        let revision = outcome.record_revision.ok_or_else(unavailable)?;
        state.saved.remove(&id.to_string());
        let request = digest(&(&key, expected))?;
        state.settle_candidate(key, request, next, revision, step.previous)?;
        Ok(changed(revision, false))
    }
}
