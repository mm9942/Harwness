//! Local handoff for an already approved, dedicated app visit. No transport
//! method, app-supplied decision or permission to submit or fetch history.
//! Only the mounted Workbench owner can supply the live, consumed effects.
use super::*;
use harw_protocol::Cursor;
use harw_session_host::host::{ChatEvidence, ChatObservation};
use harw_types::ContentDigest;

#[cfg(test)]
mod tests;

type Digest = [u8; 32];

/// One independently reviewed decision from the native owner checkpoint.
/// The owner must keep its revocation guard through local publication.
/// No app, transport, message text or Workbench snapshot implements this.
pub(super) trait OwnerEffect {
    /// Check the exact reviewed effect, installation and live owner revision.
    /// Nonblocking. Do not re-enter membership, host or record locks.
    fn current(&self, binding: Digest) -> bool;

    /// Atomically consume a fresh owner decision under its rollback fence.
    /// Refuse ambiguous prior writes, restoration and retired generations.
    fn consume_once(&mut self, binding: Digest) -> Result<(), HostError>;
}

/// An owner-issued reference, never a Job System execution claim. The
/// installation digest includes the reviewed OS identity and custody roles.
/// A distinct companion requires separate chat attribution and cannot use this.
pub(super) struct Target {
    pub(super) job: WorkId,
    pub(super) session: SessionId,
    pub(super) generation: u32,
    pub(super) installation: Digest,
    pub(super) installation_key: Digest,
    pub(super) revision: ContentDigest,
    pub(super) approval: Digest,
    pub(super) expires: Timestamp,
}

pub(super) struct Message {
    target: Target,
    visit: AppJobVisit,
    watch: Arc<ChatObservation>,
    binding: Digest,
    approved_text: Digest,
    head: Cursor,
    key: String,
    released: bool,
    attempted: bool,
}

/// Borrowed only for the first native registration. There is no restore
/// shortcut here. Keep the local message reference inside the SDK.
pub(super) struct FirstIssue<'a> {
    pub(super) target: &'a Target,
    pub(super) binding: Digest,
    pub(super) approved_text: Digest,
    pub(super) head: Cursor,
    pub(super) key: &'a str,
}

pub(super) struct Response {
    pub(super) target: Target,
    pub(super) binding: Digest,
    pub(super) evidence: ChatEvidence,
}

fn text_commitment(text: &str) -> Result<Digest, HostError> {
    if text.len() > 16_384 || text.trim().is_empty() {
        return Err(HostError::Revoked);
    }
    Ok(*blake3::hash(text.as_bytes()).as_bytes())
}

fn stamp(context: &'static str, data: impl serde::Serialize) -> Result<Digest, HostError> {
    let bytes = serde_json::to_vec(&data).map_err(|_| HostError::Revoked)?;
    Ok(blake3::derive_key(context, &bytes))
}

impl Target {
    fn validate(&self, member: &VerifiedUserMembership, now: Timestamp) -> Result<(), HostError> {
        if self.installation_key != member.key_fingerprint || member.issued_revision == 0
            || [self.installation, self.installation_key, self.approval].contains(&[0; 32])
            || self.expires <= now || now.duration_until(self.expires) > SignedDuration::from_secs(900)
        {
            return Err(HostError::Revoked);
        }
        Ok(())
    }

    fn scope(&self, index: &Index, member: &VerifiedUserMembership) -> Result<Digest, HostError> {
        self.validate(member, Timestamp::now())?;
        stamp("harwness.app-adapter.chat.scope.v1", (
            (&index.profile, &index.gateway, index.gateway_key, index.epoch),
            (&member.tenant, &member.user_id, &member.device, &member.node,
                member.issued_revision, self.installation_key, self.installation),
            (&self.job, &self.session, self.generation, self.revision, self.approval, self.expires),
        ))
    }
}

fn send_binding(
    scope: Digest, generation: u32, head: Cursor, key: &str, text: Digest,
) -> Result<Digest, HostError> {
    if head.live != 0 || head.generation != generation || key.trim().is_empty() || key.len() > 128
        || scope == [0; 32] || text == [0; 32]
    {
        return Err(HostError::Revoked);
    }
    stamp("harwness.app-adapter.chat.send.v1", (scope, head, key, text))
}

