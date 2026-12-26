//! Receipt adapter for an explicit owner preference and learning evidence.
//! The caller supplies only messages which may teach. Ordinary text never
//! marks a field dirty or causes a second model turn. The scheduled look back
//! keeps its own opt-in ledger. A manual review can use a separate eligibility
//! witness for a completed pair, because its ordinary receipt does not prove
//! that the turn was eligible to teach.

use harw_memory::facts::Sensitivity;
use harw_protocol::uia::AssistantOwnerWorkReference;
use harw_session_host::AssistantAdmission;

use super::*;

pub(super) const MAX_PENDING: usize = 16;

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Queued {
    pub event: Observation,
    pub source: AssistantOwnerWorkReference,
    pub policy: ContentDigest,
    pub revision: u64,
    /// Nothing classifies a waiting message, so this stays unspecified.
    #[serde(default, skip_serializing_if = "unspecified")]
    pub sensitivity: Sensitivity,
    /// The end of the policy it waits for. None means no known end.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub valid_until: Option<Timestamp>,
    /// The conversation of the message. None is the main one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thread: Option<AssistantThreadId>,
}

fn unspecified(sensitivity: &Sensitivity) -> bool {
    *sensitivity == Sensitivity::Unspecified
}

impl Queued {
    /// An expired row is kept until the next change, but it is neither offered
    /// nor approved and blocks nothing.
    pub(super) fn expired(&self, now: Timestamp) -> bool {
        self.valid_until.is_some_and(|until| until <= now)
    }

    /// Whether the message may still teach. Otherwise the row counts for
    /// nothing, and the next change of the journal drops it.
    pub(super) fn teaches(&self, directory: &File, record: &PersonalUiaRecord) -> bool {
        may_teach(
            directory,
            record,
            self.thread.as_ref(),
            &self.source.user_message,
        )
    }
}

/// One closed preference command of the owner.
#[derive(Clone)]
struct Directive {
    code: ContentDigest,
    slot: Slot,
    value: PreferenceValue,
    replaces: Option<ContentDigest>,
}

impl Directive {
    fn parse(text: &str) -> Option<Self> {
        if text.len() > 256 || !text.starts_with('/') {
            return None;
        }
        let mut words = text.split(' ');
        let replaces = match words.next()? {
            "/prefer" => None,
            "/correct-preference" => Some(words.next()?.parse().ok()?),
            _ => return None,
        };
        let code = words.next()?.parse().ok()?;
        let scope = parse(words.next()?).ok()?;
        let field = parse(words.next()?).ok()?;
        let value: PreferenceValue = parse(words.next()?).ok()?;
        let slot = Slot { field, scope };
        if words.next().is_some() || !slot.valid() || slot.work() || value.field() != field {
            return None;
        }
        Some(Self {
            code,
            slot,
            value,
            replaces,
        })
    }

    /// Names the setting in the ledger of the look back, never its value.
    fn slot_key(&self) -> Result<String, HostError> {
        Ok(format!(
            "{}/{}",
            key(self.slot.field)?,
            key(self.slot.scope)?
        ))
    }
}

/// What became of a directive.
enum Reconciled {
    /// Applied, queued for a review, already known or no longer valid.
    Settled,
    /// The queue is full. `opened_gap` if this message made the slot incomplete.
    Waits { opened_gap: bool },
}

#[derive(Clone)]
pub(crate) struct Signal {
    client_request_id: ItemId,
    text_digest: ContentDigest,
    directive: Option<Directive>,
    /// The conversation of the message. None is the main one.
    thread: Option<AssistantThreadId>,
}

impl Signal {
    /// None for a message without text and for a conversation of a project,
    /// which has its own rules.
    pub(crate) fn parse(
        text: &str,
        request: &ItemId,
        thread: Option<&AssistantThreadId>,
    ) -> Option<Self> {
        if text.trim().is_empty() || thread.is_some_and(conversation::in_project) {
            return None;
        }
        Some(Self {
            client_request_id: request.clone(),
            text_digest: ContentDigest::of(text.as_bytes()),
            directive: Directive::parse(text),
            thread: thread.cloned(),
        })
    }

