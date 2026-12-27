//! Remote management of the spaces that the owner's assistants share. It
//! needs its own switch in the enrollment and never touches a private store.
//! A grant names the recipient, processor and records of one exact preview.

use harw_protocol::uia::{
    AssistantInstanceId, AssistantSharedMemoryAction as Shared,
    AssistantSharedMemoryPurpose as WirePurpose, AssistantSharedMemoryResult as View,
    AssistantSharedMemoryRight as WireRight,
};

use super::{
    super::{
        model::InstancePurpose,
        shared::{self as spaces, Entry, Recipient},
    },
    provider::Snapshot,
    *,
};
use crate::session_serve_remote::remote_state_dir;

/// Everything that a preview and its grant must have in common.
struct Offer<'a> {
    access: spaces::Access,
    space: &'a str,
    instance: &'a AssistantInstanceId,
    right: WireRight,
    purpose: WirePurpose,
    expires_at: Option<Timestamp>,
}

fn access(
    space: &str,
    instance: &AssistantInstanceId,
    right: WireRight,
    purpose: WirePurpose,
) -> spaces::Access {
    spaces::Access {
        space: space.to_owned(),
        assistant: instance.clone(),
        right: right.into(),
        purpose: purpose.into(),
    }
}

fn offer(action: &Shared) -> Option<Offer<'_>> {
    match action {
        Shared::Preview {
            space,
            instance,
            right,
            purpose,
            expires_at,
        }
        | Shared::Grant {
            space,
            instance,
            right,
            purpose,
            expires_at,
            ..
        } => Some(Offer {
            access: access(space, instance, *right, *purpose),
            space,
            instance,
            right: *right,
            purpose: *purpose,
            expires_at: *expires_at,
        }),
        _ => None,
    }
}

fn selected(space: &str, fact: &str) -> Result<RecordSelector, HostError> {
    let selector = RecordSelector {
        space: space.to_owned(),
        fact: fact.to_owned(),
    };
    selector.valid().then_some(selector).ok_or_else(unavailable)
}

impl Offer<'_> {
    /// Contains no time. Any change of the store, enrollment, recipient or
    /// its processor between preview and grant gives another value.
    fn proof(
        &self,
        context: &Context<'_>,
        state: &State,
        head: Option<ContentDigest>,
        sharing: NonZeroU64,
        request: &AssistantMemoryRequest,
        recipient: &Recipient,
    ) -> Result<ContentDigest, HostError> {
        digest(&(
            "uia-shared-grant-proof/v1",
            (&state.namespace, state.revision, head),
            (&context.identity, sharing, &request.instance),
            (
                self.space,
                self.instance,
                self.right,
                self.purpose,
                self.expires_at,
            ),
            (&recipient.record, &recipient.pin),
            state.shared_records(self.space)?,
        ))
    }
}

impl Enrollment {
    /// The caller holds the store of the enrollment and has checked it. The
    /// shared store is locked second, as in a recall.
    pub(super) fn review_shared(
        &self,
        own: &Context<'_>,
        until: Timestamp,
        request: &AssistantMemoryRequest,
        action: &Shared,
        scope: ContentDigest,
        recheck: impl Fn() -> Result<(), HostError>,
    ) -> Result<(AssistantMemoryReply, Snapshot), HostError> {
        let own = &own.installed()?;
        if !self.manage_shared
            || (matches!(action, Shared::Get { .. }) && !self.access.view)
            || (action.writes() && request.sharing_revision != Some(self.revision))
        {
            return Err(HostError::Revoked);
        }
        let remote = remote_state_dir(own.home).map_err(|_| HostError::Revoked)?;
        let root = spaces::root(&remote)?;
        let context = spaces::context(own, &root);
        let namespace = Namespace::shared(own.catalog, own.member)?;
        // Only an explicit new space can create the store.
        let mut store = match action {
            Shared::Create { .. } => store::Store::open(&root, &namespace, true)?,
            _ if action.writes() => store::Store::existing(&root, &namespace, true)?,
            _ => store::Store::open(&root, &namespace, false)?,
        };
        let mut state = store.read()?;
        let mut deadline = self.deadline(own, until)?;
        let offer = offer(action);
        let recipient = offer.as_ref().and_then(|offer| {
            spaces::recipient(&context, &offer.access.assistant, offer.access.right).ok()
        });
        let (result, commit) = if action.writes() {
            self.stage_shared(
                &context,
                &mut state,
                request,
                offer.as_ref().zip(recipient.as_ref()),
                store.head(),
                &mut deadline,
            )?
        } else {
            let result = self.project_shared(
                &context,
                &state,
                request,
                offer.as_ref().zip(recipient.as_ref()),
                store.head(),
                &mut deadline,
            )?;
            (ResultView::Shared { result }, false)
        };
        let reply = self.reply(own, request, deadline, false, result);
        reply.validate_for(request).map_err(|_| unavailable())?;
        let snapshot = Snapshot {
            reviewed: Vec::new(),
            scope,
            projects: Vec::new(),
            shared: Some(digest(&state)?),
            expiry: self.expires_at,
        };
        let confirm = || {
            spaces::require_root(&remote, &root)?;
            if let (Some(offer), Some(expected)) = (&offer, &recipient)
                && commit
                && &spaces::recipient(&context, &offer.access.assistant, offer.access.right)?
                    != expected
            {
                return Err(HostError::Revoked);
            }
            recheck()
        };
        if commit {
            store.commit(&state, deadline, confirm)?;
        } else {
            store.current()?;
            confirm()?;
        }
        if Timestamp::now() >= deadline {
            return Err(HostError::Revoked);
        }
        Ok((reply, snapshot))
    }

