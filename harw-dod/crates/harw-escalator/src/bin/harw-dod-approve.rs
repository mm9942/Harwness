#![forbid(unsafe_code)]

#[cfg(target_os = "linux")]
#[path = "../wire.rs"]
mod wire;

#[cfg(target_os = "linux")]
fn run() -> std::io::Result<()> {
    use std::io::{self, IsTerminal as _, Write as _};
    use std::os::unix::net::UnixStream;
    use std::time::Instant;
    use wire::{
        Action, Confirmation, Outcome, Review, ReviewResponse, bind_timeouts, read_frame,
        write_frame,
    };

    const USAGE: &str = "usage: harw-dod-approve <spool-id> \
        [--thaw | --isolate-network | --lift-isolation | --kill-process-tree]";

    let mut args = std::env::args().skip(1);
    let usage = || io::Error::other(USAGE);
    let spool_id = args.next().ok_or_else(usage)?;
    let action = match args.next().as_deref() {
        None => Action::Freeze,
        Some(flag) if args.next().is_none() => match flag {
            "--thaw" => Action::Thaw,
            "--isolate-network" => Action::IsolateNetwork,
            "--lift-isolation" => Action::LiftIsolation,
            "--kill-process-tree" => Action::KillProcessTree,
            _ => return Err(usage()),
        },
        _ => return Err(usage()),
    };
    if !io::stdin().is_terminal() || !io::stdout().is_terminal() {
        return Err(io::Error::other("use an independent operator terminal"));
    }
    let stream = UnixStream::connect(wire::APPROVER_SOCKET)?;
    let server = rustix::net::sockopt::socket_peercred(&stream)?;
    if server.uid.as_raw() != 0 || server.pid.as_raw_pid() != 1 {
        return Err(io::Error::other("untrusted Escalator listener"));
    }
    bind_timeouts(&stream)?;
    write_frame(&mut &stream, &Review { spool_id, action })?;
    let mut input = wire::read_before(&stream, Instant::now() + wire::TIMEOUT);
    let proposal = match read_frame::<ReviewResponse>(&mut input)? {
        ReviewResponse::Proposal { proposal } => proposal,
        ReviewResponse::Receipt { outcome } => return show_outcome(outcome),
    };
    let valid_digest = |digest: &str| {
        digest.len() == 64
            && digest
                .bytes()
                .all(|b| b.is_ascii_digit() || matches!(b, b'a'..=b'f'))
    };
    if proposal.action != action
        || !valid_digest(&proposal.digest)
        || !valid_digest(&proposal.record_digest)
    {
        return Err(io::Error::other("invalid proposal digest"));
    }
    match (
        action,
        proposal.original.as_ref(),
        proposal.original_isolation.as_ref(),
    ) {
        (Action::Freeze, None, None) => println!(
            "Freeze cgroup {:?} (kernel ID {}) for {} seconds.",
            proposal.cgroup, proposal.kernel_id, proposal.hold_secs
        ),
        (Action::Thaw, Some(original), None) if valid_digest(&original.approval_digest) => {
            println!(
                "Thaw cgroup {:?} (kernel ID {}) before its timed hold ends.",
                proposal.cgroup, proposal.kernel_id
            );
            println!(
                "Original Freeze approval {}. Scheduled thaw {}.",
                original.approval_digest, original.thaw_at
            );
        }
        (Action::IsolateNetwork, None, None) => {
            println!(
                "Cut all inbound and outbound network traffic of cgroup {:?} (kernel ID {}).",
                proposal.cgroup, proposal.kernel_id
            );
            println!(
                "The isolation has no timer. It stays until a separately approved \
                 --lift-isolation request with this spool ID."
            );
            println!("Open connections are lost and do not come back after a lift.");
        }
        (Action::LiftIsolation, None, Some(original))
            if valid_digest(&original.approval_digest) =>
        {
            println!(
                "Lift the network isolation of cgroup {:?} (kernel ID {}).",
                proposal.cgroup, proposal.kernel_id
            );
            println!(
                "Original isolation approval {}, issued {}.",
                original.approval_digest, original.issued_at
            );
            println!("{}", isolation_receipt(original.receipt));
            if original.target_present {
                println!("Its processes can use the network again.");
            } else {
                println!("The cgroup is gone. Only its remaining network rules are removed.");
            }
        }
        (Action::KillProcessTree, None, None) => {
            println!(
                "End every process in cgroup {:?} (kernel ID {}) and in all cgroups below it.",
                proposal.cgroup, proposal.kernel_id
            );
            println!("This is permanent and cannot be undone. Unsaved work is lost.");
        }
        _ => return Err(io::Error::other("invalid original approval scope")),
    }
    println!(
        "Finding {:?}, rule {:?}, severity {:?}.",
        proposal.finding, proposal.rule, proposal.severity
    );
    println!("Record digest {}", proposal.record_digest);
    println!("Proposal digest {}", proposal.digest);
    println!("Confirmation expires at Unix time {}.", proposal.expires_at);
    let short = &proposal.digest[..12];
    print!("Enter {short} to request independent authorization: ");
    io::stdout().flush()?;
    let mut answer = String::new();
    io::stdin().read_line(&mut answer)?;
    if answer.trim() != short {
        return Err(io::Error::other("confirmation cancelled"));
    }
    // A separate prompt, so that one habitual answer can never cover both.
    let irreversible_ack = match proposal.acknowledgement() {
        None => None,
        Some(phrase) => {
            print!("Type \"{phrase}\" to accept this consequence: ");
            io::stdout().flush()?;
            let mut typed = String::new();
            io::stdin().read_line(&mut typed)?;
            if typed.trim() != phrase {
                return Err(io::Error::other("confirmation cancelled"));
            }
            Some(typed.trim().to_owned())
        }
    };
    write_frame(
        &mut &stream,
        &Confirmation {
            typed_short_digest: short.into(),
            digest: proposal.digest,
            irreversible_ack,
        },
    )?;
    show_outcome(read_frame::<Outcome>(&mut input)?)
}

