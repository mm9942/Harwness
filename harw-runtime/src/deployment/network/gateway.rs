//! Mount one currently published Client service and, for DualPlane,
//! exactly one separate Internal service. Launch evidence is never persisted.
use std::{
    fmt,
    sync::{Arc, Mutex},
};

use harw_agent_artifact::TransportProfile;
use harw_onion::{
    OnionLocator, OnionPlane, OnionPublication, OnionPublisherStatus, OnionServiceId,
};
use harw_protocol::onion_rollover::RouteVersion;
use serde::Deserialize;
use tokio::sync::watch;

use super::{Deployment, Entry, MAX_SETTINGS, Pin, refused};
use crate::{EmbeddedAgent, RuntimeResult};

type PublicationWatch = watch::Receiver<OnionPublisherStatus>;
type PublicationSource = Arc<dyn Fn() -> Option<OnionPublication> + Send + Sync>;

/// Publisher of one gateway plane.
pub enum GatewayRoute {
    /// Bound to its exact launch.
    Fixed(watch::Receiver<OnionPublisherStatus>),
    /// Deployed at `genesis`. `current` follows signed address changes.
    Managed {
        genesis: RouteVersion,
        current: PublicationSource,
    },
}

#[derive(Deserialize)]
struct Internal {
    service_id: String,
    locator: String,
    locator_generation: u64,
}

/// The deployment names exactly this locator and generation.
fn origin(expected: (&str, u64), found: (&str, u64)) -> bool {
    expected == found
}

/// A managed publisher may already serve a later signed generation when it is
/// mounted. The first one exists only at the enrolled locator.
fn starts(genesis: &RouteVersion, generation: u64, locator: &str) -> bool {
    generation > genesis.generation
        || origin(
            (&genesis.locator, genesis.generation),
            (locator, generation),
        )
}

/// Address of one publication, without its launch.
#[derive(Clone, Copy)]
struct Address<'a> {
    plane: OnionPlane,
    service: &'a OnionServiceId,
    generation: u64,
    locator: &'a OnionLocator,
}

impl<'a> Address<'a> {
    fn of(publication: &'a OnionPublication) -> Self {
        Self {
            plane: publication.plane(),
            service: publication.service_id(),
            generation: publication.locator_generation().get(),
            locator: publication.locator(),
        }
    }

    /// Only a signed Commit moves a service, always to a higher generation at
    /// another locator. A relaunch of the same address is no successor.
    fn succeeds(self, held: Self) -> bool {
        self.plane == held.plane
            && self.service == held.service
            && self.generation > held.generation
            && self.locator != held.locator
    }
}

#[derive(Clone)]
enum Running {
    Fixed {
        status: PublicationWatch,
        launch: OnionPublication,
    },
    /// All clones share `held`, so they stay equal across an address change.
    Managed {
        source: PublicationSource,
        held: Arc<Mutex<OnionPublication>>,
    },
}

impl Running {
    /// `deployed` is the locator and generation of the signed deployment. The
    /// returned publication is the actual one at this moment.
    fn open(
        route: GatewayRoute,
        plane: OnionPlane,
        deployed: (&str, u64),
    ) -> Option<(Self, OnionPublication)> {
        let (running, launch) = match route {
            GatewayRoute::Fixed(status) => {
                let OnionPublisherStatus::Published(launch) = status.borrow().clone() else {
                    return None;
                };
                let locator = launch.locator().to_string();
                if !origin(deployed, (&locator, launch.locator_generation().get())) {
                    return None;
                }
                let running = Self::Fixed {
                    status,
                    launch: launch.clone(),
                };
                (running, launch)
            }
            GatewayRoute::Managed { genesis, current } => {
                if !origin(deployed, (&genesis.locator, genesis.generation)) {
                    return None;
                }
                let launch = current()?;
                let locator = launch.locator().to_string();
                if !starts(&genesis, launch.locator_generation().get(), &locator) {
                    return None;
                }
                let running = Self::Managed {
                    source: current,
                    held: Arc::new(Mutex::new(launch.clone())),
                };
                (running, launch)
            }
        };
        (launch.plane() == plane && launch.is_live()).then_some((running, launch))
    }

    fn current(&self) -> bool {
        match self {
            Self::Fixed { status, launch } => {
                status.has_changed().is_ok()
                    && launch.is_live()
                    && matches!(&*status.borrow(), OnionPublisherStatus::Published(active)
                        if launch.same_launch(active))
            }
            Self::Managed { source, held } => {
                // The lock comes before the read. Otherwise another thread
                // could store the new address in between, and this one would
                // answer false once, which withdraws every child for good.
                let Ok(mut held) = held.lock() else {
                    return false;
                };
                let Some(active) = source().filter(OnionPublication::is_live) else {
                    return false;
                };
                if held.same_launch(&active) {
                    return true;
                }
                let moved = Address::of(&active).succeeds(Address::of(&held));
                if moved {
                    *held = active;
                }
                moved
            }
        }
    }

    fn same(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Fixed { launch, .. }, Self::Fixed { launch: other, .. }) => {
                launch.same_launch(other)
            }
            (Self::Managed { held, .. }, Self::Managed { held: other, .. }) => {
                Arc::ptr_eq(held, other)
            }
            _ => false,
        }
    }
}

#[derive(Clone)]
pub(crate) struct GatewayMountEvidence {
    deployment: Arc<Deployment>,
    client: Running,
    internal: Option<Running>,
}

impl fmt::Debug for GatewayMountEvidence {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        out.debug_struct("GatewayMountEvidence")
            .finish_non_exhaustive()
    }
}

