//! Bind the fixed Polkit action to the live peer and exact reviewed proposal.

use std::os::unix::net::UnixStream;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use jiff::Timestamp;

use super::{AdmittedPeer, Result, connected, process_alive};
use crate::wire::{Action, Proposal};

const POLICY_MAX_WAIT: Duration = Duration::from_secs(60);

pub(super) fn authorize(
    admitted: &AdmittedPeer,
    proposal: &Proposal,
    stream: &UnixStream,
    deadline: Instant,
) -> Result<bool> {
    let peer = admitted.initial;
    if !connected(stream)? || !process_alive(&admitted.pidfd)? || Instant::now() >= deadline {
        return Ok(false);
    }
    let subject = format!("{},{},{}", peer.pid, peer.start_ticks, peer.uid);
    let kernel_id = proposal.kernel_id.to_string();
    let hold = proposal.hold_secs.to_string();
    let expires_at = proposal.expires_at.to_string();
    let mut process = Command::new("/usr/bin/pkcheck");
    process
        .env_clear()
        .env("LANG", "C")
        .args([
            "--action-id",
            match proposal.action {
                Action::Freeze => "org.harw.dod.freeze",
                Action::Thaw => "org.harw.dod.early-thaw",
                Action::IsolateNetwork => "org.harw.dod.isolate-network",
                Action::LiftIsolation => "org.harw.dod.lift-isolation",
                Action::KillProcessTree => "org.harw.dod.kill-process-tree",
            },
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
        ("expires_at", expires_at.as_str()),
        ("proposal_digest", proposal.digest.as_str()),
        ("short_digest", &proposal.digest[..12]),
    ] {
        process.args(["-d", name, value]);
    }
    if let Some(original) = &proposal.original {
        process.args(["-d", "original_approval", &original.approval_digest]);
        process.args(["-d", "original_thaw_at", &original.thaw_at.to_string()]);
    }
    if let Some(isolation) = &proposal.original_isolation {
        process.args([
            "-d",
            "original_isolation_approval",
            &isolation.approval_digest,
        ]);
        process.args([
            "-d",
            "isolation_issued_at",
            &isolation.issued_at.to_string(),
        ]);
    }
    let mut child = process.spawn()?;
    let start = Instant::now();
    let wait = loop {
        match child.try_wait() {
            Ok(Some(status)) => break Ok(status.success()),
            Ok(None) => {}
            Err(error) => break Err(error),
        }
        match connected(stream)
            .and_then(|connected| Ok(connected && process_alive(&admitted.pidfd)?))
        {
            Ok(true)
                if start.elapsed() < POLICY_MAX_WAIT
                    && Instant::now() < deadline
                    && Timestamp::now().as_second() < proposal.expires_at => {}
            Ok(_) => break Ok(false),
            Err(error) => break Err(error),
        }
        std::thread::sleep(Duration::from_millis(100));
    };
    let _ = child.kill();
    let _ = child.wait();
    Ok(wait?)
}
