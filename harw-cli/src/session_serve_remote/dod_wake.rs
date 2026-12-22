//! Optional single-device wake delivery. The ordinary DoD feed, questions
//! and decision receipts do not depend on the presence of a relay.

pub(super) mod policy;
mod relay;
mod signal;
mod store;

use std::{path::PathBuf, sync::Arc, time::Duration};

use harw_protocol::{PortError, dod::SnapshotRequest};
use harw_runtime::dod_watch::DodOwnerHandle;
use harw_session_host::{
    SessionHost,
    dod_read::{DodReadOptions, DodWakeProvider},
};
use harw_types::NodeId;
use tokio::{
    sync::{Notify, watch},
    task::{AbortHandle, JoinHandle},
};

use self::{
    policy::{Policy, Settings},
    relay::{Handoff, Outcome},
    signal::Observation,
    store::Store,
};
use super::{PeerPolicyGate, RemoteServeConfig};

const PERIOD: Duration = Duration::from_secs(30);

struct Registration {
    policy: Policy,
    store: Store,
    changed: Notify,
}

pub(super) struct Mount {
    home: PathBuf,
    owner: DodOwnerHandle,
    registration: Arc<Registration>,
}

pub(super) fn mount(
    config: &RemoteServeConfig,
    host: &SessionHost,
    pins: Arc<PeerPolicyGate>,
    node: &NodeId,
    public_key: &[u8],
) -> Option<Mount> {
    match configure(config, host, pins, node, public_key) {
        Ok(mount) => mount,
        Err(_) => {
            tracing::warn!(
                "DoD wake disabled, check operator grant, current enrollment and private storage"
            );
            None
        }
    }
}

// The separate Owner socket requires a root gateway. The relay rejects
// root and reserved peer UIDs before it reads the registration token.
fn supported_dispatcher(local: bool, real: u32, effective: u32) -> bool {
    local && real == effective && !matches!(effective, 0 | 65534 | u32::MAX)
}

fn configure(
    config: &RemoteServeConfig,
    host: &SessionHost,
    pins: Arc<PeerPolicyGate>,
    node: &NodeId,
    public_key: &[u8],
) -> Result<Option<Mount>, PortError> {
    let Some(settings) = Settings::read()? else {
        return Ok(None);
    };
    let owner = config.dod_watch.clone().ok_or(PortError::Revoked)?;
    if !supported_dispatcher(
        owner.as_local().is_some(),
        rustix::process::getuid().as_raw(),
        rustix::process::geteuid().as_raw(),
    ) {
        tracing::warn!(
            "DoD wake disabled, the relay requires a local dispatcher on a dedicated non-root gateway"
        );
        return Ok(None);
    }
    settings.check_location(config)?;
    let policy = match Policy::open(config, &settings, pins) {
        Ok(policy) => policy,
        Err(error) => {
            // A standing consent must not wait on disk for a later return of
            // the role. Any other failure proves nothing and keeps it.
            if Policy::owner_ended(config, &settings) {
                Store::forget(&settings.directory)?;
            }
            return Err(error);
        }
    };
    let binding = policy.binding(settings.revision, node, public_key, host.epoch())?;
    let consent = policy.consent(settings.revision, node, public_key)?;
    let store = Store::open(&settings.directory, binding, consent)?;
    let registration = Arc::new(Registration {
        policy,
        store,
        changed: Notify::new(),
    });
    host.install_dod_wake(settings.grant, registration.provider())
        .map_err(|_| PortError::Revoked)?;
    Ok(Some(Mount {
        home: config.home.clone(),
        owner,
        registration,
    }))
}

#[test]
fn wake_registration_requires_a_local_dispatcher_and_a_nonroot_service_uid() {
    assert!(supported_dispatcher(true, 63180, 63180));
    assert!(!supported_dispatcher(false, 63180, 63180));
    assert!(!supported_dispatcher(true, 0, 63180));
    assert!(!supported_dispatcher(true, 63180, 0));
    for uid in [0, 65534, u32::MAX] {
        assert!(!supported_dispatcher(true, uid, uid));
    }
}

/// Whether the policy guard let a pass begin. False while the policy is only
/// busy, every other refusal stays an error.
fn admitted(answer: Result<(), PortError>) -> Result<bool, PortError> {
    match answer {
        Ok(()) => Ok(true),
        Err(PortError::Busy(_)) => Ok(false),
        Err(error) => Err(error),
    }
}

#[test]
fn only_a_busy_policy_skips_a_pass() {
    assert!(matches!(admitted(Ok(())), Ok(true)));
    assert!(matches!(
        admitted(Err(PortError::Busy("policy".into()))),
        Ok(false)
    ));
    assert!(matches!(
        admitted(Err(PortError::Revoked)),
        Err(PortError::Revoked)
    ));
    assert!(matches!(
        admitted(Err(PortError::Denied("policy".into()))),
        Err(PortError::Denied(_))
    ));
}

