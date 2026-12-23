//! The standing contact choice for one released device. A reduction applies at
//! once. A raise needs the `manage` release and a short review that is bound to
//! this device, the exact change and the current policy. A topic is named only
//! as the reason of one message, and only while its source is still authorized.

use harw_ops::proactive::ContactMode;
use harw_protocol::uia::{
    ASSISTANT_CONTACT_MIN_HOURS, ASSISTANT_CONTACT_TOPICS, AssistantContactAction,
    AssistantContactChange, AssistantContactMode, AssistantContactQuiet, AssistantContactReason,
    AssistantContactReply, AssistantContactRequest, AssistantContactResult, AssistantContactRule,
    AssistantContactSource, AssistantContactTarget, AssistantContactTopic, AssistantContactView,
};
use harw_session_host::AssistantContactProvider;
use harw_types::ItemId;

use super::super::policy::{Effect, Rule, Topic, Update, minutes};
use super::grant::ContactAccess;
use super::*;
use crate::personal_uia_memory::{OutreachFact, outreach_fact_stands};

const REVIEW: SignedDuration = SignedDuration::from_secs(90);

type ContactProjection = (AssistantContactReply, Box<dyn AssistantNotebookWitness>);

pub(crate) fn install_contact(
    host: &SessionHost,
    home: &Path,
    remote: &Path,
    pinned: &File,
    profile: &str,
    instances: impl Iterator<Item = (AssistantInstanceRef, Arc<File>)>,
) -> Result<(), HostError> {
    let fleet = Fleet::new(home, remote, pinned, profile, instances)?;
    host.install_persistent_uia_contact(Arc::new(fleet))
}

impl AssistantContactProvider for Fleet {
    fn execute(
        &self,
        admission: &AssistantAdmission,
        record: &PersonalUiaRecord,
        request: &AssistantContactRequest,
        attached: &dyn Fn() -> bool,
    ) -> Result<ContactProjection, HostError> {
        self.visit(admission, record)?.contact(request, attached)
    }
}

