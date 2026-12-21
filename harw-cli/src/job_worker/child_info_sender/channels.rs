//! Independently selected, fixed operations for a live worker attempt.
//! Persist the reservation before sending. Recovery may query only the
//! original receipt named by a separate local and remote permission.
use std::{
    collections::HashMap, ffi::OsStr, os::fd::AsFd as _, path::Path, sync::Arc, time::Duration,
};

use harw_core::admission::{IdempotencyKey, idempotent_work_id};
use harw_fsutil::{
    AtomicWriteOptions, AtomicWriteOutcome, atomic::write_atomic_at_checked, open_dir_nofollow,
};
use harw_protocol::internal_probe::runtime::{
    CHUNK_BYTES, MAX_EVENTS, MAX_REQUESTS, Observation, Permit, Request, ResultBody, Route, Stage,
};
use harw_session_remote::{
    ConnectCancellation,
    endpoint_credentials::{AttemptEndpoints, EndpointUse},
    internal_probe::{AttemptChannel, InternalProbeDialer},
};
use harw_types::{ApprovalActor, ChannelId, ContentDigest, PeerId, TenantId, WorkspaceId};
use tokio::{sync::oneshot, task::JoinHandle};
use zeroize::Zeroizing;

use super::{
    Grant, MAX_CONFIG_BYTES, Pin, RECOVERY_INTERVAL, REQUEST_TIMEOUT, Route as Transport, Sender,
    private_directory,
};
use crate::session_listener::attempt_journal::{Journal, Manifest, observation};

pub(super) struct Outbound {
    pin: Pin,
    book: Journal,
    received: Option<(u64, u64)>,
}

impl Outbound {
    pub(super) fn load(
        path: &Path,
        grant: &Grant,
        context: ContentDigest,
        job_root: &Path,
    ) -> Option<Self> {
        private_directory(path.parent()?)?;
        let (pin, raw) = Pin::read(path, MAX_CONFIG_BYTES)?;
        let manifest: Manifest = toml::from_str(std::str::from_utf8(&raw).ok()?).ok()?;
        let policy = &manifest.policy;
        if policy.worker()
            || policy.child != grant.sender.session
            || policy.parent != grant.recipient.session
            || policy.work_id.as_str() != grant.work_id
            || policy.attempt != grant.attempt
            || policy.owner_epoch != grant.owner_epoch
            || policy.lease_commitment != grant.lease_commitment
            || policy.runtime != grant.runtime
            || policy.valid_until_ms > grant.valid_until_ms
            || manifest.directory == job_root
            || manifest.directory == grant.outbox
            || manifest.directory == grant.outbound_directory
            || !pin.current()
        {
            return None;
        }
        let received = if policy
            .grants
            .iter()
            .any(|grant| matches!(grant, Permit::ReadArtifact { .. }))
        {
            Some(private_directory(&manifest.directory.join("received"))?)
        } else {
            None
        };
        let book = Journal::mount(manifest, context, true, job_root)?;
        Some(Self {
            pin,
            book,
            received,
        })
    }

    fn current(&self, sender: &Sender, stop: &ConnectCancellation) -> Option<u64> {
        if stop.is_cancelled()
            || !self.pin.current()
            || !self.book.current()
            || !sender.policy.current()
        {
            return None;
        }
        sender
            .policy
            .time()
            .filter(|now| *now < self.book.policy.valid_until_ms.get())
    }

    fn pending(&self, permit: &Permit) -> Option<Request> {
        let Permit::Reconcile { subject } = permit else {
            return None;
        };
        let request = self
            .book
            .policy
            .request(self.book.scope, subject.get() as usize - 1, 0)?;
        let row = self.book.lookup(&request)??;
        (matches!(
            row.stage,
            Stage::Queued | Stage::Admitted | Stage::Uncertain
        ) || (row.stage == Stage::Delivered && request.route == Route::AgentMessages))
            .then_some(request)
    }

    pub(super) fn has_pending(&self) -> bool {
        self.book
            .policy
            .grants
            .iter()
            .any(|p| self.pending(p).is_some())
    }

