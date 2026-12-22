//! Optional worker messages to the owner, and the lookup of messages from
//! the parent agent. They need their own grants, have no effect on the lease
//! and never change the rights of this worker.
use std::{
    num::{NonZeroU32, NonZeroU64},
    sync::Arc,
    time::{Duration, Instant},
};

use harw_core::child_comms::PARENT_INFO_MIN_INTERVAL;
use harw_job_store::{RecordStore, StoreError};
use harw_protocol::internal_probe::runtime::{
    MAX_MESSAGES, Policy, Request, ResultBody, Route, Stage, WorkerOperation, WorkerText,
};
use harw_session_remote::internal_probe::AttemptChannel;
use harw_types::{ContentDigest, cancel::CancelToken};
use serde::{Deserialize, Serialize};

use super::{DIAL, Lease, Owner};

/// Shorter than a normal exchange. A renewal waits behind each message and
/// must still finish inside the lease freshness window.
const MESSAGE: Duration = Duration::from_secs(4);
/// Kept free for the stream and the signed exchange of the handoff.
const HANDOFF_RESERVE: Duration = Duration::from_secs(30);
/// Pause between two lookups while no parent message waits.
const POLL: Duration = Duration::from_secs(5);
/// Pause after a lost exchange or a failed dial.
pub(super) const RETRY: Duration = Duration::from_secs(15);
const HELD: &str = "native_messages";
const HELD_LIMIT: usize = 4096;

/// Cursor and rate limit of the status lines.
#[derive(Default)]
pub(super) struct Pace {
    cursor: u64,
    last: Option<Instant>,
}

impl Pace {
    /// The next cursor, or `None` inside the interval. A lost status line
    /// is never sent again, so its cursor stays spent.
    pub(super) fn admit(&mut self, now: Instant) -> Option<NonZeroU64> {
        if self
            .last
            .is_some_and(|last| now.saturating_duration_since(last) < PARENT_INFO_MIN_INTERVAL)
        {
            return None;
        }
        let next = NonZeroU64::new(self.cursor.checked_add(1)?)?;
        self.cursor = next.get();
        self.last = Some(now);
        Some(next)
    }
}

pub(super) fn usable(stream: &AttemptChannel) -> bool {
    stream.remaining_requests() > 0
        && stream.remaining_lifetime() > AttemptChannel::EXCHANGE_TIMEOUT
}

/// The piece of `text` at `offset`. `None` without the grant or if the whole
/// text exceeds it. The text is never shortened to fit.
fn piece(
    policy: &Policy,
    scope: ContentDigest,
    nonce: ContentDigest,
    text: &str,
    offset: usize,
) -> Option<Request> {
    let (part, _) = WorkerText::prefix(text.get(offset..)?)?;
    policy.worker_request(
        scope,
        WorkerOperation::Deliver {
            nonce,
            outcome: ContentDigest::of(text.as_bytes()),
            bytes: NonZeroU32::new(u32::try_from(text.len()).ok()?)?,
            offset: u32::try_from(offset).ok()?,
            text: part,
        },
    )
}

/// The next offset, if the owner stored more than before and stopped at a
/// character of this text.
fn resume(text: &str, offset: usize, through: u64) -> Option<usize> {
    let through = usize::try_from(through).ok()?;
    (through > offset && text.is_char_boundary(through)).then_some(through)
}

/// Parent messages this attempt took over, written before the owner hears
/// of it. Only their commitments are kept. This worker has one model round
/// that may already be running, so no later boundary could read the text.
/// The owner keeps it.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Held {
    version: u8,
    scope: ContentDigest,
    nonce: ContentDigest,
    messages: Vec<ContentDigest>,
}

/// `Some(true)` for the next new message and `Some(false)` for one already
/// held unchanged. `None` for other content under a known id, or a gap.
fn place(held: &[ContentDigest], id: NonZeroU32, message: ContentDigest) -> Option<bool> {
    let index = usize::try_from(id.get()).ok()?.checked_sub(1)?;
    match held.get(index) {
        Some(prior) => (*prior == message).then_some(false),
        None => (index == held.len()).then_some(true),
    }
}

struct Inbox {
    store: RecordStore<()>,
    held: Held,
}

impl Inbox {
    /// `None` if a record is unreadable or belongs to another boot.
    fn load(owner: &Owner, nonce: ContentDigest) -> Option<Self> {
        let store = RecordStore::create_ambient(&owner.settings.directory).ok()?;
        let held = match store.read_sidecar(HELD, &owner.scope.to_string()).ok()? {
            Some(bytes) if bytes.len() > HELD_LIMIT => return None,
            Some(bytes) => serde_json::from_slice::<Held>(&bytes)
                .ok()
                .filter(|held| {
                    held.version == 1 && held.scope == owner.scope && held.nonce == nonce
                })?,
            None => Held {
                version: 1,
                scope: owner.scope,
                nonce,
                messages: Vec::new(),
            },
        };
        Some(Self { store, held })
    }

