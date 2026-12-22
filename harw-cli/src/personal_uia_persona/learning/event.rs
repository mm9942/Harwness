//! Reconcile one owner-selected committed event. Generated text, peer reports,
//! uncommitted messages and private fact stores are never event sources.

use harw_protocol::uia::{AssistantCapability, AssistantOwnerWorkReference};
use harw_session_host::{PersonalUiaReceiptRequest, read_persistent_uia_completed_receipt};
use harw_session_store::TranscriptStore;
use harw_types::WorkId;

use super::*;

pub(super) fn directive(
    policy: Policy,
    value: &str,
    replaces: Option<ContentDigest>,
) -> Result<String, HostError> {
    let source = replaces.map_or_else(
        || "/prefer".to_owned(),
        |id| format!("/correct-preference {id}"),
    );
    Ok(format!(
        "{source} {} {} {} {value}",
        policy.code,
        key(policy.slot.scope)?,
        key(policy.slot.field)?
    ))
}

pub(super) enum Input<'a> {
    Message {
        slot: Slot,
        source: &'a AssistantOwnerWorkReference,
        value: PreferenceValue,
        replaces: Option<ContentDigest>,
    },
    Work {
        slot: Slot,
        trigger: &'a str,
        work: &'a str,
        outcome: Outcome,
    },
}

pub(super) struct MessageSource<'a> {
    pub catalog: &'a PersonalUiaCatalog,
    pub record: &'a PersonalUiaRecord,
    pub path: &'a Path,
    pub member: &'a harw_session_host::membership::VerifiedUserMembership,
    pub epoch: NonZeroU64,
}

impl MessageSource<'_> {
    pub(super) fn message(
        &self,
        source: &AssistantOwnerWorkReference,
        policy: Policy,
        value: PreferenceValue,
        replaces: Option<ContentDigest>,
    ) -> Result<Observation, HostError> {
        if policy.slot.work()
            || value.field() != policy.slot.field
            || !crate::personal_uia_memory::matches_source(source, self.record, self.epoch)
        {
            return Err(HostError::Revoked);
        }
        let text = directive(policy, &key(value)?, replaces)?;
        if ContentDigest::of(text.as_bytes()) != source.text_digest {
            return Err(HostError::Denied(
                "Der Beleg gehört nicht zur exakten Präferenzanweisung.".into(),
            ));
        }
        let transcripts = TranscriptStore::new(&self.path.join("transcripts"));
        let receipt = read_persistent_uia_completed_receipt(
            self.catalog,
            self.record,
            &transcripts,
            self.member,
            PersonalUiaReceiptRequest {
                client_request_id: &source.client_request_id,
                user_message: &source.user_message,
                assistant_message: &source.assistant_message,
                text_digest: source.text_digest,
            },
        )?;
        let message = digest(&(
            "harw.personal-uia.preference-message/v1",
            &self.record.instance,
            &self.record.canonical_session,
            &source.user_message,
        ))?;
        Ok(Observation {
            id: message,
            witness: receipt.witness_digest(),
            slot: policy.slot,
            evidence: Evidence::OwnerMessage {
                sequence: receipt.user_sequence(),
                message,
            },
            value: Some(value),
            replaces,
        })
    }
}

