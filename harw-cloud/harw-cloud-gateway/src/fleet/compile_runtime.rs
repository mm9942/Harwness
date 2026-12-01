//! Sealed Fleet routing for an already reviewed Worker-local compile.

use std::future::Future;
use std::pin::Pin;
use std::sync::Weak;

use serde::{Deserialize, Serialize};

use super::*;

/// Revalidates a sealed authorization against the Worker journal and trust.
pub type CompileCurrent = Arc<dyn Fn() -> bool + Send + Sync>;
pub type CompileFuture<'a> = Pin<Box<dyn Future<Output = Result<CompileOutcome>> + Send + 'a>>;

/// A request authenticated as the exact active Hub and selected Worker. The
/// sealed Fleet check is necessary in addition to the worker-local approval.
pub struct CompileAdmission {
    actor: Member,
    selector: CompileSelector,
    before_launch: CompileCurrent,
    while_owned: CompileCurrent,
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

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Admit {
    request: CompileStartRequest,
    actor: Member,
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
                    && state.fleet() == selector.fleet
                    && state.local() == &selector.worker
                    && state.tenant() == actor.tenant
                    && state.epoch() == selector.worker_epoch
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
        if path == COMPILE_ADMIT_PATH {
            let Some(hub) = self
                .authenticate_service(&ingress, Role::HubCandidate)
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
                    state.snapshot(&actor)?;
                    if state.active()? != &request.hub {
                        return Err(FleetError::Stale);
                    }
                    let selector = &request.selector;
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
                })
            }
        };
        self.with_hub(gate(request.clone(), actor.clone(), ingress.clone()))
            .await?;
        let forwarded = Admit { request, actor };
        let answer = self
            .call(&worker, Role::Worker, COMPILE_ADMIT_PATH, &forwarded)
            .await?;
        self.with_hub(gate(forwarded.request, forwarded.actor, ingress))
            .await
            .map_err(|_| FleetError::Unavailable)?;
        valid_compile_outcome(answer)
    }

    async fn admit_compile(
        self: &Arc<Self>,
        forwarded: Admit,
        hub: PeerBinding,
        ingress: Ingress,
    ) -> Result<CompileOutcome> {
        let Admit { request, actor } = forwarded;
        if !ingress.live()
            || request.hub.endpoint != hub
            || !actor.valid()
            || !request.selector.valid()
        {
            return Err(FleetError::Denied);
        }
        let owner = self.compile_owner.get().ok_or(FleetError::Unavailable)?;
        let selector = request.selector;
        let before_launch = compile_current(self, &actor, &selector, Some(request.hub));
        let while_owned = compile_current(self, &actor, &selector, None);
        require_compile_current(&before_launch).await?;
        let result = owner
            .start(CompileAdmission {
                actor,
                selector,
                before_launch,
                while_owned: while_owned.clone(),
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
        CompileOutcome::Artifact(artifact) => {
            ids(&artifact.original)
                && artifact.source != [0; 32]
                && artifact.toolchain != [0; 32]
                && artifact.sha256 != [0; 32]
                && (1..=64 * 1024 * 1024).contains(&artifact.bytes)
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
