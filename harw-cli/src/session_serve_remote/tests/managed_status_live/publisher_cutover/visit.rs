//! Distinguish application-level refusal from a lost socket. Every negative
//! needs the corresponding authenticated counters from the new process.
use super::channel::Stats;
use super::*;
use tokio::time::{Instant, MissedTickBehavior, interval_at};

impl Run<'_> {
    async fn read(&self) -> Result<OwnerObservationStatus, RolloverError> {
        self.client
            .read_managed_owner_status(self.profile, self.session.clone(), deadline(), self.cancel)
            .await
    }

    async fn report(&self) -> Result<(), OwnerPlacementLookupError> {
        self.reporter
            .publish_owner_report_once(self.placement, || std::future::ready(true))
            .await
    }

    async fn visit(&self, hub: &mut Hub, withdraw: bool) -> TestResult {
        let next_report = Box::pin(visit_after_preparation(
            deadline(),
            async || self.report().await,
            async |until| hub.wait_prepared(until).await,
            async |next| Ok(next),
        ))
        .await?;
        let initial = hub.stats().await?;
        if withdraw {
            hub.withdraw_on_proof().await?;
        }
        let (done, mut completed) = tokio::sync::oneshot::channel();
        let refresh = async {
            let mut tick = interval_at(next_report, REPORT_PERIOD);
            tick.set_missed_tick_behavior(MissedTickBehavior::Skip);
            loop {
                tokio::select! {
                    biased;
                    _ = &mut completed => break,
                    _ = tick.tick() => {}
                }
                if hub.stats().await?.checks != initial.checks {
                    break;
                }
                let _ = self.report().await;
            }
            Ok::<_, Box<dyn std::error::Error + Send + Sync>>(())
        };
        let (result, renewed) = tokio::join!(
            async {
                let result = Box::pin(self.read()).await;
                let _ = done.send(());
                result
            },
            refresh
        );
        renewed?;
        let observed = hub.stats().await?;
        assert!(observed.checks > initial.checks);
        assert!(observed.current > initial.current);
        assert_eq!(observed.forbidden, initial.forbidden);
        assert_eq!(observed.attempts, initial.attempts + 1);
        assert_eq!(observed.opened, initial.opened + 1);
        if withdraw {
            hub_refused(result)?;
            assert!(
                observed.denied > initial.denied,
                "no grant recheck after proof admission"
            );
        } else {
            assert_eq!(result?, OwnerObservationStatus::Idle);
            assert_eq!(observed.denied, initial.denied);
        }
        Ok(())
    }

    async fn unpublished_placement(&self, hub: &mut Hub, before: Stats) -> TestResult {
        hub_refused(Box::pin(self.read()).await)?;
        let after = hub.stats().await?;
        assert!(
            after.checks > before.checks,
            "the Hub did not receive the authorized device"
        );
        assert_eq!(after.denied, before.denied);
        assert_eq!(
            after.attempts, before.attempts,
            "absent or expired report opened a proof"
        );
        assert_eq!(after.forbidden, before.forbidden);
        Ok(())
    }

    pub(super) async fn before_cutover(&self, hub: &mut Hub) -> TestResult {
        drop(wait_for_fixture_onion(&self.onion.phone, &self.onion.hub_locator).await?);
        Box::pin(self.visit(hub, false)).await?;
        self.assert_chat(self.original).await?;
        Box::pin(self.visit(hub, true)).await?;
        self.assert_chat(self.original).await?;

        // Replace a watched input after the actual Hub handshake, before the
        // authenticated report's POST. Equal bytes cannot revive the watch.
        let before = hub.stats().await?;
        let mut replacement = None;
        let result = self
            .reporter
            .publish_owner_report_once(self.placement, || {
                let changed = replace(&self.root.join("observer-checkpoint.json"), self.signed);
                let accepted = changed.is_ok();
                replacement = Some(changed);
                std::future::ready(accepted)
            })
            .await;
        replacement.ok_or("fixture did not reach authenticated reporter authorization")??;
        assert!(matches!(result, Err(OwnerPlacementLookupError::Denied)));
        let refused = hub.stats().await?;
        assert_eq!(refused.forbidden, before.forbidden + 1);
        assert_eq!(refused.current, before.current);
        assert_eq!(refused.attempts, before.attempts);
        self.assert_chat(self.original).await
    }

    pub(super) async fn after_cutover(&self, hub: &mut Hub, chat: &RemotePort) -> TestResult {
        drop(wait_for_fixture_onion(&self.onion.phone, &self.onion.hub_locator).await?);
        let empty = hub.stats().await?;
        assert_eq!((empty.checks, empty.current, empty.opened), (0, 0, 0));
        Box::pin(self.unpublished_placement(hub, empty)).await?;
        self.assert_chat(chat).await?;
        Box::pin(self.visit(hub, false)).await?;
        let last = hub.stats().await?;
        // No scheduling through the fixture reporter while this clock runs.
        tokio::time::sleep(Duration::from_secs(31)).await;
        Box::pin(self.unpublished_placement(hub, last)).await?;
        self.assert_chat(chat).await?;
        Box::pin(self.visit(hub, false)).await?;
        self.assert_chat(chat).await
    }
}

fn hub_refused(result: Result<OwnerObservationStatus, RolloverError>) -> TestResult {
    match result {
        Err(RolloverError::ManagedStatus(ManagedStatusStage::HubExchange)) => Ok(()),
        Ok(_) => Err("withdrawn or expired status authority accepted".into()),
        Err(error) => Err(format!("managed Status refusal was inconclusive ({error})").into()),
    }
}
