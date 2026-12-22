use std::fs::{self, File};
use std::io::{self, Read};
use std::os::fd::{AsFd, OwnedFd};
use std::os::unix::fs::{FileTypeExt, MetadataExt};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::Path;
use std::time::{Duration, Instant};

use harw_dod_ladder::Ladder;
use harw_dod_rules::finding::FindingRecord;
use harw_dod_rules::{FindingKind, OperatorDecision, Verdict, triage_record_operator};
use harw_dod_sentinel::spool::{SpoolId, VerifiedSpoolReader};
use harw_dod_signals::{Hardness, Severity};
use harw_dod_warden::trust::{FileSecrecy, TrustRules, read_trusted_file};
use harw_dod_warden_proto::{
    AuthorizationBody, CgroupKernelId, CgroupTarget, Denial, FreezeReceipt, FreezeReceiptQuery,
    KeyId, ProofKey, ReceiptResponse, SignedAuthorization, TimedFreezeStatus,
    WARDEN_PROTOCOL_VERSION, WardenAction, WardenReply, WardenRequest, WardenResponse,
    thaw_binding,
};
use harw_fsutil::{OpenMode, open_beneath, open_dir_at, open_dir_nofollow, same_file_at};
use harw_types::{ApprovalActor, CgroupId, ContentDigest};
use jiff::Timestamp;
use serde::{Deserialize, de::DeserializeOwned};

use crate::authority::{
    ConsumedApproval, CurrentApproval, Identities, Peer, PendingApproval, parse_frozen,
    proof_expiry,
};
use crate::journal::{Authentication, Entry, Journal, JournalKey};
use crate::wire::{
    self, Action, Confirmation, OriginalFreeze, Outcome, Proposal, Review, ReviewResponse,
};

mod maintenance;
mod polkit;

const POLICY: &str = "/etc/harw-dod/escalator.toml";
const ENABLED: &str = "/etc/harw-dod/escalator.enable";
const SPOOL: &str = "/var/lib/harw-dod/escalator-spool";
const CGROUP_ROOT: &str = "/sys/fs/cgroup";
const STATE: &str = "/var/lib/harw-escalator";
const WARDEN_SOCKET: &str = "/run/harw/warden.sock";
const KEY: &str = "/run/credentials/harw-escalator.service/warden-proof";
const HOLD_SECS: u32 = 30;

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PolicyFile {
    schema_version: u32,
    escalator_uid: u32,
    sentinel_uid: u32,
    gateway_uid: u32,
    approver_uid: u32,
    warden_uid: u32,
    spool_gid: u32,
    cgroup: String,
    #[serde(default)]
    allow_early_thaw: bool,
}

struct Policy {
    file: PolicyFile,
    ids: Identities,
    digest: ContentDigest,
    cgroup: CgroupId,
}

impl Policy {
    fn load() -> Result<Self> {
        let bytes = read_trusted_file(
            Path::new(POLICY),
            TrustRules::root(),
            FileSecrecy::Public,
            4096,
            "Escalator policy",
        )?;
        let file: PolicyFile = toml::from_str(std::str::from_utf8(&bytes)?)?;
        let ids = Identities {
            escalator: file.escalator_uid,
            sentinel: file.sentinel_uid,
            gateway: file.gateway_uid,
            approver: file.approver_uid,
        };
        let valid_segment = |segment: &str| {
            !segment.is_empty()
                && segment != "."
                && segment != ".."
                && segment
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.'))
        };
        if file.schema_version != 1
            || !ids.valid()
            || [0, ids.escalator, ids.approver, ids.gateway, ids.sentinel]
                .contains(&file.warden_uid)
            || file.spool_gid == 0
            || file.cgroup.len() > 126
            || !file.cgroup.contains('/')
            || !file.cgroup.split('/').all(valid_segment)
        {
            return Err(denied().into());
        }
        let cgroup = CgroupId::try_from_str(&file.cgroup)?;
        Ok(Self {
            file,
            ids,
            digest: ContentDigest::of(&bytes),
            cgroup,
        })
    }
}

fn denied() -> io::Error {
    io::Error::new(
        io::ErrorKind::PermissionDenied,
        "independent DoD approval unavailable or denied",
    )
}

fn require_enabled() -> Result<()> {
    let marker = read_trusted_file(
        Path::new(ENABLED),
        TrustRules::root(),
        FileSecrecy::Public,
        1,
        "Escalator enable marker",
    )?;
    if marker.is_empty() || marker == b"\n" {
        return Ok(());
    }
    Err(denied().into())
}

