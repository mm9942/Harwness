//! Repeats the full admission in the same process after a watched signed
//! input changed. The old activation is gone before the next one is read,
//! and a refused renewal never falls back to it.

use std::{path::PathBuf, sync::Arc, time::Duration};

use harw_cloud_gateway::{
    owner_placement_listener::serve_owner_placement_onion,
    owner_proof_exchange::PinnedOwnerPlacementProofExchange,
};
use harw_node_transport::LocalNode;
use harw_onion::OnionClient;

use super::{
    Activation, CONFIG_MAX, HubRoute, Refusal, Startup,
    managed_observer::{self, InputBaseline},
    read_private,
};

/// Longest wait for current reads and the publisher of a closed activation.
const RENEWAL_DRAIN: Duration = Duration::from_secs(30);

pub(super) async fn serve(
    startup: &Startup,
    route: &HubRoute,
    first: Activation,
    local: LocalNode,
    tor: Arc<OnionClient>,
) -> Result<(), String> {
    let HubRoute::Onion {
        locator,
        server: onion_server,
        ..
    } = route
    else {
        return Err("Owner Hub: managed observer requires Onion mode".into());
    };
    let mut paths = vec![startup.config_path.clone()];
    for owner in &startup.config.owners {
        if let Some(observer) = &owner.managed_observer {
            paths.extend(observer.input_paths().map(PathBuf::from));
        }
    }
    // One listener for every round. A new one could miss a signal that
    // arrives between two activations.
    let mut stop = std::pin::pin!(crate::gateway::shutdown_signal());
    let mut active = first;
    loop {
        let Activation {
            server,
            ingress,
            watched,
            leases,
        } = active;
        let exchange = Arc::new(PinnedOwnerPlacementProofExchange::new_onion(
            local.clone(),
            Arc::clone(&tor),
        ));
        let changed = tokio::sync::watch::channel(false).0;
        let ended = {
            let stopping = async {
                tokio::select! {
                    biased;
                    () = stop.as_mut() => {}
                    () = managed_observer::wait_for_change(watched) => {
                        changed.send_replace(true);
                    }
                }
            };
            let serving = serve_owner_placement_onion(
                server,
                onion_server.clone(),
                locator,
                ingress,
                exchange,
                stopping,
            );
            let drained = async {
                let result = serving.await;
                let renewing = *changed.borrow();
                if renewing {
                    // The retained floors can be reopened only after the last
                    // reader of the old activation is gone.
                    for lease in leases {
                        let _ = lease.await;
                    }
                }
                result
            };
            let mut seen = changed.subscribe();
            let overdue = async {
                let unused = seen.wait_for(|changed| *changed).await.is_err();
                if unused {
                    std::future::pending::<()>().await;
                }
                tokio::time::sleep(RENEWAL_DRAIN).await;
            };
            tokio::select! {
                biased;
                result = drained => Some(result),
                () = overdue => None,
            }
        };
        let renewing = *changed.borrow();
        match ended {
            Some(result) if !renewing => {
                return result
                    .map_err(|_| "Owner Hub: pinned Onion listener unavailable".to_owned());
            }
            Some(Ok(())) => {}
            // The old publisher or a floor reader may still be alive.
            _ => {
                return Err(
                    "Owner Hub: the previous activation did not drain; restart for fresh admission"
                        .into(),
                );
            }
        }
        tracing::info!("Owner Hub closed after a watched input changed; repeating admission");
        let config_current = || {
            read_private(&startup.config_path, CONFIG_MAX).as_deref()
                == Some(startup.source.as_str())
        };
        active = tokio::select! {
            biased;
            () = stop.as_mut() => return Ok(()),
            next = reopen(&paths, config_current, async || {
                admit(startup, route, &local, &tor).await
            }) => next?,
        };
    }
}