    /// Note the message before it is sent, so that a stop between the reply
    /// and [`Self::after_commit`] loses nothing. The turn never depends on it.
    pub(crate) async fn announce(
        &self,
        home: PathBuf,
        admission: AssistantAdmission,
        config_revision: NonZeroU64,
        user_message: ItemId,
    ) {
        let signal = self.clone();
        let result = tokio::task::spawn_blocking(move || {
            let device = &admission.member().device;
            let target = Target::open_mounted(&home, device, admission.instance())
                .map_err(|_| HostError::Revoked)?;
            if target.member() != admission.member() {
                return Err(HostError::Revoked);
            }
            target.with_current_work_directory_at_live_epoch(|directory, catalog, record, _| {
                let slot = signal.slot_key()?;
                let thread = signal.thread.as_ref();
                if !target.wants_turn(directory, record, (thread, slot.is_some()))?
                    || !catalog.policy(record)?.settings.memory_capture
                    || !may_teach(directory, record, thread, &user_message)
                    || record.config_revision != config_revision
                {
                    return Ok(());
                }
                target.expect_turn(
                    directory,
                    record,
                    admission.instance(),
                    (thread, &signal.client_request_id, &user_message),
                    signal.text_digest,
                    slot,
                )
            })
        })
        .await;
        if !matches!(result, Ok(Ok(()))) {
            // No device, field, content or source metadata in diagnostics.
            tracing::debug!("Personal UIA message was not noted before its reply.");
        }
    }

    fn slot_key(&self) -> Result<Option<String>, HostError> {
        self.directive.as_ref().map(Directive::slot_key).transpose()
    }

    /// The caller already committed the pair. Failure here cannot make the
    /// conversation appear unsent. The exact exported pair remains replayable
    /// through the owner command, and the look back replays a noted directive.
    pub(crate) async fn after_commit(
        self,
        home: PathBuf,
        admission: AssistantAdmission,
        config_revision: NonZeroU64,
        user_message: ItemId,
        assistant_message: ItemId,
        user_sequence: u64,
    ) {
        let handle = tokio::runtime::Handle::current();
        let result = tokio::task::spawn_blocking(move || {
            let source = AssistantOwnerWorkReference {
                version: AssistantOwnerWorkReference::VERSION,
                instance: admission.instance().clone(),
                config_revision,
                client_request_id: self.client_request_id.clone(),
                user_message,
                assistant_message,
                text_digest: self.text_digest,
            };
            source.validate().map_err(|_| HostError::Revoked)?;
            let thread = self.thread.as_ref();
            let device = &admission.member().device;
            let target = if self.directive.is_some() {
                handle
                    .block_on(Target::open(
                        &home,
                        device,
                        Some(source.instance.key.instance_id.as_str()),
                    ))
                    .map_err(|_| HostError::Revoked)?
            } else {
                Target::open_mounted(&home, device, admission.instance())
                    .map_err(|_| HostError::Revoked)?
            };
            if target.member() != admission.member() {
                return Err(HostError::Revoked);
            }
            target.with_current_work_directory_at_live_epoch(|directory, catalog, record, epoch| {
                if !catalog.policy(record)?.settings.memory_capture {
                    return Ok(());
                }
                let send = target.current_send_grant()?;
                if send.revision != admission.grant_revision()
                    || send.expires_at != admission.expires_at()
                    || source.instance.coordinator.epoch != epoch
                {
                    return Err(HostError::Revoked);
                }
                if crate::personal_uia_memory::matches_source(&source, record, epoch)
                    && may_teach(directory, record, thread, &source.user_message)
                {
                    let witnessed = target.with_current_recall_grant(&send, || {
                        let session = conversation::session_of(directory, record, thread)?;
                        episodes::note_memory_review(
                            directory,
                            &target.instance_dir(),
                            record,
                            &session,
                            ReviewEvidence {
                                user: source.user_message.clone(),
                                assistant: source.assistant_message.clone(),
                                sequence: user_sequence,
                                digest: source.text_digest,
                            },
                        )
                    });
                    if witnessed.is_err() {
                        tracing::debug!("Personal UIA memory review witness was not stored.");
                    }
                }
                let slot = self.slot_key()?;
                // A missing mark only means that the turn is no source.
                let held = (directory, catalog, record, epoch);
                if mark(&target, held, (thread, &source), slot).is_err() {
                    tracing::debug!("Personal UIA turn was not marked as a source.");
                }
                let Some(directive) = &self.directive else {
                    return Ok(());
                };
                let (snapshot, state) = store::load_learning(directory, record)?;
                let ctx = Context {
                    home: &home,
                    target: &target,
                    directory,
                    catalog,
                    record,
                    epoch,
                    snapshot,
                    state,
                };
                let message = (thread, &source.user_message);
                match directive.reconcile(&ctx, (thread, &source), false)? {
                    Reconciled::Settled => target.settle_directive(directory, record, message),
                    Reconciled::Waits { opened_gap: true } => {
                        target.note_gap(directory, record, message)
                    }
                    Reconciled::Waits { opened_gap: false } => Ok(()),
                }
            })
        })
        .await;
        if !matches!(result, Ok(Ok(()))) {
            // No device, field, content or source metadata in diagnostics.
            tracing::debug!("Preference receipt not consumed. Owner replay is available.");
        }
    }
}