pub fn run() -> Result<()> {
    let effective = rustix::process::geteuid().as_raw();
    require_enabled()?;
    let policy = Policy::load()?;
    if effective != policy.ids.escalator || rustix::process::getuid().as_raw() != effective {
        return Err(denied().into());
    }
    drop(VerifiedSpoolReader::open(
        Path::new(SPOOL),
        policy.ids.sentinel,
        policy.file.spool_gid,
    ).map_err(|error| {
        io::Error::other(format!(
            "cannot open Escalator spool {SPOOL}; expected a directory without a symlink, owned by Sentinel UID {} and spool GID {} with mode 2750: {error}",
            policy.ids.sentinel,
            policy.file.spool_gid,
        ))
    })?);
    let base = journal_directory()?;
    let meta = base.metadata()?;
    if meta.uid() != effective || meta.mode() & 0o7777 != 0o700 {
        return Err(denied().into());
    }
    use rustix::fs::{Mode, OFlags, openat};
    let lock_name = Path::new("owner.lock");
    let lease = File::from(openat(
        &base,
        lock_name,
        OFlags::CREATE | OFlags::RDWR | OFlags::NOFOLLOW | OFlags::CLOEXEC | OFlags::NONBLOCK,
        Mode::RUSR | Mode::WUSR,
    )?);
    let lock = lease.metadata()?;
    if !lock.is_file()
        || lock.uid() != effective
        || lock.nlink() != 1
        || lock.mode() & 0o7777 != 0o600
    {
        return Err(denied().into());
    }
    rustix::fs::flock(&lease, rustix::fs::FlockOperation::NonBlockingLockExclusive)?;
    if !same_file_at(base.as_fd(), lock_name, &lease)? {
        return Err(denied().into());
    }
    let audit_state = base.try_clone()?;
    let mut audit = harw_escalator_audit::AuditPublisher::attach_active_owner(&audit_state, &lease)
        .map_err(|error| {
            io::Error::other(format!(
                "cannot attach Escalator audit at /run/harw-escalator/audit; check the tmpfiles setup, root-owned parent directories, and Escalator ownership with mode 2750: {error}"
            ))
        })?;
    let socket = active_listener()?;
    let key = proof_key(effective)?;
    let journal = Journal::new(base);
    let recover_until = Instant::now() + Duration::from_secs(3);
    for (key, entry) in journal.entries()? {
        if Instant::now() >= recover_until {
            break;
        }
        reconcile(&journal, key, &entry, &policy);
        settle_hold(&journal, key, &entry, &policy);
    }
    journal.publish_audit(&mut audit);
    // Keep approval consumption and receipt reconciliation on this sole
    // owner thread. A queued review can never interleave with a status read.
    socket.set_nonblocking(true)?;
    let mut schedule = maintenance::Schedule::new(Instant::now());
    let mut cursor = None;
    loop {
        if let Some(republish) = schedule.due(Instant::now()) {
            journal.maintain_audit(&mut audit, &mut cursor, republish)?;
            schedule.completed(Instant::now(), republish);
        }
        if !schedule.ready(&socket)? {
            continue;
        }
        let stream = match socket.accept() {
            Ok((stream, _)) => stream,
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::WouldBlock
                        | io::ErrorKind::Interrupted
                        | io::ErrorKind::ConnectionAborted
                ) =>
            {
                continue;
            }
            Err(error) => return Err(error.into()),
        };
        stream.set_nonblocking(false)?;
        if wire::bind_timeouts(&stream).is_err() {
            continue;
        }
        match serve(&stream, effective, &key, &journal) {
            Ok(Outcome::Unresolved) => {
                eprintln!("harw-escalator: outcome unresolved in its private ledger");
                schedule.expedite(Instant::now());
            }
            Ok(Outcome::ObservedFrozen | Outcome::RecordedExecution) => {
                schedule.expedite(Instant::now())
            }
            _ => {}
        }
        journal.publish_audit(&mut audit);
    }
}

fn journal_directory() -> io::Result<File> {
    let root = File::from(open_dir_nofollow(Path::new("/"))?);
    let var = open_dir_at(root.as_fd(), Path::new("var"))?;
    let lib = open_dir_at(var.as_fd(), Path::new("lib"))?;
    for directory in [&root, &var, &lib] {
        let metadata = directory.metadata()?;
        if metadata.uid() != 0 || metadata.mode() & 0o022 != 0 {
            return Err(denied());
        }
    }
    let leaf = Path::new(STATE).file_name().ok_or_else(denied)?;
    open_dir_at(lib.as_fd(), Path::new(leaf))
}

fn active_listener() -> Result<UnixListener> {
    let mut fds = sd_listen_fds::get()?;
    if fds.len() != 1 {
        return Err(denied().into());
    }
    let (_, fd) = fds.pop().ok_or_else(denied)?;
    let fd = fd.into_std();
    rustix::io::fcntl_setfd(&fd, rustix::io::FdFlags::CLOEXEC)?;
    let listener = UnixListener::from(fd);
    if listener.local_addr()?.as_pathname() != Some(Path::new(wire::APPROVER_SOCKET)) {
        return Err(denied().into());
    }
    Ok(listener)
}

fn proof_key(effective: u32) -> Result<ProofKey> {
    use harw_fsutil::open_nofollow;
    let path = Path::new(KEY);
    let original = fs::symlink_metadata(path)?;
    if !original.is_file()
        || original.mode() & 0o0077 != 0
        || ![0, effective].contains(&original.uid())
    {
        return Err(denied().into());
    }
    let file = open_nofollow(path, OpenMode::read_only())?;
    let opened = file.metadata()?;
    if (opened.dev(), opened.ino()) != (original.dev(), original.ino()) {
        return Err(denied().into());
    }
    let mut raw = Vec::new();
    file.take(66).read_to_end(&mut raw)?;
    let parsed = std::str::from_utf8(&raw)
        .ok()
        .map(str::trim_end)
        .and_then(|value| value.parse::<ContentDigest>().ok());
    raw.fill(0);
    std::hint::black_box(&raw);
    Ok(ProofKey::from_bytes(*parsed.ok_or_else(denied)?.as_bytes()))
}

