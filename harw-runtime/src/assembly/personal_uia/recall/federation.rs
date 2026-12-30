//! Federated input is supplied by a trusted resolver, never deserialized
//! from a client. No temporary FactStore is needed for encrypted sources.

use harw_memory::routing::federation::{AuthorizedEvidence, hosted_projection};

use super::*;

pub enum PersonalRecallSelection {
    Legacy(PersonalRecallInput),
    Spaces(Arc<dyn PersonalSpaceAuthority>),
}

impl From<PersonalRecallInput> for PersonalRecallSelection {
    fn from(value: PersonalRecallInput) -> Self {
        Self::Legacy(value)
    }
}

/// A single authority holds all selected source revisions through reply
/// commit. Stacking unrelated grant locks can re-enter sender admission.
pub struct PersonalSpaceDisclosure {
    pub evidence: Vec<AuthorizedEvidence>,
    /// Part of the allowed sources could not be searched or shown.
    pub partial: bool,
    pub provider_check: PersonalRecallSendCheck,
    pub commit_gate: PersonalRecallCommitGate,
    pub expires_at: jiff::Timestamp,
}

/// Resolve under the authenticated caller, exact conversation and destination.
/// Every source must pass its own read and processor grants. The returned
/// callbacks must recheck the same profile, source versions, bytes and grants.
pub trait PersonalSpaceAuthority: Send + Sync {
    fn resolve(
        &self,
        turn: &PersonalTurnCheck<'_>,
        processor_route: &str,
    ) -> Option<PersonalSpaceDisclosure>;
}