impl Visit<'_> {
    /// A share from before the contact policy existed never shows it.
    pub(super) fn contact_access(
        &self,
        store: &Outbox,
        sharing: Option<NonZeroU64>,
    ) -> Result<usize, HostError> {
        let slot = self.access(store, sharing)?;
        store.sharing[slot]
            .contact
            .map(|_| slot)
            .ok_or(HostError::Revoked)
    }

    /// Whether this device may reduce contact, also by a phrase in the chat.
    pub(in crate::personal_uia_outreach) fn may_reduce(
        &self,
        store: &Outbox,
    ) -> Result<bool, HostError> {
        let slot = self.contact_access(store, None)?;
        Ok(store.sharing[slot].writable)
    }

    pub(super) fn contact(
        &self,
        request: &AssistantContactRequest,
        attached: &dyn Fn() -> bool,
    ) -> Result<ContactProjection, HostError> {
        request.validate().map_err(|_| HostError::Revoked)?;
        if !attached()
            || !self.names(
                &request.instance,
                &request.definition,
                request.config_revision,
                request.grant_revision,
            )
        {
            return Err(HostError::Revoked);
        }
        self.current()?;
        let directory = &self.source.directory;
        let key = &self.record.instance;
        let sharing = request.sharing_revision;
        // Never create a policy or even a lock file for an unenrolled device.
        self.contact_access(&storage::read::<Outbox>(directory, key)?, sharing)?;
        let mut store = Transaction::<Outbox>::begin(directory, key)?;
        let slot = self.contact_access(&store.data, sharing)?;
        let started = Instant::now();
        let now = Timestamp::now();
        let share = &store.data.sharing[slot];
        let (writable, sharing_revision) = (share.writable, share.revision);
        let mut until = now
            .checked_add(REVIEW)
            .map_err(|_| HostError::Revoked)?
            .min(self.expires_at);
        let (mut result, look_back) = match &request.action {
            action @ (AssistantContactAction::Topics { .. }
            | AssistantContactAction::PreviewTopics { .. }
            | AssistantContactAction::ApplyTopics { .. }) => {
                let decided = self.topics(&mut store.data, slot, action, now, &mut until)?;
                (decided.result, decided.look_back)
            }
            action => (
                evaluate(&mut store.data, slot, action, now, &mut until)?,
                None,
            ),
        };
        if let AssistantContactResult::Reason { reason } = &mut result {
            let share = &store.data.sharing[slot];
            self.explain(&store.data, share, reason, now, &mut until)?;
        }
        let reply = AssistantContactReply {
            instance: request.instance.clone(),
            definition: request.definition.clone(),
            config_revision: request.config_revision,
            grant_revision: self.revision,
            sharing_revision,
            policy_revision: store.data.revision,
            checked_at: now,
            expires_at: until,
            writable,
            result,
        };
        reply
            .validate_for(request)
            .map_err(|_| HostError::Revoked)?;
        let live = || attached() && self.current().is_ok() && fresh(started, now, until);
        if matches!(reply.result, AssistantContactResult::Applied { .. }) {
            save_applied(&store, look_back.as_ref(), now, until, &live)?;
        }
        let witness = Witness {
            source: self.source.clone(),
            member: self.member.clone(),
            record: self.record.clone(),
            snapshot: snapshot(&store.data)?,
            started,
            checked: now,
            until,
        };
        if !live() {
            return Err(HostError::Revoked);
        }
        Ok((reply, Box::new(witness)))
    }

    /// Add topic and source while the exact fact, its outreach right and this
    /// device are still the ones that allowed the message. The host already
    /// holds the device grant, so nothing here may take it again.
    fn explain(
        &self,
        store: &Outbox,
        share: &Share,
        reason: &mut AssistantContactReason,
        now: Timestamp,
        until: &mut Timestamp,
    ) -> Result<(), HostError> {
        let Some(event) = store.published(&reason.message) else {
            return Ok(());
        };
        let auth = &event.authorization;
        if owner(self.record, self.member)? != auth.owner
            || auth.send_revision != self.revision
            || auth.catalog != super::super::authority::catalog_digest(self.record)?
        {
            return Ok(());
        }
        let fact = OutreachFact {
            space: &auth.topic.space,
            fact: &auth.topic.fact,
            revision: auth.fact_revision,
            digest: auth.fact_digest,
            grant_revision: auth.fact_grant_revision,
            processor: &auth.processor,
        };
        let deadline = match outreach_fact_stands(
            &self.source.home,
            &self.source.remote,
            &self.source.directory,
            self.record,
            self.member,
            (self.revision, self.expires_at),
            &fact,
        ) {
            Ok(deadline) if now < deadline => deadline,
            // A locked store says nothing about the source.
            Err(HostError::Busy(text)) => return Err(HostError::Busy(text)),
            _ => return Ok(()),
        };
        let key = auth.topic.key()?;
        reason.source = AssistantContactSource::Memory {
            label: auth.topic.fact.clone(),
            revision: auth.fact_revision,
        };
        reason.topic = Some(AssistantContactTopic {
            label: Some(auth.topic.fact.clone()),
            ..share.shown(store, key, now)
        });
        *until = (*until).min(deadline);
        Ok(())
    }
}

impl Share {
    /// The topic under its handle. Its name can itself be sensitive.
    fn shown(&self, store: &Outbox, key: ContentDigest, now: Timestamp) -> AssistantContactTopic {
        let muted = store.muted.contains(&key);
        AssistantContactTopic {
            id: self.topic(key),
            label: None,
            muted,
            can_unmute: muted
                && self.writable
                && self.contact == Some(ContactAccess::Raise)
                && store.approval_stands(key, now),
        }
    }

    pub(super) fn topic(&self, key: ContentDigest) -> String {
        let mut bytes = b"harw.personal-uia.contact.topic/v1".to_vec();
        bytes.extend_from_slice(key.to_string().as_bytes());
        blake3::keyed_hash(&self.key, &bytes).to_hex().to_string()
    }

    fn contact_review(
        &self,
        expected: u64,
        change: &AssistantContactChange,
        until: Timestamp,
    ) -> Result<String, HostError> {
        let bytes = serde_json::to_vec(&(
            "harw.personal-uia.contact.review/v1",
            self.binding,
            self.revision,
            self.expires_at,
            expected,
            change,
            until,
        ))
        .map_err(|_| invalid())?;
        Ok(blake3::keyed_hash(&self.key, &bytes).to_hex().to_string())
    }
}

/// Every topic that the assistant may choose or that a contact names.
fn topics(store: &Outbox) -> impl Iterator<Item = &Topic> {
    store
        .standing
        .iter()
        .flat_map(|standing| standing.topics.iter().map(|row| &row.topic))
        .chain(store.events.iter().map(|event| &event.authorization.topic))
}