// Keep the independently reviewable mapping private to this module. The
// only production source of these fields is ChatObservation::confirmed.
#[derive(Clone, Copy)]
struct Mapping<'a> {
    session: &'a SessionId,
    send_binding: Digest,
    message_key: &'a str,
    turn: &'a harw_types::TurnId,
    after: Cursor,
    before: Cursor,
}

impl<'a> From<&'a ChatEvidence> for Mapping<'a> {
    fn from(e: &'a ChatEvidence) -> Self {
        Self { session: &e.session, send_binding: e.send_binding, message_key: &e.message_key,
            turn: &e.turn, after: e.after, before: e.before }
    }
}

fn response_binding(
    scope: Digest, send: &Target, binding: Digest, key: &str, head: Cursor,
    read: &Target, evidence: Mapping<'_>,
) -> Result<Digest, HostError> {
    if read.session != send.session || read.generation != send.generation
        || read.installation != send.installation || read.installation_key != send.installation_key
        || read.approval == send.approval || read.expires > send.expires
        || evidence.session != &send.session || evidence.send_binding != binding
        || evidence.message_key != key || evidence.after != head
        || head.generation != send.generation || head.live != 0
        || evidence.before.generation != head.generation || evidence.before.live != 0
        || evidence.before.durable <= head.durable
    {
        return Err(HostError::Revoked);
    }
    stamp("harwness.app-adapter.chat.read.v1",
        (scope, binding, key, evidence.turn, evidence.after, evidence.before))
}

// Only opaque commitments on disk. Missing or replaced controls cannot
// establish first issuance: that requires the independent owner transaction.
fn marker(session: &SessionId, key: &str) -> Result<String, HostError> {
    let digest = stamp("harwness.app-adapter.chat.message-id.v1", (session, key))?;
    Ok(format!("msg-{}", blake3::Hash::from(digest).to_hex()))
}

fn remember_first(
    records: &FsJobRecordStore, name: &str, binding: Digest,
) -> Result<(), HostError> {
    let store = records.records();
    let _guard = store.lock(name).map_err(|_| HostError::Revoked)?;
    if store.read_control(name, 32).map_err(|_| HostError::Revoked)?.is_some() {
        return Err(HostError::Revoked);
    }
    store.write_control(name, &binding).map_err(|_| HostError::Revoked)?;
    require_marker(records, name, binding)
}

fn require_marker(
    records: &FsJobRecordStore, name: &str, binding: Digest,
) -> Result<(), HostError> {
    let bytes = records.records().read_control(name, 32).map_err(|_| HostError::Revoked)?;
    if bytes.as_deref() != Some(binding.as_slice()) { return Err(HostError::Revoked); }
    Ok(())
}

impl Issuer {
    fn chat_current(
        &self, visit: &AppJobVisit, target: &Target, binding: Digest, owner: &dyn OwnerEffect,
    ) -> Result<(), HostError> {
        let member = visit.member();
        target.validate(member, Timestamp::now())?;
        if !visit.belongs_to(&self.1) || !visit.current() || !owner.current(binding) {
            return Err(HostError::Revoked);
        }
        self.0.live_session(member, &target.session, target.generation, target.revision)
    }

    // Observe and resolve outside these locks. Check the identical membership
    // and host epoch again when returning either native decision.
    fn chat_fence(
        &self, visit: &AppJobVisit, check: impl Fn() -> Result<(), HostError>,
    ) -> Result<(), HostError> {
        let epoch = std::num::NonZeroU64::new(self.0.epoch).ok_or(HostError::Revoked)?;
        self.1.with_live_owner_epoch(epoch, || {
            self.0.members.with_endpoint_members(std::slice::from_ref(visit.member()), &mut || {
                check().map_err(|_| PortError::Revoked)
            }).map_err(|_| HostError::Revoked)
        }).ok_or(HostError::Revoked)?
    }

    // Both review functions produce commitments only. Allocate the decision
    // ID before review. No one-shot marker, observation or read is issued here.
    pub(super) fn review_message(
        &self, visit: &AppJobVisit, target: &Target, head: Cursor, key: &str, text: &str,
    ) -> Result<Digest, HostError> {
        if !visit.belongs_to(&self.1) || !visit.current() { return Err(HostError::Revoked); }
        let scope = target.scope(&self.0, visit.member())?;
        send_binding(scope, target.generation, head, key, text_commitment(text)?)
    }

