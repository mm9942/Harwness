use super::*;
use harw_protocol::terminal::{
    TerminalBlock, TerminalErrorCode as Refusal, TerminalSize, TerminalSnapshot, TerminalState,
};
use harw_terminal::{TerminalAccess, TerminalAttachment, TerminalOutput, TerminalService};
use std::cell::Cell;

const PROFILE: &str = "shell";
const SIZE: TerminalSize = TerminalSize { rows: 24, cols: 80 };
const RESIZED: TerminalSize = TerminalSize { rows: 37, cols: 98 };
const RACE: &str = "00000000000000000000000000000001";
const REVOKE: &str = "00000000000000000000000000000002";
const OUTSIDE: &str = "00000000000000000000000000000008";
const BROKER: [&str; 2] = [
    "00000000000000000000000000000003",
    "00000000000000000000000000000004",
];
const LAUNCHER: [&str; 2] = [
    "00000000000000000000000000000005",
    "00000000000000000000000000000006",
];

pub(super) fn exercise(config: &Path, step: &str) -> TestResult {
    let service = TerminalService::from_file(config)?;
    assert!(!service.requires_owner());
    let access = service.access(identity()?, Arc::new(|| true))?;
    let (profiles, limits) = eventually(|| Ok(access.ready().ok()))?;
    assert_eq!(profiles.len(), 1);
    assert_eq!(profiles[0].id, PROFILE);
    assert_eq!(profiles[0].account, "pr180work");
    assert_eq!(limits.sessions_per_device, 2);
    assert_eq!(limits.sessions_per_node, 8);
    assert_eq!(limits.output_buffer_bytes, 256 * 1024);
    assert_eq!(limits.max_block_bytes, 16 * 1024);
    match step {
        "terminal-grants" => grants(&service, &access),
        "terminal-live" => interrupt(&access, BROKER, false),
        "terminal-reopen" => recover(&access),
        "terminal-launcher" => interrupt(&access, LAUNCHER, true),
        _ => Err("unexpected terminal step".into()),
    }
}

fn open(
    access: &TerminalAccess,
    request: &str,
) -> TestResult<(TerminalAttachment, TerminalSnapshot)> {
    let (writer, opened) = access.open(request, PROFILE, SIZE)?;
    let writer = writer.ok_or("missing fresh PTY")?;
    let mut output = Vec::new();
    eventually(|| {
        match writer.output(output.len() as u64)? {
            TerminalOutput::Pending => {}
            TerminalOutput::Block(block) => {
                assert_eq!(block.offset, output.len() as u64);
                output.extend(block.bytes);
                assert!(output.len() < 4096);
            }
            _ => return Err("isolated PTY closed before readiness".into()),
        }
        Ok(String::from_utf8_lossy(&output)
            .contains("READY:2001")
            .then_some(()))
    })?;
    let (retry, same) = access.open(request, PROFILE, SIZE)?;
    assert!(retry.is_none());
    assert_eq!(same.handle, opened.handle);
    assert!(matches!(
        access.open(request, PROFILE, RESIZED),
        Err(Refusal::Invalid)
    ));
    Ok((writer, opened))
}

