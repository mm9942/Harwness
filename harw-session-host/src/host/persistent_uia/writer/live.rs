//! Late binding of an explicitly queued message to the head its turn starts on.

use harw_protocol::uia::AssistantCapability;
use harw_session_store::SessionStoreError;

use super::super::{HostConnection, unavailable};
use super::{
    AssistantSubmitHorizon, WriterMount,
    history::{self, HistoryHorizon, MAX_TRANSCRIPT_BYTES},
};
use crate::HostError;

impl HostConnection {
    /// Move the proof of an explicitly queued message to the head its turn
    /// starts on. The original history stays a verified prefix, and the
    /// original grant revision, binding and restriction stay in force. Never
    /// call this for a message that was sent for the current head.
    ///
    /// # Errors
    /// Refuses a changed grant, configuration or transcript prefix.
    pub async fn advance_persistent_uia_submit_horizon(
        &self,
        horizon: &AssistantSubmitHorizon,
    ) -> Result<AssistantSubmitHorizon, HostError> {
        if horizon.history_only {
            return Err(HostError::Revoked);
        }
        self.revalidate_persistent_uia(&horizon.admission).await?;
        let mount = self
            .persistent_uia_authority(AssistantCapability::ReadConversation)?
            .writer_for(horizon.instance())
            .cloned()
            .ok_or_else(unavailable)?;
        let proof = horizon.clone();
        let permit = history::reader_permit()?;
        let current = tokio::task::spawn_blocking(move || {
            let _permit = permit;
            proof.current_head(&mount)
        })
        .await
        .map_err(|_| HostError::Storage("personal UIA horizon lookup stopped".into()))??;
        self.revalidate_persistent_uia(&horizon.admission).await?;
        Ok(AssistantSubmitHorizon {
            horizon: current,
            ..horizon.clone()
        })
    }
}

impl AssistantSubmitHorizon {
    fn current_head(&self, mount: &WriterMount) -> Result<HistoryHorizon, HostError> {
        if self.restriction.as_ref().is_some_and(|check| !check()) {
            return Err(HostError::Revoked);
        }
        mount.confirm_directory()?;
        let binding = mount.catalog.read_for_coordinator(self.instance())?;
        if binding.as_ref() != Some(&self.binding) {
            return Err(HostError::Revoked);
        }
        let session = &self.binding.canonical_session;
        let snapshot = match mount
            .transcripts
            .snapshot_reader(session, MAX_TRANSCRIPT_BYTES)
        {
            Ok(snapshot) => Some(snapshot),
            Err(SessionStoreError::NotFound { .. }) => None,
            Err(error) => return Err(error.into()),
        };
        let current =
            history::scan_horizon(session, snapshot.into_iter().flatten(), None, |_| Ok(()))?;
        // The proof has to be a prefix of exactly this head.
        let mut snapshot = mount.horizon(session, current.head, MAX_TRANSCRIPT_BYTES)?;
        history::verify_horizon(session, &mut snapshot, self.horizon)?;
        Ok(current)
    }
}

#[cfg(test)]
mod tests {
    use std::{
        fs::DirBuilder,
        num::{NonZeroU16, NonZeroU64},
        os::unix::fs::DirBuilderExt as _,
        path::Path,
        sync::{
            Arc,
            atomic::{AtomicBool, AtomicU64, Ordering},
        },
    };

    use harw_protocol::{
        SessionPort as _,
        session_wire::HelloParams,
        uia::{
            AssistantInstanceId, AssistantInstanceKey, AssistantInstanceRef, AssistantScope,
            CoordinatorRef, DefinitionRef,
        },
    };
    use harw_session_store::{RecordKind, TranscriptRecord, TranscriptStore};
    use harw_types::{
        AuthStrength, ContentDigest, DeviceId, IngressSurface, ModelId, NodeId, PermissionTier,
        Principal, PrincipalKind, ProviderId, SessionId, TenantId, ThreadRef, TrustZone,
    };
    use jiff::Timestamp;
    use serde_json::json;