/// None if the change names a topic or a message that this policy does not
/// know, or a muted topic whose approval ended.
fn update(
    store: &Outbox,
    share: &Share,
    change: &AssistantContactChange,
    now: Timestamp,
) -> Result<Option<Update>, HostError> {
    Ok(match change {
        AssistantContactChange::SetMode { mode } => Some(Update::Mode(match mode {
            AssistantContactMode::Off => ContactMode::Off,
            AssistantContactMode::FollowUps => ContactMode::FollowUps,
            AssistantContactMode::Personal => ContactMode::Personal,
        })),
        AssistantContactChange::SetResearch { enabled } => Some(Update::Research(*enabled)),
        AssistantContactChange::SetInterval { hours } => Some(Update::Interval(*hours)),
        AssistantContactChange::LessOften => Some(Update::Interval(store.slower())),
        AssistantContactChange::Mute {
            target: AssistantContactTarget::Message { item },
        } => store
            .published(item)
            .map(|event| Update::Mute(event.authorization.topic.clone())),
        AssistantContactChange::Mute {
            target: AssistantContactTarget::Topic { id },
        } => {
            for topic in topics(store) {
                if share.topic(topic.key()?) == *id {
                    return Ok(Some(Update::Mute(topic.clone())));
                }
            }
            None
        }
        AssistantContactChange::Unmute { topic } => store
            .muted
            .iter()
            .copied()
            .find(|key| share.topic(*key) == *topic && store.approval_stands(*key, now))
            .map(Update::Unmute),
    })
}

/// What the policy alone knows about one message. It names no topic.
fn reason(store: &Outbox, message: &ItemId, now: Timestamp) -> Option<AssistantContactReason> {
    let event = store.published(message)?;
    let State::Published { receipt } = &event.state else {
        return None;
    };
    (receipt.recorded_at <= now).then(|| AssistantContactReason {
        message: receipt.id.clone(),
        contact: event.kind().wire(),
        topic: None,
        source: AssistantContactSource::Unavailable,
        rule: match event.rule {
            None => AssistantContactRule::SingleApproval,
            Some(Rule::Personal) => AssistantContactRule::Personal,
            Some(Rule::ResearchInitiative) => AssistantContactRule::ResearchInitiative,
        },
        policy_revision: event.policy_revision,
        sent_at: receipt.recorded_at,
    })
}

fn view(
    store: &Outbox,
    share: &Share,
    after: Option<&str>,
    now: Timestamp,
    deadline: &mut Timestamp,
) -> Result<AssistantContactView, HostError> {
    let paused_until = store.paused_until.filter(|until| *until > now);
    if let Some(end) = paused_until {
        *deadline = (*deadline).min(end);
    }
    let standing = store.standing.as_ref();
    // A muted topic stays listed after its last contact, so that it can be
    // allowed again.
    let mut keys = store.muted.clone();
    for topic in standing
        .into_iter()
        .flat_map(|standing| standing.topics.iter().map(|row| &row.topic))
        .chain(
            store
                .events
                .iter()
                .filter(|event| event.state.cancellable())
                .map(|event| &event.authorization.topic),
        )
    {
        keys.insert(topic.key()?);
    }
    let mut topics: Vec<_> = keys
        .into_iter()
        .map(|key| share.shown(store, key, now))
        .collect();
    topics.sort_by(|left, right| left.id.cmp(&right.id));
    topics.retain(|topic| after.is_none_or(|after| topic.id.as_str() > after));
    let more = topics.len() > ASSISTANT_CONTACT_TOPICS;
    topics.truncate(ASSISTANT_CONTACT_TOPICS);
    let next = topics.last().filter(|_| more).map(|row| row.id.clone());
    Ok(AssistantContactView {
        mode: match store.mode() {
            ContactMode::Off => AssistantContactMode::Off,
            ContactMode::FollowUps => AssistantContactMode::FollowUps,
            ContactMode::Personal => AssistantContactMode::Personal,
        },
        research_initiative: standing.is_some_and(|row| row.research_initiative),
        interval_hours: standing.map_or(ASSISTANT_CONTACT_MIN_HOURS, |row| row.interval_hours),
        // The interval never falls below one day.
        daily_limit: Some(1),
        weekly_limit: standing.and_then(|row| row.weekly_limit),
        quiet: standing
            .and_then(|row| row.quiet.as_ref())
            .map(|quiet| AssistantContactQuiet {
                time_zone: quiet.zone.clone(),
                from_minute: minutes(quiet.from),
                until_minute: minutes(quiet.until),
            }),
        paused_until,
        topics,
        next,
    })
}

