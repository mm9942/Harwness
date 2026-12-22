//! Receipt adapter for an explicit, exact owner preference. Ordinary text
//! never opens storage, marks a field dirty or causes a second model turn.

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
}

pub(crate) struct Signal {
    client_request_id: ItemId,
    text_digest: ContentDigest,
    code: ContentDigest,
    slot: Slot,
    value: PreferenceValue,
    replaces: Option<ContentDigest>,
}

impl Signal {
    pub(crate) fn parse(text: &str, request: &ItemId) -> Option<Self> {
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
            client_request_id: request.clone(),
            text_digest: ContentDigest::of(text.as_bytes()),
            code,
            slot,
            value,
            replaces,
        })
    }

    /// The caller already committed the pair. Failure here cannot make the
    /// conversation appear unsent. The exact exported pair remains replayable
    /// through the owner command if the host stops before reconciliation.
    pub(crate) async fn after_commit(
        self,
        home: PathBuf,
        admission: AssistantAdmission,
        config_revision: NonZeroU64,
        user_message: ItemId,
        assistant_message: ItemId,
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
            let target = handle
                .block_on(Target::open(
                    &home,
                    &admission.member().device,
                    Some(source.instance.key.instance_id.as_str()),
                ))
                .map_err(|_| HostError::Revoked)?;
            if target.member() != admission.member() {
                return Err(HostError::Revoked);
            }
            target.with_current_work_directory_at_live_epoch(|directory, catalog, record, epoch| {
                if !catalog.policy(record)?.settings.memory_capture {
                    return Ok(());
                }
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
                let send = target.current_send_grant()?;
                if send.revision != admission.grant_revision()
                    || send.expires_at != admission.expires_at()
                    || source.instance.coordinator.epoch != epoch
                {
                    return Err(HostError::Revoked);
                }
                self.reconcile(&ctx, source)
            })
        })
        .await;
        if !matches!(result, Ok(Ok(()))) {
            // No device, field, content or source metadata in diagnostics.
            tracing::debug!("Preference receipt not consumed. Owner replay is available.");
        }
    }

    fn reconcile(
        &self,
        ctx: &Context<'_>,
        source: AssistantOwnerWorkReference,
    ) -> Result<(), HostError> {
        let apply = ctx.authorized(self.slot, |policy| {
            if self.code != policy.code {
                return Err(HostError::Revoked);
            }
            let event = ctx.message(&source, policy, self.value, self.replaces)?;
            let due = match ctx.state.preflight(event, policy, Timestamp::now()) {
                Ok(Some(_)) => return Ok(false),
                Ok(None) => true,
                Err(HostError::Busy(_)) => false,
                Err(error) => return Err(error),
            };
            if due && policy.mode == Mode::Automatic {
                return Ok(true);
            }
            if ctx
                .state
                .pending
                .iter()
                .any(|entry| entry.event.id == event.id)
            {
                return Ok(false);
            }
            let mut next = ctx.state.clone();
            let now = Timestamp::now();
            next.pending.retain(|row| !row.expired(now));
            if next.pending.len() >= MAX_PENDING {
                // Coverage is explicitly incomplete. Do not advance the
                // cursor when the original receipt must be replayed manually.
                next.incomplete.insert(self.slot);
            } else {
                next.pending.push(Queued {
                    event,
                    source: source.clone(),
                    policy: policy.code,
                    revision: ctx.snapshot.revision,
                    sensitivity: Sensitivity::default(),
                    valid_until: (policy.expires_at != Timestamp::MAX).then_some(policy.expires_at),
                });
            }
            if next != ctx.state {
                ctx.write(next, ctx.snapshot.fields.clone(), event.id)?;
            }
            Ok(false)
        })?;
        if apply {
            ctx.observe(
                event::Input::Message {
                    slot: self.slot,
                    source: &source,
                    value: self.value,
                    replaces: self.replaces,
                },
                false,
                false,
                None,
                &mut None,
            )?;
        }
        Ok(())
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
        assert!(Signal::parse(&text, &id).is_some());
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
            assert!(Signal::parse(&other, &id).is_none());
        }
    }
}