    /// Whether this exact message is now durably held.
    fn hold(&mut self, lease: &Lease, id: NonZeroU32, message: ContentDigest) -> bool {
        match place(&self.held.messages, id, message) {
            None => return false,
            Some(false) => return true,
            Some(true) => self.held.messages.push(message),
        }
        let written = serde_json::to_vec(&self.held).is_ok_and(|bytes| {
            self.store
                .write_sidecar_checked(HELD, &self.held.scope.to_string(), &bytes, || {
                    if lease.current_time().is_some() {
                        Ok(())
                    } else {
                        Err(StoreError::Io(std::io::ErrorKind::PermissionDenied.into()))
                    }
                })
                .is_ok()
        });
        if !written {
            self.held.messages.pop();
        }
        written
    }
}

/// Result of one lookup.
enum Lookup {
    /// The owner knows this many messages as taken over.
    Taken(u32),
    Empty,
    /// The outcome is unknown. Ask for the same id again before anything
    /// else is sent.
    Lost,
    /// The message contradicts the held ones or could not be stored.
    Refused,
}

/// Takes over parent messages until `stop`. A failure never touches the
/// lease or the turn.
///
/// The present worker runs one tool-free model round for exactly the
/// approved task, and its meter admits no second one. No model boundary
/// remains at which a message could be read. It therefore reports only
/// `Admitted`, never `Delivered` or `Consumed`, and the owner ends the
/// message as not consumed.
pub(super) async fn attend(
    owner: Arc<Owner>,
    lease: Arc<Lease>,
    nonce: ContentDigest,
    stop: CancelToken,
) {
    let Some(mut inbox) = Inbox::load(&owner, nonce) else {
        return;
    };
    let mut stream = None;
    let mut after = 0;
    while after < MAX_MESSAGES {
        let pause = match owner
            .lookup(&mut stream, &lease, &mut inbox, after, &stop)
            .await
        {
            Lookup::Taken(id) => {
                after = id;
                continue;
            }
            Lookup::Empty => POLL,
            Lookup::Lost => RETRY,
            Lookup::Refused => return,
        };
        tokio::select! {
            biased;
            () = stop.cancelled() => return,
            () = tokio::time::sleep(pause) => {}
        }
    }
}

impl Owner {
    /// One optional exchange that never delays a renewal. It does not queue
    /// for the lock and starts only with a fresh proof. Once started, it
    /// ends by itself and is not dropped by `stop`.
    pub(super) async fn quiet(
        &self,
        stream: &mut AttemptChannel,
        lease: &Lease,
        request: Request,
        stop: &CancelToken,
    ) -> Option<ResultBody> {
        loop {
            if stop.is_cancelled() {
                return None;
            }
            if let Ok(_exchange) = lease.exchange.try_lock()
                && lease.renewed()
            {
                if !lease.ready() {
                    return None;
                }
                return tokio::time::timeout(MESSAGE, self.send(stream, lease, request))
                    .await
                    .ok()?;
            }
            tokio::select! {
                biased;
                () = stop.cancelled() => return None,
                () = tokio::time::sleep(Duration::from_millis(250)) => {}
            }
        }
    }

    /// Looks up the message after `after` and takes it over. The stream is
    /// kept only after a complete exchange.
    async fn lookup(
        &self,
        stream: &mut Option<AttemptChannel>,
        lease: &Lease,
        inbox: &mut Inbox,
        after: u32,
        stop: &CancelToken,
    ) -> Lookup {
        let (policy, nonce) = (&self.settings.policy, inbox.held.nonce);
        let fetch = WorkerOperation::Fetch { nonce, after };
        let Some(query) = policy.worker_request(self.scope, fetch) else {
            return Lookup::Refused;
        };
        let channel = match stream.take().filter(usable) {
            Some(channel) => Some(channel),
            None => tokio::select! {
                biased;
                () = stop.cancelled() => None,
                channel = self.connect(Route::AgentMessages, lease, DIAL) => channel,
            },
        };
        let Some(mut channel) = channel else {
            return Lookup::Lost;
        };
        let (id, message, stage) = match self.quiet(&mut channel, lease, query, stop).await {
            Some(ResultBody::Cursor { .. }) => {
                *stream = Some(channel);
                return Lookup::Empty;
            }
            Some(ResultBody::Message {
                id, message, stage, ..
            }) => (id, message, stage),
            _ => return Lookup::Lost,
        };
        if !inbox.hold(lease, id, message) {
            return Lookup::Refused;
        }
        if stage == Stage::Queued {
            let taken = WorkerOperation::Acknowledge {
                nonce,
                id,
                message,
                stage: Stage::Admitted,
            };
            let Some(request) = policy.worker_request(self.scope, taken) else {
                return Lookup::Refused;
            };
            let reply = self.quiet(&mut channel, lease, request, stop).await;
            if !matches!(reply, Some(ResultBody::Message { .. })) {
                return Lookup::Lost;
            }
        }
        *stream = Some(channel);
        Lookup::Taken(id.get())
    }

