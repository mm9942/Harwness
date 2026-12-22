//! The previous Client route is already a signed Commit. Move it through
//! the normal staged probe and recipient confirmation while the Hub is down.
use super::*;

fn now() -> TestResult<u64> {
    Ok(u64::try_from(
        SystemTime::now().duration_since(UNIX_EPOCH)?.as_millis(),
    )?)
}

impl Run<'_> {
    fn next_spec(&self, generation: LocatorGeneration) -> TestResult<OnionServiceSpec> {
        let root = self.root.join("fixture-next-owner-tor");
        let mut config = OnionServerConfig::new(root.join("state"), root.join("cache"));
        config.nickname = "fixture-next-owner".into();
        config.limits.max_circuits = 32;
        config.limits.max_streams = 32;
        private_dir(&config.state_dir)?;
        private_dir(&config.cache_dir)?;
        config.expected_locator = Some(OnionServer::provision_identity(&config)?);
        Ok(OnionServiceSpec {
            id: OnionServiceId::new(CLIENT_ONION_SERVICE)?,
            plane: OnionPlane::Client,
            locator_generation: generation,
            config,
        })
    }

    fn offer(&self, candidate: RouteVersion) -> TestResult<SignedOffer> {
        let prior = &self.prior_checkpoint;
        let at = now()?;
        let row = RouteOffer {
            version: VERSION,
            scope: self.scope.clone(),
            prior: prior.owner_route.clone(),
            prior_record: prior.client_record,
            prior_lineage: prior.client_record,
            prior_high_water: prior.owner_route.generation,
            candidate,
            rotation_id: [5; 16],
            probe_nonce: [6; 32],
            not_before_ms: at,
            expires_at_ms: at + 30 * 60 * 1000,
        };
        Ok(SignedOffer {
            signature: signature(self.client_key, &row.transcript()?)?,
            offer: row,
        })
    }

    fn commit(
        &self,
        offer: &RouteOffer,
        at: u64,
        drain_until_ms: u64,
    ) -> TestResult<SignedDecision> {
        let decision = RouteDecision {
            version: VERSION,
            offer_digest: offer.commitment()?,
            rotation_id: offer.rotation_id,
            candidate_generation: offer.candidate.generation,
            decided_at_ms: at,
            decision_epoch: 2,
            kind: DecisionKind::Commit { drain_until_ms },
        };
        Ok(SignedDecision {
            signature: signature(self.client_key, &decision.transcript()?)?,
            decision,
        })
    }

    fn observer_record(&self, row: &HandoverState) -> TestResult<(Digest, Vec<u8>)> {
        let current = HubObserverCheckpoint {
            version: HUB_OBSERVER_VERSION,
            scope: self.observer.commitment()?,
            prior: Some(self.prior_checkpoint.commitment(self.observer)?),
            owner_route: row.offer.offer.candidate.clone(),
            client_record: row
                .decision
                .as_ref()
                .ok_or("unsigned Client transition")?
                .decision
                .commitment()?,
        };
        current.follows(self.prior_checkpoint, self.observer)?;
        let signed = serde_json::to_vec(&serde_json::json!({
            "checkpoint": &current,
            "signature": signature(self.observer_key, &current.transcript(self.observer)?)?,
        }))?;
        Ok((current.commitment(self.observer)?, signed))
    }

    pub(super) async fn rotate(&mut self) -> TestResult<(Digest, RolloverProbeOwner)> {
        let was = self.publication.locator_generation();
        assert_eq!(was.get(), 2);
        let generation = LocatorGeneration::new(3)?;
        let spec = self.next_spec(generation)?;
        let locator = spec
            .config
            .expected_locator
            .clone()
            .ok_or("candidate identity missing")?;
        assert_ne!(locator.host(), self.onion.hub_locator.host());
        let next = RouteVersion {
            generation: generation.get(),
            locator: locator.to_string(),
        };
        let offer = self.offer(next.clone())?;
        let offer_id = offer.offer.commitment()?;
        let (probe, route) = RolloverProbeOwner::authorize(
            self.scope,
            self.client_key.public_key().as_ref(),
            self.anchor,
            offer.clone(),
        )?;
        let gate = self.gate.clone();
        let intake = self.intake.clone();
        let task = self.inventory.start_candidate(
            &self.publication,
            was,
            spec,
            |_| {},
            move |stream| {
                let (gate, route, intake) = (gate.clone(), route.clone(), intake.clone());
                async move {
                    let _ = intake
                        .serve_managed_rollover(stream, gate, Some(route), RPC)
                        .await;
                }
            },
        )?;
        let published = self
            .candidate
            .insert(task)
            .wait_published(BUILD)
            .await
            .ok_or("candidate publisher did not start")?;
        drop(wait_for_fixture_onion(&self.onion.phone, &locator).await?);
        assert!(self.publication.is_live() && published.is_live());
        let mut prior = self.prior.clone();
        prior.progress.committed = 1;
        let mut current = HandoverState {
            offer,
            decision: None,
            progress: HandoverProgress {
                required: 1,
                staged: 0,
                committed: 0,
            },
        };
        let predecessor = self.prior_checkpoint.owner_route.clone();
        let journal = self.root.join("fixture-controller.json");
        replace(&journal, &serde_json::to_vec(&current)?)?;
        self.routes.replace_durable_routes(CommittedRoutes {
            active: predecessor.clone(),
            admit_mutations: true,
            candidate: Some(next.clone()),
            draining: None,
            handover: Some(current.clone()),
            completed: Arc::from([prior.clone()]),
        });
        let until = deadline();
        loop {
            let staged = self.client.synchronize_before(until, self.cancel).await?;
            assert_eq!(staged.active_generation, was);
            if let Some(observation) = probe.staged()
                && observation.receipt(offer_id, &published).await.is_some()
            {
                break;
            }
            if tokio::time::Instant::now() >= until {
                return Err("recipient did not stage the exact live publisher".into());
            }
            tokio::time::sleep(Duration::from_secs(1)).await;
        }
        self.assert_chat(self.original).await?;
        let at = now()?;
        let drain_until_ms = at + 120_000;
        current.progress.staged = 1;
        current.decision = Some(self.commit(&current.offer.offer, at, drain_until_ms)?);
        let history = serde_json::to_vec(&serde_json::json!({
            "version": VERSION,
            "transitions": [
                {"offer": &prior.offer, "decision": &prior.decision},
                {"offer": &current.offer, "decision": &current.decision},
            ],
        }))?;
        RecoveryBundle::from_json(&history)?;
        let (id, signed) = self.observer_record(&current)?;
        self.routes.hold_current_mutations();
        replace(&journal, &history)?;
        let mut routes = CommittedRoutes {
            active: next,
            admit_mutations: true,
            candidate: None,
            draining: Some((predecessor, drain_until_ms)),
            handover: Some(current.clone()),
            completed: Arc::from([prior.clone(), current.clone()]),
        };
        self.routes.replace_durable_routes(routes.clone());
        let result = self
            .client
            .synchronize_before(deadline(), self.cancel)
            .await?;
        assert_eq!(result.active_generation, generation);
        assert!(result.commit_confirmed);
        assert!(self.original.connection().route_retired());
        assert!(!self.original.connection().peer_revoked());
        assert!(self.original.list().await.is_err());
        assert!(self.publication.is_live());
        self.publisher
            .take()
            .ok_or("predecessor supervisor missing")?
            .stop_and_confirm()
            .await?;
        assert!(!self.publication.is_live());
        self.candidate
            .as_ref()
            .ok_or("candidate supervisor missing")?
            .promote(&published)?;
        current.progress.committed = 1;
        routes.draining = None;
        routes.handover = None;
        routes.completed = Arc::from([prior, current]);
        self.routes.replace_durable_routes(routes);

        // These are the new signed inputs, never a copy of the retained floor.
        replace(
            &self.remote.join("owner-placement-observer-checkpoint.json"),
            &signed,
        )?;
        replace(&self.root.join("signed-client-history.json"), &history)?;
        replace(&self.root.join("observer-checkpoint.json"), &signed)?;
        Ok((id, probe))
    }
}