/// The same admission as at process start, with nothing carried over.
async fn admit(
    startup: &Startup,
    route: &HubRoute,
    local: &LocalNode,
    tor: &OnionClient,
) -> Result<Activation, Refusal> {
    let prepared = startup.prepare(route)?;
    startup
        .activate(prepared, local, route, Some(tor))
        .await?
        .ok_or_else(|| "Owner Hub: observer provisioning cannot serve".into())
}

/// Stay closed until an admission succeeds. Only another input change starts
/// the next attempt. The log names the reason class, never its details.
async fn reopen<T>(
    paths: &[PathBuf],
    config_current: impl Fn() -> bool,
    mut admit: impl AsyncFnMut() -> Result<T, Refusal>,
) -> Result<T, String> {
    loop {
        // Taken before the attempt, so a change during it is not lost.
        let baseline = InputBaseline::capture(paths);
        if !config_current() {
            return Err("Owner Hub: the configuration changed; restart to admit it".into());
        }
        match admit().await {
            Ok(next) => {
                tracing::info!("Owner Hub admitted the changed inputs");
                return Ok(next);
            }
            Err(refusal) => tracing::warn!(
                reason = refusal.class,
                "Owner Hub stays closed until a watched input changes"
            ),
        }
        managed_observer::wait_for_replacement(baseline).await;
    }
}

#[cfg(test)]
mod tests {
    use std::{cell::Cell, fs, os::unix::fs::PermissionsExt, path::Path};

    use super::*;
    use crate::test_support::{TestError, TestResult, ctx};

    fn install(path: &Path) -> std::io::Result<()> {
        let next = path.with_extension("next");
        fs::write(&next, b"{}")?;
        fs::set_permissions(&next, fs::Permissions::from_mode(0o600))?;
        fs::rename(&next, path)
    }

    #[tokio::test]
    async fn a_change_during_a_refused_attempt_starts_exactly_one_more() -> TestResult {
        let temp = tempfile::tempdir().map_err(ctx("fixture directory"))?;
        let path = temp.path().join("checkpoint.json");
        install(&path).map_err(ctx("first input"))?;
        let attempts = Cell::new(0);
        let paths = [path.clone()];
        let admitted = reopen(
            &paths,
            || true,
            async || -> Result<(), Refusal> {
                attempts.set(attempts.get() + 1);
                if attempts.get() > 1 {
                    return Ok(());
                }
                install(&path).map_err(|error| error.to_string())?;
                Err(Refusal::from("refused"))
            },
        );
        tokio::time::timeout(Duration::from_secs(20), admitted)
            .await
            .map_err(ctx("renewal deadline"))?
            .map_err(ctx("renewal"))?;
        assert_eq!(attempts.get(), 2);
        Ok(())
    }

    #[tokio::test]
    async fn a_refused_admission_is_not_repeated_without_a_change() -> TestResult {
        let temp = tempfile::tempdir().map_err(ctx("fixture directory"))?;
        let path = temp.path().join("checkpoint.json");
        install(&path).map_err(ctx("input"))?;
        let attempts = Cell::new(0);
        let paths = [path];
        let closed = reopen::<()>(
            &paths,
            || true,
            async || {
                attempts.set(attempts.get() + 1);
                Err(Refusal::from("refused"))
            },
        );
        if tokio::time::timeout(Duration::from_secs(3), closed)
            .await
            .is_ok()
        {
            return Err(TestError::Unexpected("closed Hub reopened".into()));
        }
        assert_eq!(attempts.get(), 1);
        Ok(())
    }

    #[tokio::test]
    async fn a_changed_configuration_ends_the_process_without_an_attempt() -> TestResult {
        let attempts = Cell::new(0);
        let refused = reopen(
            &[],
            || false,
            async || {
                attempts.set(attempts.get() + 1);
                Ok(())
            },
        )
        .await;
        assert!(refused.is_err());
        assert_eq!(attempts.get(), 0);
        Ok(())
    }
}
