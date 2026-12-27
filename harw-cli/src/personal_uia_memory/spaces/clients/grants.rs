//! Rights of an Owner device on its own direct records, listed, granted and
//! withdrawn from its client. Granting needs the operator's `--grant` in the
//! enrollment and the proof of one exact proposal, so no assistant, tool or
//! chat text can reach it. A right for another device stays a proposal until
//! the operator confirms it on this host.

use std::collections::BTreeMap;

use harw_node_listener::DeviceRegistry;
use harw_protocol::uia::{
    AssistantMemoryGrantAction as Rights, AssistantMemoryGrantOffer as Offer,
    AssistantMemoryGrantProposal, AssistantMemoryGrantResult as View,
    AssistantMemoryGrantRight as WireRight, AssistantMemoryGrantRow as Row,
    AssistantMemoryGrantState as Standing, AssistantMemoryHeldRight,
};
use harw_types::PermissionTier;
use jiff::SignedDuration;

use super::{
    super::{
        model::{Grant, InstanceRight, ProcessorPin},
        shared as spaces,
    },
    provider::Snapshot,
    *,
};
use crate::{
    admin::membership::Registry, personal_uia_grant::active_device,
    personal_uia_model::authorizes_follow, session_serve_remote::remote_state_dir,
};

pub(super) const MAX_PROPOSALS: usize = 8;
pub(super) const MAX_RETIRED: usize = 32;
const MAX_DEVICES: usize = 32;
const PROPOSAL_TTL: SignedDuration = SignedDuration::from_secs(7 * 24 * 60 * 60);
/// The first one is needed for the others.
const RECORD_RIGHTS: [Right; 3] = [Right::Read, Right::Inference, Right::Outreach];

/// A right that this device suggests for another one of the same owner.
#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Proposal {
    pub(super) target: Identity,
    pub(super) scope: GrantScope,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) expires_at: Option<Timestamp>,
    pub(super) valid_until: Timestamp,
}

impl Proposal {
    fn live(&self, now: Timestamp) -> bool {
        now < self.valid_until && self.expires_at.is_none_or(|end| now < end)
    }

    /// Preview of the grant in the syntax of `Action::Grant`. The operator
    /// still has to review and confirm it.
    fn command(&self, instance: &str) -> Result<String, HostError> {
        let id = digest(&("uia-memory-grant-proposal/v1", self))?.to_string();
        let right = match self.scope.right {
            Right::Read => "read",
            Right::Write => "write",
            Right::Inference => "inference",
            Right::Outreach => "outreach",
            Right::Derive | Right::DeviceInference | Right::Work => return Err(unavailable()),
        };
        let mut command = format!(
            "harw uia memory --device {} --instance {} spaces grant --right {right} --space {}",
            quoted(self.target.device().as_str()),
            quoted(instance),
            self.scope.space,
        );
        if let Some(fact) = &self.scope.fact {
            command.push_str(&format!(" --fact {fact}"));
        }
        if let Some(end) = self.expires_at {
            command.push_str(&format!(" --expires-at {end}"));
        }
        if discloses(self.scope.right) {
            command.push_str(" --allow-canonical-readership");
        }
        if self.scope.right == Right::Outreach {
            command.push_str(" --allow-background");
        }
        command.push_str(&format!(" --mutation-id proposal-{}", &id[..16]));
        Ok(command)
    }
}

/// One shell word, also for a device ID with unusual characters.
fn quoted(word: &str) -> String {
    let plain = word
        .bytes()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'-' | b'_' | b'.' | b':'));
    if plain && !word.starts_with('-') {
        word.to_owned()
    } else {
        format!("'{}'", word.replace('\'', r"'\''"))
    }
}

/// Rights on an earlier revision of a record. They only mark which approvals
/// the owner may want to repeat for the revision named here.
#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Retired {
    selector: RecordSelector,
    revision: NonZeroU64,
    rights: Vec<Right>,
}