pub(super) fn evaluate(
    store: &mut Outbox,
    slot: usize,
    action: &AssistantContactAction,
    now: Timestamp,
    deadline: &mut Timestamp,
) -> Result<AssistantContactResult, HostError> {
    use AssistantContactAction as Action;
    use AssistantContactResult as Outcome;
    let share = store.sharing.get(slot).ok_or(HostError::Revoked)?;
    let access = share.contact.ok_or(HostError::Revoked)?;
    let (expected, change) = match action {
        Action::Inspect { after } => {
            let view = Box::new(view(store, share, after.as_deref(), now, deadline)?);
            return Ok(Outcome::View { view });
        }
        Action::Why { message } => {
            return Ok(match reason(store, message, now) {
                Some(reason) => Outcome::Reason {
                    reason: Box::new(reason),
                },
                None => Outcome::Protected,
            });
        }
        // Decided with the live rights, not by the policy alone.
        Action::Topics { .. } | Action::PreviewTopics { .. } | Action::ApplyTopics { .. } => {
            return Err(HostError::Revoked);
        }
        Action::Reduce { expected, change }
        | Action::Preview { expected, change }
        | Action::Apply {
            expected, change, ..
        } => (*expected, change),
    };
    if !share.writable {
        return Ok(Outcome::Protected);
    }
    if expected != store.revision {
        return Ok(Outcome::Conflict);
    }
    let Some(update) = update(store, share, change, now)? else {
        return Ok(Outcome::Protected);
    };
    let raises = match store.effect(&update) {
        Effect::Refused => return Ok(Outcome::Protected),
        Effect::Unchanged if matches!(action, Action::Preview { .. }) => {
            return Ok(Outcome::Protected);
        }
        Effect::Unchanged => return Ok(Outcome::Unchanged),
        Effect::Reduces => false,
        Effect::Raises => true,
    };
    let immediate = matches!(action, Action::Reduce { .. });
    if raises && (immediate || access != ContactAccess::Raise) {
        return Ok(Outcome::Protected);
    }
    match action {
        Action::Preview { .. } => {
            return Ok(Outcome::Review {
                review: share.contact_review(expected, change, *deadline)?,
                review_until: *deadline,
                raises,
            });
        }
        Action::Apply {
            review,
            review_until,
            ..
        } => {
            if *review_until <= now
                || *review_until > *deadline
                || *review != share.contact_review(expected, change, *review_until)?
            {
                return Ok(Outcome::Protected);
            }
            *deadline = *review_until;
        }
        _ => {}
    }
    let withdrawn = store.change(update)?;
    Ok(Outcome::Applied {
        revision: store.revision,
        withdrawn: Some(withdrawn),
    })
}

#[cfg(test)]
mod tests {
    use harw_protocol::uia::AssistantContactKind;
    use harw_session_host::AssistantInteractionReceipt;
    use serde_json::json;

    use super::*;
    use crate::personal_uia_outreach::{
        policy::AllowedTopic,
        tests::{approved, fixture, timing},
    };

    type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

    fn share(device: &str, key: u8, revision: u64, contact: ContactAccess) -> TestResult<Share> {
        Ok(serde_json::from_value(json!({
            "device": device, "binding": ContentDigest::of(device.as_bytes()),
            "expires_at": Timestamp::MAX, "revision": revision, "writable": true,
            "can_watch": false, "watching": false, "key": vec![key; 32], "contact": contact,
        }))?)
    }

    /// One published message and one waiting contact, each with its own
    /// single approval. The first device may only reduce contact.
    fn store(now: Timestamp) -> TestResult<(Outbox, ItemId)> {
        let mut store = Outbox::default();
        for fact in ["garden", "guitar"] {
            store.issue(approved(fact, now)?, timing(now)?, now)?;
        }
        store.sharing = vec![
            share("phone", 7, 1, ContactAccess::View)?,
            share("desktop", 8, 2, ContactAccess::Raise)?,
        ];
        let (record, _) = fixture()?;
        let id = AssistantInteractionReceipt::event_id(&record, store.events[0].occurrence)?;
        store.events[0].attempted_at = Some(now);
        store.events[0].state = State::Published {
            receipt: AssistantInteractionReceipt {
                id: id.clone(),
                sequence: 4,
                recorded_at: now,
                text_digest: ContentDigest::of(b"a question?"),
            },
        };
        Ok((store, id))
    }

