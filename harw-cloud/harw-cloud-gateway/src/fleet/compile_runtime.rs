//! Sealed Fleet routing for an already reviewed Worker-local compile.

use std::future::Future;
use std::pin::Pin;
use std::sync::Weak;

use serde::{Deserialize, Serialize};

use super::*;

/// Revalidates a sealed authorization against the Worker journal and trust.
pub type CompileCurrent = Arc<dyn Fn() -> bool + Send + Sync>;
pub type CompileFuture<'a> = Pin<Box<dyn Future<Output = Result<CompileOutcome>> + Send + 'a>>;
pub type CompileConfirmation =
    Arc<dyn Fn() -> Pin<Box<dyn Future<Output = bool> + Send>> + Send + Sync>;

const LAUNCH_WINDOW: Duration = Duration::from_secs(180);
const MAX_LAUNCHES: usize = 32;
const CONFIRM_TRANSIT: Duration = Duration::from_secs(15);
const CONFIRM_LOCAL: Duration = Duration::from_secs(3);

/// A request authenticated as the exact active Hub and selected Worker. The
/// sealed Fleet check is necessary in addition to the worker-local approval.
pub struct CompileAdmission {
    actor: Member,
    selector: CompileSelector,
    before_launch: CompileCurrent,
    while_owned: CompileCurrent,
    confirm: CompileConfirmation,
    confirmed: CompileCurrent,
}

impl CompileAdmission {
    pub fn actor(&self) -> &Member {
        &self.actor
    }

    pub fn selector(&self) -> &CompileSelector {
        &self.selector
    }

    /// Also requires the originally admitted Hub generation, through launch.
    pub fn before_launch(&self) -> CompileCurrent {
        Arc::clone(&self.before_launch)
    }

    /// Keeps the current Worker and caller membership fences across handover.
    pub fn while_owned(&self) -> CompileCurrent {
        Arc::clone(&self.while_owned)
    }

    /// Ask the original current Hub to confirm its exact live grant after
    /// staging; this cannot allocate another launch.
    pub fn confirm(&self) -> CompileConfirmation {
        Arc::clone(&self.confirm)
    }

    pub fn confirmed(&self) -> CompileCurrent {
        Arc::clone(&self.confirmed)
    }
}

/// A currently authenticated lookup on the original Worker.
pub struct CompileLookup {
    actor: Member,
    selector: CompileSelector,
    current: CompileCurrent,
}

impl CompileLookup {
    pub fn actor(&self) -> &Member {
        &self.actor
    }

    pub fn selector(&self) -> &CompileSelector {
        &self.selector
    }

    pub fn current(&self) -> CompileCurrent {
        Arc::clone(&self.current)
    }
}

/// A locally provisioned Worker owner. Implementations resolve a fixed
/// registration and its separately authenticated local Owner. A Fleet Member
/// never supplies that principal or the executable recipe.
pub trait FleetCompileOwner: Send + Sync + 'static {
    fn start(&self, request: CompileAdmission) -> CompileFuture<'_>;
    fn lookup(&self, request: CompileLookup) -> CompileFuture<'_>;
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Admit {
    request: CompileStartRequest,
    actor: Member,
    nonce: Digest,
}

pub(super) struct CompileLaunch {
    admitted: Admit,
    deadline: Instant,
}

impl FleetRuntime {
    /// Mounts an independently provisioned compile owner on this Worker only.
    pub fn mount_compile_owner(&self, owner: Arc<dyn FleetCompileOwner>) -> Result<()> {
        let Authority::Worker(store) = &self.authority else {
            return Err(FleetError::Denied);
        };
        store.read(|state| {
            if !state.compile_role_current()
                || self.trust.worker_epoch(state.local()) != Some(state.epoch())
            {
                return Err(FleetError::Denied);
            }
            Ok(())
        })?;
        self.compile_owner
            .set(owner)
            .map_err(|_| FleetError::Conflict)
    }

    /// Local owner reconciliation can recheck one already registered remote
    /// subject against this original Worker even during Hub handover.
    pub fn compile_subject_current(&self, actor: &Member, selector: &CompileSelector) -> bool {
        self.compile_current_for(actor, selector, None)
    }

    /// Confirms where the local owner may reconcile an already claimed
    /// attempt, including cleanup after subsequent revocation.
    pub fn compile_original_worker(&self, actor: &Member, selector: &CompileSelector) -> bool {
        let Authority::Worker(store) = &self.authority else {
            return false;
        };
        store
            .read(|state| Ok(compile_worker_binding(state, actor, selector)))
            .unwrap_or(false)
    }

