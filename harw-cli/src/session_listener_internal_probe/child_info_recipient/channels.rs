//! Direct endpoint policy for a selected parent/child attempt. This does
//! not mount on a broker, a receipt-only route, or a static service pin.
use std::{io::Read as _, path::Path, sync::Arc, time::Duration};

use harw_core::child_comms::{AttemptQuestion, PARENT_QUESTION_TIMEOUT};
use harw_job_runtime::{JobKind, StoredJob};
use harw_node_listener::internal_probe::InternalPeerAdmission;
use harw_protocol::internal_probe::runtime::{
    CHUNK_BYTES, Observation, Permit, Reply, Request, ResultBody, Route, Signed, Stage,
};
use harw_session_driver::HarwCoreRuntime;
use harw_session_remote::endpoint_credentials::AttemptEndpoints;
use harw_session_store::JobStore;
use harw_types::ContentDigest;
use jiff::Timestamp;
use zeroize::Zeroizing;

use super::super::{ConfigPin, MAX_CONFIG, owned_directory};
use super::{ChildInfoOwner, Grant, Role, direct::DirectRecipient};
use crate::session_listener::attempt_journal::{Journal, Manifest, observation};

#[path = "channels/work.rs"]
mod work;
#[path = "channels/worker.rs"]
mod worker;

const UNAVAILABLE: &str = "The independently approved attempt channel is unavailable.";

pub(in crate::session_listener::internal_probe) struct Channels {
    pin: ConfigPin,
    journal: Journal,
    core: Arc<HarwCoreRuntime>,
    parent_jobs: JobStore,
    commitment: ContentDigest,
}

impl Channels {
    pub(in crate::session_listener::internal_probe) fn load(
        path: &Path,
        grant: &Grant,
        core: Arc<HarwCoreRuntime>,
        job_root: &Path,
        commitment: ContentDigest,
    ) -> Result<Self, String> {
        owned_directory(path.parent().ok_or(UNAVAILABLE)?)?;
        let pin = ConfigPin::open(path)?;
        let mut bytes = Zeroizing::new(Vec::new());
        (&pin.file)
            .take(MAX_CONFIG + 1)
            .read_to_end(&mut bytes)
            .map_err(|_| UNAVAILABLE)?;
        let manifest: Manifest =
            toml::from_str(std::str::from_utf8(&bytes).map_err(|_| UNAVAILABLE)?)
                .map_err(|_| UNAVAILABLE)?;
        let policy = &manifest.policy;
        if !matches!(grant.recipient.role, Role::Owner)
            || !grant.matches_work()
            || !pin.current()
            || bytes.len() as u64 > MAX_CONFIG
            || policy.root != grant.root
            || policy.child != grant.sender.session
            || policy.parent != grant.recipient.session
            || policy.work_id.as_str() != grant.work_id
            || policy.attempt != grant.attempt
            || policy.owner_epoch != grant.owner_epoch
            || policy.lease_commitment != commitment
            || policy.valid_until_ms > grant.valid_until_ms
            || manifest.directory == job_root
            || manifest.directory == grant.journal
        {
            return Err(UNAVAILABLE.into());
        }
        let context = grant.context().commitment().map_err(|_| UNAVAILABLE)?;
        let parent_jobs = JobStore::new(job_root);
        let journal =
            Journal::mount(manifest, context, false, parent_jobs.root()).ok_or(UNAVAILABLE)?;
        Ok(Self {
            pin,
            journal,
            core,
            parent_jobs,
            commitment,
        })
    }

    fn parent(&self, grant: &Grant) -> Option<StoredJob> {
        let job = self.parent_jobs.get(&self.journal.policy.work_id).ok()?;
        if job.job.kind != JobKind::Worker
            || job.scope.tenant().as_str() != grant.tenant
            || job.scope.workspace().as_str() != grant.workspace
            || !job.admits_endpoint_attempt(
                grant.attempt.get(),
                grant.grant_revision.get(),
                self.commitment,
                Timestamp::now(),
            )
        {
            return None;
        }
        Some(job)
    }

