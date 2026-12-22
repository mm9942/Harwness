//! Single-service local operator. The authority journal remains the only
//! source of signed decisions. The private mailbox serializes reviews and
//! lets the running controller recheck consent at the point of effect.

use super::{store::View, *};
use harw_onion::{
    AcceptLimits, OnionCandidateReservation, OnionCandidateTurn, OnionServer, OnionServerConfig,
    OnionServiceManager, OnionServiceSpec,
};
use std::sync::Arc;
use std::time::Duration;

mod cli;
#[cfg(test)]
pub(in crate::onion_rollover) mod exercise;
mod files;
mod supervision;
#[cfg(test)]
mod tests;

pub use cli::Arguments;
use files::{Directory, Lease};
pub(super) use supervision::{ResumedRetirement, TICK, interrupted};

/// Exactly one candidate per reviewed deployment. The enrolled recipient,
/// service identity, port and authority always come from the verified journal.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Plan {
    directory: PathBuf,
    pub(super) generation: u64,
    state: PathBuf,
    cache: PathBuf,
    nickname: String,
    offer_lifetime_ms: u64,
    drain_ms: u64,
}

impl Plan {
    /// The stopped controller's mailbox, only while it still describes this
    /// exact plan and journal. Never initialize a fresh mailbox.
    fn offline(&self, anchor: Digest, view: &View) -> Result<State> {
        let directory = Directory(PrivateDirectory::open(&self.directory)?);
        let guard = directory.lock()?;
        if directory.online()?
            || guard.state.emergency
            || guard.state.phase == Phase::Withdrawn
            || guard.state.scope != anchor
            || guard.state.active_generation != view.active.generation
            || guard.state.checkpoint != view.checkpoint
            || guard.state.generation != self.generation
            || guard.state.plan
                != digest(&serde_json::to_vec(self).map_err(|_| "invalid operator plan")?)
        {
            return Err("operator approval, generation or checkpoint changed");
        }
        Ok(guard.state.clone())
    }

    /// Offline recovery may select a supervised generation even before it
    /// moves into the ordinary inventory.
    pub(super) fn backup_storage(
        &self,
        anchor: Digest,
        view: &View,
    ) -> Result<Option<super::backup::Storage>> {
        self.offline(anchor, view)?;
        Ok(
            (self.generation == view.active.generation).then(|| super::backup::Storage {
                locator: view.active.locator.clone(),
                state: self.state.clone(),
                cache: self.cache.clone(),
                nickname: self.nickname.clone(),
            }),
        )
    }

    /// Whether the controller recorded the end of the predecessor's retirement.
    /// A plan for a later generation says nothing about it, the signed journals
    /// alone decide then.
    pub(super) fn retirement_settled(&self, anchor: Digest, view: &View) -> Result<bool> {
        let state = self.offline(anchor, view)?;
        Ok(self.generation != view.active.generation || state.settled_retirement(now_ms()?))
    }

    pub(super) fn backup_paths(&self) -> [&PathBuf; 3] {
        [&self.state, &self.cache, &self.directory]
    }