    fn compile_current_for(
        &self,
        actor: &Member,
        selector: &CompileSelector,
        required_hub: Option<&HubBinding>,
    ) -> bool {
        let Authority::Worker(store) = &self.authority else {
            return false;
        };
        let trust = self.trust.as_ref();
        store
            .read(|state| {
                let original_worker = state.compile_role_current()
                    && compile_worker_binding(state, actor, selector)
                    && trust.worker_epoch(state.local()) == Some(state.epoch())
                    && trust.owner_is_current(actor);
                if !original_worker {
                    return Ok(false);
                }
                if let Some(expected) = required_hub {
                    let actual = state.active_hub()?;
                    return Ok(actual.endpoint == expected.endpoint
                        && actual.generation == expected.generation
                        && actual.revision <= expected.revision
                        && trust
                            .service_identity(&actual.endpoint, Role::HubCandidate)
                            .is_some());
                }
                Ok(true)
            })
            .unwrap_or(false)
    }

    pub(super) async fn route_compile<B>(
        self: &Arc<Self>,
        path: &str,
        body: B,
        ingress: Ingress,
    ) -> Response<NodeBody>
    where
        B: BodyExt + Unpin,
        B::Data: AsRef<[u8]>,
    {
        if path == COMPILE_CONFIRM_PATH {
            let Some(worker) = self
                .authenticate_service(&ingress, Role::Worker, false)
                .await
            else {
                return refusal();
            };
            return match decode(body, CONTROL_LIMIT).await {
                Ok(input) => reply(self.confirm_compile(input, worker, ingress).await),
                Err(error) => reply::<()>(Err(error)),
            };
        }
        if path == COMPILE_ADMIT_PATH {
            let Some(hub) = self
                .authenticate_service(&ingress, Role::HubCandidate, false)
                .await
            else {
                return refusal();
            };
            return match decode(body, CONTROL_LIMIT).await {
                Ok(input) => reply(self.admit_compile(input, hub, ingress).await),
                Err(error) => reply::<()>(Err(error)),
            };
        }
        let (trust, channel) = (self.trust.clone(), ingress.channel.clone());
        let Ok(Some(actor)) =
            tokio::task::spawn_blocking(move || trust.current_owner(&channel)).await
        else {
            return refusal();
        };
        if !ingress.live() || !actor.valid() {
            return refusal();
        }
        match path {
            COMPILE_START_PATH => match decode(body, CONTROL_LIMIT).await {
                Ok(input) => reply(self.forward_compile(input, actor, ingress).await),
                Err(error) => reply::<()>(Err(error)),
            },
            COMPILE_LOOKUP_PATH => match decode(body, CONTROL_LIMIT).await {
                Ok(input) => reply(self.lookup_compile(input, actor, ingress).await),
                Err(error) => reply::<()>(Err(error)),
            },
            _ => refusal(),
        }
    }

    async fn forward_compile(
        &self,
        request: CompileStartRequest,
        actor: Member,
        ingress: Ingress,
    ) -> Result<CompileOutcome> {
        let selector = &request.selector;
        if !selector.valid() || selector.fleet != self.fleet() {
            return Err(FleetError::Invalid);
        }
        let worker = selector.worker.clone();
        let gate = |request: CompileStartRequest, actor: Member, ingress: Ingress| {
            move |store: &HubStore, trust: &dyn FleetTrust| {
                store.read(|state| {
                    ingress.owner(trust, &actor)?;
                    compile_hub_grant(state, trust, &request, &actor)
                })
            }
        };
        self.with_hub(gate(request.clone(), actor.clone(), ingress.clone()))
            .await?;
        let mut nonce = [0; 32];
        SystemRandom::new()
            .fill(&mut nonce)
            .map_err(|_| FleetError::Unavailable)?;
        let forwarded = Admit {
            request,
            actor,
            nonce,
        };
        {
            let now = Instant::now();
            let mut launches = self
                .compile_launches
                .lock()
                .map_err(|_| FleetError::Unavailable)?;
            launches.retain(|_, launch| launch.deadline > now);
            if launches.len() >= MAX_LAUNCHES || launches.contains_key(&nonce) {
                return Err(FleetError::Capacity);
            }
            launches.insert(
                nonce,
                CompileLaunch {
                    admitted: forwarded.clone(),
                    deadline: now + LAUNCH_WINDOW,
                },
            );
        }
        let answer = self
            .call(&worker, Role::Worker, COMPILE_ADMIT_PATH, &forwarded)
            .await?;
        self.with_hub(gate(forwarded.request, forwarded.actor, ingress))
            .await
            .map_err(|_| FleetError::Unavailable)?;
        valid_compile_outcome(answer)
    }