    fn live(&self) -> bool {
        let policy = &self.journal.policy;
        self.pin.current()
            && self.journal.current()
            && self
                .core
                .admits_sealed_child_info(&policy.root, &policy.child, &policy.parent)
    }

    pub(super) fn allows(&self, route: Route) -> bool {
        self.live()
            && self
                .journal
                .policy
                .grants
                .iter()
                .any(|grant| grant.route() == route)
    }

    fn object(&self, digest: ContentDigest, expected: u32) -> Option<Zeroizing<Vec<u8>>> {
        let root = self.journal.directory.join("artifacts");
        owned_directory(&root).ok()?;
        let pin = ConfigPin::open(&root.join(digest.to_string())).ok()?;
        let mut bytes = Zeroizing::new(Vec::new());
        (&pin.file)
            .take(u64::from(expected) + 1)
            .read_to_end(&mut bytes)
            .ok()?;
        (bytes.len() == expected as usize && pin.current() && ContentDigest::of(&bytes) == digest)
            .then_some(bytes)
    }

    fn process(
        &self,
        grant: &Grant,
        command: Request,
        current: &dyn Fn() -> bool,
    ) -> Option<(ResultBody, Option<AttemptQuestion>)> {
        let book = &self.journal;
        if !book.policy.admits(book.scope, &command) || !current() {
            return None;
        }
        let permit = book
            .policy
            .grants
            .get(command.sequence.get() as usize - 1)?;
        if book.policy.worker() {
            let proof = worker::operation(self, grant, command, current)?;
            return Some((ResultBody::Receipt { observation: proof }, None));
        }
        match permit {
            Permit::ReadEvents { after } => return Some((book.page(*after)?, None)),
            Permit::Reconcile { subject } => {
                let selected = book
                    .policy
                    .request(book.scope, subject.get() as usize - 1, 0)?;
                let mut existing = book.lookup(&selected)?;
                if selected.route == Route::WorkControl
                    && existing
                        .as_ref()
                        .is_some_and(|row| row.stage == Stage::Admitted)
                    && let Some(proof) = work::recover(self, grant, selected)
                {
                    existing = Some(book.record(&selected, proof, current)?);
                }
                let body = existing.map_or(ResultBody::Unknown, |observation| {
                    ResultBody::Receipt { observation }
                });
                return Some((body, None));
            }
            Permit::ReadArtifact { artifact, bytes } => {
                let data = self.object(*artifact, bytes.get())?;
                let start = command.offset as usize;
                let end = (start + CHUNK_BYTES).min(data.len());
                let base64 = data_encoding::BASE64.encode(data.get(start..end)?);
                return Some((
                    ResultBody::Chunk {
                        artifact: *artifact,
                        bytes: *bytes,
                        base64,
                    },
                    None,
                ));
            }
            _ => {}
        }
        if let Some(prior) = book.lookup(&command)? {
            // Admitted may be the last durable boundary before a crash.
            // Never repeat the original effect to manufacture an ACK.
            return Some((ResultBody::Receipt { observation: prior }, None));
        }
        let mut row = book.begin(&command, current)?;
        if !current() {
            return None;
        }
        let mut waiter = None;
        match permit {
            Permit::InspectPeer => {
                row.stage = Stage::Consumed;
                row.evidence = Some(grant.recipient.credential);
            }
            Permit::InspectLineage => {
                row.stage = Stage::Consumed;
                row.evidence = Some(self.commitment);
            }
            Permit::AskParent { question, .. } => {
                waiter = self.core.begin_attempt_question(
                    &grant.root,
                    &grant.sender.session,
                    &grant.recipient.session,
                    question,
                );
                row.stage = if waiter.is_some() {
                    Stage::Delivered
                } else {
                    Stage::Declined
                };
            }
            Permit::HandoffDigest { result } => {
                // Receipt for this exact operator-selected output digest.
                // No child prose enters the owner's instructions or transcript.
                row.stage = Stage::Delivered;
                row.evidence = Some(*result);
            }
            Permit::VerifyArtifact { artifact, bytes } => {
                row = work::verify(self, grant, command, *artifact, *bytes, current)?;
            }
            _ => return None,
        }
        let result = book.record(&command, row, current)?;
        Some((
            ResultBody::Receipt {
                observation: result,
            },
            waiter,
        ))
    }
}

