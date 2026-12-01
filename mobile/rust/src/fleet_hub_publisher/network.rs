//! Physical relay routes for the role publisher. The chat HubState is not
//! consulted, and withdrawing a publisher never mutates this network owner.

use std::{
    num::NonZeroU64,
    sync::{Arc, Mutex},
};

use harw_onion::{
    OnionError, ProtectedOnionNetwork, ProtectedOnionNetworkOwner, RelaySocketProtector,
};

static ROUTES: Mutex<RelayRoutes> = Mutex::new(RelayRoutes::new());

#[derive(Clone, Copy, Eq, PartialEq)]
enum Source {
    #[cfg(any(target_os = "android", test))]
    Ordinary {
        observer: i64,
        handle: u64,
    },
    Vpn {
        owner: i64,
        worker: i64,
    },
}

struct Selected {
    source: Source,
    // Dropping the owner retires every lease of this exact generation.
    _owner: ProtectedOnionNetworkOwner,
    network: ProtectedOnionNetwork,
}

struct RelayRoutes {
    #[cfg(any(target_os = "android", test))]
    ordinary: Option<i64>,
    vpn: Option<i64>,
    selected: Option<Selected>,
    next: u64,
}

impl RelayRoutes {
    const fn new() -> Self {
        Self {
            #[cfg(any(target_os = "android", test))]
            ordinary: None,
            vpn: None,
            selected: None,
            next: 1,
        }
    }

    fn set(&mut self, source: Source, protector: Arc<dyn RelaySocketProtector>) {
        if self
            .selected
            .as_ref()
            .is_some_and(|selected| selected.source == source)
        {
            return;
        }
        // Unpublish the prior lease before minting the next generation.
        self.selected = None;
        let Some(generation) = NonZeroU64::new(self.next) else {
            return;
        };
        self.next = self.next.checked_add(1).unwrap_or(0);
        let (owner, network) = ProtectedOnionNetworkOwner::new(generation, protector);
        self.selected = Some(Selected {
            source,
            _owner: owner,
            network,
        });
    }

    #[cfg(any(target_os = "android", test))]
    fn claim_ordinary(&mut self, observer: i64) -> bool {
        if self.ordinary.is_some() {
            return false;
        }
        self.ordinary = Some(observer);
        true
    }

    #[cfg(any(target_os = "android", test))]
    fn set_ordinary(
        &mut self,
        observer: i64,
        observed: Option<(u64, Arc<dyn RelaySocketProtector>)>,
    ) {
        if self.ordinary != Some(observer) || self.vpn.is_some() {
            return;
        }
        match observed {
            Some((handle, protector)) => self.set(Source::Ordinary { observer, handle }, protector),
            None => self.selected = None,
        }
    }

    #[cfg(any(target_os = "android", test))]
    fn release_ordinary(&mut self, observer: i64) {
        if self.ordinary == Some(observer) {
            self.set_ordinary(observer, None);
            self.ordinary = None;
        }
    }

    fn claim_vpn(&mut self, owner: i64) {
        if self.vpn != Some(owner) {
            self.vpn = Some(owner);
            self.selected = None;
        }
    }

    fn set_vpn(&mut self, owner: i64, worker: i64, protector: Arc<dyn RelaySocketProtector>) {
        if self.vpn == Some(owner) {
            self.set(Source::Vpn { owner, worker }, protector);
        }
    }

    fn stop_vpn(&mut self, owner: i64, worker: i64) {
        if self
            .selected
            .as_ref()
            .is_some_and(|route| route.source == Source::Vpn { owner, worker })
        {
            self.selected = None;
        }
    }

    fn release_vpn(&mut self, owner: i64) {
        if self.vpn == Some(owner) {
            self.vpn = None;
            self.selected = None;
            // A plain route must be observed again. Never promote a stale
            // pre-VPN physical route when a protected worker stops.
        }
    }

    fn snapshot(&self) -> Result<ProtectedOnionNetwork, OnionError> {
        self.selected
            .as_ref()
            .map(|selected| selected.network.clone())
            .ok_or(OnionError::RelayNetworkUnavailable)
    }
}

pub(super) fn current() -> Result<ProtectedOnionNetwork, OnionError> {
    ROUTES
        .lock()
        .map_err(|_| OnionError::RelayNetworkUnavailable)?
        .snapshot()
}

pub(crate) fn claim_vpn(owner: i64) {
    if let Ok(mut routes) = ROUTES.lock() {
        routes.claim_vpn(owner);
    }
}

