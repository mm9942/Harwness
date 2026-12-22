//! The gateway's existing supervised event wake calls this synchronous lane.
//! One bounded attempt per instance. The worker lock survives model I/O, but
//! no writer, source, policy, roster, catalog or epoch guard does.

use std::{
    fs::File,
    num::NonZeroU64,
    os::unix::fs::MetadataExt as _,
    path::{Path, PathBuf},
    sync::Arc,
};

use harw_local_host::build_personal_uia_composer;
use harw_protocol::uia::AssistantInstanceRef;
use harw_runtime::{ModelSource, SecretResolver, personal_persona::PersonalPersonaOverrides};
use harw_session_host::{
    AssistantInteractionCheck, AssistantInteractionHorizon, HostError, SessionHost,
    uia_catalog::PersonalUiaRecord,
};
use harw_types::ContentDigest;
use jiff::Timestamp;
use zeroize::Zeroizing;

use crate::{
    personal_uia_grant::Target,
    personal_uia_provision::{STORE, open_private},
    personal_uia_recall::ProcessorRoutePolicy,
    session_serve_remote::personal_uia::load_profile,
};

use super::{
    authority::{self, Evidence},
    owner,
    policy::{Authorization, CONVERSATION_GAP, Outbox, State, Suppression},
    storage::{self, Transaction},
};

pub(crate) fn tick(
    home: &Path,
    host: &SessionHost,
    remote_dir: &Path,
    instances: &[AssistantInstanceRef],
) -> Result<(), String> {
    let unavailable = || "Personal-UIA-Kontakt konnte nicht geprüft werden.".to_owned();
    if instances.len() > harw_protocol::uia::MAX_PROFILE_ASSISTANTS
        || !host.persistent_uia_history_available()
    {
        return Err(unavailable());
    }
    let remote = open_private(remote_dir).map_err(|_| unavailable())?;
    let profile = load_profile(&remote).map_err(|_| unavailable())?;
    let root = open_private(&remote_dir.join(STORE)).map_err(|_| unavailable())?;
    let mut failed = false;
    for instance in instances {
        if !host.admits_owner_epoch(instance.coordinator.epoch) {
            return Err(unavailable());
        }
        let event = profile
            .slot(&instance.key)
            .ok_or(HostError::Revoked)
            .and_then(|slot| slot.open_root(&root, &instance.key))
            .and_then(|dir| advance(home, host, remote_dir, instance, &dir));
        // Transient writer contention defers an unclaimed occurrence. Never
        // log event IDs, device identifiers, model output or owner data.
        if !matches!(event, Ok(()) | Err(HostError::Busy(_))) {
            failed = true;
        }
    }
    if failed { Err(unavailable()) } else { Ok(()) }
}

fn advance(
    home: &Path,
    host: &SessionHost,
    remote: &Path,
    instance: &AssistantInstanceRef,
    dir: &File,
) -> Result<(), HostError> {
    let preview = storage::read::<Outbox>(dir, &instance.key)?;
    if !preview
        .events
        .iter()
        .any(|e| e.in_flight() || e.state.cancellable())
    {
        return Ok(());
    }
    let _worker = storage::exclusive(dir, ".outreach-driver.lock")?;
    let Some((occurrence, authorized, publishing)) = select(host, instance, dir)? else {
        return Ok(());
    };
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let target = runtime.block_on(Target::open(
        home,
        &authorized.device,
        Some(instance.key.instance_id.as_str()),
    ));
    let Ok(target) = target else {
        // The authorized device may have disappeared while queued. No
        // inference or substitution of another device is permitted.
        if !publishing {
            suppress(
                host,
                instance,
                dir,
                occurrence,
                Suppression::AuthorizationChanged,
            )?;
        }
        return Err(HostError::Revoked);
    };
    if target.remote_dir() != remote || &target.record().instance != &instance.key {
        return Err(HostError::Revoked);
    }
    let pinned = dir.metadata()?;
    let attempt = Arc::new(Attempt {
        home: home.to_owned(),
        host: host.clone(),
        instance: instance.clone(),
        target,
        directory: (pinned.dev(), pinned.ino()),
        occurrence,
        authorized,
    });
    if publishing {
        return attempt.reconcile();
    }

    let prepared = match attempt.prepare() {
        Ok(Some(prepared)) => prepared,
        Ok(None) => return Ok(()),
        Err(HostError::Revoked | HostError::NotFound | HostError::Denied(_)) => {
            return suppress(
                host,
                instance,
                dir,
                occurrence,
                Suppression::AuthorizationChanged,
            );
        }
        Err(other) => return Err(other),
    };
    let outcome = match runtime.block_on(attempt.compose(&prepared)) {
        Ok(Some(text)) => attempt.publish(&prepared.horizon, &text),
        Ok(None) => suppress(host, instance, dir, occurrence, Suppression::NoOpening),
        Err(error) => Err(error),
    };
    if outcome.is_err() {
        // Only a composing row can be suppressed here. A publishing row may
        // already be durable in chat and must be reconciled on the next wake.
        suppress(host, instance, dir, occurrence, Suppression::Uncertain)?;
    }
    outcome
}