fn stored(right: WireRight) -> Right {
    match right {
        WireRight::Read => Right::Read,
        WireRight::Inference => Right::Inference,
        WireRight::Outreach => Right::Outreach,
        WireRight::Write => Right::Write,
    }
}

/// A transfer into a derived record is no right of this channel. The use by a
/// model on the device has its own list in `releases`. Background work is
/// released only on the host.
fn shown(right: Right) -> Option<WireRight> {
    match right {
        Right::Read => Some(WireRight::Read),
        Right::Inference => Some(WireRight::Inference),
        Right::Outreach => Some(WireRight::Outreach),
        Right::Write => Some(WireRight::Write),
        Right::Derive | Right::DeviceInference | Right::Work => None,
    }
}

fn discloses(right: Right) -> bool {
    matches!(right, Right::Inference | Right::Outreach | Right::Work)
}

fn target(space: &str, fact: Option<&str>, right: WireRight) -> GrantScope {
    GrantScope {
        right: stored(right),
        space: space.to_owned(),
        fact: fact.map(str::to_owned),
        destination: None,
    }
}

/// The end of a device grant without a limit is no date.
pub(super) fn dated(end: Timestamp) -> Option<Timestamp> {
    (end != Timestamp::MAX).then_some(end)
}

/// Model route of this assistant as the catalog and configuration hold it
/// now, from the same computation as a recall.
fn processor(own: &Context<'_>) -> Result<ProcessorPin, HostError> {
    let own = &own.installed()?;
    let remote = remote_state_dir(own.home).map_err(|_| HostError::Revoked)?;
    let root = spaces::root(&remote)?;
    let recipient = spaces::recipient(
        &spaces::context(own, &root),
        &own.catalog.instance.instance_id,
        InstanceRight::Read,
    )?;
    if &recipient.record != own.catalog || !authorizes_follow(&remote, &recipient.record) {
        return Err(HostError::Revoked);
    }
    recipient.pin.ok_or_else(unavailable)
}

/// Another active Owner device of the same user, with its exact membership.
fn owner_device(own: &Context<'_>, device: &DeviceId) -> Result<Identity, HostError> {
    let own = &own.installed()?;
    let remote = remote_state_dir(own.home).map_err(|_| HostError::Revoked)?;
    let member = Registry::open(remote.clone())
        .and_then(|registry| registry.owner_provisioning_membership(device))
        .map_err(|_| unavailable())?;
    let row = active_device(&remote, &member)?;
    if &member.device != device
        || member.device == own.member.device
        || member.user_id != own.member.user_id
        || member.tenant != own.member.tenant
        || row.tier != PermissionTier::Owner
    {
        return Err(unavailable());
    }
    Ok(Identity::from_member(&member))
}

/// An unreadable registry ends the visit and never looks like no device.
fn owner_devices(own: &Context<'_>) -> Result<Vec<DeviceId>, HostError> {
    let own = &own.installed()?;
    let remote = remote_state_dir(own.home).map_err(|_| HostError::Revoked)?;
    let scan = DeviceRegistry::new(&remote)
        .scan_bounded(1024 * 1024)
        .map_err(|_| HostError::Revoked)?;
    if !scan.rejected.is_empty() {
        return Err(HostError::Revoked);
    }
    Ok(scan
        .records
        .into_iter()
        .filter(|row| {
            !row.revoked
                && row.tier == PermissionTier::Owner
                && row.tenant == own.member.tenant
                && row.device != own.member.device
        })
        .map(|row| row.device)
        .filter(|device| owner_device(own, device).is_ok())
        .take(MAX_DEVICES)
        .collect())
}

/// Everything that a proposal and its approval must have in common.
struct Terms {
    scope: GrantScope,
    /// None is the asking device.
    target: Option<Identity>,
    record: Option<(NonZeroU64, ContentDigest)>,
    shared: bool,
    pin: Option<ProcessorPin>,
    expires_at: Option<Timestamp>,
    replaces: Option<NonZeroU64>,
}

