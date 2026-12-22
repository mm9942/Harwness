//! Test harness for the installed Client supervisor. Only deployment
//! provisioning and recipient enrollment are fixture responsibilities.
//! All changes go through the running service's normal local operator.

use super::*;
use crate::onion_rollover::operator::exercise::Control;
use harw_fsutil::{AtomicWriteOptions, write_atomic};
use serde_json::{Value, json};

pub(crate) struct SupervisedRoutes {
    control: Control,
    settings: PathBuf,
    running: Option<RunningRollover>,
}

impl SupervisedRoutes {
    pub(crate) fn provision(
        root: &Path,
        scope: RouteScope,
        recipient: &NodeIdentity,
    ) -> TestResult<(Self, OnionLocator, LocatorAuthority)> {
        let first = provision_storage(root, "supervised-genesis")?;
        let custody = root.join("locator-authority");
        let storage = root.join("controller");
        let settings = root.join("settings");
        for directory in [&custody, &storage, &settings] {
            DirBuilder::new().mode(0o700).create(directory)?;
        }
        let control = Control::new(root, "client", &scope.service, 30_000)?;
        let key = PqdsaKeyPair::generate(&ML_DSA_87_SIGNING)?;
        let public = key.public_key().as_ref().to_vec();
        let authority = LocatorAuthority::from_trusted_key(
            scope.authority_id.clone(),
            scope.authority_version,
            public.clone(),
        )?;
        write_atomic(
            &custody.join(KEY_FILE),
            key.to_pkcs8v1()?.as_ref(),
            AtomicWriteOptions::private(),
        )?;
        drop(key);
        let document = json!({
            "version": VERSION,
            "scope": scope,
            "provision": true,
            "recipient_public_key_hex": data_encoding::HEXLOWER.encode(&recipient.public_key),
            "authority_public_key_hex": data_encoding::HEXLOWER.encode(&public),
            "authority_directory": custody,
            "journal_directory": storage,
            "genesis": { "locator": first.locator, "generation": 1 },
            "publications": [{
                "locator": first.locator, "state": first.state, "cache": first.cache,
                "nickname": first.nickname,
            }],
            "operator": control.plan,
        });
        let path = settings.join("supervised-client.json");
        write_atomic(
            &path,
            &serde_json::to_vec(&document)?,
            AtomicWriteOptions::private(),
        )?;
        let this = Self {
            control,
            settings: path,
            running: None,
        };
        Ok((this, first.locator.parse()?, authority))
    }

    fn open(
        &self,
        identity: &NodeIdentity,
        verifier: &dyn NodeVerifier,
    ) -> TestResult<ConfiguredRollover> {
        ConfiguredRollover::load_from(identity, verifier, &self.settings)?
            .ok_or_else(|| "missing Client supervisor".into())
    }

    pub(crate) async fn start(
        &mut self,
        identity: &NodeIdentity,
        verifier: &dyn NodeVerifier,
        remote: &Path,
        intake: StreamIntake,
    ) -> TestResult {
        let controller = self.open(identity, verifier)?;
        let spec = controller.active_spec()?;
        assert_eq!(spec.locator_generation.get(), 1);
        let manager = OnionServiceManager::new(
            OnionAggregateLimits {
                circuits: 2 * CLIENT_PUBLICATION_CAPACITY,
                streams: 2 * CLIENT_PUBLICATION_CAPACITY,
            },
            [spec.clone()],
        )?;
        let session = controller
            .launch(manager, intake, spec, remote, Default::default())
            .await?;
        self.running = Some(session);
        Ok(())
    }

    async fn phase(&self, target: &str, deadline: Instant) -> TestResult<Value> {
        tokio::time::timeout_at(deadline, async {
            loop {
                let report = self.control.status()?;
                if report["phase"] == target {
                    return Ok(report);
                }
                if report["operator_online"] != true
                    || matches!(
                        report["phase"].as_str(),
                        Some("withdrawn" | "interrupted" | "aborted")
                    )
                {
                    return Err("supervised Client left the expected transition".into());
                }
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
        })
        .await?
    }

    pub(crate) async fn offer(&self, deadline: Instant) -> TestResult {
        self.control.prepare()?;
        let offered = self.phase("offered", deadline).await?;
        assert_eq!(offered["generation"], 1);
        assert_eq!(offered["staged"], 0);
        Ok(())
    }

    pub(crate) async fn commit(&self, deadline: Instant) -> TestResult {
        let stage = self.phase("staged", deadline).await?;
        assert_eq!(stage["staged"], 1);
        assert_eq!(stage["required"], 1);
        assert_eq!(stage["confirmed"], 0);
        assert_eq!(stage["commit_requested"], false);
        assert_eq!(self.control.confirm("commit")?["commit_requested"], true);
        let drain = self.phase("draining", deadline).await?;
        assert_eq!(drain["generation"], 2);
        Ok(())
    }

    pub(crate) async fn retired(&self, deadline: Instant) -> TestResult {
        self.phase("retired", deadline).await?;
        self.control.retired()?;
        Ok(())
    }

    pub(crate) async fn stop(&mut self) {
        if let Some(session) = self.running.take() {
            session.stop_and_join().await;
        }
    }

    pub(crate) fn verify_reopen(
        self,
        identity: &NodeIdentity,
        verifier: &dyn NodeVerifier,
    ) -> TestResult {
        let report = self.control.status()?;
        assert_eq!(report["operator_online"], false);
        let mut document: Value = serde_json::from_slice(&std::fs::read(&self.settings)?)?;
        document["provision"] = false.into();
        document["retained_checkpoint"] = report["checkpoint"].clone();
        write_atomic(
            &self.settings,
            &serde_json::to_vec(&document)?,
            AtomicWriteOptions::private(),
        )?;
        let controller = self.open(identity, verifier)?;
        let view = controller.journal.current()?;
        let state = view
            .active_handover()
            .ok_or("lost signed Client decision")?;
        assert_eq!(view.active.generation, 2);
        assert_eq!(view.completed.len(), 1);
        assert!(view.pending.is_none());
        let signed = state.decision.as_ref().ok_or("missing signed commit")?;
        let ack = CommittedAck::from_transition(
            &state.offer.offer,
            &signed.decision,
            controller.journal.anchor()?,
        )?;
        assert_eq!(state.progress.committed, 1);
        assert!(
            controller
                .journal
                .read_confirmation(ack.commitment()?)?
                .as_ref()
                == Some(&ack)
        );
        let active = controller.active_spec()?;
        assert_eq!(active.locator_generation.get(), 2);
        assert!(active.config.expected_locator == Some(view.active.locator.parse()?));
        Ok(())
    }
}