fn serve(
    stream: &UnixStream,
    effective: u32,
    key: &ProofKey,
    journal: &Journal,
) -> Result<Outcome> {
    let deadline = Instant::now() + wire::TIMEOUT;
    let policy = Policy::load()?;
    let admitted = admit_peer(stream, effective, &policy)?;
    let peer = admitted.initial;
    let mut reader = wire::read_before(stream, deadline);
    let review: Review = wire::read_frame(&mut reader)?;
    let spool_id = SpoolId::parse(&review.spool_id)
        .filter(|id| id.seq() != 0)
        .ok_or_else(denied)?;
    let journal_key = JournalKey {
        digest: spool_id.digest(),
        action: review.action,
    };
    if let Some(entry) = journal.get(journal_key)? {
        let outcome = if entry.requester_uid == peer.uid && entry.spool_id == review.spool_id {
            reconcile(journal, journal_key, &entry, &policy)
        } else {
            Outcome::Denied
        };
        wire::write_frame(&mut &*stream, &ReviewResponse::Receipt { outcome })?;
        return Ok(outcome);
    }
    if journal.retired_unresolved(&review.spool_id, peer.uid, review.action)? {
        let outcome = Outcome::RetiredUnresolved;
        wire::write_frame(&mut &*stream, &ReviewResponse::Receipt { outcome })?;
        return Ok(outcome);
    }
    require_enabled()?;
    let prepare_source = || -> Result<(ReviewSource, Observation)> {
        let source = match review.action {
            Action::Freeze => {
                settle_old_holds(journal, &policy)?;
                ReviewSource::Freeze(VerifiedSpoolReader::open(
                    Path::new(SPOOL),
                    policy.ids.sentinel,
                    policy.file.spool_gid,
                )?)
            }
            Action::Thaw if policy.file.allow_early_thaw => {
                let freeze = JournalKey {
                    digest: spool_id.digest(),
                    action: Action::Freeze,
                };
                let original = journal
                    .get(freeze)?
                    .filter(|entry| {
                        entry.requester_uid == peer.uid && entry.spool_id == review.spool_id
                    })
                    .ok_or_else(denied)?;
                reconcile(journal, freeze, &original, &policy);
                let entry = journal
                    .get(freeze)?
                    .filter(Entry::holds_original)
                    .ok_or_else(denied)?;
                ReviewSource::Thaw(Box::new(entry))
            }
            Action::Thaw => return Err(denied().into()),
        };
        let observation = admitted.observe_current(effective, &policy, || {
            source.observe(&spool_id, &policy, journal)
        })?;
        Ok((source, observation))
    };
    let (source, observation) = match prepare_source() {
        Ok(result) => result,
        Err(_) if review.action == Action::Thaw => {
            let outcome = Outcome::Denied;
            wire::write_frame(&mut &*stream, &ReviewResponse::Receipt { outcome })?;
            return Ok(outcome);
        }
        Err(error) => return Err(error),
    };
    if !journal.prepare(
        Timestamp::now().as_second(),
        observation.target.first_seen.as_second(),
        review.action,
    )? {
        let outcome = Outcome::Denied;
        wire::write_frame(&mut &*stream, &ReviewResponse::Receipt { outcome })?;
        return Ok(outcome);
    }
    admitted.revalidate(effective, &policy)?;
    let proposal = source.proposal(&observation, &policy, peer, deadline)?;
    let digest: ContentDigest = proposal.digest.parse()?;
    let pending = PendingApproval {
        peer,
        proposal_digest: *digest.as_bytes(),
        record_digest: *spool_id.digest().as_bytes(),
        policy_digest: *policy.digest.as_bytes(),
        kernel_id: observation.target.kernel_id.get(),
        expires_at: proposal.expires_at,
    };
    let request = LiveReview {
        stream,
        source,
        spool_id: &spool_id,
        admitted: &admitted,
        effective,
        deadline,
        digest,
        journal,
    };

    wire::write_frame(
        &mut &*stream,
        &ReviewResponse::Proposal {
            proposal: proposal.clone(),
        },
    )?;
    let confirm: Confirmation = wire::read_frame(&mut reader)?;
    if confirm.digest != proposal.digest
        || confirm.typed_short_digest != proposal.digest[..12]
        || Timestamp::now().as_second() >= pending.expires_at
    {
        wire::write_frame(&mut &*stream, &Outcome::Denied)?;
        return Ok(Outcome::Denied);
    }
    let authorized = polkit::authorize(&admitted, &proposal, stream, deadline)?;
    let outcome = match request.current() {
        Ok((current, observation, policy)) => {
            if let Some(grant) = pending.confirm(current, authorized) {
                dispatch(
                    key,
                    &request,
                    &grant,
                    observation,
                    &policy,
                    proposal,
                    peer,
                    journal_key,
                )?
            } else {
                Outcome::Denied
            }
        }
        Err(_) => Outcome::Denied,
    };
    wire::write_frame(&mut &*stream, &outcome)?;
    Ok(outcome)
}

enum ReviewSource {
    Freeze(VerifiedSpoolReader),
    Thaw(Box<Entry>),
}

struct Observation {
    target: CgroupTarget,
    record: Option<FindingRecord>,
    original: Option<OriginalFreeze>,
}

impl ReviewSource {
    fn observe(&self, id: &SpoolId, policy: &Policy, journal: &Journal) -> Result<Observation> {
        match self {
            Self::Freeze(spool) => {
                let record = spool.get(id)?.ok_or_else(denied)?;
                let target = record_target(&record, policy, Timestamp::now())?;
                Ok(Observation {
                    target,
                    record: Some(record),
                    original: None,
                })
            }
            Self::Thaw(entry) => {
                let target = entry.authorization.target.clone();
                if !policy.file.allow_early_thaw || target.path != policy.cgroup {
                    return Err(denied().into());
                }
                match timed_freeze_status(entry, policy)? {
                    TimedFreezeStatus::Active { thaw_at }
                        if thaw_at > Timestamp::now() && observed_frozen(&target, true)? =>
                    {
                        let original = OriginalFreeze {
                            approval_digest: entry.proposal.digest.clone(),
                            nonce: thaw_binding::nonce_hex(&entry.authorization.nonce),
                            thaw_at,
                        };
                        Ok(Observation {
                            target,
                            record: None,
                            original: Some(original),
                        })
                    }
                    status => {
                        apply_hold_status(journal, id.digest(), entry, status)?;
                        Err(denied().into())
                    }
                }
            }
        }
    }