impl Terms {
    /// Contains no time. Any change of the store, enrollment, device grant,
    /// recipient or its processor gives another value.
    fn proof(
        &self,
        context: &Context<'_>,
        state: &State,
        head: Option<ContentDigest>,
        sharing: NonZeroU64,
        request: &AssistantMemoryRequest,
        offer: &Offer,
    ) -> Result<ContentDigest, HostError> {
        digest(&(
            "uia-memory-grant-proof/v1",
            (&state.namespace, state.revision, head),
            (&context.identity, sharing, context.device_grant),
            &request.instance,
            offer,
            self.record,
            &self.pin,
            &self.target,
        ))
    }

    /// The same review as on the host. The visit itself holds no send grant
    /// and no processor, so only this one step names them.
    fn grant(
        &self,
        context: &Context<'_>,
        state: &mut State,
        next: NonZeroU64,
        commit: bool,
    ) -> Result<mutations::Outcome, HostError> {
        let context = &context.installed()?;
        let (revision, expires_at) = context.device_grant.ok_or(HostError::Revoked)?;
        let send = PersonalUiaGrantState {
            node: context.member.node.clone(),
            key_fingerprint: context.member.key_fingerprint,
            membership_revision: context.member.issued_revision,
            revision,
            expires_at,
            capabilities: Vec::new(),
            revoked: false,
        };
        let granting = Context {
            home: context.home,
            instance: context.instance,
            owner: context.owner,
            identity: context.identity.clone(),
            send: Some(&send),
            device_grant: context.device_grant,
            processor: self.pin.as_ref().map(|pin| pin.route.as_str()),
            source_epoch: context.source_epoch,
            now: context.now,
        };
        state.apply(
            &granting,
            &Action::Grant {
                scope: self.scope.clone(),
                expires_at: None,
                allow_canonical_readership: discloses(self.scope.right),
                allow_background: self.scope.right == Right::Outreach,
            },
            None,
            next,
            commit,
            None,
        )
    }

    /// Checked again under the store lock, immediately before the commit.
    fn stands(&self, context: &Context<'_>) -> Result<(), HostError> {
        if let Some(pin) = &self.pin
            && &processor(context)? != pin
        {
            return Err(HostError::Revoked);
        }
        if let Some(target) = &self.target
            && &owner_device(context, target.device())? != target
        {
            return Err(HostError::Revoked);
        }
        Ok(())
    }
}

/// One row before its page is known. No record body is opened for it.
struct Candidate<'a> {
    space: &'a str,
    record: Option<(&'a str, &'a model::Record)>,
    held: Vec<(&'a Grant, Standing)>,
    renew: Vec<Right>,
}

impl Candidate<'_> {
    fn active(&self, right: Right) -> bool {
        self.held
            .iter()
            .any(|(grant, state)| grant.scope.right == right && *state == Standing::Active)
    }
}

/// What a stored right is worth now. A disclosure and a release also need the
/// read right that they were approved with.
pub(super) fn standing(
    context: &Context<'_>,
    state: &State,
    grant: &Grant,
    pin: Option<&ProcessorPin>,
) -> Standing {
    if context.now >= grant.expires_at {
        return Standing::Expired;
    }
    if !grant.has_device_grant(context) {
        return Standing::Ended;
    }
    let Some(fact) = &grant.scope.fact else {
        return Standing::Active;
    };
    let selector = RecordSelector {
        space: grant.scope.space.clone(),
        fact: fact.clone(),
    };
    let revision = state
        .spaces
        .get(&selector.space)
        .and_then(|space| space.records.get(fact))
        .filter(|record| record.value.is_some())
        .map(|record| record.revision);
    if revision.is_none() || grant.record_revision != revision {
        return Standing::Ended;
    }
    if !discloses(grant.scope.right) && grant.scope.right != Right::DeviceInference {
        return Standing::Active;
    }
    let reads = GrantScope::record(Right::Read, &selector)
        .key(&context.identity)
        .ok()
        .and_then(|key| state.grants.get(&key))
        .is_some_and(|read| {
            Some(read.revision) == grant.read_revision
                && read.record_revision == revision
                && context.now < read.expires_at
                && read.has_device_grant(context)
        });
    if !reads {
        return Standing::Ended;
    }
    // Its model runs on the device or is reached from there. The host has no
    // route for it.
    if grant.scope.right == Right::DeviceInference {
        return Standing::Active;
    }
    let approved = grant
        .disclosure
        .as_ref()
        .zip(pin)
        .zip(context.device_grant)
        .is_some_and(|((approved, pin), (revision, end))| {
            context.installed().is_ok_and(|own| {
                approved.permits(
                    own.catalog,
                    own.member,
                    revision,
                    end,
                    &pin.route,
                    context.now,
                )
            })
        });
    if approved {
        Standing::Active
    } else {
        Standing::ModelChanged
    }
}