impl BoundPersonalRecall {
    pub(in super::super) fn prepare_selected(
        self,
        selection: PersonalRecallSelection,
    ) -> RuntimeResult<PreparedPersonalRecall> {
        let authority = match selection {
            PersonalRecallSelection::Legacy(input) => return self.prepare(input),
            PersonalRecallSelection::Spaces(authority) => authority,
        };
        let turn = PersonalTurnCheck {
            binding: &self.binding,
            expected_head: self.expected_head,
            message_id: &self.message_id,
            message_digest: self.message_digest,
            provider: &self.provider,
            model: &self.model,
            purpose: self.purpose,
        };
        if !valid_recall_turn(&turn, &self.processor_route) {
            return Err(denied());
        }
        let disclosure = authority
            .resolve(&turn, &self.processor_route)
            .ok_or_else(denied)?;
        let now = jiff::Timestamp::now();
        if now >= disclosure.expires_at || disclosure.evidence.iter().any(|hit| hit.updated > now) {
            return Err(denied());
        }
        let namespace = PersonalFactNamespace::from_instance(&self.binding.instance.key).space;
        let body = hosted_projection(
            &namespace,
            self.binding.instance.coordinator.node.as_str(),
            &disclosure.evidence,
            MAX_FACT_BYTES,
            disclosure.partial,
        )
        .ok_or_else(denied)?;
        let expires_at = disclosure.expires_at;
        let check = disclosure.provider_check;
        if jiff::Timestamp::now() >= expires_at || !check() || jiff::Timestamp::now() >= expires_at {
            return Err(denied());
        }
        let fragment = Fragment {
            label: FragmentLabel::try_new(PERSONAL_RECALL_SECTION).map_err(|_| denied())?,
            section: SectionName::try_new(PERSONAL_RECALL_SECTION).map_err(|_| denied())?,
            trust: TrustClass::Data,
            stability: Stability::Fresh,
            origin: FragmentOrigin {
                provider: "runtime.personal-recall".into(),
                namespace,
                produced_at: jiff::Timestamp::now(),
            },
            cost: CostEstimate((body.len() as u32).div_ceil(4)),
            digest: ContentDigest::of(body.as_bytes()),
            body,
        };
        Ok(PreparedPersonalRecall {
            binding: self.binding,
            expected_head: self.expected_head,
            message_id: self.message_id,
            message_digest: self.message_digest,
            provider: self.provider,
            model: self.model,
            purpose: self.purpose,
            remote_route: Some(self.processor_route),
            fragment,
            provider_check: check,
            commit_gate: disclosure.commit_gate,
            commit_expires_at: expires_at,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use harw_memory::routing::federation::RecordSelector;
    use harw_protocol::uia::{
        AssistantInstanceId, AssistantInstanceRef, AssistantScope, CoordinatorRef, DefinitionRef,
    };
    use harw_types::{NodeId, SessionId, TenantId};
    use std::{
        error::Error,
        sync::atomic::{AtomicBool, Ordering},
    };

    struct Authority(Arc<AtomicBool>, jiff::Timestamp);
    impl PersonalSpaceAuthority for Authority {
        fn resolve(
            &self,
            turn: &PersonalTurnCheck<'_>,
            route: &str,
        ) -> Option<PersonalSpaceDisclosure> {
            if route != "approved" {
                return None;
            }
            let namespace = PersonalFactNamespace::from_instance(&turn.binding.instance.key);
            let evidence = ["one", "two"]
                .into_iter()
                .map(|space| AuthorizedEvidence {
                    scope: MemoryStorageScope::PersonalCloud,
                    namespace: namespace.space.clone(),
                    storage_node: turn.binding.instance.coordinator.node.as_str().to_owned(),
                    selector: RecordSelector {
                        space: space.to_owned(),
                        fact: "label".to_owned(),
                    },
                    revision: NonZeroU64::MIN,
                    updated: self.1,
                    digest: ContentDigest::of(space.as_bytes()),
                    body: space.to_owned(),
                })
                .collect();
            let send = Arc::clone(&self.0);
            let commit = Arc::clone(&self.0);
            Some(PersonalSpaceDisclosure {
                evidence,
                partial: false,
                provider_check: Arc::new(move || send.load(Ordering::Acquire)),
                commit_gate: Arc::new(move |append| {
                    if !commit.load(Ordering::Acquire) {
                        return Err(recall_commit_denied());
                    }
                    append()
                }),
                expires_at: jiff::Timestamp::MAX,
            })
        }
    }

    #[test]
    fn exact_federated_turn_revalidates_both_dispatch_and_commit() -> Result<(), Box<dyn Error>> {
        let node = NodeId::try_from_str("memory-node")?;
        let binding = PersonalUiaBinding {
            instance: AssistantInstanceRef {
                key: AssistantInstanceKey {
                    scope: AssistantScope {
                        issuer: node.clone(),
                        issuer_key_fingerprint: [1; 32],
                        tenant: TenantId::from_str("tenant"),
                        user_id: "owner".into(),
                    },
                    instance_id: AssistantInstanceId::parse("one")?,
                },
                coordinator: CoordinatorRef {
                    node,
                    key_fingerprint: [1; 32],
                    epoch: NonZeroU64::MIN,
                },
            },
            canonical_session: SessionId::new(),
            definition: DefinitionRef {
                id: "agent".into(),
                revision: NonZeroU64::MIN,
                digest: ContentDigest::of(b"definition"),
            },
            config_revision: NonZeroU64::MIN,
        };
        let provider = ProviderId::from("provider");
        let model = ModelId::from("model");
        let id = ItemId::new();
        let turn = PersonalTurnCheck {
            binding: &binding,
            expected_head: Cursor::start(1),
            message_id: &id,
            message_digest: ContentDigest::of(b"request"),
            provider: &provider,
            model: &model,
            purpose: PersonalTurnPurpose::Converse,
        };
        let live = Arc::new(AtomicBool::new(true));
        let prepare_at = |purpose, updated| {
            BoundPersonalRecall {
                binding: binding.clone(),
                expected_head: turn.expected_head,
                message_id: id.clone(),
                message_digest: turn.message_digest,
                provider: provider.clone(),
                model: model.clone(),
                purpose,
                processor_route: "approved".into(),
            }
            .prepare_selected(PersonalRecallSelection::Spaces(Arc::new(Authority(
                Arc::clone(&live), updated,
            ))))
        };
        let prepare = |purpose| prepare_at(purpose, jiff::Timestamp::UNIX_EPOCH);
        assert!(prepare_at(turn.purpose, jiff::Timestamp::MAX).is_err());
        let mut rotated = binding.clone();
        rotated.instance.coordinator.epoch = NonZeroU64::new(2).ok_or("epoch")?;
        let other = PersonalTurnCheck { binding: &rotated, ..turn };
        assert!(prepare(turn.purpose)?.for_turn(&other, "approved").is_err());
        assert!(prepare(PersonalTurnPurpose::Plan).is_err());
        assert!(prepare(turn.purpose)?.for_turn(&turn, "different").is_err());
        let (fragment, send, (commit, _)) = prepare(turn.purpose)?.for_turn(&turn, "approved")?;
        assert_eq!(fragment.trust, TrustClass::Data);
        assert!(fragment.body.contains("one") && fragment.body.contains("two"));
        assert!(send());
        live.store(false, Ordering::Release);
        assert!(!send());
        let mut published = false;
        assert!(
            commit(&mut || {
                published = true;
                Ok(())
            })
            .is_err()
        );
        assert!(!published);
        assert!(prepare(turn.purpose).is_err());
        Ok(())
    }
}