/// States what is known about the isolation a lift refers to.
#[cfg(target_os = "linux")]
fn isolation_receipt(receipt: wire::Outcome) -> &'static str {
    use wire::Outcome;
    match receipt {
        Outcome::ObservedIsolated => {
            "Isolation receipt: the Warden's native network rules were read back."
        }
        Outcome::RecordedExecution => {
            "Isolation receipt: the Warden recorded successful execution."
        }
        _ => "Isolation receipt: it is unknown whether the isolation was applied.",
    }
}

#[cfg(target_os = "linux")]
fn show_outcome(outcome: wire::Outcome) -> std::io::Result<()> {
    use std::io;
    use wire::Outcome;
    match outcome {
        Outcome::ObservedFrozen => {
            println!("Warden acknowledged the action and the target was observed frozen.")
        }
        Outcome::ObservedThawed => {
            println!("Warden acknowledged early Thaw and the target was observed thawed.")
        }
        Outcome::ObservedIsolated => {
            println!("The native rules were read back and isolate this target.");
        }
        Outcome::ObservedIsolationLifted => {
            println!("The native rules were read back and no longer isolate this target.");
        }
        Outcome::ObservedProcessesGone => {
            println!("Warden acknowledged the action. No process was observed in the cgroup.");
        }
        Outcome::RecordedExecution => {
            println!("The Warden recorded successful execution.");
        }
        Outcome::RecordedFailure => {
            return Err(io::Error::other(
                "the Warden recorded a failure; the effect is uncertain",
            ));
        }
        Outcome::Denied => return Err(io::Error::other("approval denied")),
        Outcome::NoEffect => return Err(io::Error::other("Warden confirmed no action was taken")),
        Outcome::Unresolved => {
            return Err(io::Error::other("outcome unresolved in Escalator ledger"));
        }
        Outcome::RetiredUnresolved => {
            return Err(io::Error::other(
                "unresolved approval retired without an execution claim",
            ));
        }
    }
    Ok(())
}

fn main() -> std::process::ExitCode {
    #[cfg(target_os = "linux")]
    match run() {
        Ok(()) => return std::process::ExitCode::SUCCESS,
        Err(error) => eprintln!("harw-dod-approve: {error}"),
    }
    #[cfg(not(target_os = "linux"))]
    eprintln!("harw-dod-approve requires Linux");
    std::process::ExitCode::FAILURE
}
