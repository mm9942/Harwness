//! Test-only scheduling of one real controller transition. The normal
//! supervisor commits immediately on staging. Here the detached worker must
//! reach its first model request between those two journal operations.

use std::{
    fs::{DirBuilder, OpenOptions},
    io::Write as _,
    os::unix::fs::{DirBuilderExt as _, OpenOptionsExt as _},
};

use harw_onion::OnionAggregateLimits;
use harw_protocol::onion_rollover::CommittedAck;
use harw_session_remote::{
    AssistantActivityConnection, ConnectCancellation,
    rollover::{LocatorAuthority, MountedRollover, RolloverPhase},
};
use tokio::time::Instant;

use super::*;

#[path = "supervised_client.rs"]
mod supervised;
pub(crate) use supervised::SupervisedRoutes;

type TestResult<T = ()> = std::result::Result<T, Box<dyn std::error::Error>>;

pub(crate) struct SignedRoutes {
    controller: ConfiguredRollover,
    fence: Arc<ClientPublicationFence>,
    owner: RolloverAdmissionOwner,
    gate: RolloverAdmission,
    receipts: mpsc::Receiver<CommitReceiptRequest>,
    primary: Option<OnionSupervisor>,
    candidate: Option<OnionCandidatePublisher>,
    published: Option<Published>,
    retained: Option<(Digest, RolloverStageObservation)>,
    expected: Option<CommittedAck>,
}

struct Published {
    predecessor: OnionPublication,
    successor: OnionPublication,
    probe: RolloverProbeOwner,
}

fn provision_storage(root: &Path, name: &str) -> TestResult<PublicationStorage> {
    let mut config =
        OnionServerConfig::new(root.join(name).join("state"), root.join(name).join("cache"));
    config.nickname = name.into();
    for dir in [&config.state_dir, &config.cache_dir] {
        DirBuilder::new().recursive(true).mode(0o700).create(dir)?;
    }
    Ok(PublicationStorage {
        locator: OnionServer::provision_identity(&config)?.to_string(),
        state: config.state_dir,
        cache: config.cache_dir,
        nickname: config.nickname,
    })
}

impl SignedRoutes {
    /// Provision authority custody and an independent enrollment pin before
    /// either publisher starts. Called by the synchronous fixture owner.
    pub(crate) fn provision(
        root: &Path,
        remote: &Path,
        scope: RouteScope,
    ) -> TestResult<(Self, OnionLocator, LocatorAuthority)> {
        let first = provision_storage(root, "cycle-primary")?;
        let next = provision_storage(root, "cycle-successor")?;
        assert_ne!(first.locator, next.locator);
        let authority = root.join("locator-authority");
        let storage = root.join("controller");
        for dir in [&authority, &storage] {
            DirBuilder::new().mode(0o700).create(dir)?;
        }
        let key = PqdsaKeyPair::generate(&ML_DSA_87_SIGNING)?;
        let public = key.public_key().as_ref().to_vec();
        let pin = LocatorAuthority::from_trusted_key(
            scope.authority_id.clone(),
            scope.authority_version,
            public.clone(),
        )?;
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(authority.join(KEY_FILE))?;
        file.write_all(key.to_pkcs8v1()?.as_ref())?;
        file.sync_all()?;
        drop(file);
        drop(key);

        let genesis = RouteVersion {
            generation: LocatorGeneration::FIRST.get(),
            locator: first.locator.clone(),
        };
        let anchor = genesis.anchor(&scope, digest(&public))?;
        let signer = LocatorSigner::open(&authority, scope.clone(), public)?;
        let mut journal = Journal::open(
            &storage,
            signer,
            genesis,
            checkpoint(anchor, anchor, anchor, 1, None),
            true,
        )?;
        let fence = Arc::new(ClientPublicationFence::managed(remote, anchor)?);
        let view = journal.current()?;
        journal.retain_active_publication(&fence, &view)?;
        let locator = journal.genesis_locator()?;
        let (owner, gate, receipts) = RolloverAdmissionOwner::from_durable_routes(
            scope,
            locator.clone(),
            routes(&view, false, false),
        )?;
        let controller = ConfiguredRollover {
            journal,
            publications: vec![first, next],
            proposal: None,
            operator: None,
            recipients: Default::default(),
            client_limits: AcceptLimits {
                max_circuits: CLIENT_PUBLICATION_CAPACITY,
                max_streams: CLIENT_PUBLICATION_CAPACITY,
                ..AcceptLimits::default()
            },
            recovery_export: None,
            recovery_export_pending: false,
        };
        Ok((
            Self {
                controller,
                fence,
                owner,
                gate,
                receipts,
                primary: None,
                candidate: None,
                published: None,
                retained: None,
                expected: None,
            },
            locator,
            pin,
        ))
    }

