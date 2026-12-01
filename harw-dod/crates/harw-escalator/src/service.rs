use std::fs::{self, File, OpenOptions};
use std::io::{self, BufReader, Read, Write};
use std::os::fd::AsFd;
use std::os::unix::fs::{FileTypeExt, MetadataExt, OpenOptionsExt};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use harw_dod_ladder::Ladder;
use harw_dod_rules::finding::FindingRecord;
use harw_dod_rules::{FindingKind, OperatorDecision, Verdict, triage_record_operator};
use harw_dod_sentinel::spool::{SpoolId, VerifiedSpoolReader};
use harw_dod_signals::{Hardness, Severity};
use harw_dod_warden::trust::{FileSecrecy, TrustRules, read_trusted_file};
use harw_dod_warden_proto::{
    AuthorizationBody, CgroupKernelId, CgroupTarget, KeyId, ProofKey, SignedAuthorization,
    WARDEN_PROTOCOL_VERSION, WardenAction, WardenReply, WardenRequest, WardenResponse,
};
use harw_fsutil::{OpenMode, open_beneath, open_dir_nofollow};
use harw_types::{ApprovalActor, CgroupId, ContentDigest};
use jiff::{SignedDuration, Timestamp};
use serde::{Deserialize, Serialize};

use crate::authority::{CurrentApproval, Identities, Peer, PendingApproval, parse_frozen};
use crate::wire::{self, Confirmation, Outcome, Proposal, Review};

const POLICY: &str = "/etc/harw-dod/escalator.toml";
const SPOOL: &str = "/var/lib/harw-dod/escalator-spool";
const CGROUP_ROOT: &str = "/sys/fs/cgroup";
const STATE: &str = "/var/lib/harw-escalator";
const WARDEN_SOCKET: &str = "/run/harw/warden.sock";
const KEY: &str = "/run/credentials/harw-escalator.service/warden-proof";
const HOLD_SECS: u32 = 30;
const MAX_APPROVALS: usize = 256;
const POLICY_MAX_WAIT: Duration = Duration::from_secs(60);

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

