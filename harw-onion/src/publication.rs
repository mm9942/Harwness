//! Metadata minted by the acceptor for an actual Onion publication.

use std::fmt;
use std::sync::Arc;
#[cfg(feature = "service")]
use std::sync::atomic::{AtomicU64, Ordering};

use tokio::sync::watch;

use crate::rotation::LocatorGeneration;
use crate::{OnionError, OnionLocator};

/// Stable operator-selected name of a managed Onion service.
#[derive(Clone, Debug, Eq, Hash, PartialEq)]
pub struct OnionServiceId(String);

impl OnionServiceId {
    pub fn new(id: impl Into<String>) -> Result<Self, OnionError> {
        let id = id.into();
        let mut bytes = id.bytes();
        if id.len() > 64
            || !bytes.next().is_some_and(|byte| byte.is_ascii_lowercase())
            || !bytes.all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'-')
        {
            return Err(OnionError::Config("invalid Onion service ID".into()));
        }
        Ok(Self(id))
    }

    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }

    #[cfg(feature = "service")]
    pub(crate) fn legacy() -> Self {
        Self("harw-session".into())
    }
}

/// The physical service plane configured by the acceptor.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub enum OnionPlane {
    Client,
    Internal,
}

/// A process-local publication identity for one actual running acceptor.
/// The identity changes on every launch and grants no remote peer rights.
#[derive(Clone)]
pub struct OnionPublication(Arc<Publication>);

struct Publication {
    id: OnionServiceId,
    plane: OnionPlane,
    locator: OnionLocator,
    locator_generation: LocatorGeneration,
    generation: u64,
    retired: watch::Receiver<bool>,
    #[cfg(feature = "service")]
    managed: Option<Arc<()>>,
    #[cfg(all(unix, feature = "protected-service"))]
    scope: Option<tokio_util::sync::CancellationToken>,
}

impl OnionPublication {
    #[must_use]
    pub fn service_id(&self) -> &OnionServiceId {
        &self.0.id
    }

    #[must_use]
    pub fn plane(&self) -> OnionPlane {
        self.0.plane
    }

    #[must_use]
    pub fn locator(&self) -> &OnionLocator {
        &self.0.locator
    }

    /// Durable service locator generation. Different publication launches may
    /// use this same locator and generation after a routine restart.
    #[must_use]
    pub fn locator_generation(&self) -> LocatorGeneration {
        self.0.locator_generation
    }

    /// Process-local identity of one publisher launch.
    #[must_use]
    pub fn generation(&self) -> u64 {
        self.0.generation
    }

    /// Compare the identities of two accepted streams' actual publisher launches.
    #[must_use]
    pub fn same_launch(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }

    #[cfg(feature = "service")]
    pub(crate) fn belongs_to(&self, permit: &Arc<()>) -> bool {
        self.0.managed.as_ref().is_some_and(|managed| Arc::ptr_eq(managed, permit))
    }

    #[must_use]
    pub fn is_live(&self) -> bool {
        #[cfg(all(unix, feature = "protected-service"))]
        if self.0.scope.as_ref().is_some_and(|scope| scope.is_cancelled()) {
            return false;
        }
        !*self.0.retired.borrow()
    }

    pub async fn retired(&self) {
        let mut retired = self.0.retired.clone();
        #[cfg(all(unix, feature = "protected-service"))]
        if let Some(scope) = &self.0.scope {
            tokio::select! {
                () = scope.cancelled() => {},
                _ = retired.wait_for(|retired| *retired) => {},
            }
            return;
        }
        let _ = retired.wait_for(|retired| *retired).await;
    }
}

impl fmt::Debug for OnionPublication {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("OnionPublication")
            .field("plane", &self.plane())
            .field("generation", &self.generation())
            .field("live", &self.is_live())
            .finish_non_exhaustive()
    }
}

#[cfg(feature = "service")]
pub(crate) struct PublicationOwner(watch::Sender<bool>);

#[cfg(feature = "service")]
impl PublicationOwner {
    pub(crate) fn new_scoped(
        id: OnionServiceId,
        plane: OnionPlane,
        locator: OnionLocator,
        locator_generation: LocatorGeneration,
        managed: Option<Arc<()>>,
        #[cfg(all(unix, feature = "protected-service"))]
        scope: Option<tokio_util::sync::CancellationToken>,
    ) -> Result<(Self, OnionPublication), OnionError> {
        static NEXT_GENERATION: AtomicU64 = AtomicU64::new(1);
        let generation = NEXT_GENERATION
            .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |value| {
                value.checked_add(1)
            })
            .map_err(|_| OnionError::Runtime("Onion publication generation exhausted".into()))?;
        let (owner, retired) = watch::channel(false);
        let publication = OnionPublication(Arc::new(Publication {
            id,
            plane,
            locator,
            locator_generation,
            generation,
            retired,
            managed,
            #[cfg(all(unix, feature = "protected-service"))]
            scope,
        }));
        Ok((Self(owner), publication))
    }

    pub(crate) fn retire(&self) {
        self.0.send_replace(true);
    }
}

#[cfg(feature = "service")]
impl Drop for PublicationOwner {
    fn drop(&mut self) {
        self.retire();
    }
}