    fn proposal(
        &self,
        observed: &Observation,
        policy: &Policy,
        peer: Peer,
        deadline: Instant,
    ) -> Result<Proposal> {
        let mut view = match (self, &observed.record, &observed.original) {
            (Self::Freeze(_), Some(record), None) => {
                return proposal(record, &observed.target, policy, peer, deadline);
            }
            (Self::Thaw(prior), None, Some(original)) => {
                let expiry = displayed_deadline(deadline)?.min(original.thaw_at.as_second());
                if expiry <= Timestamp::now().as_second() {
                    return Err(denied().into());
                }
                let mut view = prior.proposal.clone();
                view.expires_at = expiry;
                view.hold_secs = 0;
                view.action = Action::Thaw;
                view.original = Some(original.clone());
                view
            }
            _ => return Err(denied().into()),
        };
        view.digest = proposal_digest(&view, policy.digest, peer)?.to_string();
        Ok(view)
    }
}

struct LiveReview<'a> {
    stream: &'a UnixStream,
    source: ReviewSource,
    spool_id: &'a SpoolId,
    admitted: &'a AdmittedPeer,
    effective: u32,
    deadline: Instant,
    digest: ContentDigest,
    journal: &'a Journal,
}

impl LiveReview<'_> {
    fn current(&self) -> Result<(CurrentApproval, Observation, Policy)> {
        let policy = Policy::load()?;
        let observation = self.admitted.observe_current(self.effective, &policy, || {
            self.source.observe(self.spool_id, &policy, self.journal)
        })?;
        // Sample both deadlines after filesystem and peer validation.
        let connected = connected(self.stream)? && Instant::now() < self.deadline;
        let current = CurrentApproval {
            peer: self.admitted.initial,
            proposal_digest: *self.digest.as_bytes(),
            record_digest: *self.spool_id.digest().as_bytes(),
            policy_digest: *policy.digest.as_bytes(),
            kernel_id: observation.target.kernel_id.get(),
            now: Timestamp::now().as_second(),
            connected,
        };
        Ok((current, observation, policy))
    }
}

struct AdmittedPeer {
    initial: Peer,
    pidfd: OwnedFd,
    proc_dir: OwnedFd,
}

fn observe_then_check<T>(
    observe: impl FnOnce() -> Result<T>,
    check: impl FnOnce(&T) -> Result<()>,
) -> Result<T> {
    let observation = observe()?;
    check(&observation)?;
    Ok(observation)
}

impl AdmittedPeer {
    fn observe_current(
        &self,
        effective: u32,
        policy: &Policy,
        observe: impl FnOnce() -> Result<Observation>,
    ) -> Result<Observation> {
        self.current(effective, policy)?;
        observe_then_check(observe, |observation| {
            let target = &observation.target;
            if target.path != policy.cgroup
                || cgroup_dir(&target.path)?.metadata()?.ino() != target.kernel_id.get()
            {
                return Err(denied().into());
            }
            // Warden status and freezer readback can block. Read the authority
            // again after both and after the final exact target observation.
            self.revalidate(effective, policy)?;
            if observation
                .original
                .as_ref()
                .is_some_and(|original| Timestamp::now() >= original.thaw_at)
            {
                return Err(denied().into());
            }
            Ok(())
        })
    }

    fn revalidate(&self, effective: u32, expected: &Policy) -> Result<()> {
        require_enabled()?;
        let current = Policy::load()?;
        if current.digest != expected.digest {
            return Err(denied().into());
        }
        self.current(effective, &current)?;
        Ok(())
    }

    fn current(&self, effective: u32, policy: &Policy) -> Result<Peer> {
        if !policy.ids.admits(effective, self.initial.uid) || !process_alive(&self.pidfd)? {
            return Err(denied().into());
        }
        let peer = inspect_process(&self.proc_dir, self.initial.uid, self.initial.pid)?;
        if peer != self.initial || !process_alive(&self.pidfd)? {
            return Err(denied().into());
        }
        Ok(peer)
    }
}

fn process_alive(pidfd: &OwnedFd) -> io::Result<bool> {
    use rustix::event::{PollFd, PollFlags, Timespec, poll};
    let mut descriptors = [PollFd::new(pidfd, PollFlags::IN)];
    poll(
        &mut descriptors,
        Some(&Timespec {
            tv_sec: 0,
            tv_nsec: 0,
        }),
    )?;
    Ok(descriptors[0].revents().is_empty())
}

fn admit_peer(stream: &UnixStream, effective: u32, policy: &Policy) -> Result<AdmittedPeer> {
    let creds = rustix::net::sockopt::socket_peercred(stream)?;
    let uid = creds.uid.as_raw();
    let pid = u32::try_from(creds.pid.as_raw_pid())?;
    if !policy.ids.admits(effective, uid) || pid == 0 {
        return Err(denied().into());
    }
    // The fd is acquired from the socket's original struct pid. Looking up
    // the numeric SO_PEERCRED PID could instead pin a recycled process.
    let pidfd = nix::sys::socket::getsockopt(stream, nix::sys::socket::sockopt::PeerPidfd)?;
    if !process_alive(&pidfd)? {
        return Err(denied().into());
    }
    let proc_dir = open_dir_nofollow(&Path::new("/proc").join(pid.to_string()))?;
    let initial = inspect_process(&proc_dir, uid, pid)?;
    let admitted = AdmittedPeer {
        initial,
        pidfd,
        proc_dir,
    };
    admitted.current(effective, policy)?;
    Ok(admitted)
}

fn inspect_process(process: &OwnedFd, uid: u32, pid: u32) -> Result<Peer> {
    let status = read_proc(process.as_fd(), "status")?;
    let status_uid = status
        .lines()
        .find_map(|line| line.strip_prefix("Uid:"))
        .ok_or_else(denied)?;
    if status_uid.split_ascii_whitespace().count() != 4
        || !status_uid
            .split_ascii_whitespace()
            .all(|value| value.parse::<u32>() == Ok(uid))
    {
        return Err(denied().into());
    }
    let cgroup = read_proc(process.as_fd(), "cgroup")?;
    let cgroup = cgroup
        .lines()
        .find_map(|line| line.strip_prefix("0::"))
        .ok_or_else(denied)?;
    if !cgroup.starts_with('/')
        || cgroup == "/"
        || cgroup
            .split('/')
            .any(|part| part.starts_with("harw-") || part.starts_with("harw."))
    {
        return Err(denied().into());
    }
    let stat = read_proc(process.as_fd(), "stat")?;
    let ticks = stat
        .rsplit_once(") ")
        .and_then(|(_, tail)| tail.split_ascii_whitespace().nth(19))
        .and_then(|value| value.parse::<u64>().ok())
        .filter(|value| *value != 0)
        .ok_or_else(denied)?;
    Ok(Peer {
        uid,
        pid,
        start_ticks: ticks,
    })
}