    /// A future key must not be generated into an existing publication,
    /// export, or operator directory, even under a different nickname.
    pub(super) fn separate_from<'a>(
        &self,
        paths: impl IntoIterator<Item = &'a PathBuf>,
    ) -> Result<()> {
        for other in paths {
            if !other.is_absolute()
                || other
                    .components()
                    .any(|c| c == std::path::Component::ParentDir)
            {
                return Err("invalid rollover inventory path");
            }
            for planned in [&self.state, &self.cache, &self.directory] {
                if other.starts_with(planned) || planned.starts_with(other) {
                    return Err("operator storage overlaps existing publication or exchange");
                }
            }
        }
        Ok(())
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum Phase {
    Ready,
    Scheduled,
    Preparing,
    Publishing,
    Proving,
    Offered,
    Staged,
    Draining,
    AwaitingRetirement,
    Retired,
    Aborted,
    Interrupted,
    Withdrawn,
}

#[derive(Serialize, Deserialize, Clone, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
struct State {
    version: u16,
    plane: RolloverPlane,
    service: String,
    scope: Digest,
    plan: Digest,
    boot: Digest,
    seq: u64,
    generation: u64,
    active_generation: u64,
    checkpoint: Digest,
    offer_lifetime_ms: u64,
    drain_ms: u64,
    phase: Phase,
    paused: bool,
    not_before_ms: Option<u64>,
    offer_expires_ms: Option<u64>,
    #[serde(default)]
    stage_until_ms: Option<u64>,
    drain_until_ms: Option<u64>,
    staged: bool,
    confirmed: bool,
    additional: (u16, u16, u16),
    commit_requested: bool,
    abort_requested: bool,
    forced_retirement: bool,
    emergency: bool,
    /// Failed idempotent exports that the controller still retries.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pending_exports: Option<String>,
}

impl State {
    fn observe(&mut self, view: &View) {
        self.checkpoint = view.checkpoint;
        self.active_generation = view.active.generation;
        if let Some(state) = view.active_handover()
            && state.offer.offer.candidate.generation == self.generation
        {
            self.staged = state.progress.staged == state.progress.required;
            self.confirmed = state.progress.committed == state.progress.required;
            if let Some(decision) = &state.decision
                && let DecisionKind::Commit { drain_until_ms } = decision.decision.kind
            {
                self.drain_until_ms = Some(drain_until_ms);
            }
        } else if let Some(offer) = &view.pending
            && offer.offer.candidate.generation == self.generation
        {
            self.offer_expires_ms = Some(offer.offer.expires_at_ms);
            self.staged = view.staged;
            self.stage_until_ms = view.stage_until_ms;
        }
    }

    /// Older versions could report Retired with a confirmation missing.
    fn settled_retirement(mut self, now: u64) -> bool {
        self.phase == Phase::Retired && self.retirement_ready(now)
    }

    fn same_deployment(&self, next: &Self) -> bool {
        self.version == next.version
            && self.plane == next.plane
            && self.service == next.service
            && self.scope == next.scope
    }
}

pub(super) struct Operator {
    directory: Directory,
    lease: File,
    state: PrivateDirectory,
    cache: PrivateDirectory,
    plan: Plan,
    boot: Digest,
    candidate: bool,
}

impl Operator {
    pub(super) fn open(
        plan: Plan,
        journal: &Journal,
        additional: (u16, u16, u16),
    ) -> Result<Arc<Self>> {
        let view = journal.current()?;
        let next = view.next_generation()?;
        if plan.generation <= 1
            || !(1..=MAX_OFFER_LIFETIME_MS).contains(&plan.offer_lifetime_ms)
            || plan.drain_ms > MAX_OFFER_LIFETIME_MS
            || plan.nickname.is_empty()
            || plan.nickname.len() > 64
            || !plan
                .nickname
                .bytes()
                .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == b'-')
            || (plan.generation != next
                && plan.generation != view.active.generation
                && !view
                    .pending
                    .as_ref()
                    .is_some_and(|p| p.offer.candidate.generation == plan.generation)
                && !view
                    .completed
                    .last()
                    .is_some_and(|c| c.offer.offer.candidate.generation == plan.generation))
        {
            return Err("invalid or stale operator plan");
        }
        let state = PrivateDirectory::open(&plan.state)?;
        let cache = PrivateDirectory::open(&plan.cache)?;
        let raw = PrivateDirectory::open(&plan.directory)?;
        let private = [
            &state,
            &cache,
            &raw,
            journal.directory(),
            journal.authority_directory(),
        ];
        for (index, one) in private.iter().enumerate() {
            for other in &private[..index] {
                let identity = |dir: &PrivateDirectory| {
                    dir.dir
                        .metadata()
                        .map(|m| (m.dev(), m.ino()))
                        .map_err(|_| "operator storage unavailable")
                };
                if one.path.starts_with(&other.path)
                    || other.path.starts_with(&one.path)
                    || identity(one)? == identity(other)?
                {
                    return Err(
                        "operator, authority, journal and publisher storage must be disjoint",
                    );
                }
            }
        }
        let directory = Directory(raw);
        let lease = directory.acquire()?;
        let mut boot = [0; 32];
        aws_lc_rs::rand::fill(&mut boot).map_err(|_| "rollover launch ID unavailable")?;
        let candidate = plan.generation == next && view.pending.is_none();
        let phase = if candidate {
            Phase::Ready
        } else if view.active.generation == plan.generation {
            // Recover only the committed identity. The signed deadline and
            // all required receipts still govern the retirement decision.
            Phase::Draining
        } else if view.pending.is_some() {
            Phase::Interrupted
        } else {
            Phase::Aborted
        };
        let mut initial = State {
            version: VERSION,
            plane: journal.scope().plane,
            service: journal.scope().service.clone(),
            scope: journal.anchor()?,
            plan: digest(&serde_json::to_vec(&plan).map_err(|_| "operator plan unavailable")?),
            boot,
            seq: 0,
            generation: plan.generation,
            active_generation: view.active.generation,
            checkpoint: view.checkpoint,
            offer_lifetime_ms: plan.offer_lifetime_ms,
            drain_ms: plan.drain_ms,
            phase,
            paused: false,
            not_before_ms: None,
            offer_expires_ms: None,
            stage_until_ms: None,
            drain_until_ms: None,
            staged: false,
            confirmed: false,
            additional,
            commit_requested: false,
            abort_requested: false,
            forced_retirement: false,
            emergency: false,
            pending_exports: None,
        };
        initial.observe(&view);
        if phase == Phase::Draining {
            if initial.drain_until_ms.is_none() {
                return Err("supervised recovery lacks the signed retirement deadline");
            }
            initial.retirement_ready(now_ms()?);
        }
        directory.initialize(initial)?;
        Ok(Arc::new(Self {
            directory,
            lease,
            state,
            cache,
            plan,
            boot,
            candidate,
        }))
    }

    pub(super) fn has_candidate(&self) -> bool {
        self.candidate
    }

    pub(super) fn generation(&self) -> u64 {
        self.plan.generation
    }

    pub(super) fn drain_ms(&self) -> u64 {
        self.plan.drain_ms
    }

    pub(super) fn lifetime_ms(&self) -> u64 {
        self.plan.offer_lifetime_ms
    }

    fn server(&self, port: u16, limits: AcceptLimits) -> Result<OnionServerConfig> {
        self.state.still_owned()?;
        self.cache.still_owned()?;
        let mut config = OnionServerConfig::new(&self.plan.state, &self.plan.cache);
        config.virtual_port = port;
        config.nickname = self.plan.nickname.clone();
        config.limits = limits;
        Ok(config)
    }

    /// A crash after Commit needs the same plan and its key, even if the
    /// separate operator-maintained inventory has not been edited yet.
    pub(super) fn recovered(
        &self,
        version: &RouteVersion,
        limits: AcceptLimits,
    ) -> Result<Option<OnionServerConfig>> {
        if self.plan.generation != version.generation {
            return Ok(None);
        }
        let active = locator(version)?;
        let mut config = self.server(active.port(), limits)?;
        config.expected_locator = Some(active);
        if OnionServer::stored_identity(&config).ok().flatten() != config.expected_locator {
            return Err("operator inventory no longer holds the committed identity");
        }
        Ok(Some(config))
    }

    pub(super) fn provision(
        &self,
        manager: &OnionServiceManager,
        turn: OnionCandidateTurn,
        predecessor: &OnionPublication,
        view: &View,
        limits: AcceptLimits,
    ) -> Result<Option<OnionCandidateReservation>> {
        let mut guard = self.lock()?;
        let now = now_ms()?;
        if !self.candidate
            || guard.state.phase != Phase::Scheduled
            || guard.state.not_before_ms.is_none_or(|start| {
                now < start || now >= start.saturating_add(guard.state.offer_lifetime_ms)
            })
            || guard.state.abort_requested
            || guard.state.emergency
            || view.checkpoint != guard.state.checkpoint
            || view.pending.is_some()
            || view.next_generation()? != self.plan.generation
        {
            return Err("operator authorization changed before key generation");
        }
        // A pause during the shared queue or publication wait releases the
        // turn for the other plane without consuming this generation.
        if guard.state.paused {
            return Ok(None);
        }
        let spec = OnionServiceSpec {
            id: predecessor.service_id().clone(),
            plane: predecessor.plane(),
            locator_generation: LocatorGeneration::new(self.plan.generation)
                .map_err(|_| "invalid candidate generation")?,
            config: self.server(predecessor.locator().port(), limits)?,
        };
        let high_water =
            LocatorGeneration::new(self.plan.generation - 1).map_err(|_| "invalid high-water")?;
        // Cross-process consent is committed before the inventory mutex
        // reserves resources and creates the first bytes of the key.
        guard.state.phase = Phase::Preparing;
        guard.save()?;
        manager
            .provision_candidate_with_turn(turn, predecessor, high_water, spec)
            .map(Some)
            .map_err(|_| "candidate key could not be provisioned under its resource reservation")
    }
}