/// Mark one completed pair after its receipt was verified once. An excluded
/// conversation or message gets no mark. The caller has checked the member and
/// the grant.
fn mark(
    target: &Target,
    (directory, catalog, record, epoch): (
        &File,
        &PersonalUiaCatalog,
        &PersonalUiaRecord,
        NonZeroU64,
    ),
    (thread, source): (Option<&AssistantThreadId>, &AssistantOwnerWorkReference),
    slot: Option<String>,
) -> Result<(), HostError> {
    if !target.wants_turn(directory, record, (thread, slot.is_some()))?
        || !may_teach(directory, record, thread, &source.user_message)
    {
        return Ok(());
    }
    if !crate::personal_uia_memory::matches_source(source, record, epoch) {
        return Err(HostError::Revoked);
    }
    let receipt = completed_pair(
        (catalog, record),
        &target.instance_dir(),
        target.member(),
        thread,
        source,
    )?;
    let done = (receipt.user_sequence(), receipt.witness_digest());
    target.mark_turn(directory, record, (thread, source), slot, done)?;
    Ok(())
}

impl Directive {
    /// A `delayed` message is never applied at once, because the owner may have
    /// edited the Persona since. It waits for a review instead.
    fn reconcile(
        &self,
        ctx: &Context<'_>,
        (thread, source): (Option<&AssistantThreadId>, &AssistantOwnerWorkReference),
        delayed: bool,
    ) -> Result<Reconciled, HostError> {
        let (directory, record) = (ctx.directory, ctx.record);
        let outcome = ctx.authorized(self.slot, |policy| {
            if self.code != policy.code {
                return Ok(Some(Reconciled::Settled));
            }
            // Refuses an excluded message.
            let event = ctx.message(thread, source, policy, self.value, self.replaces)?;
            let now = Timestamp::now();
            let known =
                event::preflight(directory, record, &ctx.state, (thread, event), policy, now);
            let due = match known {
                Ok(Some(_)) => return Ok(Some(Reconciled::Settled)),
                Ok(None) => true,
                Err(HostError::Busy(_)) => false,
                Err(error) => return Err(error),
            };
            if due && policy.mode == Mode::Automatic && !delayed {
                return Ok(None);
            }
            if ctx
                .state
                .pending
                .iter()
                .any(|entry| entry.event.id == event.id)
            {
                return Ok(Some(Reconciled::Settled));
            }
            let mut next = ctx.state.clone();
            let now = Timestamp::now();
            next.pending
                .retain(|row| !row.expired(now) && row.teaches(directory, record));
            let outcome = if next.pending.len() >= MAX_PENDING {
                // Coverage is explicitly incomplete. The noted message is
                // replayed once there is room again.
                Reconciled::Waits {
                    opened_gap: next.incomplete.insert(self.slot),
                }
            } else {
                next.pending.push(Queued {
                    event,
                    source: source.clone(),
                    policy: policy.code,
                    revision: ctx.snapshot.revision,
                    sensitivity: Sensitivity::default(),
                    valid_until: (policy.expires_at != Timestamp::MAX).then_some(policy.expires_at),
                    thread: thread.cloned(),
                });
                Reconciled::Settled
            };
            if next != ctx.state {
                let message = (thread, &source.user_message);
                ctx.write_from(next, ctx.snapshot.fields.clone(), event.id, message)?;
            }
            Ok(Some(outcome))
        })?;
        if let Some(outcome) = outcome {
            return Ok(outcome);
        }
        ctx.observe(
            event::Input::Message {
                slot: self.slot,
                thread,
                source,
                value: self.value,
                replaces: self.replaces,
            },
            false,
            false,
            None,
            &mut None,
        )?;
        Ok(Reconciled::Settled)
    }
}