fn read_proc(process: std::os::fd::BorrowedFd<'_>, part: &str) -> io::Result<String> {
    let file = open_beneath(process, Path::new(part), OpenMode::read_only())?;
    read_bounded_file(file, 16_384)
}

fn read_bounded(path: &Path, limit: u64) -> io::Result<String> {
    read_bounded_file(File::open(path)?, limit)
}

fn read_bounded_file(file: File, limit: u64) -> io::Result<String> {
    let mut text = String::new();
    file.take(limit + 1).read_to_string(&mut text)?;
    if text.len() as u64 > limit {
        return Err(denied());
    }
    Ok(text)
}

fn connected(stream: &UnixStream) -> io::Result<bool> {
    use rustix::event::{PollFd, PollFlags, Timespec, poll};
    let mut descriptors = [PollFd::new(stream, PollFlags::HUP | PollFlags::RDHUP)];
    poll(
        &mut descriptors,
        Some(&Timespec {
            tv_sec: 0,
            tv_nsec: 0,
        }),
    )?;
    Ok(!descriptors[0]
        .revents()
        .intersects(PollFlags::HUP | PollFlags::RDHUP | PollFlags::ERR | PollFlags::NVAL))
}

fn record_target(record: &FindingRecord, policy: &Policy, now: Timestamp) -> Result<CgroupTarget> {
    let evidence = record.evidence();
    let age = now
        .as_second()
        .saturating_sub(record.observed_at().as_second());
    let boot = read_bounded(Path::new("/proc/stat"), 65_536)?
        .lines()
        .find_map(|line| line.strip_prefix("btime "))
        .and_then(|value| value.parse::<i64>().ok())
        .ok_or_else(denied)?;
    if record.kind() != FindingKind::RuleTriggered
        || record.hardness() != Hardness::Observed
        || record.severity() < Severity::High
        || !(0..300).contains(&age)
        || record.observed_at().as_second() < boot
        || !evidence.samples.is_empty()
        || !record
            .rule_id()
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
    {
        return Err(denied().into());
    }
    let kernel_id = CgroupKernelId::new(cgroup_dir(&policy.cgroup)?.metadata()?.ino())?;
    let origin = record.complete_trigger_origin().ok_or_else(denied)?;
    if origin.cgroup_kid() != kernel_id.get() {
        return Err(denied().into());
    }
    Ok(CgroupTarget::new(
        policy.cgroup.clone(),
        kernel_id,
        record.observed_at(),
    ))
}

fn cgroup_dir(id: &CgroupId) -> io::Result<File> {
    let root = open_dir_nofollow(Path::new(CGROUP_ROOT))?;
    let file = open_beneath(root.as_fd(), Path::new(id.as_str()), OpenMode::read_only())?;
    let fs_type = rustix::fs::fstatfs(&file)?.f_type;
    if !file.metadata()?.is_dir() || fs_type != 0x6367_7270 {
        return Err(denied());
    }
    Ok(file)
}

fn proposal(
    record: &FindingRecord,
    target: &CgroupTarget,
    policy: &Policy,
    peer: Peer,
    deadline: Instant,
) -> Result<Proposal> {
    let now = Timestamp::now().as_second();
    let expires_at =
        displayed_deadline(deadline)?.min(record.observed_at().as_second().saturating_add(300));
    if expires_at <= now {
        return Err(denied().into());
    }
    let severity = match record.severity() {
        Severity::High => "high",
        Severity::Critical => "critical",
        _ => return Err(denied().into()),
    };
    let mut view = Proposal {
        digest: String::new(),
        finding: record.finding_id().to_string(),
        record_digest: record.digest().to_string(),
        rule: record.rule_id().to_owned(),
        severity: severity.to_owned(),
        cgroup: target.path.to_string(),
        kernel_id: target.kernel_id.get(),
        hold_secs: HOLD_SECS,
        expires_at,
        action: Action::Freeze,
        original: None,
    };
    view.digest = proposal_digest(&view, policy.digest, peer)?.to_string();
    Ok(view)
}

fn displayed_deadline(deadline: Instant) -> Result<i64> {
    let remaining = deadline.saturating_duration_since(Instant::now()).as_secs();
    Ok(Timestamp::now()
        .as_second()
        .saturating_add(i64::try_from(remaining)?))
}

fn proposal_digest(
    proposal: &Proposal,
    policy: ContentDigest,
    peer: Peer,
) -> Result<ContentDigest> {
    let mut view = proposal.clone();
    view.digest.clear();
    let material = serde_json::to_vec(&(
        match view.action {
            Action::Freeze => "harw:dod:freeze-proposal:v1",
            Action::Thaw => "harw:dod:early-thaw-proposal:v1",
        },
        &view,
        policy,
        peer.uid,
        peer.pid,
        peer.start_ticks,
    ))?;
    Ok(ContentDigest::of(&material))
}