    pub(crate) async fn publish(&mut self, intake: StreamIntake) -> TestResult {
        let first = self.controller.active_spec()?;
        let manager = OnionServiceManager::new(
            OnionAggregateLimits {
                circuits: 2 * CLIENT_PUBLICATION_CAPACITY,
                streams: 2 * CLIENT_PUBLICATION_CAPACITY,
            },
            [first.clone()],
        )?;
        let primary = self.primary.insert(manager.start(
            &first.id,
            |_| {},
            listener(&intake, &self.gate, None, &self.fence, Default::default()),
        )?);
        let predecessor = primary
            .wait_published(PUBLICATION_BUDGET)
            .await
            .ok_or("cycle predecessor was not published")?;
        let target = self.controller.publications[1]
            .locator
            .parse::<OnionLocator>()?;
        let turn = tokio::time::timeout(HANDSHAKE_BUDGET, manager.wait_candidate_turn()).await??;
        let revision = self.controller.journal.current()?.revision;
        let offer = self
            .controller
            .journal
            .reserve(revision, &predecessor, &target, 1_800_000)?;
        let spec = self.controller.spec(&offer.offer.candidate)?;
        let high_water = LocatorGeneration::new(offer.offer.prior_high_water)?;
        let (probe, route) = self.controller.probe(offer)?;
        let candidate = self.candidate.insert(manager.start_candidate_with_turn(
            turn,
            &predecessor,
            high_water,
            spec,
            |_| {},
            listener(
                &intake,
                &self.gate,
                Some(route),
                &self.fence,
                Default::default(),
            ),
        )?);
        let successor = candidate
            .wait_published(PUBLICATION_BUDGET)
            .await
            .ok_or("cycle successor was not published")?;
        self.owner
            .replace_durable_routes(routes(&self.controller.journal.current()?, true, false));
        assert!(self.gate.current_publication(&predecessor));
        assert!(!self.gate.current_publication(&successor));
        self.published = Some(Published {
            predecessor,
            successor,
            probe,
        });
        Ok(())
    }

    pub(crate) async fn stage(
        &mut self,
        client: &MountedRollover,
        cancel: &ConnectCancellation,
        opening: Instant,
        deadline: Instant,
    ) -> TestResult {
        let published = self.published.as_ref().ok_or("missing cycle publishers")?;
        // The first managed activity open already synchronizes and can deliver
        // the authenticated candidate proof. Bound its age by the entire open,
        // keeping half the freshness window for CLI admission and the first RPCs.
        // The journal still checks the exact timestamp at stage and commit.
        let mut initial = published
            .probe
            .staged()
            .filter(|_| opening.elapsed() < Duration::from_millis(STAGE_FRESHNESS_MS / 2));
        loop {
            let (status, proof) = match initial.take() {
                Some(proof) => (client.status().await?, Some(proof)),
                None => {
                    let status = client.synchronize_before(deadline, cancel).await?;
                    (status, published.probe.staged())
                }
            };
            assert_eq!(status.active_generation, LocatorGeneration::FIRST);
            if let Some(proof) = proof {
                assert_eq!(status.phase, RolloverPhase::Staged);
                let journal = &mut self.controller.journal;
                let revision = journal.current()?.revision;
                let revision = journal
                    .record_staged(revision, &published.successor, &proof)
                    .await?;
                let staged = journal.current()?;
                assert!(staged.staged && staged.revision == revision);
                self.owner
                    .replace_durable_routes(routes(&staged, true, false));
                // Keep this exact verified evidence even if another probe arrives.
                self.retained = Some((revision, proof));
                return Ok(());
            }
            if Instant::now() >= deadline {
                return Err("cycle candidate proof did not arrive".into());
            }
            tokio::time::sleep(Duration::from_secs(1)).await;
        }
    }