fn select(
    host: &SessionHost,
    instance: &AssistantInstanceRef,
    dir: &File,
) -> Result<Option<(ContentDigest, Authorization, bool)>, HostError> {
    let mut store = Transaction::<Outbox>::begin(dir, &instance.key)?;
    let now = Timestamp::now();
    if store.data.recover(now) {
        host.with_live_catalog_epoch(instance.coordinator.epoch, || store.save())
            .ok_or(HostError::Revoked)??;
    }
    if let Some(event) = store
        .data
        .events
        .iter()
        .find(|row| matches!(row.state, State::Publishing { .. }))
    {
        return Ok(Some((event.occurrence, event.authorization.clone(), true)));
    }
    for event in &store.data.events {
        if store.data.permitted(event, now)? {
            return Ok(Some((event.occurrence, event.authorization.clone(), false)));
        }
    }
    Ok(None)
}

fn suppress(
    host: &SessionHost,
    instance: &AssistantInstanceRef,
    dir: &File,
    occurrence: ContentDigest,
    reason: Suppression,
) -> Result<(), HostError> {
    let mut store = Transaction::<Outbox>::begin(dir, &instance.key)?;
    let index = store.data.index(occurrence)?;
    let row = &mut store.data.events[index];
    if row.state.cancellable() {
        row.suppress(reason);
        host.with_live_catalog_epoch(instance.coordinator.epoch, || store.save())
            .ok_or(HostError::Revoked)??;
    }
    Ok(())
}

struct Attempt {
    home: PathBuf,
    host: SessionHost,
    instance: AssistantInstanceRef,
    target: Target,
    directory: (u64, u64),
    occurrence: ContentDigest,
    authorized: Authorization,
}

struct Prepared {
    horizon: AssistantInteractionHorizon,
    persona: PersonalPersonaOverrides,
    text: Zeroizing<String>,
}