pub(super) fn handle<O: ChildInfoOwner>(
    receiver: Arc<DirectRecipient<O>>,
    peer: InternalPeerAdmission,
    signed: Signed<Request>,
) -> Option<Signed<Reply>> {
    let channel = receiver.owner.channels()?;
    let request = signed.payload;
    let now = receiver.time()?;
    let (sender, recipient) = receiver.keys.resolve(&receiver.grant, now).ok()?;
    let endpoints = AttemptEndpoints {
        runtime: &sender,
        owner: &recipient,
        signer: &receiver.keys.signer,
    };
    if !endpoints.verifies_request(peer.channel(), now, &signed) {
        return None;
    }
    let deadline = sender
        .valid_until_ms()
        .min(recipient.valid_until_ms())
        .min(request.valid_until_ms.get());
    let current = || {
        #[cfg(feature = "eop-dual-plane")]
        if channel.journal.policy.worker() && !worker::current(channel, &receiver.grant) {
            return false;
        }
        receiver.time().is_some_and(|now| now < deadline)
            && receiver.resolves_peer(&peer)
            && channel.live()
            && channel.parent(&receiver.grant).is_some()
    };
    let (body, waiter) = receiver.owner.with_live_attempt(&receiver.grant, || {
        channel.process(&receiver.grant, request, &current)
    })??;
    if let Some(question) = waiter {
        // A dropped HTTP response is not a cancellation. Keep only the bounded
        // waiter while the independently admitted owner and child are current.
        tokio::spawn(wait_for_choice(
            receiver.clone(),
            request,
            deadline,
            question,
        ));
    }
    if !current() || !receiver.owner.is_current(&receiver.grant) {
        return None;
    }
    let response =
        endpoints.sign_reply(peer.channel(), receiver.time()?, Reply { request, body })?;
    if channel.journal.policy.worker() && request.route == Route::AgentHandoff {
        receiver.owner.with_live_attempt(&receiver.grant, || {
            worker::finalize(channel, &receiver.grant, request, &current)
        })??;
        return Some(response);
    }
    (current() && receiver.owner.is_current(&receiver.grant)).then_some(response)
}

async fn wait_for_choice<O: ChildInfoOwner>(
    receiver: Arc<DirectRecipient<O>>,
    request: Request,
    deadline: u64,
    question: AttemptQuestion,
) {
    let Some(now) = receiver.time() else { return };
    let budget = Duration::from_millis(deadline.saturating_sub(now)).min(PARENT_QUESTION_TIMEOUT);
    let response = question.answer(budget);
    tokio::pin!(response);
    let answer = loop {
        tokio::select! {
            result = &mut response => break result,
            () = tokio::time::sleep(Duration::from_secs(1)) => {
                if !receiver.owner.is_current(&receiver.grant)
                    || !receiver.owner.channels().is_some_and(Channels::live)
                    || !receiver.time().is_some_and(|now| now < deadline)
                {
                    return;
                }
            }
        }
    };
    let _ = tokio::task::spawn_blocking(move || {
        let channels = receiver.owner.channels()?;
        let book = &channels.journal;
        let Permit::AskParent { choices, .. } = book
            .policy
            .grants
            .get(request.sequence.get() as usize - 1)?
        else {
            return None;
        };
        let row: Observation = match answer {
            Some(text) => {
                if let Some(choice) = choices.iter().position(|choice| *choice == text) {
                    let mut row = observation(&request, Stage::Consumed);
                    row.choice = Some(u8::try_from(choice).ok()?);
                    row
                } else {
                    observation(&request, Stage::Declined)
                }
            }
            None => observation(&request, Stage::Expired),
        };
        receiver.owner.with_live_attempt(&receiver.grant, || {
            book.record(&request, row, &|| {
                receiver.time().is_some_and(|now| now < deadline)
                    && channels.live()
                    && channels.parent(&receiver.grant).is_some()
            })
        })?
    })
    .await;
}