pub fn run() -> Result<()> {
    let effective = rustix::process::geteuid().as_raw();
    let policy = Policy::load()?;
    if effective != policy.ids.escalator {
        return Err(denied().into());
    }
    let base = File::from(open_dir_nofollow(Path::new(STATE))?);
    let meta = base.metadata()?;
    if meta.uid() != effective || meta.mode() & 0o7777 != 0o700 {
        return Err(denied().into());
    }
    let lease = OpenOptions::new()
        .create(true)
        .read(true)
        .write(true)
        .truncate(false)
        .mode(0o600)
        .custom_flags(rustix::fs::OFlags::NOFOLLOW.bits() as i32)
        .open(Path::new(STATE).join("owner.lock"))?;
    rustix::fs::flock(&lease, rustix::fs::FlockOperation::NonBlockingLockExclusive)?;
    let socket = active_listener()?;
    let key = proof_key(effective)?;
    for incoming in socket.incoming() {
        let stream = incoming?;
        wire::bind_timeouts(&stream)?;
        if let Ok(Outcome::Unresolved) = serve(&stream, effective, &key) {
            eprintln!("harw-escalator: outcome unresolved in its private ledger");
        }
    }
    Ok(())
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

fn serve(stream: &UnixStream, effective: u32, key: &ProofKey) -> Result<Outcome> {
    let policy = Policy::load()?;
    let peer = admit_peer(stream, effective, &policy)?;
    let mut reader = BufReader::new(stream);
    let review: Review = wire::read_frame(&mut reader)?;
    let spool_id = SpoolId::parse(&review.spool_id)
        .filter(|id| id.seq() != 0)
        .ok_or_else(denied)?;
    let spool =
        VerifiedSpoolReader::open(Path::new(SPOOL), policy.ids.sentinel, policy.file.spool_gid)?;
    let record = spool.get(&spool_id)?.ok_or_else(denied)?;
    let target = record_target(&record, &policy, Timestamp::now())?;
    let proposal = proposal(&record, &target, &policy, peer)?;
    let digest: ContentDigest = proposal.digest.parse()?;
    let pending = PendingApproval {
        peer,
        proposal_digest: *digest.as_bytes(),
        policy_digest: *policy.digest.as_bytes(),
        kernel_id: target.kernel_id.get(),
        expires_at: proposal.expires_at,
    };

    wire::write_frame(&mut &*stream, &proposal)?;
    let confirm: Confirmation = wire::read_frame(&mut reader)?;
    if confirm.digest != proposal.digest
        || confirm.typed_short_digest != proposal.digest[..12]
        || Timestamp::now().as_second() >= pending.expires_at
    {
        wire::write_frame(&mut &*stream, &Outcome::Denied)?;
        return Ok(Outcome::Denied);
    }
    let authorized = polkit(peer, &proposal, stream)?;
    let current_policy = Policy::load()?;
    let current_peer = admit_peer(stream, effective, &current_policy)?;
    let now = Timestamp::now();
    let fresh = spool.get(&spool_id)?.ok_or_else(denied)?;
    let current_target = record_target(&fresh, &current_policy, now)?;
    if !pending.confirm(CurrentApproval {
        peer: current_peer,
        proposal_digest: *digest.as_bytes(),
        policy_digest: *current_policy.digest.as_bytes(),
        kernel_id: current_target.kernel_id.get(),
        now: now.as_second(),
        connected: connected(stream)?,
        polkit_authorized: authorized,
    }) {
        wire::write_frame(&mut &*stream, &Outcome::Denied)?;
        return Ok(Outcome::Denied);
    }
    let outcome = dispatch(
        key,
        &current_policy,
        current_peer,
        &spool_id,
        &fresh,
        current_target,
        &proposal,
        now,
        stream,
    )?;
    wire::write_frame(&mut &*stream, &outcome)?;
    Ok(outcome)
}

fn admit_peer(stream: &UnixStream, effective: u32, policy: &Policy) -> Result<Peer> {
    let creds = rustix::net::sockopt::socket_peercred(stream)?;
    let uid = creds.uid.as_raw();
    let pid = u32::try_from(creds.pid.as_raw_pid())?;
    if !policy.ids.admits(effective, uid) || pid == 0 {
        return Err(denied().into());
    }
    let process = open_dir_nofollow(&Path::new("/proc").join(pid.to_string()))?;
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
    if evidence.events.is_empty()
        || !evidence.events.iter().all(|event| {
            event
                .actor
                .as_ref()
                .and_then(harw_dod_signals::Actor::raw_cgroup_id)
                == Some(kernel_id.get())
        })
    {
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
) -> Result<Proposal> {
    let expires_at = Timestamp::now().as_second().saturating_add(90);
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
    };
    let material = serde_json::to_vec(&(
        "harw:dod:freeze-proposal:v1",
        &view,
        policy.digest,
        peer.uid,
        peer.pid,
        peer.start_ticks,
    ))?;
    view.digest = ContentDigest::of(&material).to_string();
    Ok(view)
}

fn polkit(peer: Peer, proposal: &Proposal, stream: &UnixStream) -> Result<bool> {
    let subject = format!("{},{},{}", peer.pid, peer.start_ticks, peer.uid);
    let kernel_id = proposal.kernel_id.to_string();
    let hold = proposal.hold_secs.to_string();
    let mut process = Command::new("/usr/bin/pkcheck");
    process
        .env_clear()
        .env("LANG", "C")
        .args([
            "--action-id",
            "org.harw.dod.freeze",
            "--process",
            &subject,
            "--allow-user-interaction",
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    for (name, value) in [
        ("finding", proposal.finding.as_str()),
        ("cgroup", proposal.cgroup.as_str()),
        ("kernel_id", kernel_id.as_str()),
        ("rule", proposal.rule.as_str()),
        ("severity", proposal.severity.as_str()),
        ("hold_secs", hold.as_str()),
        ("proposal_digest", proposal.digest.as_str()),
        ("short_digest", &proposal.digest[..12]),
    ] {
        process.args(["-d", name, value]);
    }
    let mut child = process.spawn()?;
    let start = Instant::now();
    let wait = loop {
        match child.try_wait() {
            Ok(Some(status)) => break Ok(status.success()),
            Ok(None) => {}
            Err(error) => break Err(error),
        }
        match connected(stream) {
            Ok(true) if start.elapsed() < POLICY_MAX_WAIT => {}
            Ok(_) => break Ok(false),
            Err(error) => break Err(error),
        }
        std::thread::sleep(Duration::from_millis(100));
    };
    let _ = child.kill();
    let _ = child.wait();
    Ok(wait?)
}

#[derive(Serialize)]
struct Intent<'a> {
    proposal: &'a Proposal,
    record: String,
    approver_uid: u32,
    nonce: [u8; 16],
    authorized_at: Timestamp,
}

#[allow(clippy::too_many_arguments)]
fn dispatch(
    key: &ProofKey,
    policy: &Policy,
    peer: Peer,
    spool_id: &SpoolId,
    record: &FindingRecord,
    target: CgroupTarget,
    proposal: &Proposal,
    now: Timestamp,
    stream: &UnixStream,
) -> Result<Outcome> {
    let actor = format!("uid:{}", peer.uid);
    let decision = OperatorDecision::new(Verdict::Confirmed, &actor, now, record.digest());
    let checked = triage_record_operator(record, decision)?;
    let stage = Ladder::stage_for_or_reject(&checked)?;
    let action = WardenAction::FreezeCgroup {
        cgroup: target.path.clone(),
    };
    if !Ladder::admissible(&action, stage) {
        return Err(denied().into());
    }
    let mut nonce = [0; 16];
    if rustix::rand::getrandom(&mut nonce[..], rustix::rand::GetRandomFlags::empty())?
        != nonce.len()
    {
        return Err(denied().into());
    }
    if fs::read_dir(STATE)?.take(MAX_APPROVALS + 2).count() >= MAX_APPROVALS {
        return Err(denied().into());
    }
    let state = Path::new(STATE);
    let id = record.digest().to_string();
    durable_new(
        &state.join(format!("{id}.intent")),
        &Intent {
            proposal,
            record: spool_id.to_string(),
            approver_uid: peer.uid,
            nonce,
            authorized_at: now,
        },
    )?;

    let warden = match connect_warden(policy.file.warden_uid) {
        Ok(fd) => fd,
        Err(_) => {
            durable_new(&state.join(format!("{id}.outcome")), &Outcome::Denied)?;
            return Ok(Outcome::Denied);
        }
    };
    // A policy or peer change during intent fsync or socket setup still
    // prevents signing. No endpoint setup follows this admission.
    let latest = Policy::load()?;
    let issued_at = Timestamp::now();
    if latest.digest != policy.digest
        || issued_at.as_second() >= proposal.expires_at
        || admit_peer(stream, policy.ids.escalator, &latest)? != peer
        || !connected(stream)?
        || cgroup_dir(&target.path)?.metadata()?.ino() != target.kernel_id.get()
    {
        durable_new(&state.join(format!("{id}.outcome")), &Outcome::Denied)?;
        return Ok(Outcome::Denied);
    }
    let ticket = AuthorizationBody {
        finding_id: record.finding_id().clone(),
        approver: ApprovalActor::Operator { id: actor },
        action: action.clone(),
        stage,
        target: target.clone(),
        hold_secs: Some(HOLD_SECS),
        irreversible_ack: false,
        nonce,
        issued_at,
        expires_at: issued_at.checked_add(SignedDuration::from_secs(15))?,
    };
    let proof = SignedAuthorization::sign(key, &KeyId::new("escalator")?, ticket);
    let reply = warden_request(&warden, &WardenRequest::new(action.clone(), proof));
    let outcome = match reply {
        Ok(WardenResponse::Executed { audit })
            if audit.action == action
                && audit.audit_name == action.audit_name()
                && frozen(&target).unwrap_or(false) =>
        {
            Outcome::ObservedFrozen
        }
        // A refusal may follow an execution/verification failure. Preserve
        // uncertainty at this boundary until a separate audit reconciliation.
        _ => Outcome::Unresolved,
    };
    if durable_new(&state.join(format!("{id}.outcome")), &outcome).is_err() {
        return Ok(Outcome::Unresolved);
    }
    Ok(outcome)
}

fn durable_new(path: &Path, value: &impl Serialize) -> Result<()> {
    let bytes = serde_json::to_vec(value)?;
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)?;
    file.write_all(&bytes)?;
    file.sync_all()?;
    File::open(Path::new(STATE))?.sync_all()?;
    Ok(())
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

fn warden_request(fd: &std::os::fd::OwnedFd, request: &WardenRequest) -> Result<WardenResponse> {
    use rustix::net::{RecvFlags, SendFlags, recv, send};
    let bytes = serde_json::to_vec(request)?;
    if send(fd, &bytes, SendFlags::NOSIGNAL)? != bytes.len() {
        return Err(denied().into());
    }
    let mut frame = [0u8; 4096];
    let (copied, len) = recv(fd, &mut frame[..], RecvFlags::TRUNC)?;
    if copied == 0 || copied != len {
        return Err(denied().into());
    }
    let reply: WardenReply = serde_json::from_slice(&frame[..copied])?;
    if reply.version != WARDEN_PROTOCOL_VERSION {
        return Err(denied().into());
    }
    Ok(reply.outcome)
}

fn frozen(target: &CgroupTarget) -> Result<bool> {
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
            Some(true) => return Ok(true),
            Some(false) if start.elapsed() < Duration::from_secs(2) => {
                std::thread::sleep(Duration::from_millis(50));
            }
            _ => return Ok(false),
        }
    }
}