    /// One message. The renewal lock is held for this exchange only.
    async fn message(
        &self,
        stream: &mut AttemptChannel,
        lease: &Lease,
        request: Request,
    ) -> Option<ResultBody> {
        let _exchange = lease.exchange.lock().await;
        if !lease.ready() {
            return None;
        }
        tokio::time::timeout(MESSAGE, self.send(stream, lease, request))
            .await
            .ok()?
    }

    /// Deliver the exact text in contiguous pieces. Repeating a piece has no
    /// second effect on the owner, so one lost reply per piece is tolerated.
    pub(super) async fn deliver(
        &self,
        lease: &Lease,
        nonce: ContentDigest,
        text: &str,
    ) -> Option<()> {
        let until = lease.deadline.checked_sub(HANDOFF_RESERVE)?;
        let mut stream: Option<AttemptChannel> = None;
        let (mut offset, mut repeated) = (0, false);
        while offset < text.len() {
            // Without the grant or above its size this ends before any dial.
            let request = piece(&self.settings.policy, self.scope, nonce, text, offset)?;
            // Checked between the steps only, so the reserve never abandons
            // an exchange that is already under way.
            let left = until.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return None;
            }
            let mut channel = match stream.take().filter(usable) {
                Some(channel) => Some(channel),
                None => {
                    self.connect(Route::AgentHandoff, lease, DIAL.min(left))
                        .await
                }
            };
            let reply = match channel.as_mut() {
                Some(channel) => self.message(channel, lease, request).await,
                None => None,
            };
            match reply {
                Some(ResultBody::Cursor { through }) => {
                    offset = resume(text, offset, through)?;
                    repeated = false;
                    stream = channel;
                }
                // A lost reply or a failed dial. Send the same piece once
                // more on a new stream, the old one is spent.
                None if !repeated => repeated = true,
                _ => return None,
            }
        }
        Some(())
    }

    /// One status line without any retry.
    pub(super) async fn progress(
        &self,
        lease: &Lease,
        nonce: ContentDigest,
        cursor: NonZeroU64,
        text: &str,
    ) -> Option<()> {
        // Without the grant this ends before any dial.
        let request = self.settings.policy.worker_request(
            self.scope,
            WorkerOperation::Progress {
                nonce,
                cursor,
                text: WorkerText::new(text)?,
            },
        )?;
        if lease.deadline.saturating_duration_since(Instant::now()) <= HANDOFF_RESERVE + DIAL + DIAL
        {
            return None;
        }
        let mut stream = self.connect(Route::AgentEvents, lease, DIAL).await?;
        matches!(
            self.message(&mut stream, lease, request).await?,
            ResultBody::Cursor { .. }
        )
        .then_some(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use harw_protocol::internal_probe::runtime::{Permit, WorkerProfile};
    use harw_types::{SessionId, WorkId};

    type TestResult = Result<(), Box<dyn std::error::Error>>;

    fn policy(body: Option<u32>) -> Option<(Policy, ContentDigest)> {
        let mut grants = vec![
            Permit::StartWorker {
                profile: WorkerProfile::AgentOutbound,
                agent: "worker@1".into(),
                artifact: ContentDigest::of(b"worker"),
                task: ContentDigest::of(b"task"),
                max_tokens: NonZeroU64::MIN,
                max_seconds: NonZeroU32::MIN,
            },
            Permit::Reconcile {
                subject: NonZeroU32::MIN,
            },
            Permit::WorkerResult,
        ];
        if let Some(bytes) = body {
            grants.push(Permit::WorkerBody {
                bytes: NonZeroU32::new(bytes)?,
            });
        }
        let policy = Policy {
            revision: NonZeroU64::MIN,
            context: ContentDigest::of(b"context"),
            lease_commitment: ContentDigest::of(b"lease"),
            runtime: None,
            root: SessionId::from_str("root"),
            child: SessionId::from_str("child"),
            parent: SessionId::from_str("parent"),
            work_id: WorkId::from_str("work"),
            attempt: NonZeroU32::MIN,
            owner_epoch: NonZeroU64::MIN,
            valid_until_ms: NonZeroU64::MAX,
            grants,
        };
        let scope = policy.bind(policy.context)?;
        Some((policy, scope))
    }

    fn nonce() -> ContentDigest {
        ContentDigest::of(b"boot")
    }

    #[test]
    fn pieces_join_to_exactly_the_announced_text() -> TestResult {
        let source = "\u{1}\"\\\n\u{e4}\u{20ac}\u{1f980}plain".repeat(900);
        let total = u32::try_from(source.len())?;
        let (policy, scope) = policy(Some(total)).ok_or("policy")?;
        let (mut joined, mut count) = (String::new(), 0);
        while joined.len() < source.len() {
            let request = piece(&policy, scope, nonce(), &source, joined.len()).ok_or("piece")?;
            assert_eq!(request.route, Route::AgentHandoff);
            let Some(WorkerOperation::Deliver {
                nonce: boot,
                outcome,
                bytes,
                offset,
                text,
            }) = request.worker
            else {
                return Err("delivery".into());
            };
            assert_eq!(boot, nonce());
            assert_eq!(outcome, ContentDigest::of(source.as_bytes()));
            assert_eq!(bytes.get(), total);
            assert_eq!(usize::try_from(offset)?, joined.len());
            joined.push_str(text.as_str());
            count += 1;
        }
        assert!(count > 1);
        assert!(joined == source);
        assert!(piece(&policy, scope, nonce(), &source, source.len()).is_none());
        Ok(())
    }

    #[test]
    fn no_piece_exists_without_the_grant_or_above_its_size() -> TestResult {
        let (plain, scope) = policy(None).ok_or("plain policy")?;
        assert!(piece(&plain, scope, nonce(), "answer", 0).is_none());
        let (small, scope) = policy(Some(6)).ok_or("small policy")?;
        assert!(piece(&small, scope, nonce(), "answer", 0).is_some());
        assert!(piece(&small, scope, nonce(), "answers", 0).is_none());
        assert!(piece(&small, scope, nonce(), "", 0).is_none());
        Ok(())
    }

    #[test]
    fn delivery_resumes_only_forward_at_a_character_of_the_text() {
        let text = "a\u{20ac}b";
        assert_eq!(resume(text, 0, 1), Some(1));
        assert_eq!(resume(text, 1, 5), Some(5));
        assert_eq!(resume(text, 0, 0), None);
        assert_eq!(resume(text, 4, 1), None);
        assert_eq!(resume(text, 1, 2), None);
        assert_eq!(resume(text, 1, 6), None);
        assert_eq!(resume(text, 1, u64::MAX), None);
    }

    #[test]
    fn status_lines_keep_the_interval_and_count_from_one() -> TestResult {
        let mut pace = Pace::default();
        let now = Instant::now();
        let due = now.checked_add(PARENT_INFO_MIN_INTERVAL).ok_or("time")?;
        let early = due
            .checked_sub(Duration::from_millis(1))
            .ok_or("early time")?;
        assert_eq!(pace.admit(now), Some(NonZeroU64::MIN));
        assert_eq!(pace.admit(now), None);
        assert_eq!(pace.admit(early), None);
        assert_eq!(pace.admit(due), NonZeroU64::new(2));
        assert_eq!(pace.admit(due), None);
        Ok(())
    }

    #[test]
    fn lookups_of_parent_messages_need_their_grant() -> TestResult {
        let operations = [
            WorkerOperation::Fetch {
                nonce: nonce(),
                after: 0,
            },
            WorkerOperation::Acknowledge {
                nonce: nonce(),
                id: NonZeroU32::MIN,
                message: ContentDigest::of(b"message"),
                stage: Stage::Admitted,
            },
        ];
        let (plain, scope) = policy(Some(6)).ok_or("policy without the grant")?;
        for op in operations {
            assert!(plain.worker_request(scope, op).is_none());
        }
        let mut granted = plain;
        granted.grants.push(Permit::WorkerMessages);
        let scope = granted.bind(granted.context).ok_or("granted scope")?;
        for op in operations {
            let request = granted.worker_request(scope, op).ok_or("request")?;
            assert_eq!(request.route, Route::AgentMessages);
        }
        Ok(())
    }

    #[test]
    fn a_held_message_is_accepted_once_and_never_replaced() -> TestResult {
        let (first, second) = (ContentDigest::of(b"first"), ContentDigest::of(b"second"));
        let next = NonZeroU32::new(2).ok_or("id")?;
        assert_eq!(place(&[], NonZeroU32::MIN, first), Some(true));
        assert_eq!(place(&[], next, second), None);
        let held = [first];
        assert_eq!(place(&held, NonZeroU32::MIN, first), Some(false));
        assert_eq!(place(&held, NonZeroU32::MIN, second), None);
        assert_eq!(place(&held, next, second), Some(true));
        Ok(())
    }
}