fn grants(service: &Arc<TerminalService>, access: &TerminalAccess) -> TestResult {
    let other = TerminalIdentity {
        key_fingerprint: [18; 32],
        ..identity()?
    };
    let wrong = service.access(other, Arc::new(|| true))?;
    assert!(matches!(wrong.ready(), Err(Refusal::Denied)));
    assert!(matches!(
        access.open(RACE, "owner-root", SIZE),
        Err(Refusal::Denied)
    ));
    // An existing folder outside the workspace. The refusal reserves no lease.
    assert_eq!(
        access.open_in(OUTSIDE, PROFILE, SIZE, "/etc").err(),
        Some(Refusal::DirectoryUnavailable)
    );
    assert!(service.access(identity()?, Arc::new(|| false)).is_err());
    let replaced = Cell::new(false);
    let refused = access.open_on_ingress(RACE, PROFILE, SIZE, &|| {
        // The stopped trampoline and the pending receipt already exist.
        // Replace the real grant file while the enrollment check is in flight.
        replaced.set(barrier("replace-policy").is_ok());
        replaced.get()
    });
    assert!(replaced.get());
    assert!(matches!(refused, Err(Refusal::Denied)));
    assert!(matches!(
        access.open(RACE, PROFILE, SIZE),
        Err(Refusal::Stale)
    ));
    barrier("cancelled-before-commit")?;

    let (writer, opened) = open(access, REVOKE)?;
    let observation = eventually(|| Ok(access.session_observation(&opened.handle)))?;
    // Independent check in the disposable fixture's own delegated subtree.
    // The launcher alone reads the controls below this private directory.
    let path = format!(
        "/sys/fs/cgroup/system.slice/harw-pr180-observe.service/terminal/terminal-{}",
        opened.handle.id
    );
    let leaf = std::fs::symlink_metadata(&path)?;
    assert!(leaf.is_dir());
    let boot = std::fs::read_to_string("/proc/sys/kernel/random/boot_id")?;
    let expected = harw_types::dod_audit::observed_cgroup(
        boot.trim(),
        &path,
        std::os::unix::fs::MetadataExt::ino(&leaf),
    );
    assert!(
        Some(observation) == expected,
        "terminal cgroup evidence mismatch"
    );
    assert!(wrong.session_observation(&opened.handle).is_none());
    let input = TerminalBlock {
        offset: 0,
        bytes: b"one\n".to_vec(),
    };
    assert_eq!(writer.input(&input)?, 4);
    assert_eq!(writer.input(&input), Err(Refusal::Invalid));
    let detached = writer.detach()?;
    assert_eq!(detached.input_offset, 4);
    let (next, attached) = access.attach(&detached.handle, detached.output_end)?;
    assert_eq!(attached.handle.id, opened.handle.id);
    assert_eq!(attached.handle.epoch, opened.handle.epoch + 1);
    assert!(access.session_observation(&opened.handle).is_none());
    assert_eq!(
        eventually(|| Ok(access.session_observation(&attached.handle)))?,
        observation
    );
    assert_eq!(writer.resize(RESIZED), Err(Refusal::Stale));
    assert_eq!(next.resize(RESIZED)?, RESIZED);
    assert_eq!(
        next.input(&TerminalBlock {
            offset: 4,
            bytes: b"flood\n".to_vec()
        })?,
        10
    );
    let retained = eventually(|| {
        let current = access.status(&attached.handle)?;
        if current.output_end < 300_000 {
            return Ok(None);
        }
        let TerminalOutput::Block(tail) = next.output(current.output_end - 32)? else {
            return Ok(None);
        };
        Ok(String::from_utf8_lossy(&tail.bytes)
            .contains("DONE:flood")
            .then_some(current))
    })?;
    assert_eq!(retained.output_end - retained.output_start, 256 * 1024);
    assert!(
        matches!(next.output(0)?, TerminalOutput::Gap { from: 0, to } if to == retained.output_start)
    );
    let final_handle = next.detach()?.handle;
    barrier(&format!("revoke-detached {}", final_handle.id))?;
    assert!(access.session_observation(&final_handle).is_none());
    assert!(matches!(access.ready(), Err(Refusal::Denied)));
    assert!(matches!(
        access.attach(&final_handle, retained.output_end),
        Err(Refusal::Denied)
    ));
    assert!(access.list()?.is_empty());
    barrier("restore-policy")?;
    assert!(access.ready().is_ok());
    assert!(matches!(
        access.open(REVOKE, PROFILE, SIZE),
        Err(Refusal::Stale)
    ));
    Ok(())
}

fn interrupt(access: &TerminalAccess, requests: [&str; 2], launcher: bool) -> TestResult {
    let (_writer, first) = open(access, requests[0])?;
    let (second_writer, _) = open(access, requests[1])?;
    let second = second_writer.detach()?;
    assert!(matches!(
        access.open("00000000000000000000000000000007", PROFILE, SIZE),
        Err(Refusal::Busy)
    ));
    let event = if launcher {
        "stop-launcher"
    } else {
        "stop-broker"
    };
    barrier(&format!("{event} {} {}", first.handle.id, second.handle.id))?;
    assert!(launcher, "broker survived required interruption");
    assert!(matches!(access.ready(), Err(Refusal::Unavailable)));
    for handle in [&first.handle, &second.handle] {
        eventually(|| Ok((access.status(handle)?.state == TerminalState::Closing).then_some(())))?;
        assert!(access.session_observation(handle).is_none());
        assert!(access.attach(handle, 0).is_err());
    }
    Ok(())
}

fn recover(access: &TerminalAccess) -> TestResult {
    for request in BROKER {
        let row = eventually(|| {
            let (writer, row) = access.open(request, PROFILE, SIZE)?;
            assert!(writer.is_none());
            assert_eq!(row.open_request_id, request);
            Ok((row.state == TerminalState::Lost).then_some(row))
        })?;
        assert_eq!(row.output_start, row.output_end);
        assert!(access.session_observation(&row.handle).is_none());
        assert!(access.attach(&row.handle, row.output_end).is_err());
        barrier(&format!("lost {} {}", request, row.handle.id))?;
    }
    Ok(())
}