#[allow(clippy::too_many_arguments)]
fn dispatch(
    key: &ProofKey,
    request: &LiveReview<'_>,
    grant: &ConsumedApproval,
    observation: Observation,
    policy: &Policy,
    proposal: Proposal,
    peer: Peer,
    journal_key: JournalKey,
) -> Result<Outcome> {
    let issued_at = Timestamp::now();
    let Some(expires_sec) = proof_expiry(issued_at.as_second(), proposal.expires_at) else {
        return Ok(Outcome::Denied);
    };
    if proposal.original != observation.original || proposal.action != journal_key.action {
        return Ok(Outcome::Denied);
    }
    let target = observation.target;
    let (finding_id, stage, actor, action, hold_secs) = match (&request.source, observation.record)
    {
        (ReviewSource::Freeze(_), Some(record)) => {
            // pkcheck identifies the requester. It does not disclose the administrator's UID.
            let actor = format!(
                "polkit-requester:uid:{}:proposal:{}",
                peer.uid, proposal.digest
            );
            let decision =
                OperatorDecision::new(Verdict::Confirmed, &actor, issued_at, record.digest());
            let checked = triage_record_operator(&record, decision)?;
            (
                record.finding_id().clone(),
                Ladder::stage_for_or_reject(&checked)?,
                actor,
                WardenAction::FreezeCgroup {
                    cgroup: target.path.clone(),
                },
                Some(HOLD_SECS),
            )
        }
        (ReviewSource::Thaw(prior), None) => {
            let original = proposal.original.as_ref().ok_or_else(denied)?;
            let actor = thaw_binding::operator_id(peer.uid, &original.nonce, &proposal.digest)
                .ok_or_else(denied)?;
            (
                prior.authorization.finding_id.clone(),
                prior.authorization.stage,
                actor,
                WardenAction::ThawCgroup {
                    cgroup: target.path.clone(),
                },
                None,
            )
        }
        _ => return Ok(Outcome::Denied),
    };
    if !Ladder::admissible(&action, stage) {
        return Ok(Outcome::Denied);
    }
    let mut nonce = [0; 16];
    if rustix::rand::getrandom(&mut nonce[..], rustix::rand::GetRandomFlags::empty())?
        != nonce.len()
    {
        return Ok(Outcome::Denied);
    }
    let ticket = AuthorizationBody {
        finding_id,
        approver: ApprovalActor::Operator { id: actor },
        action,
        stage,
        target,
        hold_secs,
        irreversible_ack: false,
        nonce,
        issued_at,
        expires_at: Timestamp::new(expires_sec, 0)?,
    };
    let mut entry = Entry {
        spool_id: request.spool_id.to_string(),
        proposal,
        policy_digest: policy.digest,
        requester_uid: peer.uid,
        requester_pid: peer.pid,
        requester_start_ticks: peer.start_ticks,
        authentication: Authentication::PolkitAuthAdmin,
        administrator_uid: None,
        authorization: ticket,
        submission_started: false,
        outcome: Outcome::Unresolved,
        hold_settled: false,
    };
    let journal = request.journal;
    journal.begin(journal_key, &entry)?;
    let outcome = if let Ok(warden) = connect_warden(policy.file.warden_uid) {
        journal.mark_submission(journal_key)?;
        entry.submission_started = true;
        send_approved(key, request, grant, &entry, &warden)?
    } else {
        Outcome::Denied
    };
    if outcome == Outcome::Unresolved {
        return Ok(reconcile(journal, journal_key, &entry, policy));
    }
    Ok(record_outcome(journal, journal_key, outcome))
}

fn send_approved(
    key: &ProofKey,
    request: &LiveReview<'_>,
    grant: &ConsumedApproval,
    entry: &Entry,
    warden: &OwnedFd,
) -> Result<Outcome> {
    let bound_proposal = proposal_digest(
        &entry.proposal,
        entry.policy_digest,
        request.admitted.initial,
    )?;
    if bound_proposal != request.digest
        || entry.proposal.digest != bound_proposal.to_string()
        || entry.authorization.hold_secs
            != entry
                .proposal
                .action
                .is_freeze()
                .then_some(entry.proposal.hold_secs)
        || entry.authorization.expires_at.as_second() > entry.proposal.expires_at
    {
        return Ok(Outcome::Denied);
    }
    let exact = || {
        request.current().is_ok_and(|(current, observation, _)| {
            grant.check(current)
                && observation.target == entry.authorization.target
                && observation.original == entry.proposal.original
                && Timestamp::now() < entry.authorization.expires_at
        })
    };
    // A revocation after intent fsync or socket setup must be seen before
    // signing. Revalidate again directly before nonblocking submission.
    if !exact() {
        return Ok(Outcome::Denied);
    }
    let proof =
        SignedAuthorization::sign(key, &KeyId::new("escalator")?, entry.authorization.clone());
    let action = &entry.authorization.action;
    let packet = serde_json::to_vec(&WardenRequest::new(action.clone(), proof))?;
    if !exact() {
        return Ok(Outcome::Denied);
    }
    let reply: Result<WardenReply> = warden_exchange(warden, &packet);
    // Lost replies and denials that may follow an effect leave the durable
    // intent unresolved until the exact Warden receipt proves its outcome.
    Ok(reply.map_or(Outcome::Unresolved, |reply| {
        classify_reply(reply, action, || {
            observed_frozen(
                &entry.authorization.target,
                entry.proposal.action.is_freeze(),
            )
            .unwrap_or(false)
        })
    }))
}

fn classify_reply(
    reply: WardenReply,
    action: &WardenAction,
    confirmed_state: impl FnOnce() -> bool,
) -> Outcome {
    if reply.version != WARDEN_PROTOCOL_VERSION {
        return Outcome::Unresolved;
    }
    match reply.outcome {
        WardenResponse::Executed { audit }
            if audit.action == *action
                && audit.audit_name == action.audit_name()
                && confirmed_state() =>
        {
            match action {
                WardenAction::FreezeCgroup { .. } => Outcome::ObservedFrozen,
                WardenAction::ThawCgroup { .. } => Outcome::ObservedThawed,
                _ => Outcome::Unresolved,
            }
        }
        WardenResponse::Denied {
            reason:
                Denial::PolicyDenied
                | Denial::NotAdmissibleAtStage
                | Denial::IrreversibleAckRequired
                | Denial::UnsupportedVersion
                | Denial::Malformed
                | Denial::PeerRejected,
        } => Outcome::NoEffect,
        _ => Outcome::Unresolved,
    }
}