    fn project_shared(
        &self,
        context: &Context<'_>,
        state: &State,
        request: &AssistantMemoryRequest,
        offer: Option<(&Offer<'_>, &Recipient)>,
        head: Option<ContentDigest>,
        deadline: &mut Timestamp,
    ) -> Result<View, HostError> {
        let Request::Shared { action } = &request.action else {
            return Err(unavailable());
        };
        match action {
            Shared::Spaces => state.shared_spaces(context),
            Shared::Space { space } => state.shared_space(context, space),
            Shared::Get { space, fact } => {
                let (record, text) = state.shared_text(context, &selected(space, fact)?)?;
                Ok(View::Record {
                    space: space.clone(),
                    record,
                    text: text.to_string(),
                })
            }
            Shared::Preview { .. } => {
                let (offer, recipient) = offer.ok_or_else(unavailable)?;
                if let Some(end) = offer.expires_at {
                    if end <= context.now {
                        return Err(unavailable());
                    }
                    *deadline = (*deadline).min(end);
                }
                let current = state.shared_revision(&offer.access)?;
                let pin = recipient.pin.as_ref();
                Ok(View::Preview {
                    space: offer.space.to_owned(),
                    instance: offer.instance.clone(),
                    right: offer.right,
                    purpose: offer.purpose,
                    expires_at: offer.expires_at,
                    provider: pin.map(|pin| pin.provider.clone()),
                    model: pin.map(|pin| pin.model.clone()),
                    records: state.shared_records(offer.space)?,
                    current_revision: current.map(NonZeroU64::get),
                    proof: offer.proof(context, state, head, self.revision, request, recipient)?,
                })
            }
            _ => Err(unavailable()),
        }
    }

    /// A lost acknowledgement can only produce the receipt of the first
    /// change. The receipt names no text and approves nothing again.
    fn stage_shared(
        &self,
        context: &Context<'_>,
        state: &mut State,
        request: &AssistantMemoryRequest,
        offer: Option<(&Offer<'_>, &Recipient)>,
        previous: Option<ContentDigest>,
        deadline: &mut Timestamp,
    ) -> Result<(ResultView, bool), HostError> {
        let Request::Shared { action } = &request.action else {
            return Err(unavailable());
        };
        let fingerprint = digest(&(
            "uia-shared-client-request/v1",
            &state.namespace,
            &context.identity,
            request,
        ))?;
        let key = digest(&("uia-shared-client-receipt/v1", fingerprint))?.to_string();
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
        // Outer None is current. A stale request changes nothing at all.
        let stale = match action {
            Shared::Create { space } => state
                .spaces
                .contains_key(space)
                .then_some(Some(state.revision)),
            Shared::Grant { proof, .. } => {
                let (offer, recipient) = offer.ok_or_else(unavailable)?;
                let current = state.shared_revision(&offer.access)?.map(NonZeroU64::get);
                let expected =
                    offer.proof(context, state, previous, self.revision, request, recipient)?;
                (proof != &expected).then_some(current)
            }
            Shared::Revoke {
                space,
                instance,
                right,
                purpose,
                expected,
            } => {
                let current = state
                    .shared_revision(&access(space, instance, *right, *purpose))?
                    .map(NonZeroU64::get);
                (current != Some(*expected)).then_some(current)
            }
            Shared::Save {
                space,
                fact,
                expected,
                ..
            }
            | Shared::Forget {
                space,
                fact,
                expected,
            } => {
                let current = state.record_revision(&selected(space, fact)?)?;
                (current.unwrap_or_default() != *expected).then_some(current)
            }
            _ => return Err(unavailable()),
        };
        if let Some(current_revision) = stale {
            return Ok((ResultView::Conflict { current_revision }, false));
        }
        let cleaning = matches!(action, Shared::Revoke { .. } | Shared::Forget { .. });
        if !state.make_room(1, cleaning) {
            return Err(unavailable());
        }
        let next = mutations::increment(state.revision)?;
        let revision = match action {
            Shared::Create { space } => {
                state.create_shared(space)?;
                next
            }
            Shared::Grant { .. } => {
                let (offer, recipient) = offer.ok_or_else(unavailable)?;
                state.grant_shared(context, &offer.access, offer.expires_at, recipient, next)?;
                *deadline = (*deadline).min(offer.expires_at.unwrap_or(*deadline));
                next
            }
            Shared::Revoke {
                space,
                instance,
                right,
                purpose,
                expected,
            } => {
                state.revoke_shared(&access(space, instance, *right, *purpose), *expected)?;
                next
            }
            Shared::Save {
                space,
                fact,
                expected,
                text,
            } => {
                let (revision, until) = state.write_shared(
                    context,
                    &Entry {
                        selector: &selected(space, fact)?,
                        expected: *expected,
                        text,
                        purpose: InstancePurpose::Conversation,
                        source: None,
                    },
                    true,
                )?;
                *deadline = (*deadline).min(until);
                revision
            }
            Shared::Forget {
                space,
                fact,
                expected,
            } => state.forget_shared(context, &selected(space, fact)?, *expected)?,
            _ => return Err(unavailable()),
        };
        if Timestamp::now() >= *deadline {
            return Err(unavailable());
        }
        state.settle_shared(key, fingerprint, next, revision, previous);
        Ok((
            ResultView::Changed {
                revision: revision.get(),
                replay: false,
            },
            true,
        ))
    }
}