impl PartialEq for GatewayMountEvidence {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.deployment, &other.deployment)
            && self.client.same(&other.client)
            && match (&self.internal, &other.internal) {
                (Some(left), Some(right)) => left.same(right),
                (None, None) => true,
                _ => false,
            }
    }
}

impl Eq for GatewayMountEvidence {}

impl GatewayMountEvidence {
    #[cfg(feature = "eop-dual-plane")]
    pub(crate) fn admits_child(&self, digest: harw_types::ContentDigest) -> bool {
        self.internal.is_some()
            && self.deployment.profile() == TransportProfile::DualPlane
            && matches!(self.deployment.entry(),
                Entry::Gateway { child_policy: Some(current), .. } if *current == digest)
    }

    pub(crate) fn matches(&self, agent: &EmbeddedAgent) -> bool {
        let selection = &self.deployment.selection;
        agent.digest() == &selection.bundle
            && agent.root_id() == selection.agent
            && agent
                .transport()
                .is_some_and(|transport| transport.profile == selection.profile)
            && self.deployment.current()
            && self.client.current()
            && self.internal.as_ref().is_none_or(Running::current)
    }
}

impl Deployment {
    /// Bind a typed UIA to its actual publishers. Replacing the launch of a
    /// fixed one retires this evidence, even under the same locator. A managed
    /// one is deployed at its genesis and may only move on to a higher signed
    /// generation of the same service.
    ///
    /// # Errors
    /// The signed artifact, operator pins or published identities disagree.
    pub fn mount_gateway(
        self: &Arc<Self>,
        agent: EmbeddedAgent,
        client: GatewayRoute,
        internal: Option<GatewayRoute>,
    ) -> RuntimeResult<EmbeddedAgent> {
        let Entry::Gateway {
            peers,
            locator,
            generation,
            internal_settings,
            child_policy,
            ..
        } = self.entry()
        else {
            return Err(refused());
        };
        let (client, client_launch) =
            Running::open(client, OnionPlane::Client, (locator, generation.get()))
                .ok_or_else(refused)?;
        if agent.root_ir().role != harw_agent_dsl::roles::AgentRoleId::UserInterface
            || !self.pins.iter().any(|pin| pin.digest == Some(*peers))
            || child_policy
                .is_some_and(|expected| !self.pins.iter().any(|pin| pin.digest == Some(expected)))
        {
            return Err(refused());
        }
        let internal = match (self.profile(), internal, internal_settings) {
            (TransportProfile::ClientGateway, None, None) => None,
            (TransportProfile::DualPlane, Some(route), Some(expected)) => {
                let pin = self
                    .pins
                    .iter()
                    .find(|pin| pin.digest == Some(*expected))
                    .ok_or_else(refused)?;
                let (read, bytes) = Pin::read(&pin.path, MAX_SETTINGS).ok_or_else(refused)?;
                if read.digest != Some(*expected) || !pin.current() {
                    return Err(refused());
                }
                let private: Internal =
                    toml::from_str(std::str::from_utf8(&bytes).map_err(|_| refused())?)
                        .map_err(|_| refused())?;
                let deployed = (private.locator.as_str(), private.locator_generation);
                let (internal, launch) =
                    Running::open(route, OnionPlane::Internal, deployed).ok_or_else(refused)?;
                if launch.service_id() == client_launch.service_id()
                    || launch.locator() == client_launch.locator()
                    || launch.service_id().as_str() != private.service_id
                {
                    return Err(refused());
                }
                Some(internal)
            }
            _ => return Err(refused()),
        };
        let mut rights = agent.rights().clone();
        rights.full_access = false;
        rights.host = false;
        agent
            .with_rights(rights)
            .with_gateway_mount(GatewayMountEvidence {
                deployment: self.clone(),
                client,
                internal,
            })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    type TestResult = Result<(), Box<dyn std::error::Error>>;

    const A: &str = "aeaqcaibaeaqcaibaeaqcaibaeaqcaibaeaqcaibaeaqcaibaea37ead.onion:443";
    const B: &str = "aibaeaqcaibaeaqcaibaeaqcaibaeaqcaibaeaqcaibaeaqcaibejsqd.onion:443";

    #[test]
    fn a_deployed_origin_is_exact() {
        assert!(origin((A, 1), (A, 1)));
        assert!(!origin((A, 1), (B, 1)));
        assert!(!origin((A, 1), (A, 2)));
        assert!(!origin((A, 2), (A, 1)));
    }

    #[test]
    fn a_managed_publisher_never_starts_before_its_genesis() {
        let genesis = RouteVersion {
            generation: 2,
            locator: A.into(),
        };
        assert!(starts(&genesis, 2, A));
        assert!(starts(&genesis, 3, B));
        assert!(!starts(&genesis, 2, B));
        assert!(!starts(&genesis, 1, A));
        assert!(!starts(&genesis, 1, B));
    }

    #[test]
    fn only_a_higher_generation_of_the_same_service_succeeds() -> TestResult {
        let (a, b): (OnionLocator, OnionLocator) = (A.parse()?, B.parse()?);
        let service = OnionServiceId::new("agents")?;
        let other = OnionServiceId::new("other")?;
        let held = Address {
            plane: OnionPlane::Internal,
            service: &service,
            generation: 2,
            locator: &a,
        };
        let next = Address {
            generation: 3,
            locator: &b,
            ..held
        };
        assert!(next.succeeds(held));
        for wrong in [
            held,
            Address {
                generation: 2,
                ..next
            },
            Address {
                generation: 1,
                ..next
            },
            Address {
                locator: &a,
                ..next
            },
            Address {
                plane: OnionPlane::Client,
                ..next
            },
            Address {
                service: &other,
                ..next
            },
        ] {
            assert!(!wrong.succeeds(held));
        }
        Ok(())
    }
}