    async fn confirm_compile(
        &self,
        input: Admit,
        worker: PeerBinding,
        ingress: Ingress,
    ) -> Result<Digest> {
        if input.request.selector.worker != worker {
            return Err(FleetError::Denied);
        }
        let request = input.clone();
        self.with_hub(move |store, trust| {
            store.read(|state| {
                ingress.require_peer(trust, Role::Worker, &worker)?;
                compile_hub_grant(state, trust, &request.request, &request.actor)
            })
        })
        .await?;
        let mut launches = self
            .compile_launches
            .lock()
            .map_err(|_| FleetError::Unavailable)?;
        if !launches
            .get(&input.nonce)
            .is_some_and(|launch| launch.deadline > Instant::now() && launch.admitted == input)
        {
            return Err(FleetError::Denied);
        }
        launches.remove(&input.nonce);
        Ok(input.nonce)
    }

    async fn admit_compile(
        self: &Arc<Self>,
        forwarded: Admit,
        hub: PeerBinding,
        ingress: Ingress,
    ) -> Result<CompileOutcome> {
        let Admit {
            request,
            actor,
            nonce,
        } = &forwarded;
        if !ingress.live()
            || request.hub.endpoint != hub
            || !actor.valid()
            || !request.selector.valid()
            || *nonce == [0; 32]
        {
            return Err(FleetError::Denied);
        }
        let owner = self.compile_owner.get().ok_or(FleetError::Unavailable)?;
        let selector = request.selector.clone();
        let actor = actor.clone();
        let before_launch = compile_current(self, &actor, &selector, Some(request.hub.clone()));
        let while_owned = compile_current(self, &actor, &selector, None);
        let (confirm, confirmed) = compile_confirmation(self, forwarded, before_launch.clone());
        require_compile_current(&before_launch).await?;
        let result = owner
            .start(CompileAdmission {
                actor,
                selector,
                before_launch,
                while_owned: while_owned.clone(),
                confirm,
                confirmed,
            })
            .await?;
        require_compile_current(&while_owned)
            .await
            .map_err(|_| FleetError::Unavailable)?;
        valid_compile_outcome(result)
    }

    async fn lookup_compile(
        self: &Arc<Self>,
        selector: CompileSelector,
        actor: Member,
        ingress: Ingress,
    ) -> Result<CompileOutcome> {
        if !selector.valid() {
            return Err(FleetError::Invalid);
        }
        let owner = self.compile_owner.get().ok_or(FleetError::Unavailable)?;
        let binding = compile_current(self, &actor, &selector, None);
        let current: CompileCurrent = Arc::new(move || ingress.live() && binding());
        require_compile_current(&current).await?;
        let outcome = owner
            .lookup(CompileLookup {
                actor,
                selector,
                current: current.clone(),
            })
            .await?;
        require_compile_current(&current).await?;
        valid_compile_outcome(outcome)
    }
}

fn compile_worker_binding(
    state: &WorkerJournal,
    actor: &Member,
    selector: &CompileSelector,
) -> bool {
    state.fleet() == selector.fleet
        && state.local() == &selector.worker
        && state.tenant() == actor.tenant
        && state.epoch() == selector.worker_epoch
}

fn compile_hub_grant(
    state: &HubJournal,
    trust: &dyn FleetTrust,
    request: &CompileStartRequest,
    actor: &Member,
) -> Result<()> {
    let selector = &request.selector;
    if !selector.valid() || selector.fleet != state.fleet() || !trust.owner_is_current(actor) {
        return Err(FleetError::Denied);
    }
    state.snapshot(actor)?;
    if state.active()? != &request.hub {
        return Err(FleetError::Stale);
    }
    let grant = state
        .current_role(Role::Worker, &selector.worker)
        .ok_or(FleetError::Denied)?;
    if !state.worker_adopted(&selector.worker)
        || !grant.matches_worker_epoch(Some(selector.worker_epoch))
        || trust.worker_epoch(&selector.worker) != Some(selector.worker_epoch)
    {
        return Err(FleetError::Denied);
    }
    validate_grant(trust, grant)
}