    fn valid_observation(&self, grant: &Grant, subject: &Request, row: &Observation) -> bool {
        if row.operation != subject.operation || !self.book.policy.admits(self.book.scope, subject)
        {
            return false;
        }
        let empty = row.evidence.is_none() && row.work.is_none() && row.choice.is_none();
        if row.stage == Stage::Admitted {
            return empty;
        }
        let bound = |expected| {
            row.stage == Stage::Consumed
                && row.evidence == Some(expected)
                && row.work.is_none()
                && row.choice.is_none()
        };
        match &self.book.policy.grants[subject.sequence.get() as usize - 1] {
            Permit::InspectPeer => bound(grant.recipient.credential),
            Permit::InspectLineage => bound(grant.lease_commitment),
            Permit::AskParent { choices, .. } => match row.stage {
                Stage::Delivered | Stage::Expired | Stage::Declined => empty,
                Stage::Consumed => {
                    row.evidence.is_none()
                        && row.work.is_none()
                        && row
                            .choice
                            .is_some_and(|choice| (choice as usize) < choices.len())
                }
                _ => false,
            },
            Permit::HandoffDigest { result } => {
                row.stage == Stage::Delivered
                    && row.evidence == Some(*result)
                    && row.work.is_none()
                    && row.choice.is_none()
            }
            Permit::VerifyArtifact { artifact, bytes } => {
                if row.stage == Stage::Declined {
                    return empty;
                }
                let (Ok(tenant), Ok(workspace), Ok(key)) = (
                    TenantId::try_from_str(&grant.tenant),
                    WorkspaceId::try_from_str(&grant.workspace),
                    IdempotencyKey::parse(&subject.operation.to_string()),
                ) else {
                    return false;
                };
                let actor = ApprovalActor::ChannelPeer {
                    channel: ChannelId::from_str("agent-internal-artifact-v1"),
                    peer: PeerId::from_str(grant.sender.credential.to_string()),
                };
                row.stage == Stage::Consumed
                    && row.evidence == Some(*artifact)
                    && row.choice.is_none()
                    && row.work.as_ref().is_some_and(|proof| {
                        proof.id == idempotent_work_id(&tenant, &workspace, &actor, &key)
                            && proof.verified_bytes == *bytes
                            && proof.attempt.get() == 1
                            && proof.lease_epoch.get() == 1
                            && proof.lease_commitment.as_bytes() != &[0; 32]
                    })
            }
            _ => false,
        }
    }

    fn valid_page(&self, after: u64, body: &ResultBody) -> bool {
        match body {
            ResultBody::Gap {
                first_retained,
                through,
            } => after > *through || after.saturating_add(1) < *first_retained,
            ResultBody::Events { through, events } => {
                *through >= after
                    && events.len() as u64 == (*through - after).min(MAX_EVENTS as u64)
                    && events.iter().enumerate().all(|(i, event)| {
                        event.cursor == after + (i + 1) as u64
                            && event.stage != Stage::Queued
                            && self
                                .book
                                .policy
                                .grants
                                .iter()
                                .enumerate()
                                .any(|(index, grant)| {
                                    !matches!(
                                        grant,
                                        Permit::ReadEvents { .. }
                                            | Permit::Reconcile { .. }
                                            | Permit::ReadArtifact { .. }
                                    ) && self
                                        .book
                                        .policy
                                        .request(self.book.scope, index, 0)
                                        .is_some_and(|command| command.operation == event.operation)
                                })
                    })
            }
            _ => false,
        }
    }

    fn publish_artifact(
        &self,
        digest: ContentDigest,
        bytes: &[u8],
        current: &dyn Fn() -> bool,
    ) -> Option<()> {
        let directory = self.book.directory.join("received");
        let expected = self.received?;
        let dir = open_dir_nofollow(&directory).ok()?;
        let metadata = std::fs::File::from(dir);
        use std::os::unix::fs::MetadataExt as _;
        let data = metadata.metadata().ok()?;
        if (data.dev(), data.ino()) != expected
            || private_directory(&directory)? != expected
            || !current()
            || ContentDigest::of(bytes) != digest
        {
            return None;
        }
        let result = write_atomic_at_checked(
            metadata.as_fd(),
            OsStr::new(&digest.to_string()),
            bytes,
            AtomicWriteOptions::private(),
            || {
                if current() && private_directory(&directory) == Some(expected) {
                    Ok(())
                } else {
                    Err(std::io::ErrorKind::PermissionDenied.into())
                }
            },
        )
        .ok()?;
        (!matches!(result, AtomicWriteOutcome::DurabilityUncertain(_))).then_some(())
    }