    fn ask(
        store: &mut Outbox,
        slot: usize,
        action: &AssistantContactAction,
        now: Timestamp,
    ) -> TestResult<AssistantContactResult> {
        let mut until = now.checked_add(REVIEW)?;
        Ok(evaluate(store, slot, action, now, &mut until)?)
    }

    fn reduce(store: &Outbox, change: AssistantContactChange) -> AssistantContactAction {
        AssistantContactAction::Reduce {
            expected: store.revision,
            change,
        }
    }

    fn mute(target: AssistantContactTarget) -> AssistantContactChange {
        AssistantContactChange::Mute { target }
    }

    fn listed(store: &mut Outbox, slot: usize, now: Timestamp) -> TestResult<AssistantContactView> {
        let inspect = AssistantContactAction::Inspect { after: None };
        match ask(store, slot, &inspect, now)? {
            AssistantContactResult::View { view } => Ok(*view),
            _ => Err("missing contact view".into()),
        }
    }

    #[test]
    fn a_message_and_a_handle_name_the_topic_to_mute() -> TestResult {
        let now = Timestamp::UNIX_EPOCH;
        let (mut policy, item) = store(now)?;
        let revision = policy.revision;
        let foreign = harw_protocol::uia::personal_interaction_item_id(ContentDigest::of(b"x"))?;
        for unknown in [
            AssistantContactTarget::Message { item: foreign },
            AssistantContactTarget::Topic {
                id: policy.sharing[1].topic(policy.events[1].authorization.topic.key()?),
            },
        ] {
            let action = reduce(&policy, mute(unknown));
            assert!(ask(&mut policy, 0, &action, now)? == AssistantContactResult::Protected);
        }
        assert_eq!(policy.revision, revision);

        // The published message has no waiting contact to withdraw.
        let action = reduce(&policy, mute(AssistantContactTarget::Message { item }));
        let applied = |revision, withdrawn| AssistantContactResult::Applied {
            revision,
            withdrawn: Some(withdrawn),
        };
        assert!(ask(&mut policy, 0, &action, now)? == applied(revision + 1, 0));
        let id = policy.sharing[0].topic(policy.events[1].authorization.topic.key()?);
        let action = reduce(&policy, mute(AssistantContactTarget::Topic { id }));
        assert!(ask(&mut policy, 0, &action, now)? == applied(revision + 2, 1));
        assert!(ask(&mut policy, 0, &action, now)? == AssistantContactResult::Conflict);
        assert_eq!(policy.muted.len(), 2);
        // Both stay listed, although no contact on them is left.
        let view = listed(&mut policy, 0, now)?;
        assert_eq!(view.topics.len(), 2);
        assert!(
            view.topics
                .iter()
                .all(|topic| topic.muted && !topic.can_unmute && topic.label.is_none())
        );
        Ok(())
    }

    #[test]
    fn less_often_doubles_the_interval_and_never_repeats_itself() -> TestResult {
        let now = Timestamp::UNIX_EPOCH;
        let (mut policy, _) = store(now)?;
        let action = reduce(&policy, AssistantContactChange::LessOften);
        assert!(matches!(
            ask(&mut policy, 0, &action, now)?,
            AssistantContactResult::Applied { .. }
        ));
        assert!(ask(&mut policy, 0, &action, now)? == AssistantContactResult::Conflict);
        assert_eq!(listed(&mut policy, 0, now)?.interval_hours, 48);
        policy.change(Update::Interval(720))?;
        let action = reduce(&policy, AssistantContactChange::LessOften);
        assert!(ask(&mut policy, 0, &action, now)? == AssistantContactResult::Unchanged);
        Ok(())
    }

