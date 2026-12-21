//! A single local enrollment can own several independently authenticated
//! DoD visits. The overview exposes only the narrow SDK assignment read.

use std::{collections::BTreeSet, path::PathBuf, sync::Arc};

use harw_session_remote::{OnionLocator, alias::validate_alias};
use harw_tui::hosted::HostedConnector as _;
use harwness_sdk::DodSnapshot;
use tokio::sync::OnceCell;

use super::{PinnedSource, Source};
use crate::attach_cmd::{NodeRoute, Target, resolve_alias};

const MAX_SOURCES: usize = 8;

pub(crate) struct AssignmentVisit {
    pinned: Arc<PinnedSource>,
    source: OnceCell<Source>,
    #[cfg(all(target_os = "linux", feature = "onion"))]
    route: OnceCell<harw_session_remote::rollover::ExternalRolloverRoute>,
}

impl AssignmentVisit {
    pub(crate) fn valid_selection(hosts: &[String]) -> bool {
        let mut unique = BTreeSet::new();
        (1..=MAX_SOURCES).contains(&hosts.len())
            && hosts
                .iter()
                .all(|host| validate_alias(host).is_ok() && unique.insert(host))
    }

    /// Validate the complete selection before any destination can be dialed.
    /// Keep a single AuthHub identity and Arti owner for this invocation.
    pub(crate) async fn select(
        home: PathBuf,
        profile: &str,
        hosts: &[String],
    ) -> Result<Vec<Arc<Self>>, ()> {
        let mut targets = targets(hosts, resolve_alias)?.into_iter();
        let first = PinnedSource::load(home, targets.next().ok_or(())?)
            .await
            .map_err(|_| ())?;
        let enrollment = Arc::clone(&first.enrollment);
        if enrollment.profile != profile {
            return Err(());
        }
        let mut pins = BTreeSet::new();
        let mut selected = Vec::new();
        let more = targets.map(|target| {
            let current = enrollment.current_pins().map_err(|_| ())?;
            PinnedSource::from_target(Arc::clone(&enrollment), target, &current).map_err(|_| ())
        });
        for candidate in std::iter::once(Ok(first)).chain(more) {
            let pinned = candidate?;
            if !pins.insert(pinned.fingerprint.clone()) || pinned.verify().is_err() {
                return Err(());
            }
            selected.push(Arc::new(Self {
                pinned: Arc::new(pinned),
                source: OnceCell::new(),
                #[cfg(all(target_os = "linux", feature = "onion"))]
                route: OnceCell::new(),
            }));
        }
        Ok(selected)
    }

    pub(crate) fn alias(&self) -> &str {
        self.pinned.alias()
    }

    /// Keep the route live through synchronous projection and output.
    pub(crate) fn current(&self) -> bool {
        #[cfg(all(target_os = "linux", feature = "onion"))]
        if self.pinned.rollover_role.is_some()
            && self.route.get().is_none_or(|route| route.is_retired())
        {
            return false;
        }
        self.pinned.verify().is_ok()
    }

    pub(crate) async fn verify(&self) -> bool {
        self.pinned.verify_caller().await.is_ok() && self.current()
    }

    pub(crate) async fn read(&self) -> Result<DodSnapshot, ()> {
        // Never follow a changed route to confirm an earlier observation.
        if self.source.get().is_some() && !self.current() {
            return Err(());
        }
        let source = self
            .source
            .get_or_try_init(|| Source::open(Arc::clone(&self.pinned)))
            .await
            .map_err(|_| ())?;
        source.verify().await.map_err(|_| ())?;
        let client = source.client().await.map_err(|_| ())?;
        #[cfg(all(target_os = "linux", feature = "onion"))]
        if self.route.get().is_some_and(|route| route.is_retired()) {
            return Err(());
        }
        // Never call the general snapshot, traverse an inbox or open journal
        // recovery here. A peer without the narrow capability is unavailable.
        let result = client.read_assignments().await.map_err(|_| ())?;
        #[cfg(all(target_os = "linux", feature = "onion"))]
        if let Some(owner) = self.pinned.rollover().await.map_err(|_| ())? {
            self.route
                .get_or_try_init(|| async {
                    let cancel = harw_session_remote::ConnectCancellation::new();
                    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(3);
                    owner
                        .external_route(deadline, &cancel)
                        .await
                        .map_err(|_| ())
                })
                .await?;
        }
        if !result.assignments_supported || !self.verify().await {
            return Err(());
        }
        Ok(result)
    }
}

fn targets(
    hosts: &[String],
    mut resolve: impl FnMut(&str) -> Result<Target, String>,
) -> Result<Vec<Target>, ()> {
    if !AssignmentVisit::valid_selection(hosts) {
        return Err(());
    }
    let mut locators = BTreeSet::new();
    let mut identities = BTreeSet::new();
    hosts
        .iter()
        .map(|name| {
            let target = resolve(name).map_err(|_| ())?;
            let Target::Node {
                alias,
                endpoint,
                expected_node,
                route: NodeRoute::OnionOnly,
            } = &target
            else {
                return Err(());
            };
            let locator: OnionLocator = endpoint.parse().map_err(|_| ())?;
            if alias != name
                || !locators.insert(locator.to_string())
                || !identities.insert(expected_node.clone())
            {
                return Err(());
            }
            Ok(target)
        })
        .collect()
}

#[cfg(test)]
mod tests;
