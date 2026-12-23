//! Every enrolled host with one enrolment and one Tor client.
//!
//! Mounted below `attach_cmd::hosted`, because it reuses the pins, the custody
//! and the managed routes of [`PinnedSource`] and adds no second way to trust a
//! host.

use std::path::Path;
use std::sync::Arc;

use harw_node_transport::NodeIdentity;
use harw_tui::hosted::HostedConnector as _;
use harwness_sdk::{CloudFilesClient, ConnectionProfile};

use super::super::{NodeRoute, Target, alias_store, target_from_record};
use super::{Enrollment, PinnedSource, Route};

/// The aliases with a protected route, in the order of the alias store.
fn targets() -> Result<Vec<Target>, String> {
    let records = alias_store()?.list().map_err(|error| error.to_string())?;
    Ok(records
        .iter()
        .filter_map(|record| target_from_record(record).ok())
        .filter(|target| {
            matches!(
                target,
                Target::Node {
                    route: NodeRoute::OnionOnly,
                    ..
                }
            )
        })
        .collect())
}

/// Node and alias of each host with a protected route. No key, no network.
pub(crate) fn enrolled_aliases() -> Result<Vec<(String, String)>, String> {
    Ok(targets()?
        .into_iter()
        .filter_map(|target| match target {
            Target::Node {
                alias,
                expected_node,
                ..
            } => Some((expected_node, alias)),
            Target::Unix(_) => None,
        })
        .collect())
}

/// One host as it was enrolled when it was loaded.
pub(crate) struct EnrolledHost {
    source: PinnedSource,
}

impl EnrolledHost {
    pub(crate) fn node(&self) -> &str {
        self.source.node()
    }

    /// The canonical fingerprint of the pinned key.
    pub(crate) fn fingerprint(&self) -> [u8; 32] {
        self.source
            .enrollment
            .fingerprints
            .get(self.node())
            .copied()
            .unwrap_or_default()
    }

    /// The name under which the person knows the host.
    pub(crate) fn alias(&self) -> &str {
        self.source.alias()
    }

    /// The enrolment that this computer itself uses for the host.
    pub(crate) fn identity(&self) -> &NodeIdentity {
        &self.source.enrollment.local.identity
    }

    /// Whether alias, pin, profile and custody are still the loaded ones. Reads
    /// a few small files.
    pub(crate) fn verify(&self) -> bool {
        self.source.verify().is_ok()
    }

    /// The SDK client on the pinned route. It dials nothing, but starts the Tor
    /// client at the first use. `Err(true)`: the enrolment has changed.
    pub(crate) async fn files(self: &Arc<Self>) -> Result<CloudFilesClient, bool> {
        let source = &self.source;
        source.verify_caller().await.map_err(|_| true)?;
        source.verify().map_err(|_| true)?;
        let Route::Onion(locator) = &source.route else {
            return Err(false);
        };
        let profile = ConnectionProfile::from_json(
            &serde_json::json!({
                "version": 1,
                "label": &source.alias,
                "server_node_id": source.node(),
                "server_public_key_hex": &source.pin,
                "onion": locator.to_string(),
            })
            .to_string(),
        )
        .map_err(|_| false)?;
        #[cfg(all(target_os = "linux", feature = "onion"))]
        let managed = source.rollover().await.map_err(|_| false)?.cloned();
        #[cfg(not(all(target_os = "linux", feature = "onion")))]
        let managed = None;
        let client = match managed {
            Some(owner) => {
                CloudFilesClient::from_managed_rollover(profile, owner).map_err(|_| true)?
            }
            None => {
                let connector = source.enrollment.onion().await.map_err(|_| false)?;
                CloudFilesClient::from_pinned_connector(profile, connector.clone())
            }
        };
        let host = Arc::clone(self);
        Ok(client
            .with_own_identity(self.identity().clone())
            .with_admission(Arc::new(move || host.verify())))
    }
}

/// All hosts of the active profile.
pub(crate) struct EnrolledHosts {
    enrollment: Option<Arc<Enrollment>>,
    targets: Vec<Target>,
    hosts: Vec<Arc<EnrolledHost>>,
    /// Node and alias of hosts whose pin or route cannot be used.
    unusable: Vec<(String, String)>,
}

impl EnrolledHosts {
    /// Loads the hosts and dials nothing. The enrolment, the Tor client and the
    /// hosts of `previous` are kept as far as they are unchanged.
    ///
    /// # Errors
    /// The alias store or the identity of this computer cannot be used.
    pub(crate) async fn load(home: &Path, previous: Option<&Self>) -> Result<Self, String> {
        let mut enrollment = previous
            .and_then(|previous| previous.enrollment.clone())
            .filter(|enrollment| {
                enrollment
                    .current_pins()
                    .is_ok_and(|pins| pins == enrollment.pins)
            });
        let kept = previous
            .filter(|_| enrollment.is_some())
            .map_or(&[][..], |previous| previous.hosts.as_slice());
        // Taken first: a change during the loading is noticed by `current`.
        let known = targets()?;
        let mut hosts: Vec<Arc<EnrolledHost>> = Vec::new();
        let mut unusable = Vec::new();
        let mut failed = None;
        for target in targets()? {
            if let Some(host) = kept
                .iter()
                .find(|host| host.source.target == target && host.verify())
            {
                hosts.push(Arc::clone(host));
                continue;
            }
            let Target::Node {
                alias,
                expected_node,
                ..
            } = &target
            else {
                continue;
            };
            let name = (expected_node.clone(), alias.clone());
            let source = match &enrollment {
                Some(shared) => PinnedSource::from_target(Arc::clone(shared), target, &shared.pins),
                None => PinnedSource::load(home.to_owned(), target).await,
            };
            match source {
                Ok(source) if source.verify().is_ok() => {
                    enrollment.get_or_insert_with(|| Arc::clone(&source.enrollment));
                    hosts.push(Arc::new(EnrolledHost { source }));
                }
                Ok(_) => unusable.push(name),
                Err(error) => {
                    unusable.push(name);
                    failed = Some(error);
                }
            }
        }
        match failed {
            Some(error) if enrollment.is_none() => Err(error),
            _ => Ok(Self {
                enrollment,
                targets: known,
                hosts,
                unusable,
            }),
        }
    }

    /// Whether [`Self::load`] would find the same. Reads a few small files.
    pub(crate) fn current(&self) -> bool {
        targets().is_ok_and(|targets| targets == self.targets)
            && self.enrollment.as_ref().is_none_or(|enrollment| {
                enrollment
                    .current_pins()
                    .is_ok_and(|pins| pins == enrollment.pins)
            })
            && self.hosts.iter().all(|host| host.verify())
    }

    pub(crate) fn hosts(&self) -> &[Arc<EnrolledHost>] {
        &self.hosts
    }

    pub(crate) fn unusable(&self) -> &[(String, String)] {
        &self.unusable
    }
}