impl Enrollment {
    /// Open proposals for the device of this context, for the operator.
    pub(super) fn proposed_to(&self, context: &Context<'_>) -> Vec<Result<Value, HostError>> {
        self.proposals
            .iter()
            .filter(|row| row.target == context.identity && row.live(context.now))
            .map(|row| {
                Ok(with_term(
                    json!({
                        "requested_by":self.identity.device().as_str(),
                        "space":row.scope.space, "fact":row.scope.fact, "right":row.scope.right,
                        "valid_until":row.valid_until,
                        "command":row.command(context.instance_label())?,
                    }),
                    row.expires_at,
                ))
            })
            .collect()
    }

    /// Rights that a new text of this record ends, only for a later reminder.
    pub(super) fn ending_rights(
        &self,
        context: &Context<'_>,
        state: &State,
        operation: &Action,
        expected: u64,
    ) -> Result<Vec<Right>, HostError> {
        let Action::Write { selector, .. } = operation else {
            return Ok(Vec::new());
        };
        if !self.grant || expected == 0 {
            return Ok(Vec::new());
        }
        let selector = selector.checked()?;
        Ok(RECORD_RIGHTS
            .into_iter()
            .filter(|right| {
                state
                    .grant(context, &GrantScope::record(*right, &selector))
                    .is_ok()
            })
            .collect())
    }

    /// Bookkeeping of the enrollment in the same commit. It never changes the
    /// revision of the enrollment and never restores a right.
    pub(super) fn note_ended(
        &mut self,
        operation: &Action,
        ending: Vec<Right>,
        revision: Option<NonZeroU64>,
    ) -> Result<(), HostError> {
        match operation {
            Action::Write {
                selector,
                expected_revision,
                ..
            } => {
                let selector = selector.checked()?;
                let earlier = self
                    .retired
                    .iter()
                    .position(|row| row.selector == selector)
                    .map(|index| self.retired.remove(index))
                    .filter(|row| row.revision.get() == *expected_revision)
                    .map(|row| row.rights)
                    .unwrap_or_default();
                let rights: Vec<_> = RECORD_RIGHTS
                    .into_iter()
                    .filter(|right| ending.contains(right) || earlier.contains(right))
                    .collect();
                if !rights.is_empty() {
                    if self.retired.len() >= MAX_RETIRED {
                        self.retired.remove(0);
                    }
                    self.retired.push(Retired {
                        selector,
                        revision: revision.ok_or_else(unavailable)?,
                        rights,
                    });
                }
            }
            Action::Forget { selector, .. } => {
                let selector = selector.checked()?;
                self.retired.retain(|row| row.selector != selector);
            }
            Action::Revoke(scope) => self.decided(scope),
            _ => {}
        }
        Ok(())
    }

    /// The record reached the end that its space sets. There is nothing left
    /// to approve again.
    pub(in super::super) fn forget_ended(&mut self, selector: &RecordSelector) {
        self.retired.retain(|row| &row.selector != selector);
    }

