use super::*;
use harw_protocol::operator_command::{
    Channel, CommandSpec, CommandState, MAX_OUTPUT_BYTES, ProfileInfo, Receipt, Refusal,
};
use harw_terminal::operator_command::{
    OperatorCommandAccess, OperatorCommandIdentity, OperatorCommandService,
};

const DONE: &str = "10000000000000000000000000000001";
const UNKNOWN: &str = "10000000000000000000000000000002";
const CANCEL: &str = "10000000000000000000000000000003";

fn accepted<T>(answer: Result<T, Refusal>) -> io::Result<T> {
    answer.map_err(|reason| io::Error::other(format!("isolated command refused: {reason:?}")))
}

fn receipt(spec: &CommandSpec, id: &str) -> TestResult<Receipt> {
    Ok(Receipt {
        request_id: id.into(),
        digest: accepted(spec.digest())?,
    })
}

pub(super) fn exercise(config: &Path, step: &str) -> TestResult {
    let service = OperatorCommandService::from_file(config)?;
    assert!(!service.requires_owner());
    let caller = identity()?;
    let actor = |key_fingerprint| OperatorCommandIdentity {
        tenant: caller.tenant.clone(),
        device: caller.device.clone(),
        peer_node: caller.peer_node.clone(),
        key_fingerprint,
        node: caller.node.clone(),
    };
    assert!(
        service
            .admit(actor(caller.key_fingerprint), Arc::new(|| false))
            .is_err()
    );
    assert!(service.admit(actor([18; 32]), Arc::new(|| true)).is_err());
    let access = accepted(service.admit(actor(caller.key_fingerprint), Arc::new(|| true)))?;
    let file: serde_json::Value = serde_json::from_slice(&std::fs::read(config)?)?;
    let profile: ProfileInfo = serde_json::from_value(file["profiles"][0]["info"].clone())?;
    assert_eq!(profile.account, "pr180review");
    assert_eq!(profile.id, "diagnostics");
    assert_eq!(profile.cwd, "scratch");
    assert_eq!(profile.argv[0], "/usr/bin/bash");
    if step == "command-offline" {
        assert!(accepted(access.ready())?.is_empty());
    } else {
        let advertised = eventually(|| {
            let entries = accepted(access.ready())?;
            Ok((!entries.is_empty()).then_some(entries))
        })?;
        assert_eq!(advertised, vec![profile.clone()]);
    }
    let spec = CommandSpec {
        node: caller.node,
        profile: profile.id,
        cwd: profile.cwd,
        argv: profile.argv,
    };
    if step == "command-live" {
        for changed in [
            CommandSpec {
                cwd: "other".into(),
                ..spec.clone()
            },
            CommandSpec {
                argv: vec!["/usr/bin/true".into()],
                ..spec.clone()
            },
        ] {
            let token = receipt(&changed, DONE)?;
            assert!(matches!(
                access.submit(changed, token.clone()),
                Err(Refusal::Denied)
            ));
            assert_eq!(access.status(&token), Err(Refusal::NotFound));
        }
        observe_output(&access, &spec, DONE)?;
        // The supervisor releases the real process, verifies the completed
        // durable receipt, then kills this broker before it reads the result.
        barrier("lose-committed-reply")?;
        return Err("broker survived loss of reply".into());
    }
    original(&access, &spec, DONE, CommandState::Exited)?;
    if step == "command-reopen" {
        barrier("receipt-only")?;
        observe_output(&access, &spec, UNKNOWN)?;
        // An effect is visible but the command has not yet finished. This
        // time the crash must leave an uncertain receipt after recovery.
        barrier("lose-running-reply")?;
        return Err("broker survived interrupted command".into());
    }
    original(&access, &spec, UNKNOWN, CommandState::OutcomeUnknown)?;
    if step == "command-unknown" {
        barrier("unknown-only")?;
        observe_output(&access, &spec, CANCEL)?;
        let token = receipt(&spec, CANCEL)?;
        assert_eq!(
            accepted(access.cancel(&token))?.state,
            CommandState::Cancelling
        );
        let state = eventually(|| {
            let status = accepted(access.status(&token))?;
            Ok(status.state.is_final().then_some(status.state))
        })?;
        assert_eq!(state, CommandState::Cancelled);
    }
    original(&access, &spec, CANCEL, CommandState::Cancelled)?;
    Ok(())
}

fn original(
    access: &OperatorCommandAccess,
    spec: &CommandSpec,
    id: &str,
    expected: CommandState,
) -> TestResult {
    let token = receipt(spec, id)?;
    let status = accepted(access.status(&token))?;
    assert_eq!(status.receipt, token);
    assert_eq!(status.state, expected);
    if expected == CommandState::Exited {
        assert_eq!(status.exit_code, Some(0));
        assert_eq!((status.stdout_bytes, status.stderr_bytes), (65_536, 65_536));
        assert!(status.stdout_truncated && status.stderr_truncated);
    }
    let retry = accepted(access.submit(spec.clone(), token.clone()))?;
    assert!(retry.run.is_none());
    assert_eq!(retry.status, status);
    let swapped = CommandSpec {
        cwd: "other".into(),
        ..spec.clone()
    };
    let changed = receipt(&swapped, id)?;
    assert_eq!(access.status(&changed), Err(Refusal::Conflict));
    assert!(matches!(
        access.submit(swapped, changed),
        Err(Refusal::Conflict)
    ));
    Ok(())
}

fn observe_output(access: &OperatorCommandAccess, spec: &CommandSpec, id: &str) -> TestResult {
    let token = receipt(spec, id)?;
    let submission = accepted(access.submit(spec.clone(), token.clone()))?;
    let run = submission.run.ok_or("fresh isolated command missing")?;
    let mut stdout = Vec::new();
    let mut stderr = Vec::new();
    eventually(|| {
        let progress = accepted(access.progress(&run, stdout.len() as u64, stderr.len() as u64))?;
        assert!(!progress.status.state.is_final());
        if let Some(block) = progress.stdout {
            assert_eq!(block.channel, Channel::Stdout);
            assert_eq!(block.offset, stdout.len() as u64);
            stdout.extend(block.bytes);
        }
        // Delay stderr consumption so a shared channel cursor cannot pass.
        if stdout.len() == MAX_OUTPUT_BYTES
            && let Some(block) = progress.stderr
        {
            assert_eq!(block.channel, Channel::Stderr);
            assert_eq!(block.offset, stderr.len() as u64);
            stderr.extend(block.bytes);
        }
        Ok((stderr.len() == MAX_OUTPUT_BYTES
            && progress.status.stdout_truncated
            && progress.status.stderr_truncated)
            .then_some(()))
    })?;
    assert_eq!(stdout.len(), MAX_OUTPUT_BYTES);
    assert_eq!(stdout[0], b'O');
    assert_eq!(stderr[0], b'E');
    assert!(
        stdout[1..]
            .iter()
            .chain(&stderr[1..])
            .all(|byte| *byte == b'0')
    );
    let retry = accepted(access.submit(spec.clone(), token))?;
    assert!(retry.run.is_none());
    assert_eq!(retry.status.state, CommandState::Running);
    Ok(())
}