    async fn operation(
        &self,
        sender: &Sender,
        stop: &ConnectCancellation,
        streams: &mut HashMap<Route, AttemptChannel>,
        index: usize,
    ) -> Option<()> {
        let permit = self.book.policy.grants.get(index)?;
        let command = self.book.policy.request(self.book.scope, index, 0)?;
        let subject = match permit {
            Permit::Reconcile { .. } => self.pending(permit)?,
            _ if self.book.lookup(&command)?.is_none() => command,
            _ => return None,
        };
        let Transport::Direct(target) = &sender.route else {
            return None;
        };
        let now = self.current(sender, stop)?;
        let (runtime, owner) =
            sender
                .credentials
                .resolve_for(&sender.policy.grant, now, EndpointUse::Direct)?;
        let endpoints = AttemptEndpoints {
            runtime: &runtime,
            owner: &owner,
            signer: &sender.credentials.signer,
        };
        if streams
            .get(&command.route)
            .is_some_and(|stream| stream.binding().is_none())
        {
            streams.remove(&command.route);
        }
        let stream = match streams.entry(command.route) {
            std::collections::hash_map::Entry::Occupied(entry) => entry.into_mut(),
            std::collections::hash_map::Entry::Vacant(entry) => {
                let stream = AttemptChannel::open(
                    &InternalProbeDialer::Onion(&sender.onion),
                    target,
                    &sender.local,
                    command.scope,
                    command.route,
                    REQUEST_TIMEOUT,
                    stop,
                )
                .await
                .ok()?;
                entry.insert(stream)
            }
        };
        let current = || self.current(sender, stop);
        let admitted = || current().is_some();
        if subject == command {
            sender
                .policy
                .with_lease(|| self.book.begin(&command, &admitted))??;
        }
        let mut next = command;
        let mut assembled = Zeroizing::new(Vec::new());
        loop {
            let response = match stream.send(next, &endpoints, current).await {
                Ok(reply) => reply,
                Err(_) => {
                    streams.remove(&command.route);
                    return None;
                }
            };
            let mut row = observation(&subject, Stage::Consumed);
            match (permit, response.body) {
                (
                    Permit::ReadArtifact { artifact, bytes },
                    ResultBody::Chunk {
                        artifact: digest,
                        bytes: length,
                        base64,
                    },
                ) if *artifact == digest
                    && *bytes == length
                    && assembled.len() == next.offset as usize =>
                {
                    let block =
                        Zeroizing::new(data_encoding::BASE64.decode(base64.as_bytes()).ok()?);
                    let total = bytes.get() as usize;
                    if block.len() != (total - assembled.len()).min(CHUNK_BYTES) {
                        return None;
                    }
                    assembled.extend_from_slice(&block);
                    if assembled.len() < total {
                        next = self.book.policy.request(
                            self.book.scope,
                            index,
                            assembled.len().try_into().ok()?,
                        )?;
                        continue;
                    }
                    sender
                        .policy
                        .with_lease(|| self.publish_artifact(digest, &assembled, &admitted))??;
                    row.evidence = Some(digest);
                }
                (Permit::ReadEvents { after }, page) if self.valid_page(*after, &page) => {
                    row.evidence = Some(
                        sender
                            .policy
                            .with_lease(|| self.book.archive_page(&subject, &page, &admitted))??,
                    );
                }
                (_, ResultBody::Receipt { observation })
                    if self.valid_observation(&sender.policy.grant, &subject, &observation) =>
                {
                    row = observation;
                }
                // A missing receipt is not a negative acknowledgement. Keep
                // the original reservation for a future approved lookup.
                _ => return None,
            }
            sender
                .policy
                .with_lease(|| self.book.record(&subject, row, &admitted))??;
            return Some(());
        }
    }
}

pub(super) struct Completion {
    result: oneshot::Sender<ContentDigest>,
    task: JoinHandle<()>,
}

impl Completion {
    /// Only the commitment to the persisted result reaches the dispatcher.
    /// A fast local model must not routinely cancel an already enrolled
    /// operation in flight. Never spend the lease's commit safety margin.
    pub(super) async fn finish(self, text: &str, remaining: Duration) {
        if remaining.is_zero() {
            return;
        }
        let _ = self.result.send(ContentDigest::of(text.as_bytes()));
        let _ = tokio::time::timeout(remaining.min(REQUEST_TIMEOUT * 2), self.task).await;
    }
}

pub(super) fn start(
    sender: Arc<Sender>,
    stop: ConnectCancellation,
    recovery_only: bool,
) -> Option<Completion> {
    let channel = sender.channels.as_ref()?;
    let mut handoff = channel
        .book
        .policy
        .grants
        .iter()
        .enumerate()
        .find_map(|(index, grant)| match grant {
            Permit::HandoffDigest { result } if !recovery_only => Some((index, *result)),
            _ => None,
        });
    let (result, mut finished) = oneshot::channel::<ContentDigest>();
    let task = tokio::spawn(async move {
        let Some(channel) = &sender.channels else {
            return;
        };
        // One dispatcher serializes local reservations for this claim.
        // Each independently authorized route still owns a separate stream.
        let mut streams = HashMap::new();
        if !recovery_only {
            for (index, permit) in channel.book.policy.grants.iter().enumerate() {
                if matches!(
                    permit,
                    Permit::HandoffDigest { .. } | Permit::Reconcile { .. }
                ) {
                    continue;
                }
                if channel.current(&sender, &stop).is_none() {
                    return;
                }
                let _ = channel.operation(&sender, &stop, &mut streams, index).await;
            }
        }
        let mut remaining = MAX_REQUESTS;
        loop {
            let polling = remaining > 0 && channel.has_pending();
            if (!polling && handoff.is_none()) || channel.current(&sender, &stop).is_none() {
                return;
            }
            tokio::select! {
                biased;
                () = stop.cancelled() => return,
                actual = &mut finished, if handoff.is_some() => {
                    let Some((index, expected)) = handoff.take() else { return };
                    if actual.ok() == Some(expected) {
                        let _ = channel.operation(&sender, &stop, &mut streams, index).await;
                    }
                    // Receipt lookups for the final result have their own
                    // bounded window even after an earlier question timed out.
                    remaining = MAX_REQUESTS;
                }
                () = tokio::time::sleep(RECOVERY_INTERVAL), if polling => {
                    remaining -= 1;
                    for (index, permit) in channel.book.policy.grants.iter().enumerate() {
                        if channel.pending(permit).is_some() {
                            let _ = channel.operation(&sender, &stop, &mut streams, index).await;
                        }
                    }
                }
            }
        }
    });
    Some(Completion { result, task })
}