impl Registration {
    fn provider(self: &Arc<Self>) -> DodWakeProvider {
        let registration = Arc::clone(self);
        Arc::new(move |member, request, commit| {
            let register = request.registers();
            let inspect = request.is_inspection();
            let result = registration.store.apply(request, &mut |effect| {
                commit(&mut || {
                    registration.policy.check(member)?;
                    // Keep withdrawal available even during a relay outage.
                    if register && !relay::configured() {
                        return Err(PortError::Busy("DoD wake relay unavailable".into()));
                    }
                    effect()
                })
            })?;
            if !inspect {
                registration.changed.notify_one();
            }
            Ok(result)
        })
    }

    /// A consent with an end ends with this start of the gateway as well. A
    /// standing one stays for the next start.
    fn clear(&self) -> Result<(), PortError> {
        if let Some(slot) = self.store.current()?
            && !slot.standing
        {
            self.store.invalidate(slot.revision)?;
        }
        Ok(())
    }
}

#[derive(Clone)]
struct Running {
    host: Arc<SessionHost>,
    shutdown: watch::Receiver<bool>,
    listener: AbortHandle,
}

impl Running {
    fn active(&self) -> bool {
        !self.listener.is_finished()
            && !self.host.is_draining()
            && !*self.shutdown.borrow()
            && self.shutdown.has_changed().is_ok()
    }
}

struct Baseline {
    revision: u64,
    observation: Observation,
}

impl Mount {
    pub(super) fn start(
        self,
        host: Arc<SessionHost>,
        shutdown: watch::Receiver<bool>,
        listener: AbortHandle,
    ) -> JoinHandle<()> {
        tokio::spawn(Arc::new(self).run(Running {
            host,
            shutdown,
            listener,
        }))
    }

    async fn run(self: Arc<Self>, mut running: Running) {
        let mut baseline = None;
        let mut failed = false;
        while running.active() {
            let mount = Arc::clone(&self);
            let current = running.clone();
            let pass = tokio::task::spawn_blocking(move || mount.tick(&current, baseline)).await;
            baseline = match pass {
                Ok(Ok(new)) => {
                    failed = false;
                    new
                }
                _ => {
                    if !failed && running.active() {
                        tracing::warn!("Optional DoD wake delivery unavailable");
                    }
                    failed = true;
                    None
                }
            };
            tokio::select! {
                biased;
                _ = running.shutdown.changed() => break,
                () = self.registration.changed.notified() => {},
                () = tokio::time::sleep(PERIOD) => {},
            }
        }
        // Also fence an interrupted shutdown via the next host epoch.
        let _ = tokio::task::spawn_blocking(move || self.registration.clear()).await;
    }

    fn tick(
        &self,
        running: &Running,
        previous: Option<Baseline>,
    ) -> Result<Option<Baseline>, PortError> {
        let Registration { store, policy, .. } = self.registration.as_ref();
        let Some(slot) = store.current()? else {
            return Ok(None);
        };
        let revision = slot.revision;
        if !running.active() {
            return Ok(None);
        }
        if policy.owner_lost() {
            store.invalidate(revision)?;
            return Ok(None);
        }
        if !policy.same_enrollment() {
            if !slot.standing {
                store.invalidate(revision)?;
                return Ok(None);
            }
            // Without proof of an unchanged owner nothing is sent, but nothing
            // is forgotten either.
            if !policy.adopt() {
                return Ok(None);
            }
        }
        if !slot.deliverable {
            return Ok(None);
        }
        let mut guard = |effect: &mut dyn FnMut() -> Result<(), PortError>| {
            policy.with_owner(&running.host, &mut || {
                if !running.active() {
                    return Err(PortError::Revoked);
                }
                effect()
            })
        };
        // Nothing has been read, claimed or sent yet, and the effect is empty.
        // Busy can only mean that the gateway is changing its own policy, so
        // this pass is skipped. Any later Busy remains an error.
        if !admitted(guard(&mut || Ok(())))? {
            return Ok(previous);
        }
        store.renew(revision, &mut guard)?;
        let snapshot = crate::dod_session_view::snapshot(
            &self.home,
            SnapshotRequest {
                include_inbox: true,
                ..Default::default()
            },
            DodReadOptions::default(),
            Some(&self.owner),
        )?;
        let Some(observation) = signal::observe(&snapshot, jiff::Timestamp::now().as_second())
        else {
            return Ok(None);
        };
        let event = previous
            .filter(|old| old.revision == revision)
            .and_then(|old| observation.added_since(&old.observation));
        let next = Some(Baseline {
            revision,
            observation,
        });
        if event.is_none() || !running.active() {
            return Ok(next);
        }
        let mut relay = Handoff::connect()?;
        let mut submitted = false;
        store.dispatch(revision, event, &mut guard, |token, expiry| {
            relay.submit(token, expiry)?;
            submitted = true;
            Ok(())
        })?;
        // Never hold the slot or any policy lock across a remote response.
        if submitted {
            match relay.finish() {
                Outcome::Invalid => {
                    store.reject_token(revision)?;
                    return Ok(None);
                }
                Outcome::Unavailable => {
                    return Err(PortError::Busy("DoD wake relay unavailable".into()));
                }
                Outcome::Accepted => {}
            }
        }
        Ok(next)
    }
}
