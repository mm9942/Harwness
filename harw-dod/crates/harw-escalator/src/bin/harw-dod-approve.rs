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

    let mut args = std::env::args().skip(1);
    let usage = || io::Error::other("usage: harw-dod-approve <spool-id> [--thaw]");
    let spool_id = args.next().ok_or_else(usage)?;
    let action = match args.next().as_deref() {
        None => Action::Freeze,
        Some("--thaw") if args.next().is_none() => Action::Thaw,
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
    match (action, proposal.original.as_ref()) {
        (Action::Freeze, None) => println!(
            "Freeze cgroup {:?} (kernel ID {}) for {} seconds.",
            proposal.cgroup, proposal.kernel_id, proposal.hold_secs
        ),
        (Action::Thaw, Some(original)) if valid_digest(&original.approval_digest) => {
            println!(
                "Thaw cgroup {:?} (kernel ID {}) before its timed hold ends.",
                proposal.cgroup, proposal.kernel_id
            );
            println!(
                "Original Freeze approval {}. Scheduled thaw {}.",
                original.approval_digest, original.thaw_at
            );
        }
        _ => return Err(io::Error::other("invalid original Freeze scope")),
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
    write_frame(
        &mut &stream,
        &Confirmation {
            typed_short_digest: short.into(),
            digest: proposal.digest,
        },
    )?;
    show_outcome(read_frame::<Outcome>(&mut input)?)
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