    pub(crate) async fn commit_and_open_activity(
        &mut self,
        client: &Arc<MountedRollover>,
        cancel: &ConnectCancellation,
        deadline: Instant,
    ) -> TestResult<AssistantActivityConnection> {
        let published = self
            .published
            .as_ref()
            .ok_or("missing cycle publications")?;
        let (revision, proof) = self.retained.take().ok_or("missing cycle stage proof")?;
        let journal = &mut self.controller.journal;
        let offer = journal
            .current()?
            .pending
            .ok_or("lost signed cycle offer")?;
        let decision = journal
            .commit(
                revision,
                &published.predecessor,
                &published.successor,
                &proof,
                120_000,
                || {
                    self.owner.hold_current_mutations();
                    Ok(())
                },
            )
            .await?;
        let expected =
            CommittedAck::from_transition(&offer.offer, &decision.decision, journal.anchor()?)?;
        let committed = journal.current()?;
        journal.retain_active_publication(&self.fence, &committed)?;
        self.owner
            .replace_durable_routes(routes(&committed, false, true));

        // Opening the SDK visit already synchronizes the staged decision,
        // probes the successor and confirms its receipt before acquiring the
        // channel. A separate sequential sync would force another isolated
        // Tor state poll inside the same parked-worker deadline.
        self.check_cutover()?;
        let open = client.connect_assistant_activity(deadline, cancel);
        tokio::pin!(open);
        let mut serviced = 0_usize;
        let activity = loop {
            tokio::select! {
                result = &mut open => match result {
                    Ok(activity) => break activity,
                    Err(error) => {
                        let receipt = self.controller.journal
                            .read_confirmation(expected.commitment()?)?;
                        let confirmed = receipt.as_ref() == Some(&expected);
                        return Err(format!(
                            "{error} ({serviced} receipt requests, durable ACK {confirmed})"
                        ).into());
                    }
                },
                request = self.receipts.recv() => {
                    let request = request.ok_or("cycle receipt channel closed")?;
                    self.controller.receipt(request, &self.owner, false, true).await;
                    serviced += 1;
                }
            }
        };
        let status = client.status().await?;
        assert_eq!(status.phase, RolloverPhase::Committed);
        assert_eq!(status.active_generation.get(), 2);
        assert!(status.commit_confirmed);
        self.expected = Some(expected);
        self.check_cutover()?;
        self.check_confirmation()?;
        Ok(activity)
    }

    // Re-read the same signed transition and authenticated receipt while
    // the worker is parked and again after its verified terminal result.
    pub(crate) fn check_confirmation(&self) -> TestResult {
        let expected = self.expected.as_ref().ok_or("missing cycle decision")?;
        let journal = &self.controller.journal;
        let view = journal.current()?;
        assert!(view.pending.is_none());
        assert_eq!(view.completed.len(), 1);
        assert!(view.active == expected.candidate);
        let active = view
            .active_handover()
            .ok_or("missing active cycle commit")?;
        assert_eq!(active.progress.required, 1);
        assert_eq!(active.progress.staged, 1);
        assert_eq!(active.progress.committed, 1);
        let retained = journal.read_confirmation(expected.commitment()?)?;
        assert!(retained.as_ref() == Some(expected));
        let published = self
            .published
            .as_ref()
            .ok_or("missing cycle publications")?;
        assert!(self.gate.current_publication(&published.successor));
        Ok(())
    }

    pub(crate) fn check_cutover(&self) -> TestResult {
        let published = self
            .published
            .as_ref()
            .ok_or("missing cycle publications")?;
        assert!(published.predecessor.is_live());
        assert!(!self.gate.current_publication(&published.predecessor));
        assert!(self.gate.current_publication(&published.successor));
        Ok(())
    }

    pub(crate) async fn shutdown(mut self) -> TestResult {
        let (candidate, primary) = tokio::join!(
            async {
                if let Some(candidate) = self.candidate.as_mut() {
                    candidate.stop_and_confirm().await?;
                }
                Ok::<_, harw_onion::OnionError>(())
            },
            async {
                if let Some(primary) = self.primary.as_mut() {
                    primary.stop_and_confirm().await?;
                }
                Ok::<_, harw_onion::OnionError>(())
            }
        );
        candidate?;
        primary?;
        Ok(())
    }
}