    /// The owner approved or withdrew this right, so no reminder is left.
    fn decided(&mut self, scope: &GrantScope) {
        for row in &mut self.retired {
            if row.selector.space == scope.space && Some(&row.selector.fact) == scope.fact.as_ref()
            {
                row.rights.retain(|right| *right != scope.right);
            }
        }
        self.retired.retain(|row| !row.rights.is_empty());
    }

    /// The caller holds the store of this enrollment and has checked it.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn review_rights(
        &self,
        context: &Context<'_>,
        until: Timestamp,
        request: &AssistantMemoryRequest,
        action: &Rights,
        mut store: store::Store<'_>,
        mut state: State,
        recheck: impl Fn() -> Result<(), HostError>,
    ) -> Result<(AssistantMemoryReply, Snapshot), HostError> {
        let permitted = match action {
            Rights::List { .. } => true,
            Rights::Propose { .. } | Rights::Approve { .. } => self.grant,
            Rights::Withdraw { .. } => self.access.revoke,
        };
        if !permitted || (action.writes() && request.sharing_revision != Some(self.revision)) {
            return Err(HostError::Revoked);
        }
        let mut deadline = self.deadline(context, until)?;
        let mut terms = None;
        let (result, commit) = match action {
            Rights::List { offset } => {
                let result = self.rights(context, &state, *offset, &mut deadline)?;
                (rights_result(result), false)
            }
            Rights::Propose { offer } => {
                let terms = self.terms(context, &state, offer)?;
                if terms.target.is_none() {
                    // `apply` changes its state even for a preview. This copy
                    // is dropped, so the reply describes the stored one.
                    let mut trial = store.read()?;
                    let next = mutations::increment(trial.revision)?;
                    let outcome = terms.grant(context, &mut trial, next, false)?;
                    deadline = deadline.min(outcome.deadline);
                }
                deadline = deadline.min(terms.expires_at.unwrap_or(deadline));
                let proof =
                    terms.proof(context, &state, store.head(), self.revision, request, offer)?;
                let result = View::Proposal {
                    offer: offer.clone(),
                    record_revision: terms.record.map(|(revision, _)| revision.get()),
                    shared: terms.shared,
                    provider: terms.pin.as_ref().map(|pin| pin.provider.clone()),
                    model: terms.pin.as_ref().map(|pin| pin.model.clone()),
                    expires_at: terms.expires_at,
                    replaces: terms.replaces.map(NonZeroU64::get),
                    proof,
                };
                (rights_result(result), false)
            }
            Rights::Approve { .. } | Rights::Withdraw { .. } => self.stage_rights(
                context,
                &mut state,
                request,
                action,
                store.head(),
                &mut terms,
                &mut deadline,
            )?,
        };
        // The snapshot below describes exactly what is committed.
        if commit {
            state.expire(context.now)?;
        }
        let reply = self.reply(context, request, deadline, false, result);
        reply.validate_for(request).map_err(|_| unavailable())?;
        let snapshot = Snapshot {
            reviewed: Vec::new(),
            scope: digest(&state)?,
            projects: Vec::new(),
            shared: None,
            expiry: self.expires_at,
        };
        if commit {
            store.commit(&state, deadline, || {
                if let Some(terms) = &terms {
                    terms.stands(context)?;
                }
                recheck()
            })?;
        } else {
            store.current()?;
            recheck()?;
        }
        if Timestamp::now() >= deadline {
            return Err(HostError::Revoked);
        }
        Ok((reply, snapshot))
    }

    fn rights(
        &self,
        context: &Context<'_>,
        state: &State,
        offset: u16,
        deadline: &mut Timestamp,
    ) -> Result<View, HostError> {
        let pin = processor(context).ok();
        let candidates = self.candidates(context, state, pin.as_ref());
        let start = usize::from(offset);
        let mut rows = Vec::with_capacity(ASSISTANT_MEMORY_PAGE);
        for candidate in candidates.iter().skip(start).take(ASSISTANT_MEMORY_PAGE) {
            rows.push(self.right_row(context, state, candidate, pin.as_ref(), deadline)?);
        }
        let next = start.saturating_add(rows.len());
        Ok(View::List {
            can_grant: self.grant,
            next_offset: (next < candidates.len())
                .then(|| u16::try_from(next).map_err(|_| unavailable()))
                .transpose()?,
            rows,
            devices: if self.grant {
                owner_devices(context)?
            } else {
                Vec::new()
            },
            proposals: self
                .proposals
                .iter()
                .filter(|row| row.live(context.now))
                .filter_map(|row| {
                    Some(AssistantMemoryGrantProposal {
                        offer: Offer {
                            space: row.scope.space.clone(),
                            fact: row.scope.fact.clone(),
                            right: shown(row.scope.right)?,
                            device: Some(row.target.device().clone()),
                            expires_at: row.expires_at,
                        },
                        valid_until: row.valid_until,
                    })
                })
                .collect(),
        })
    }

    /// Direct spaces and records of this approval. Rows that wait for a new
    /// approval come first. Without the switch only held rights are named. A
    /// record past its end is gone here too, also before its removal.
    fn candidates<'a>(
        &'a self,
        context: &Context<'_>,
        state: &'a State,
        pin: Option<&ProcessorPin>,
    ) -> Vec<Candidate<'a>> {
        let mut held: BTreeMap<(&str, Option<&str>), Vec<(&Grant, Standing)>> = BTreeMap::new();
        for grant in state.grants.values() {
            if grant.identity == context.identity && shown(grant.scope.right).is_some() {
                held.entry((grant.scope.space.as_str(), grant.scope.fact.as_deref()))
                    .or_default()
                    .push((grant, standing(context, state, grant, pin)));
            }
        }
        let due = state.due(Timestamp::now());
        let mut rows = Vec::new();
        for name in &self.spaces {
            let Some(space) = state.spaces.get(name).filter(|row| row.external.is_none()) else {
                continue;
            };
            rows.push(Candidate {
                space: name,
                record: None,
                held: held.remove(&(name.as_str(), None)).unwrap_or_default(),
                renew: Vec::new(),
            });
            for (fact, record) in &space.records {
                if record
                    .value
                    .as_ref()
                    .is_none_or(|value| !value.origins.is_empty())
                    || due
                        .iter()
                        .any(|row| &row.space == name && &row.fact == fact)
                {
                    continue;
                }
                let mut row = Candidate {
                    space: name,
                    record: Some((fact.as_str(), record)),
                    held: held
                        .remove(&(name.as_str(), Some(fact.as_str())))
                        .unwrap_or_default(),
                    renew: Vec::new(),
                };
                row.renew = self
                    .retired
                    .iter()
                    .filter(|old| {
                        &old.selector.space == name
                            && &old.selector.fact == fact
                            && old.revision == record.revision
                    })
                    .flat_map(|old| old.rights.iter().copied())
                    .filter(|right| !row.active(*right))
                    .collect();
                rows.push(row);
            }
        }
        rows.retain(|row| self.grant || !row.held.is_empty());
        rows.sort_by_key(|row| row.renew.is_empty());
        rows
    }

    fn right_row(
        &self,
        context: &Context<'_>,
        state: &State,
        row: &Candidate<'_>,
        pin: Option<&ProcessorPin>,
        deadline: &mut Timestamp,
    ) -> Result<Row, HostError> {
        let mut held = Vec::with_capacity(row.held.len());
        for (grant, standing) in &row.held {
            let active = *standing == Standing::Active;
            if active {
                *deadline = (*deadline).min(grant.expires_at);
            }
            let pin = pin.filter(|_| active && discloses(grant.scope.right));
            held.push(AssistantMemoryHeldRight {
                right: shown(grant.scope.right).ok_or_else(unavailable)?,
                revision: grant.revision.get(),
                expires_at: dated(grant.expires_at),
                state: *standing,
                provider: pin.map(|pin| pin.provider.clone()),
                model: pin.map(|pin| pin.model.clone()),
            });
        }
        if let Some((fact, record)) = row.record {
            let selector = RecordSelector {
                space: row.space.to_owned(),
                fact: fact.to_owned(),
            };
            let own = record
                .value
                .as_ref()
                .and_then(|value| state.fact_ends(&selector, value));
            *deadline = state
                .record_end(&selector)
                .into_iter()
                .chain(own)
                .fold(*deadline, Timestamp::min);
        }
        held.sort_by_key(|row| row.right);
        let selected =
            state
                .profiles
                .get(&context.identity.slot()?)
                .is_some_and(|profile| match row.record {
                    Some(_) => profile.read.iter().any(|space| space == row.space),
                    None => profile.write.as_deref() == Some(row.space),
                });
        Ok(Row {
            space: row.space.to_owned(),
            fact: row.record.map(|(fact, _)| fact.to_owned()),
            revision: row.record.map(|(_, record)| record.revision.get()),
            selected,
            held,
            available: self.available(context, state, row, pin.is_some()),
            renew: row.renew.iter().copied().filter_map(shown).collect(),
        })
    }

    fn available(
        &self,
        context: &Context<'_>,
        state: &State,
        row: &Candidate<'_>,
        confirmed: bool,
    ) -> Vec<WireRight> {
        if !self.grant || state.online(row.space).is_err() {
            return Vec::new();
        }
        let Some((fact, _)) = row.record else {
            return (!row.active(Right::Write))
                .then_some(WireRight::Write)
                .into_iter()
                .collect();
        };
        let selector = RecordSelector {
            space: row.space.to_owned(),
            fact: fact.to_owned(),
        };
        // A right until withdrawn cannot stand on a read right that ends.
        let end = context.device_grant.map(|(_, end)| end);
        let readable = confirmed
            && state
                .granted_read(context, &selector)
                .is_ok_and(|(_, _, _, until)| Some(until) >= end);
        RECORD_RIGHTS
            .into_iter()
            .filter(|right| !row.active(*right))
            .filter(|right| match right {
                Right::Read => true,
                Right::Inference => readable,
                Right::Outreach => {
                    readable
                        && state
                            .open_body(context, &selector)
                            .is_ok_and(|text| recall::eligible_for_outreach(&text))
                }
                Right::Write | Right::Derive | Right::DeviceInference | Right::Work => false,
            })
            .filter_map(shown)
            .collect()
    }

    /// Resolve an offer without any effect. Only direct records in an online
    /// space of this approval can be offered.
    fn terms(
        &self,
        context: &Context<'_>,
        state: &State,
        offer: &Offer,
    ) -> Result<Terms, HostError> {
        if !self.includes(&offer.space) {
            return Err(unavailable());
        }
        let space = state.online(&offer.space)?;
        if space.external.is_some() {
            return Err(unavailable());
        }
        let scope = target(&offer.space, offer.fact.as_deref(), offer.right);
        let record = if let Some(fact) = &offer.fact {
            let selector = RecordSelector {
                space: offer.space.clone(),
                fact: fact.clone(),
            };
            let (record, value) = state.live_record(&selector)?;
            if !value.origins.is_empty()
                || (scope.right == Right::Outreach
                    && !recall::eligible_for_outreach(&state.open_body(context, &selector)?))
            {
                return Err(unavailable());
            }
            Some((record.revision, value.digest))
        } else {
            None
        };
        let target = offer
            .device
            .as_ref()
            .map(|device| owner_device(context, device))
            .transpose()?;
        if offer.expires_at.is_some_and(|end| end <= context.now) {
            return Err(unavailable());
        }
        let expires_at = match target {
            Some(_) => offer.expires_at,
            None => dated(context.device_grant.ok_or(HostError::Revoked)?.1),
        };
        let key = scope.key(target.as_ref().unwrap_or(&context.identity))?;
        Ok(Terms {
            pin: discloses(scope.right)
                .then(|| processor(context))
                .transpose()?,
            replaces: state.grants.get(&key).map(|grant| grant.revision),
            shared: space.shared,
            scope,
            target,
            record,
            expires_at,
        })
    }

    /// One right per commit. A lost acknowledgement can only produce the
    /// receipt of the first change, which grants nothing again.
    #[allow(clippy::too_many_arguments)]
    fn stage_rights(
        &self,
        context: &Context<'_>,
        state: &mut State,
        request: &AssistantMemoryRequest,
        action: &Rights,
        previous: Option<ContentDigest>,
        confirmed: &mut Option<Terms>,
        deadline: &mut Timestamp,
    ) -> Result<(ResultView, bool), HostError> {
        let fingerprint = digest(&(
            "uia-memory-grant-request/v1",
            &state.namespace,
            &context.identity,
            request,
        ))?;
        let key = digest(&("uia-memory-grant-receipt/v1", fingerprint))?.to_string();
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
        let slot = context.identity.slot()?;
        let next = mutations::increment(state.revision)?;
        match action {
            Rights::Approve { offer, proof, .. } => {
                let terms = self.terms(context, state, offer)?;
                let expected =
                    terms.proof(context, state, previous, self.revision, request, offer)?;
                if proof != &expected {
                    return conflict(terms.replaces);
                }
                if !state.make_room(1, false) {
                    return Err(unavailable());
                }
                if let Some(target) = &terms.target {
                    let end = context
                        .now
                        .checked_add(PROPOSAL_TTL)
                        .map_err(|_| unavailable())?;
                    let own = state.clients.get_mut(&slot).ok_or(HostError::Revoked)?;
                    own.proposals.retain(|row| {
                        row.live(context.now) && (&row.target != target || row.scope != terms.scope)
                    });
                    if own.proposals.len() >= MAX_PROPOSALS {
                        return Err(unavailable());
                    }
                    own.proposals.push(Proposal {
                        target: target.clone(),
                        scope: terms.scope.clone(),
                        expires_at: terms.expires_at,
                        valid_until: terms.expires_at.map_or(end, |limit| limit.min(end)),
                    });
                    *deadline = (*deadline).min(terms.expires_at.unwrap_or(*deadline));
                } else {
                    let outcome = terms.grant(context, state, next, true)?;
                    *deadline = (*deadline).min(outcome.deadline);
                    state
                        .clients
                        .get_mut(&slot)
                        .ok_or(HostError::Revoked)?
                        .decided(&terms.scope);
                }
                *confirmed = Some(terms);
            }
            Rights::Withdraw {
                space,
                fact,
                right,
                expected,
            } => {
                // Neither an ended right nor an offline space may keep the
                // owner from taking a right back.
                if !self.includes(space) {
                    return Err(unavailable());
                }
                let scope = target(space, fact.as_deref(), *right);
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
                let operation = Action::Revoke(scope);
                state.apply(context, &operation, None, next, true, None)?;
                state
                    .clients
                    .get_mut(&slot)
                    .ok_or(HostError::Revoked)?
                    .note_ended(&operation, Vec::new(), None)?;
            }
            Rights::List { .. } | Rights::Propose { .. } => return Err(unavailable()),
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

fn rights_result(result: View) -> ResultView {
    ResultView::Rights {
        result: Box::new(result),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::personal_uia_memory::spaces::tests::{Fixture, scope};

    #[test]
    fn background_work_is_released_only_on_the_host() -> Result<(), Box<dyn std::error::Error>> {
        assert!(shown(Right::Work).is_none());
        assert!(discloses(Right::Work));
        assert!(!RECORD_RIGHTS.contains(&Right::Work));
        let f = Fixture::new(Mode::Hosted)?;
        let proposal = Proposal {
            target: f.context(true).identity,
            scope: scope(Right::Work, "a"),
            expires_at: None,
            valid_until: Timestamp::MAX,
        };
        assert!(proposal.command("uia").is_err());
        Ok(())
    }
}