impl Target {
    /// Consume a noted directive later, with its text from its own
    /// conversation. `closes_gap` says that no other noted message of this
    /// setting waits and that one of them had made it incomplete. True means
    /// that the message is settled.
    pub(crate) fn replay_directive(
        &self,
        home: &Path,
        (thread, source): (Option<&AssistantThreadId>, &AssistantOwnerWorkReference),
        text: &str,
        closes_gap: bool,
    ) -> Result<bool, HostError> {
        source.validate().map_err(|_| HostError::Revoked)?;
        let directive = Directive::parse(text).ok_or(HostError::Revoked)?;
        if ContentDigest::of(text.as_bytes()) != source.text_digest {
            return Err(HostError::Revoked);
        }
        let settled =
            self.with_current_work_directory_at_live_epoch(|directory, catalog, record, epoch| {
                if !catalog.policy(record)?.settings.memory_capture
                    || !crate::personal_uia_memory::matches_source(source, record, epoch)
                    || !may_teach(directory, record, thread, &source.user_message)
                {
                    return Err(HostError::Revoked);
                }
                let (snapshot, state) = store::load_learning(directory, record)?;
                // Before the check of a policy: a known message stays known,
                // even if its receipt now has another witness.
                let session = session_of(directory, record, thread)?;
                let id = event::message_event(record, &session, &source.user_message)?;
                if state.checks.iter().any(|check| check.id == id)
                    || state.pending.iter().any(|row| row.event.id == id)
                {
                    return Ok(true);
                }
                let ctx = Context {
                    home,
                    target: self,
                    directory,
                    catalog,
                    record,
                    epoch,
                    snapshot,
                    state,
                };
                let outcome = directive.reconcile(&ctx, (thread, source), true)?;
                Ok(matches!(outcome, Reconciled::Settled))
            })?;
        if settled && closes_gap {
            self.close_gap(home, directive.slot, (thread, &source.user_message))?;
        }
        Ok(settled)
    }