    pub(super) fn review_response(
        &self, parent: &Message, send: &dyn OwnerEffect, read: &Target,
    ) -> Result<Digest, HostError> {
        self.reply_mapping(parent, send, read).map(|(binding, _)| binding)
    }

    fn reply_mapping(
        &self, parent: &Message, send: &dyn OwnerEffect, read: &Target,
    ) -> Result<(Digest, ChatEvidence), HostError> {
        if !parent.released { return Err(HostError::Revoked); }
        let visit = &parent.visit;
        let name = marker(&parent.target.session, &parent.key)?;
        self.chat_fence(visit, || {
            require_marker(&self.0.records, &name, parent.binding)?;
            self.chat_current(visit, &parent.target, parent.binding, send)
        })?;
        let scope = read.scope(&self.0, visit.member())?;
        let proof = parent.watch.confirmed(visit).ok_or(HostError::Revoked)?;
        let binding = response_binding(scope, &parent.target, parent.binding,
            &parent.key, parent.head, read, Mapping::from(&proof))?;
        if binding == parent.binding { return Err(HostError::Revoked); }
        Ok((binding, proof))
    }

    pub(super) fn arm_message(
        &self, visit: &AppJobVisit, target: Target, head: Cursor, key: String,
        approved: &str, owner: &mut dyn OwnerEffect,
    ) -> Result<Message, HostError> {
        let approved_text = text_commitment(approved)?;
        let binding = self.review_message(visit, &target, head, &key, approved)?;
        let name = marker(&target.session, &key)?;
        self.chat_fence(visit, || self.chat_current(visit, &target, binding, owner))?;
        // A lost acknowledgement or failure below burns the right. Never
        // supply first_issue again and never repeat a submit to recover it.
        owner.consume_once(binding)?;
        remember_first(&self.0.records, &name, binding)?;
        let watch = visit.observe_chat(target.session.clone(), head, binding, key.clone(), approved)?;
        self.chat_fence(visit, || {
            require_marker(&self.0.records, &name, binding)?;
            self.chat_current(visit, &target, binding, owner)
        })?;
        Ok(Message {
            target, visit: visit.clone(), watch, binding, approved_text, head, key, released: false,
            attempted: false,
        })
    }

    pub(super) fn first_issue<'a>(
        &self, message: &'a mut Message, owner: &dyn OwnerEffect,
    ) -> Result<FirstIssue<'a>, HostError> {
        if std::mem::replace(&mut message.attempted, true) { return Err(HostError::Revoked); }
        let name = marker(&message.target.session, &message.key)?;
        self.chat_fence(&message.visit, || {
            require_marker(&self.0.records, &name, message.binding)?;
            self.chat_current(&message.visit, &message.target, message.binding, owner)
        })?;
        message.released = true;
        Ok(FirstIssue {
            target: &message.target, binding: message.binding, approved_text: message.approved_text,
            head: message.head, key: &message.key,
        })
    }

    pub(super) fn confirm_response(
        &self, parent: &Message, send: &dyn OwnerEffect, read: Target,
        owner: &mut dyn OwnerEffect,
    ) -> Result<Response, HostError> {
        let visit = &parent.visit;
        let name = marker(&parent.target.session, &parent.key)?;
        let check_parent = || {
            require_marker(&self.0.records, &name, parent.binding)?;
            self.chat_current(visit, &parent.target, parent.binding, send)
        };
        let (binding, _) = self.reply_mapping(parent, send, &read)?;
        self.chat_fence(visit, || {
            check_parent()?;
            self.chat_current(visit, &read, binding, owner)
        })?;
        owner.consume_once(binding)?;
        let (again, evidence) = self.reply_mapping(parent, send, &read)?;
        if again != binding { return Err(HostError::Revoked); }
        self.chat_fence(visit, || {
            check_parent()?;
            self.chat_current(visit, &read, binding, owner)
        })?;
        Ok(Response { target: read, binding, evidence })
    }
}
