//! Metadata minted by the acceptor for an actual Onion publication.

use std::fmt;
#[cfg(feature = "service")]
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, RwLock};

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
    retirement_order: Arc<RwLock<()>>,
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
        self.0
            .managed
            .as_ref()
            .is_some_and(|managed| Arc::ptr_eq(managed, permit))
    }

    #[must_use]
    pub fn is_live(&self) -> bool {
        #[cfg(all(unix, feature = "protected-service"))]
        if self
            .0
            .scope
            .as_ref()
            .is_some_and(|scope| scope.is_cancelled())
        {
            return false;
        }
        !*self.0.retired.borrow()
    }

    /// Run one short synchronous effect while this exact publisher is live.
    /// Refuses a guarded effect while retirement is ordered or when an
    /// independent cancellation scope can retire the publisher concurrently.
    /// Use the guard for the immediate local effect. The callback must not
    /// retire the publisher or reacquire its retirement gate.
    pub fn with_live<T>(&self, effect: impl FnOnce() -> T) -> Option<T> {
        #[cfg(all(unix, feature = "protected-service"))]
        if self.0.scope.is_some() {
            return None;
        }
        let _order = self.0.retirement_order.try_read().ok()?;
        self.0.retired.has_changed().ok()?;
        if *self.0.retired.borrow() {
            return None;
        }
        Some(effect())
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
pub(crate) struct PublicationOwner {
    retired: watch::Sender<bool>,
    retirement_order: Arc<RwLock<()>>,
}

#[cfg(feature = "service")]
impl PublicationOwner {
    pub(crate) fn new_scoped(
        id: OnionServiceId,
        plane: OnionPlane,
        locator: OnionLocator,
        locator_generation: LocatorGeneration,
        managed: Option<Arc<()>>,
        #[cfg(all(unix, feature = "protected-service"))] scope: Option<
            tokio_util::sync::CancellationToken,
        >,
    ) -> Result<(Self, OnionPublication), OnionError> {
        static NEXT_GENERATION: AtomicU64 = AtomicU64::new(1);
        let generation = NEXT_GENERATION
            .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |value| {
                value.checked_add(1)
            })
            .map_err(|_| OnionError::Runtime("Onion publication generation exhausted".into()))?;
        let (owner, retired) = watch::channel(false);
        let retirement_order = Arc::new(RwLock::new(()));
        let publication = OnionPublication(Arc::new(Publication {
            id,
            plane,
            locator,
            locator_generation,
            generation,
            retired,
            retirement_order: Arc::clone(&retirement_order),
            managed,
            #[cfg(all(unix, feature = "protected-service"))]
            scope,
        }));
        Ok((
            Self {
                retired: owner,
                retirement_order,
            },
            publication,
        ))
    }

    pub(crate) fn retire(&self) {
        let _order = self
            .retirement_order
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        self.retired.send_replace(true);
    }
}

#[cfg(feature = "service")]
impl Drop for PublicationOwner {
    fn drop(&mut self) {
        self.retire();
    }
}

#[cfg(all(test, feature = "service"))]
mod tests {
    use super::*;

    #[test]
    fn immediate_effect_and_retirement_exclude_each_other() -> Result<(), OnionError> {
        let (owner, publication) = PublicationOwner::new_scoped(
            OnionServiceId::legacy(),
            OnionPlane::Client,
            "2gzyxa5ihm7nsggfxnu52rck2vv4rvmdlkiu3zzui5du4xyclen53wid.onion:443".parse()?,
            LocatorGeneration::FIRST,
            None,
            #[cfg(all(unix, feature = "protected-service"))]
            None,
        )?;
        assert_eq!(
            publication.with_live(|| owner.retirement_order.try_write().is_err()),
            Some(true),
        );
        {
            let _retiring = owner.retirement_order.write();
            assert_eq!(publication.with_live(|| ()), None);
        }
        owner.retire();
        assert_eq!(publication.with_live(|| ()), None);
        Ok(())
    }
}