    use super::*;
    use crate::{
        AssistantDeviceGrant, AssistantGrantAuthority, AssistantHistoryRequest, AssistantTrust,
        ClientIdentity, HostConfig, SessionHost,
        approvals::MemoryApprovals,
        driver::{
            CancelSignal, DriverFuture, EventSink, Setting, TurnDriver, TurnInput, TurnOutcome,
        },
        identity::test_identity::scoped,
        membership::{UserMembershipResolver, VerifiedUserMembership},
        replay::MemoryTranscripts,
        uia_catalog::{PersonalUiaCatalog, PersonalUiaModelRoute, PersonalUiaRecord},
    };

    type TestResult<T = ()> = Result<T, Box<dyn std::error::Error + Send + Sync>>;

    /// Runs no turn. Only the history of the conversation is used here.
    struct NoTurns;

    fn no_turns<T: Send + 'static>() -> DriverFuture<'static, T> {
        Box::pin(async { Err(HostError::NotImplemented("test turn")) })
    }

    impl TurnDriver for NoTurns {
        fn create_session(&self, _: &SessionId, _: Option<&str>) -> DriverFuture<'_, ()> {
            no_turns()
        }

        fn run_turn(
            &self,
            _: TurnInput,
            _: CancelSignal,
            _: Arc<dyn EventSink>,
        ) -> DriverFuture<'_, TurnOutcome> {
            no_turns()
        }

        fn resume_after_approval(
            &self,
            _: &SessionId,
            _: CancelSignal,
            _: Arc<dyn EventSink>,
        ) -> DriverFuture<'_, TurnOutcome> {
            no_turns()
        }

        fn apply_setting(&self, _: &SessionId, _: Setting) -> DriverFuture<'_, ()> {
            no_turns()
        }

        fn model_name(&self, _: &SessionId) -> Option<String> {
            None
        }
    }

    /// One member with a read grant whose revision the test can change.
    struct Authority {
        instance: AssistantInstanceRef,
        member: VerifiedUserMembership,
        revision: AtomicU64,
    }

    impl UserMembershipResolver for Authority {
        fn resolve_current(
            &self,
            identity: &ClientIdentity,
        ) -> Result<Option<VerifiedUserMembership>, HostError> {
            Ok(self.member.matches(identity).then(|| self.member.clone()))
        }
    }

    impl AssistantGrantAuthority for Authority {
        fn current_grant(
            &self,
            _: &AssistantInstanceRef,
            _: &VerifiedUserMembership,
        ) -> Result<Option<AssistantDeviceGrant>, HostError> {
            Ok(Some(AssistantDeviceGrant {
                instance: self.instance.clone(),
                member: self.member.clone(),
                revision: NonZeroU64::new(self.revision.load(Ordering::Acquire))
                    .ok_or(HostError::Revoked)?,
                expires_at: Timestamp::MAX,
                capabilities: vec![AssistantCapability::ReadConversation],
                settings_scope: None,
                lifecycle_scope: None,
            }))
        }
    }

    struct Fixture {
        _root: tempfile::TempDir,
        client: HostConnection,
        authority: Arc<Authority>,
        catalog: Arc<PersonalUiaCatalog>,
        transcripts: Arc<TranscriptStore>,
        record: PersonalUiaRecord,
    }

    impl Fixture {
        async fn open() -> TestResult<Self> {
            let root = tempfile::tempdir()?;
            let path = |name: &str| root.path().join(name);
            for name in ["state", "catalog", "transcript"] {
                DirBuilder::new().mode(0o700).create(path(name))?;
            }
            let host = SessionHost::open(
                HostConfig::new(path("state")),
                Arc::new(NoTurns),
                Arc::new(MemoryTranscripts::new()),
                Arc::new(MemoryApprovals::new()),
            )?;
            let record = record()?;
            let scope = &record.instance.scope;
            let authority = Arc::new(Authority {
                instance: AssistantInstanceRef {
                    key: record.instance.clone(),
                    coordinator: CoordinatorRef {
                        node: record.coordinator_node.clone(),
                        key_fingerprint: record.coordinator_key,
                        epoch: NonZeroU64::new(host.epoch()).ok_or("missing host epoch")?,
                    },
                },
                member: VerifiedUserMembership {
                    user_id: scope.user_id.clone(),
                    tenant: scope.tenant.clone(),
                    device: DeviceId::try_from_str("phone")?,
                    node: NodeId::try_from_str("phone-node")?,
                    key_fingerprint: [17; 32],
                    issued_revision: 3,
                },
                revision: AtomicU64::new(1),
            });
            host.install_user_memberships(authority.clone())?;
            host.install_persistent_uia_admission(
                AssistantTrust {
                    issuer: scope.issuer.clone(),
                    issuer_key_fingerprint: scope.issuer_key_fingerprint,
                    coordinator: record.coordinator_node.clone(),
                    coordinator_key_fingerprint: record.coordinator_key,
                },
                authority.clone(),
            )?;
            let catalog = Arc::new(PersonalUiaCatalog::open(&path("catalog"))?);
            catalog.compare_and_set(None, &record)?;
            let transcripts = Arc::new(TranscriptStore::new(&path("transcript")));
            host.install_persistent_uia_writers(
                Arc::clone(&catalog),
                vec![(authority.instance.clone(), Arc::clone(&transcripts))],
            )?;
            let client = connect(&host, &authority.member).await?;
            Ok(Self {
                _root: root,
                client,
                authority,
                catalog,
                transcripts,
                record,
            })
        }

        /// Append the two visible rows of one committed turn.
        fn commit(&self, sequence: u64, question: &str) -> TestResult {
            let session = &self.record.canonical_session;
            let rows = [
                json!({
                    "type": "user_message", "id": format!("user-{sequence}"),
                    "content": [{"type": "text", "text": question}], "file_context": ""
                }),
                json!({
                    "type": "assistant_message", "id": format!("assistant-{sequence}"),
                    "content": [{"type": "text", "text": "reply"}], "phase": "final_answer"
                }),
            ];
            for (sequence, payload) in (sequence..).zip(rows) {
                self.transcripts.append(&TranscriptRecord {
                    session_id: session.clone(),
                    thread: ThreadRef::try_from_str(session.as_str())?,
                    sequence,
                    recorded_at: Timestamp::UNIX_EPOCH,
                    kind: RecordKind::Item,
                    payload,
                })?;
            }
            Ok(())
        }

        async fn proof(&self) -> TestResult<AssistantSubmitHorizon> {
            let page = self
                .client
                .read_persistent_uia_history(AssistantHistoryRequest {
                    instance_id: self.record.instance.instance_id.clone(),
                    config_revision: self.record.config_revision,
                    before: None,
                    limit: NonZeroU16::MIN,
                })
                .await?;
            Ok(page.submit_horizon())
        }

        async fn advance(
            &self,
            horizon: &AssistantSubmitHorizon,
        ) -> Result<AssistantSubmitHorizon, HostError> {
            self.client
                .advance_persistent_uia_submit_horizon(horizon)
                .await
        }

        async fn refuses(&self, horizon: &AssistantSubmitHorizon) -> bool {
            matches!(self.advance(horizon).await, Err(HostError::Revoked))
        }
    }

    fn record() -> TestResult<PersonalUiaRecord> {
        Ok(PersonalUiaRecord {
            created_at: None,
            lifecycle: Default::default(),
            profile_policy: None,
            instance: AssistantInstanceKey {
                scope: AssistantScope {
                    issuer: NodeId::try_from_str("issuer")?,
                    issuer_key_fingerprint: [23; 32],
                    tenant: TenantId::try_from_str("tenant")?,
                    user_id: "owner".into(),
                },
                instance_id: AssistantInstanceId::parse("uia-queue")?,
            },
            coordinator_node: NodeId::try_from_str("coordinator")?,
            coordinator_key: [29; 32],
            canonical_session: SessionId::new(),
            definition: DefinitionRef {
                id: "uia-queue".into(),
                revision: NonZeroU64::MIN,
                digest: ContentDigest::of(b"uia-queue"),
            },
            config_revision: NonZeroU64::MIN,
            model_route: Some(PersonalUiaModelRoute {
                provider: ProviderId::try_from_str("approved-provider")?,
                model: ModelId::try_from_str("approved-model")?,
            }),
        })
    }

    async fn connect(
        host: &SessionHost,
        member: &VerifiedUserMembership,
    ) -> TestResult<HostConnection> {
        let mut identity = scoped(841, PermissionTier::Owner, &member.tenant);
        identity.principal = Principal::trusted_ingress(
            PrincipalKind::Human,
            format!("device:{}", member.device),
            IngressSurface::Gateway,
            PermissionTier::Owner,
        );
        identity.zone = TrustZone::Remote;
        identity.strength = AuthStrength::MutualTls;
        identity.device = Some(member.device.clone());
        identity.authenticated_node = Some(member.node.clone());
        identity.authenticated_key_fingerprint = Some(member.key_fingerprint);
        let mut client = host.connect(identity)?;
        client.bind_transport_admission(Arc::new(|| true));
        client.persistent_uia_client = Some(Arc::new(|| true));
        client
            .hello(HelloParams {
                client_label: "test".into(),
                wire_minor: 1,
                features: Vec::new(),
                requested_caps: None,
            })
            .await?;
        Ok(client)
    }

    fn rewrite(path: &Path, from: &str, to: &str) -> TestResult {
        let bytes = std::fs::read_to_string(path)?;
        assert!(bytes.contains(from));
        std::fs::write(path, bytes.replace(from, to))?;
        Ok(())
    }

    #[tokio::test]
    async fn a_queued_proof_moves_only_along_its_own_history_and_authority() -> TestResult {
        let fixture = Fixture::open().await?;
        let client = &fixture.client;
        fixture.commit(0, "first question")?;
        let live = Arc::new(AtomicBool::new(true));
        let current = Arc::clone(&live);
        let proof = fixture
            .proof()
            .await?
            .restrict(move || current.load(Ordering::Acquire));
        let head = client.resolve_persistent_uia_submit_horizon(&proof).await?;
        assert_eq!(head.durable, 2);

        // The previous message of the queue was committed in the meantime.
        fixture.commit(2, "second question")?;
        assert!(
            client
                .resolve_persistent_uia_submit_horizon(&proof)
                .await
                .is_err()
        );
        let moved = fixture.advance(&proof).await?;
        let head = client.resolve_persistent_uia_submit_horizon(&moved).await?;
        assert_eq!(head.durable, 4);
        assert!(moved.admission == proof.admission && moved.binding == proof.binding);
        assert!(!moved.history_only);

        // The restriction of the original message stays in force.
        live.store(false, Ordering::Release);
        assert!(fixture.refuses(&proof).await);
        assert!(matches!(
            client.resolve_persistent_uia_submit_horizon(&moved).await,
            Err(HostError::Revoked)
        ));
        live.store(true, Ordering::Release);

        let fragment = AssistantSubmitHorizon {
            history_only: true,
            ..proof.clone()
        };
        assert!(fixture.refuses(&fragment).await);

        // A renewed grant with the same rights is not the original one.
        fixture.authority.revision.store(2, Ordering::Release);
        assert!(fixture.refuses(&proof).await);
        fixture.authority.revision.store(1, Ordering::Release);

        let path = fixture
            .transcripts
            .transcript_path(&fixture.record.canonical_session)?;
        rewrite(&path, "first question", "other question")?;
        assert!(fixture.refuses(&proof).await);
        rewrite(&path, "other question", "first question")?;
        // Each refusal above came from its own change alone.
        fixture.advance(&proof).await?;

        let mut changed = fixture.record.clone();
        changed.config_revision = NonZeroU64::new(2).ok_or("catalog revision")?;
        fixture
            .catalog
            .compare_and_set(Some(NonZeroU64::MIN), &changed)?;
        assert!(fixture.refuses(&proof).await);
        Ok(())
    }
}