    #[test]
    fn an_unmute_needs_the_wider_release_a_review_and_a_standing_approval() -> TestResult {
        let now = Timestamp::UNIX_EPOCH;
        let (mut policy, _) = store(now)?;
        let topic = policy.events[1].authorization.topic.clone();
        policy.change(Update::Mute(topic.clone()))?;
        let key = topic.key()?;
        let unmute = |slot: usize, policy: &Outbox| AssistantContactChange::Unmute {
            topic: policy.sharing[slot].topic(key),
        };
        let preview = |change, expected| AssistantContactAction::Preview { expected, change };
        let expected = policy.revision;
        let refused = preview(unmute(0, &policy), expected);
        assert!(ask(&mut policy, 0, &refused, now)? == AssistantContactResult::Protected);
        // The handle of another device names nothing here.
        let foreign = preview(unmute(0, &policy), expected);
        assert!(ask(&mut policy, 1, &foreign, now)? == AssistantContactResult::Protected);
        let change = unmute(1, &policy);
        let direct = reduce(&policy, change.clone());
        assert!(ask(&mut policy, 1, &direct, now)? == AssistantContactResult::Protected);
        let end = policy.events[1].timing.expires_at;
        let action = preview(change.clone(), expected);
        assert!(ask(&mut policy, 1, &action, end)? == AssistantContactResult::Protected);
        assert!(
            listed(&mut policy, 1, now)?
                .topics
                .iter()
                .any(|row| row.can_unmute)
        );
        assert!(
            !listed(&mut policy, 1, end)?
                .topics
                .iter()
                .any(|row| row.can_unmute)
        );

        let AssistantContactResult::Review {
            review,
            review_until,
            raises: true,
        } = ask(&mut policy, 1, &action, now)?
        else {
            return Err("missing contact review".into());
        };
        let apply = AssistantContactAction::Apply {
            expected,
            change,
            review,
            review_until,
        };
        assert!(matches!(
            ask(&mut policy, 1, &apply, now)?,
            AssistantContactResult::Applied {
                withdrawn: Some(0),
                ..
            }
        ));
        assert!(policy.muted.is_empty());
        assert!(!policy.events[1].state.cancellable());
        Ok(())
    }

    #[test]
    fn the_policy_alone_gives_a_reason_without_a_topic() -> TestResult {
        let now = Timestamp::UNIX_EPOCH;
        let (mut policy, item) = store(now)?;
        policy.sharing[0].writable = false;
        let why = AssistantContactAction::Why {
            message: item.clone(),
        };
        let AssistantContactResult::Reason { reason } = ask(&mut policy, 0, &why, now)? else {
            return Err("missing reason".into());
        };
        assert!(reason.message == item && reason.sent_at == now && reason.policy_revision == 1);
        assert!(reason.source == AssistantContactSource::Unavailable && reason.topic.is_none());
        assert!(
            reason.rule == AssistantContactRule::SingleApproval
                && reason.contact == AssistantContactKind::TopicQuestion
        );
        policy.events[0].rule = Some(Rule::ResearchInitiative);
        let AssistantContactResult::Reason { reason } = ask(&mut policy, 0, &why, now)? else {
            return Err("missing reason".into());
        };
        assert!(
            reason.rule == AssistantContactRule::ResearchInitiative
                && reason.contact == AssistantContactKind::ResearchFinding
        );
        let before = now.checked_sub(SignedDuration::from_secs(1))?;
        assert!(ask(&mut policy, 0, &why, before)? == AssistantContactResult::Protected);
        let unknown = AssistantContactAction::Why {
            message: harw_protocol::uia::personal_interaction_item_id(ContentDigest::of(b"x"))?,
        };
        assert!(ask(&mut policy, 0, &unknown, now)? == AssistantContactResult::Protected);
        Ok(())
    }

    #[test]
    fn a_standing_topic_can_be_muted_without_any_contact() -> TestResult {
        let now = Timestamp::UNIX_EPOCH;
        let mut policy = Outbox::default();
        let authorization = approved("garden", now)?;
        policy.allow(AllowedTopic {
            topic: authorization.topic,
            device: authorization.device,
            owner: authorization.owner,
        })?;
        policy.advance()?;
        policy.sharing = vec![share("desktop", 8, 1, ContactAccess::Raise)?];
        let id = listed(&mut policy, 0, now)?.topics.remove(0).id;
        let action = reduce(&policy, mute(AssistantContactTarget::Topic { id }));
        assert!(matches!(
            ask(&mut policy, 0, &action, now)?,
            AssistantContactResult::Applied { .. }
        ));
        let view = listed(&mut policy, 0, now)?;
        assert!(view.topics.len() == 1 && view.topics[0].can_unmute);
        Ok(())
    }
}