fn compile_confirmation(
    runtime: &Arc<FleetRuntime>,
    request: Admit,
    before_launch: CompileCurrent,
) -> (CompileConfirmation, CompileCurrent) {
    let runtime = Arc::downgrade(runtime);
    let proof = Arc::new(Mutex::new(None::<Instant>));
    let confirmed: CompileCurrent = {
        let proof = Arc::clone(&proof);
        Arc::new(move || {
            proof
                .lock()
                .is_ok_and(|deadline| deadline.is_some_and(|until| Instant::now() < until))
        })
    };
    let confirm: CompileConfirmation = Arc::new(move || {
        let (runtime, request, before_launch, proof) = (
            runtime.clone(),
            request.clone(),
            before_launch.clone(),
            Arc::clone(&proof),
        );
        Box::pin(async move {
            let Some(runtime) = runtime.upgrade() else {
                return false;
            };
            if require_compile_current(&before_launch).await.is_err() {
                return false;
            }
            let endpoint = &request.request.hub.endpoint;
            let call = runtime.call::<_, Digest>(
                endpoint,
                Role::HubCandidate,
                COMPILE_CONFIRM_PATH,
                &request,
            );
            let reply = tokio::time::timeout(CONFIRM_TRANSIT, call).await;
            if !matches!(reply, Ok(Ok(echo)) if echo == request.nonce)
                || require_compile_current(&before_launch).await.is_err()
            {
                return false;
            }
            let Ok(mut deadline) = proof.lock() else {
                return false;
            };
            *deadline = Some(Instant::now() + CONFIRM_LOCAL);
            true
        })
    });
    (confirm, confirmed)
}

fn compile_current(
    runtime: &Arc<FleetRuntime>,
    actor: &Member,
    selector: &CompileSelector,
    required_hub: Option<HubBinding>,
) -> CompileCurrent {
    let runtime: Weak<FleetRuntime> = Arc::downgrade(runtime);
    let (actor, selector) = (actor.clone(), selector.clone());
    Arc::new(move || {
        runtime.upgrade().is_some_and(|runtime| {
            runtime.compile_current_for(&actor, &selector, required_hub.as_ref())
        })
    })
}

async fn require_compile_current(check: &CompileCurrent) -> Result<()> {
    let check = Arc::clone(check);
    if matches!(tokio::task::spawn_blocking(move || check()).await, Ok(true)) {
        Ok(())
    } else {
        Err(FleetError::Denied)
    }
}

fn valid_compile_outcome(outcome: CompileOutcome) -> Result<CompileOutcome> {
    let ids = |attempt: &CompileAttempt| {
        super::super::machine::valid_id(&attempt.work)
            && attempt.attempt == format!("{}-e1", attempt.work)
    };
    let valid = match &outcome {
        CompileOutcome::Pending(attempt) | CompileOutcome::Failed(attempt) => ids(attempt),
        CompileOutcome::ArtifactUnverified { original, .. } => ids(original),
        CompileOutcome::Artifact(artifact) => {
            ids(&artifact.original)
                && artifact.source != [0; 32]
                && artifact.toolchain != [0; 32]
                && artifact.sha256 != [0; 32]
                && artifact.dependencies.is_none_or(|pin| pin != [0; 32])
                && (1..=2 * 1024 * 1024 * 1024).contains(&artifact.bytes)
                && super::super::machine::valid_id(&artifact.target)
                && super::super::machine::valid_id(&artifact.binary)
        }
        CompileOutcome::OutcomeUnknown => true,
    };
    valid.then_some(outcome).ok_or(FleetError::Unavailable)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compile_request_only_selects_a_locally_reviewed_registration() {
        let value = serde_json::json!({
            "fleet": "fleet-1",
            "worker": {"node": "worker", "fingerprint": vec![3; 32], "onion": "worker.onion"},
            "worker_epoch": 2,
            "registration": "reviewed-binary",
            "approval": vec![5; 32],
        });
        let accepted: CompileSelector = serde_json::from_value(value.clone()).unwrap();
        assert!(accepted.valid());
        for field in [
            "program",
            "cwd",
            "environment",
            "owner",
            "export_path",
            "artifact",
        ] {
            let mut augmented = value.clone();
            augmented[field] = serde_json::json!("untrusted");
            assert!(serde_json::from_value::<CompileSelector>(augmented).is_err());
        }
        assert!(
            valid_compile_outcome(CompileOutcome::Pending(CompileAttempt {
                work: "work-1".to_owned(),
                attempt: "work-2-e1".to_owned()
            }))
            .is_err()
        );
    }
}