impl Context<'_> {
    pub(super) fn message(
        &self,
        source: &AssistantOwnerWorkReference,
        policy: Policy,
        value: PreferenceValue,
        replaces: Option<ContentDigest>,
    ) -> Result<Observation, HostError> {
        MessageSource {
            catalog: self.catalog,
            record: self.record,
            path: &self.target.instance_dir(),
            member: self.target.member(),
            epoch: self.epoch,
        }
        .message(source, policy, value, replaces)
    }

    pub(super) fn work(
        &self,
        slot: Slot,
        trigger: &WorkId,
        work: &WorkId,
        outcome: Outcome,
    ) -> Result<Observation, HostError> {
        if !slot.work() || !slot.valid() {
            return Err(HostError::Revoked);
        }
        let (body, result) =
            crate::personal_uia_result::reviewed_cycle(self.home, self.target, trigger, work)?;
        if !result.requires_owner_acceptance {
            return Err(HostError::Revoked);
        }
        let value = match (slot.field, outcome) {
            (PreferenceField::SelfDescription, Outcome::Useful) => {
                Some(PreferenceValue::VerifiedCheckpoint)
            }
            (PreferenceField::WorkingStyle, Outcome::Useful)
                if result.attempt_epoch == NonZeroU64::MIN =>
            {
                Some(PreferenceValue::EvidenceFirst)
            }
            (PreferenceField::WorkingStyle, Outcome::Useful) => Some(PreferenceValue::AttemptAware),
            _ => None,
        };
        Ok(Observation {
            id: digest(&(
                "harw.personal-uia.preference-work/v1",
                &self.record.instance,
                &self.record.canonical_session,
                trigger,
                work,
                slot,
            ))?,
            witness: ContentDigest::of(body.as_bytes()),
            slot,
            evidence: Evidence::VerifiedWork {
                attempt: result.attempt_epoch,
                checkpoint: result.sequence,
                criteria: result.verified_criteria,
                outcome,
            },
            value,
            replaces: None,
        })
    }

    /// The exact send grant is held under the owner's epoch, membership and
    /// catalog fences. ObserveActivity, where required, is checked on this
    /// same immutable grant revision. No network request is made under it.
    pub(super) fn authorized<T>(
        &self,
        slot: Slot,
        effect: impl FnOnce(Policy) -> Result<T, HostError>,
    ) -> Result<T, HostError> {
        if !self.active() || !slot.valid() {
            return Err(HostError::Revoked);
        }
        crate::personal_uia_cycle::require_local_writer(self.target)?;
        let send = self.target.current_send_grant()?;
        if slot.work()
            && !send
                .capabilities
                .contains(&AssistantCapability::ObserveActivity)
        {
            return Err(HostError::Revoked);
        }
        self.target.with_current_recall_grant(&send, || {
            conversation::require_remembered(
                self.home,
                self.directory,
                &self.record.canonical_session,
            )?;
            let now = Timestamp::now();
            let policy = self.state.policy(slot, self.binding(Some(&send))?, now)?;
            self.require_policy_owner(policy.mode == Mode::Automatic, policy.allow_model)?;
            // A device that lost its Owner tier must not keep a standing policy.
            // With at most 24 hours left it is within the limit for any device.
            if policy.expires_at.duration_since(now) > MAX_TTL && !self.owner_device()? {
                return Err(HostError::Revoked);
            }
            if self.snapshot.fields.owner().owns(slot.field) {
                return Err(HostError::Revoked);
            }
            effect(policy)
        })
    }

    pub(super) fn gate(
        snapshot: &Snapshot,
        event: Observation,
        base: &PersonalPersonaProjection,
        policy: Policy,
    ) -> Result<Verdict, HostError> {
        let slot = event.slot;
        if slot != policy.slot
            || !base.permits_learning(slot.field, policy.mode == Mode::Automatic)
            || slot.work() != matches!(event.evidence, Evidence::VerifiedWork { .. })
            || slot.work() && policy.mode == Mode::Automatic
            || snapshot.fields.owner().owns(slot.field)
        {
            return Err(HostError::Revoked);
        }
        let Some(value) = event.value else {
            return Ok(Verdict::Inconclusive);
        };
        if value.field() != slot.field {
            return Err(HostError::Revoked);
        }
        let existing = snapshot
            .fields
            .preferences()
            .iter()
            .find(|row| slot.matches(row));
        if event.replaces.is_some() && event.replaces != existing.map(|row| row.source) {
            return Err(HostError::Revoked);
        }
        if let Some(active) = existing {
            if active.value == value {
                return Ok(Verdict::Unchanged);
            }
            if active.explicit && event.replaces != Some(active.source) {
                return Err(HostError::Denied(
                    "Ein Widerspruch erfordert /correct-preference mit der aktuellen Quelle."
                        .into(),
                ));
            }
        }
        if slot.field == PreferenceField::SelfDescription
            && base.defines(PreferenceField::SelfDescription)
        {
            return Err(HostError::Denied(
                "Eine vorgegebene Selbstbeschreibung bleibt Eigentümertext.".into(),
            ));
        }
        // Do not generate a Persona revision for a reflection that would
        // leave all effective data unchanged. A scoped explicit assertion
        // can still intentionally override a broader, different default.
        let now = Timestamp::now();
        let projected = base
            .at(&snapshot.fields, slot.scope, now)
            .map_err(|_| HostError::Revoked)?;
        let same = match slot.field {
            PreferenceField::CommunicationStyle => {
                projected.fields().communication_style.as_deref() == Some(value.description())
            }
            PreferenceField::Interests => projected
                .fields()
                .interests
                .as_ref()
                .is_some_and(|values| values.iter().any(|text| text == value.description())),
            PreferenceField::WorkingStyle => {
                projected.fields().working_style.as_deref() == Some(value.description())
            }
            PreferenceField::SelfDescription => {
                projected.fields().self_description.as_deref() == Some(value.description())
            }
        };
        Ok(if same {
            Verdict::Unchanged
        } else {
            Verdict::Applied
        })
    }

    pub(super) fn observe(
        &self,
        input: Input<'_>,
        reject: bool,
        use_model: bool,
        confirm: Option<&str>,
        job: &mut Option<model::Pending>,
    ) -> Result<Value, HostError> {
        let slot = match &input {
            Input::Message { slot, .. } | Input::Work { slot, .. } => *slot,
        };
        self.authorized(slot, |policy| {
            let mut work_source = None;
            let mut message = None;
            let event = match input {
                Input::Message { source, value, replaces, .. } => {
                    message = Some(source.user_message.clone());
                    self.message(source, policy, value, replaces)?
                }
                Input::Work { trigger, work, outcome, .. } => {
                    let trigger = WorkId::try_from_str(trigger).map_err(|_| HostError::NotFound)?;
                    let work = WorkId::try_from_str(work).map_err(|_| HostError::NotFound)?;
                    let event = self.work(slot, &trigger, &work, outcome)?;
                    work_source = Some((trigger, work, outcome));
                    event
                }
            };
            let now = Timestamp::now();
            if let Some(known) = self.state.preflight(event, policy, now)? {
                if known.verdict == Verdict::Reserved {
                    return model::recover(self, event, policy, known);
                }
                return Ok(json!({
                    "state":"already_observed", "instance":self.record.instance.instance_id,
                    "persona_revision":self.snapshot.revision, "check":known,
                }));
            }
            let (base, config) = installed_persona_base(self.home, self.target, self.record)?;
            let verdict = if reject { Verdict::Rejected } else { Self::gate(&self.snapshot, event, &base, policy)? };
            let route = if use_model {
                let route = processor(&config, self.directory, self.record)?;
                if !policy.allow_model || policy.processor != Some(ContentDigest::of(route.as_bytes()))
                    || verdict != Verdict::Applied
                {
                    return Err(HostError::Denied("Keine fällige, zugelassene Modellreflexion für dieses Feld.".into()));
                }
                Some(route)
            } else { None };
            let receipt = self.token(&("check", event, policy, verdict, &route))?;
            let auto = policy.mode == Mode::Automatic && !slot.work() && !reject;
            let apply = match confirm {
                Some(used) if used != receipt.to_string() => return Err(HostError::Revoked),
                Some(_) => true,
                None => auto,
            };
            let check = Check {
                id:event.id, witness:event.witness, slot, evidence:event.evidence, policy:policy.code,
                checked_at:now, before:self.snapshot.revision,
                after:self.snapshot.revision + u64::from(verdict == Verdict::Applied),
                verdict, receipt, reservation:None, processor:route.as_ref().map(|value| ContentDigest::of(value.as_bytes())),
                message,
            };
            let mut next = self.state.clone();
            let proposed = next.record(&self.snapshot, event, policy, check.clone(), false)?;
            validate_all(&base, &proposed, now)?;
            let previous = base.at(&self.snapshot.fields, slot.scope, now).map_err(|_| HostError::Revoked)?;
            let proposal = base.at(&proposed, slot.scope, now).map_err(|_| HostError::Revoked)?;
            let approved = if apply {
                if Timestamp::now() >= policy.expires_at { return Err(HostError::Revoked); }
                if let Some(route) = &route {
                    // A model reflection is a new job. Recording without a model is not.
                    self.catalog.require_new_work(self.record)?;
                    let pending = model::Pending::reserve(self, work_source.ok_or(HostError::Revoked)?, route.clone(), event, policy, check.clone())?;
                    *job = Some(pending);
                    self.snapshot.revision
                } else {
                    self.write(next, proposed, receipt)?.revision
                }
            } else { self.snapshot.revision };
            Ok(json!({
                "state": if !apply { "preview" } else if use_model { "reserved" } else { "recorded" },
                "instance":self.record.instance.instance_id, "subject":slot.field.subject(),
                "automatic":auto, "event":event, "verdict":verdict, "receipt":receipt,
                "previous":previous, "proposed":proposal, "persona_revision":approved,
                "processor_route":route, "model_input":use_model.then(|| model::payload(event)),
                "confirmation":(!apply).then_some(receipt),
                "recommendation":(verdict == Verdict::Inconclusive).then_some("review-baseline"),
            }))
        })
    }
}

/// A change to an instance-wide default may affect multiple purposes.
pub(in crate::personal_uia_persona) fn validate_all(
    base: &PersonalPersonaProjection,
    fields: &PersonalPersonaOverrides,
    now: Timestamp,
) -> Result<(), HostError> {
    use PreferenceScope::{Converse, Draft, Explain, ExploreIdea, Instance, Plan};
    for scope in [Instance, Converse, Draft, Explain, ExploreIdea, Plan] {
        base.at(fields, scope, now).map_err(|_| {
            HostError::Protocol("Effektive Persona ist für den ausgewählten Zweck ungültig.".into())
        })?;
    }
    Ok(())
}