pub(crate) fn set_vpn(owner: i64, worker: i64, protector: Arc<dyn RelaySocketProtector>) {
    if let Ok(mut routes) = ROUTES.lock() {
        routes.set_vpn(owner, worker, protector);
    }
}

pub(crate) fn stop_vpn(owner: i64, worker: i64) {
    if let Ok(mut routes) = ROUTES.lock() {
        routes.stop_vpn(owner, worker);
    }
}

pub(crate) fn release_vpn(owner: i64) {
    if let Ok(mut routes) = ROUTES.lock() {
        routes.release_vpn(owner);
    }
}

#[cfg(target_os = "android")]
mod android {
    use std::{
        io,
        os::fd::{AsRawFd, BorrowedFd},
        sync::atomic::{AtomicI64, Ordering},
    };

    use jni::{
        EnvUnowned, JValue, JavaVM, Outcome, errors, jni_sig, jni_str,
        objects::{Global, JObject},
    };

    use super::*;

    static NEXT_OBSERVER: AtomicI64 = AtomicI64::new(1);

    struct PhysicalNetwork {
        handle: u64,
        vm: JavaVM,
        observer: Global<JObject<'static>>,
    }

    impl PhysicalNetwork {
        fn still_selected(&self) -> bool {
            let result: errors::Result<bool> = self.vm.attach_current_thread_for_scope(|env| {
                env.call_method(
                    &self.observer,
                    jni_str!("physicalNetworkCurrent"),
                    jni_sig!("(J)Z"),
                    &[JValue::Long(self.handle as i64)],
                )?
                .z()
            });
            matches!(result, Ok(true))
        }
    }

    #[link(name = "android")]
    unsafe extern "C" {
        fn android_setsocknetwork(network: u64, fd: std::ffi::c_int) -> std::ffi::c_int;
    }

    impl RelaySocketProtector for PhysicalNetwork {
        fn protect(&self, socket: BorrowedFd<'_>) -> io::Result<()> {
            let denied = || io::Error::from(io::ErrorKind::PermissionDenied);
            if !self.still_selected() {
                return Err(denied());
            }
            // SAFETY: this is Android's API-23 NDK function documented in
            // android/multinetwork.h. The handle was checked against the
            // eligible Android Network both before and after this call, and
            // the borrowed socket FD stays open for this synchronous call.
            if unsafe { android_setsocknetwork(self.handle, socket.as_raw_fd()) } != 0 {
                return Err(io::Error::last_os_error());
            }
            if !self.still_selected() {
                return Err(denied());
            }
            Ok(())
        }
    }

    #[unsafe(no_mangle)]
    pub extern "system" fn Java_dev_harw_mobile_FleetPublisherNetworks_nativeClaim(
        _caller: EnvUnowned<'_>,
        _observer: JObject<'_>,
    ) -> i64 {
        let Ok(id) = NEXT_OBSERVER
            .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |id| id.checked_add(1))
        else {
            return 0;
        };
        if ROUTES
            .lock()
            .is_ok_and(|mut routes| routes.claim_ordinary(id))
        {
            id
        } else {
            0
        }
    }

    #[unsafe(no_mangle)]
    pub extern "system" fn Java_dev_harw_mobile_FleetPublisherNetworks_nativeNetworkChanged<
        'local,
    >(
        mut caller: EnvUnowned<'local>,
        observer: JObject<'local>,
        id: i64,
        handle: i64,
    ) {
        let result = caller.with_env(
            |env| -> errors::Result<Option<(u64, Arc<dyn RelaySocketProtector>)>> {
                if handle == 0 {
                    return Ok(None);
                }
                let handle = handle as u64;
                let physical = PhysicalNetwork {
                    handle,
                    vm: env.get_java_vm()?,
                    observer: env.new_global_ref(observer)?,
                };
                Ok(Some((handle, Arc::new(physical))))
            },
        );
        let selected = match result.into_outcome() {
            Outcome::Ok(selected) => selected,
            _ => None,
        };
        if let Ok(mut routes) = ROUTES.lock() {
            routes.set_ordinary(id, selected);
        }
    }

    #[unsafe(no_mangle)]
    pub extern "system" fn Java_dev_harw_mobile_FleetPublisherNetworks_nativeRelease(
        _caller: EnvUnowned<'_>,
        _observer: JObject<'_>,
        id: i64,
    ) {
        if let Ok(mut routes) = ROUTES.lock() {
            routes.release_ordinary(id);
        }
    }
}

#[cfg(test)]
mod tests;