fn reconcile(journal: &Journal, key: JournalKey, entry: &Entry, policy: &Policy) -> Outcome {
    if entry.outcome != Outcome::Unresolved {
        return record_outcome(journal, key, entry.outcome);
    }
    let lookup = || -> Result<FreezeReceipt> {
        let peer = connect_warden(policy.file.warden_uid)?;
        let lookup = FreezeReceiptQuery::new(entry.authorization.clone());
        match FreezeReceipt::decode_reply(&warden_exchange_bytes(
            &peer,
            &serde_json::to_vec(&lookup)?,
        )?)? {
            ReceiptResponse::Report(receipt) => Ok(receipt),
            ReceiptResponse::Unavailable(_) => Err(denied().into()),
        }
    };
    let outcome = if entry.submission_started {
        match lookup() {
            Ok(FreezeReceipt::Executed) => Outcome::RecordedExecution,
            Ok(FreezeReceipt::Failed) => Outcome::RecordedFailure,
            _ => return Outcome::Unresolved,
        }
    } else {
        // The atomic submission marker did not reach disk. This request
        // could not have been signed or sent.
        Outcome::Denied
    };
    record_outcome(journal, key, outcome)
}

fn record_outcome(journal: &Journal, key: JournalKey, outcome: Outcome) -> Outcome {
    if journal.finish(key, outcome).is_err() {
        return Outcome::Unresolved;
    }
    outcome
}

fn timed_freeze_status(entry: &Entry, policy: &Policy) -> Result<TimedFreezeStatus> {
    let peer = connect_warden(policy.file.warden_uid)?;
    let lookup = FreezeReceiptQuery::timed_status(entry.authorization.clone());
    match TimedFreezeStatus::decode_reply(&warden_exchange_bytes(
        &peer,
        &serde_json::to_vec(&lookup)?,
    )?)? {
        ReceiptResponse::Report(status) => Ok(status),
        ReceiptResponse::Unavailable(_) => Err(denied().into()),
    }
}

fn settle_hold(journal: &Journal, key: JournalKey, entry: &Entry, policy: &Policy) {
    if entry.holds_original()
        && let Ok(status) = timed_freeze_status(entry, policy)
    {
        let _ = apply_hold_status(journal, key.digest, entry, status);
    }
}

fn settle_old_holds(journal: &Journal, policy: &Policy) -> Result<()> {
    let until = Instant::now() + Duration::from_secs(3);
    let older = Timestamp::now().as_second().saturating_sub(300);
    for (key, entry) in journal.entries()? {
        if Instant::now() >= until {
            break;
        }
        if entry.authorization.target.first_seen.as_second() < older {
            if key.action.is_freeze() && entry.outcome == Outcome::Unresolved {
                reconcile(journal, key, &entry, policy);
                if let Some(recovered) = journal.get(key)? {
                    settle_hold(journal, key, &recovered, policy);
                }
            } else {
                settle_hold(journal, key, &entry, policy);
            }
        }
    }
    Ok(())
}

fn apply_hold_status(
    journal: &Journal,
    digest: ContentDigest,
    entry: &Entry,
    status: TimedFreezeStatus,
) -> io::Result<()> {
    journal.apply_hold_status(
        digest,
        &entry.proposal.digest,
        &thaw_binding::nonce_hex(&entry.authorization.nonce),
        status,
    )
}

fn connect_warden(warden_uid: u32) -> Result<std::os::fd::OwnedFd> {
    use rustix::net::{
        AddressFamily, Protocol, SocketAddrUnix, SocketFlags, SocketType, connect, socket_with,
        sockopt,
    };
    let parent = fs::symlink_metadata("/run/harw")?;
    let before = fs::symlink_metadata(WARDEN_SOCKET)?;
    if parent.uid() != 0
        || !parent.is_dir()
        || parent.mode() & 0o1002 != 0o1000
        || !before.file_type().is_socket()
        || before.uid() != warden_uid
        || before.mode() & 0o7777 != 0o660
    {
        return Err(denied().into());
    }
    let fd = socket_with(
        AddressFamily::UNIX,
        SocketType::SEQPACKET,
        SocketFlags::CLOEXEC,
        None::<Protocol>,
    )?;
    let timeout = Some(Duration::from_secs(3));
    sockopt::set_socket_timeout(&fd, sockopt::Timeout::Recv, timeout)?;
    sockopt::set_socket_timeout(&fd, sockopt::Timeout::Send, timeout)?;
    connect(&fd, &SocketAddrUnix::new(WARDEN_SOCKET)?)?;
    let kernel_peer = sockopt::socket_peercred(&fd)?;
    let after = fs::symlink_metadata(WARDEN_SOCKET)?;
    if kernel_peer.uid.as_raw() != 0
        || kernel_peer.pid.as_raw_pid() != 1
        || (before.dev(), before.ino()) != (after.dev(), after.ino())
    {
        return Err(denied().into());
    }
    Ok(fd)
}

fn warden_exchange<T: DeserializeOwned>(fd: &std::os::fd::OwnedFd, packet: &[u8]) -> Result<T> {
    Ok(serde_json::from_slice(&warden_exchange_bytes(fd, packet)?)?)
}

fn warden_exchange_bytes(fd: &std::os::fd::OwnedFd, packet: &[u8]) -> Result<Vec<u8>> {
    use rustix::net::{RecvFlags, SendFlags, recv, send};
    if send(fd, packet, SendFlags::NOSIGNAL | SendFlags::DONTWAIT)? != packet.len() {
        return Err(denied().into());
    }
    let mut frame = [0u8; 4096];
    let (copied, len) = recv(fd, &mut frame[..], RecvFlags::TRUNC)?;
    if copied == 0 || copied != len {
        return Err(denied().into());
    }
    Ok(frame[..copied].to_vec())
}