    /// Nothing noted waits for this setting any more, so it is complete again.
    fn close_gap(
        &self,
        home: &Path,
        slot: Slot,
        (thread, message): (Option<&AssistantThreadId>, &ItemId),
    ) -> Result<(), HostError> {
        self.with_current_work_directory_at_live_epoch(|directory, catalog, record, epoch| {
            let (snapshot, state) = store::load_learning(directory, record)?;
            if !state.incomplete.contains(&slot) {
                return Ok(());
            }
            let ctx = Context {
                home,
                target: self,
                directory,
                catalog,
                record,
                epoch,
                snapshot,
                state,
            };
            if !ctx.active() {
                return Err(HostError::Revoked);
            }
            crate::personal_uia_cycle::require_local_writer(self)?;
            let send = self.current_send_grant()?;
            self.with_current_recall_grant(&send, || {
                let mut next = ctx.state.clone();
                next.incomplete.remove(&slot);
                let session = session_of(directory, record, thread)?;
                let receipt = event::message_event(record, &session, message)?;
                let source = (thread, message);
                ctx.write_from(next, ctx.snapshot.fields.clone(), receipt, source)?;
                Ok(())
            })
        })
    }
}

impl Context<'_> {
    pub(super) fn review_queued(
        &self,
        id: ContentDigest,
        reject: bool,
        confirm: Option<&str>,
    ) -> Result<Value, HostError> {
        let queued = self
            .state
            .pending
            .iter()
            .find(|row| row.event.id == id)
            .ok_or(HostError::NotFound)?;
        if !queued.teaches(self.directory, self.record) {
            return Err(HostError::Revoked);
        }
        let slot = queued.event.slot;
        // Never auto-apply a delayed change over another owner edit.
        let policy = self
            .state
            .policies
            .iter()
            .find(|policy| policy.slot == slot && policy.code == queued.policy)
            .ok_or(HostError::Revoked)?;
        if !reject && queued.expired(Timestamp::now()) {
            return Err(HostError::Revoked);
        }
        if policy.mode == Mode::Automatic && self.snapshot.revision != queued.revision && !reject {
            return Err(HostError::Revoked);
        }
        self.observe(
            event::Input::Message {
                slot,
                thread: queued.thread.as_ref(),
                source: &queued.source,
                value: queued.event.value.ok_or(HostError::Revoked)?,
                replaces: queued.event.replaces,
            },
            reject,
            false,
            confirm,
            &mut None,
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_full_closed_preference_directive_marks_a_field_dirty() {
        let id = ItemId::new();
        let code = ContentDigest::of(b"approved");
        let text = format!("/prefer {code} converse communication-style concise");
        let directive =
            |text: &str| Signal::parse(text, &id, None).and_then(|signal| signal.directive);
        assert!(directive(&text).is_some_and(|parsed| {
            parsed.code == code && parsed.replaces.is_none() && parsed.slot.valid()
        }));
        for other in [
            format!("quoting {text}"),
            format!("{text} once"),
            format!("{text}\n"),
            text.replace("converse", "unknown"),
            text.replace("concise", "science"),
            text.replace("communication-style", "tools"),
            format!("/prefer {code} instance self-description verified-checkpoint"),
            "please keep this answer short".to_owned(),
        ] {
            assert!(directive(&other).is_none());
            // Still a message that the look back may read.
            assert!(Signal::parse(&other, &id, None).is_some_and(|signal| {
                signal.text_digest == ContentDigest::of(other.as_bytes())
                    && signal.client_request_id == id
            }));
        }
        assert!(Signal::parse(" \n", &id, None).is_none());
    }

    #[test]
    fn a_message_keeps_its_conversation_and_a_project_teaches_nothing_here()
    -> Result<(), Box<dyn std::error::Error>> {
        let id = ItemId::new();
        let thread = AssistantThreadId::parse("thread-1")?;
        let named = Signal::parse("hello", &id, Some(&thread)).ok_or("no signal")?;
        assert_eq!(named.thread.as_ref(), Some(&thread));
        assert!(Signal::parse("hello", &id, None).is_some_and(|signal| signal.thread.is_none()));
        let part = harw_protocol::project_memory::PartId::parse(&"a".repeat(64))?;
        let project = AssistantThreadId::for_project(&part);
        assert!(Signal::parse("hello", &id, Some(&project)).is_none());
        Ok(())
    }
}