impl Attempt {
    fn check(&self) -> AssistantInteractionCheck<'_> {
        AssistantInteractionCheck {
            instance: &self.instance,
            record: self.target.record(),
            member: self.target.member(),
            grant_revision: self.authorized.send_revision,
            grant_expiry: self.authorized.send_expires_at,
            occurrence: self.occurrence,
        }
    }

    fn require_target(
        &self,
        dir: &File,
        record: &PersonalUiaRecord,
        epoch: NonZeroU64,
    ) -> Result<(), HostError> {
        let metadata = dir.metadata()?;
        if self.directory != (metadata.dev(), metadata.ino())
            || epoch != self.instance.coordinator.epoch
            || !self.host.admits_owner_epoch(epoch)
            || !record.is_active()
            || !record.lifecycle.visible_at(epoch)
            || !crate::personal_uia_lifecycle::hosted_here(&self.home, record)
            || record.instance != self.instance.key
            || record.coordinator_node != self.instance.coordinator.node
            || record.coordinator_key != self.instance.coordinator.key_fingerprint
            || owner(record, self.target.member())? != self.authorized.owner
            || harw_home::active_profile_name(&self.home) != self.target.profile_name()
        {
            return Err(HostError::Revoked);
        }
        Ok(())
    }

    fn guarded<T>(
        &self,
        expected: State,
        apply: impl FnOnce(Evidence<'_>, &mut Transaction<'_, Outbox>, usize) -> Result<T, HostError>,
    ) -> Result<T, HostError> {
        self.target
            .with_current_work_directory_at_live_epoch(|dir, _, record, epoch| {
                self.require_target(dir, record, epoch)?;
                authority::with_evidence(
                    &self.home,
                    &self.target,
                    dir,
                    record,
                    &self.authorized.topic,
                    |input| {
                        if input.authorization != self.authorized {
                            return Err(HostError::Revoked);
                        }
                        let mut store = Transaction::<Outbox>::begin(dir, &self.instance.key)?;
                        let index = store.data.index(self.occurrence)?;
                        let event = &store.data.events[index];
                        if event.authorization != self.authorized
                            || event.state != expected
                            || !store.data.permitted(event, Timestamp::now())?
                        {
                            return Err(HostError::Revoked);
                        }
                        apply(input, &mut store, index)
                    },
                )
            })
    }

    fn composing(&self) -> State {
        State::Composing {
            epoch: self.instance.coordinator.epoch,
        }
    }

    fn prepare(&self) -> Result<Option<Prepared>, HostError> {
        self.guarded(State::Queued, |input, store, index| {
            let horizon = self
                .host
                .inspect_persistent_uia_interaction(&self.check())?;
            let now = Timestamp::now();
            let event = &mut store.data.events[index];
            if horizon.receipt.is_some() {
                // This earlier canonical item forbids another attempt. Only a
                // durable Publishing intent proves the exact processor, grant
                // and body digest needed to associate a receipt with a row.
                event.suppress(Suppression::AlreadyPublished);
            } else if !horizon.available() {
                event.suppress(Suppression::Unanswered);
            } else if horizon
                .last_activity
                .is_some_and(|last| last > event.created_at)
            {
                event.suppress(Suppression::ConversationChanged);
            } else if horizon
                .last_activity
                .is_some_and(|last| now.duration_since(last) < CONVERSATION_GAP)
            {
                return Ok(None);
            } else {
                event.attempted_at = Some(now);
                event.state = self.composing();
                store.save()?;
                return Ok(Some(Prepared {
                    horizon,
                    persona: input.persona.clone(),
                    text: Zeroizing::new(input.text.to_owned()),
                }));
            }
            store.save()?;
            Ok(None)
        })
    }

    fn still_current(&self, expected: &AssistantInteractionHorizon) -> bool {
        self.guarded(self.composing(), |_, store, index| {
            let current = self
                .host
                .inspect_persistent_uia_interaction(&self.check())?;
            if &current != expected
                || !store
                    .data
                    .permitted(&store.data.events[index], Timestamp::now())?
            {
                return Err(HostError::Revoked);
            }
            Ok(())
        })
        .is_ok()
    }

    async fn compose(self: &Arc<Self>, prepared: &Prepared) -> Result<Option<String>, HostError> {
        let record = self.target.record();
        let route = record.model_route.as_ref().ok_or(HostError::Revoked)?;
        let profile = harw_home::profile_dir(&self.home, self.target.profile_name())
            .map_err(|_| HostError::Revoked)?;
        let processor = ProcessorRoutePolicy::new(&self.home, &profile)?;
        let config = processor.load()?;
        let resolver = crate::secret_store::open_personal_uia_secret_resolver(
            &self.home,
            &config,
            &route.provider,
        )
        .map_err(|_| HostError::Revoked)?
        .map(|r| Arc::new(r) as Arc<dyn SecretResolver + Send + Sync>);
        let mut composer = build_personal_uia_composer(
            &self.instance,
            record,
            processor.spec().clone(),
            ModelSource::Configured,
            resolver,
        )
        .map_err(|_| HostError::Revoked)?;
        let attempt = Arc::clone(self);
        let horizon = prepared.horizon.clone();
        let check = Arc::new(move || attempt.still_current(&horizon));
        composer
            .compose_personal_interaction(
                &self.authorized.processor,
                &prepared.persona,
                self.authorized.persona_digest,
                &prepared.text,
                check,
            )
            .await
            .map_err(|_| HostError::Revoked)
    }

    fn publish(&self, expected: &AssistantInteractionHorizon, text: &str) -> Result<(), HostError> {
        self.guarded(self.composing(), |_, store, index| {
            let deadline = store.data.events[index]
                .timing
                .write_deadline(Timestamp::now())?;
            store.data.events[index].state = State::Publishing {
                epoch: self.instance.coordinator.epoch,
                text_digest: ContentDigest::of(text.as_bytes()),
            };
            // Serialize intent -> canonical append -> receipt. Policy mutations
            // cannot pass this lock until success or an uncertain outcome.
            store.save()?;
            let receipt = self.host.publish_persistent_uia_interaction(
                &self.check(),
                expected,
                text,
                deadline,
            )?;
            store.data.events[index].reconcile(self.target.record(), Some(receipt))?;
            store.save()
        })
    }

    fn reconcile(&self) -> Result<(), HostError> {
        // The fact may already be gone. Recovery inspects only the exact
        // message receipt under current conversation authority, never the
        // old prompt, model or evidence. There is no append on this path.
        self.target
            .with_current_work_directory_at_live_epoch(|dir, _, record, epoch| {
                self.require_target(dir, record, epoch)?;
                let send = self.target.current_send_grant()?;
                self.target
                    .with_current_work_grant(epoch, send.revision, send.expires_at, || {
                        let mut store = Transaction::<Outbox>::begin(dir, &record.instance)?;
                        let index = store.data.index(self.occurrence)?;
                        let event = &mut store.data.events[index];
                        let check = AssistantInteractionCheck {
                            grant_revision: send.revision,
                            grant_expiry: send.expires_at,
                            ..self.check()
                        };
                        let horizon = self.host.inspect_persistent_uia_interaction(&check)?;
                        event.reconcile(record, horizon.receipt)?;
                        store.save()
                    })
            })
    }
}
