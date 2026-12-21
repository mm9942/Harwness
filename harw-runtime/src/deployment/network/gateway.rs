//! Mount one currently published Client service and, for DualPlane,
//! exactly one separate Internal service. Launch evidence is never persisted.
use std::{fmt, sync::Arc};

use harw_agent_artifact::TransportProfile;
use harw_onion::{OnionPlane, OnionPublication, OnionPublisherStatus};
use serde::Deserialize;
use tokio::sync::watch;

use super::{Deployment, Entry, MAX_SETTINGS, Pin, refused};
use crate::{EmbeddedAgent, RuntimeResult};

type PublicationWatch = watch::Receiver<OnionPublisherStatus>;

#[derive(Deserialize)]
struct Internal {
    service_id: String,
    locator: String,
    locator_generation: u64,
}

#[derive(Clone)]
struct Running {
    status: PublicationWatch,
    launch: OnionPublication,
}

impl Running {
    fn open(status: PublicationWatch, plane: OnionPlane) -> Option<Self> {
        let OnionPublisherStatus::Published(launch) = status.borrow().clone() else {
            return None;
        };
        (launch.plane() == plane && launch.is_live()).then_some(Self { status, launch })
    }

    fn current(&self) -> bool {
        self.status.has_changed().is_ok()
            && self.launch.is_live()
            && matches!(&*self.status.borrow(), OnionPublisherStatus::Published(active)
                if self.launch.same_launch(active))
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
            && self.client.launch.same_launch(&other.client.launch)
            && match (&self.internal, &other.internal) {
                (Some(left), Some(right)) => left.launch.same_launch(&right.launch),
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
    /// Bind a typed UIA to its actual publisher status streams. Replacing
    /// either launch retires this evidence, even under the same locator.
    ///
    /// # Errors
    /// The signed artifact, operator pins or published identities disagree.
    pub fn mount_gateway(
        self: &Arc<Self>,
        agent: EmbeddedAgent,
        client: PublicationWatch,
        internal: Option<PublicationWatch>,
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
        let client = Running::open(client, OnionPlane::Client).ok_or_else(refused)?;
        if agent.root_ir().role != harw_agent_dsl::roles::AgentRoleId::UserInterface
            || !self.pins.iter().any(|pin| pin.digest == Some(*peers))
            || child_policy
                .is_some_and(|expected| !self.pins.iter().any(|pin| pin.digest == Some(expected)))
            || client.launch.locator().to_string() != *locator
            || client.launch.locator_generation().get() != generation.get()
        {
            return Err(refused());
        }
        let internal = match (self.profile(), internal, internal_settings) {
            (TransportProfile::ClientGateway, None, None) => None,
            (TransportProfile::DualPlane, Some(status), Some(expected)) => {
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
                let internal = Running::open(status, OnionPlane::Internal).ok_or_else(refused)?;
                if internal.launch.service_id() == client.launch.service_id()
                    || internal.launch.locator() == client.launch.locator()
                    || internal.launch.service_id().as_str() != private.service_id
                    || internal.launch.locator().to_string() != private.locator
                    || internal.launch.locator_generation().get() != private.locator_generation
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