fn observed_frozen(target: &CgroupTarget, expected: bool) -> Result<bool> {
    let dir = cgroup_dir(&target.path)?;
    if dir.metadata()?.ino() != target.kernel_id.get() {
        return Ok(false);
    }
    let start = Instant::now();
    loop {
        let file = open_beneath(
            dir.as_fd(),
            Path::new("cgroup.events"),
            OpenMode::read_only(),
        )?;
        let mut state = String::new();
        file.take(4097).read_to_string(&mut state)?;
        if state.len() > 4096
            || cgroup_dir(&target.path)?.metadata()?.ino() != target.kernel_id.get()
        {
            return Ok(false);
        }
        match parse_frozen(&state) {
            Some(observed) if observed == expected => return Ok(true),
            Some(_) if start.elapsed() < Duration::from_secs(2) => {
                std::thread::sleep(Duration::from_millis(50));
            }
            _ => return Ok(false),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_late_revocation_or_requester_exit_denies_after_hold_observation() -> Result<()> {
        use std::cell::Cell;
        use std::sync::mpsc::sync_channel;

        for outcome in [None, Some("policy"), Some("peer")] {
            let (stream, _inherited_socket) = UnixStream::pair()?;
            let scope = Cell::new(ContentDigest::of(b"initial policy"));
            let expected = scope.get();
            let requester_alive = Cell::new(true);
            let result = std::thread::scope(|threads| {
                let (started, observes) = sync_channel(0);
                let (complete, resumes) = sync_channel(0);
                threads.spawn(move || {
                    if observes.recv().is_ok() {
                        let _ = complete.send(outcome);
                    }
                });
                observe_then_check(
                    || {
                        started.send(())?;
                        match resumes.recv()? {
                            Some("policy") => scope.set(ContentDigest::of(b"withdrawn policy")),
                            Some("peer") => requester_alive.set(false),
                            _ => (),
                        }
                        Ok(42)
                    },
                    |target| {
                        assert_eq!(*target, 42);
                        assert!(connected(&stream)?);
                        if scope.get() != expected || !requester_alive.get() {
                            return Err(denied().into());
                        }
                        Ok(())
                    },
                )
            });
            assert_eq!(result.is_err(), outcome.is_some());
        }
        Ok(())
    }

    #[test]
    fn test_early_thaw_requires_a_root_opt_in_and_the_wire_has_no_target_override() -> Result<()> {
        let fields = r#"
schema_version = 1
escalator_uid = 10
sentinel_uid = 11
gateway_uid = 12
approver_uid = 13
warden_uid = 14
spool_gid = 15
cgroup = "harw.slice/job"
"#;
        let prior: PolicyFile = toml::from_str(fields)?;
        assert!(!prior.allow_early_thaw);
        let opted: PolicyFile = toml::from_str(&format!("{fields}\nallow_early_thaw = true"))?;
        assert!(opted.allow_early_thaw);
        assert_eq!(
            serde_json::from_str::<Review>(r#"{"spool_id":"id"}"#)?.action,
            Action::Freeze
        );
        assert_eq!(
            serde_json::from_str::<Review>(r#"{"spool_id":"id","action":"thaw"}"#)?.action,
            Action::Thaw
        );
        assert!(
            serde_json::from_str::<Review>(r#"{"spool_id":"id","action":"thaw","cgroup":"/"}"#)
                .is_err()
        );
        assert!(serde_json::from_str::<Review>(r#"{"spool_id":"id","action":"kill"}"#).is_err());
        Ok(())
    }

    #[test]
    fn test_thaw_display_binds_original_nonce_and_deadline() -> Result<()> {
        let policy = ContentDigest::of(b"policy");
        let peer = Peer {
            uid: 1002,
            pid: 3,
            start_ticks: 27,
        };
        let mut proposal = Proposal {
            digest: String::new(),
            finding: "finding-1".to_owned(),
            record_digest: ContentDigest::of(b"finding").to_string(),
            rule: "rule".to_owned(),
            severity: "high".to_owned(),
            cgroup: "harw.slice/job".to_owned(),
            kernel_id: 3,
            hold_secs: 30,
            expires_at: 20,
            action: Action::Freeze,
            original: None,
        };
        let freeze = proposal_digest(&proposal, policy, peer)?;
        proposal.action = Action::Thaw;
        proposal.hold_secs = 0;
        proposal.original = Some(OriginalFreeze {
            approval_digest: freeze.to_string(),
            nonce: "42".repeat(16),
            thaw_at: Timestamp::from_second(30)?,
        });
        let thaw = proposal_digest(&proposal, policy, peer)?;
        assert_ne!(thaw, freeze);
        let mut wrong_nonce = proposal.clone();
        wrong_nonce.original.as_mut().ok_or_else(denied)?.nonce = "43".repeat(16);
        assert_ne!(proposal_digest(&wrong_nonce, policy, peer)?, thaw);
        proposal.original.as_mut().ok_or_else(denied)?.thaw_at = Timestamp::from_second(31)?;
        assert_ne!(proposal_digest(&proposal, policy, peer)?, thaw);
        Ok(())
    }

    #[test]
    fn test_policy_refusal_is_terminal_while_possible_partial_effect_stays_unknown() -> Result<()> {
        let action = WardenAction::FreezeCgroup {
            cgroup: CgroupId::try_from_str("harw.slice/job")?,
        };
        for (reason, outcome) in [
            (Denial::PolicyDenied, Outcome::NoEffect),
            (Denial::TargetChanged, Outcome::Unresolved),
            (Denial::ExecutionFailed, Outcome::Unresolved),
            (Denial::ProofMismatch, Outcome::Unresolved),
        ] {
            let reply = WardenReply::new(WardenResponse::Denied { reason });
            assert_eq!(classify_reply(reply, &action, || false), outcome);
        }
        Ok(())
    }
}
