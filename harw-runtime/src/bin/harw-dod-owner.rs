//! Dedicated DoD dispatcher service entrypoint.

#[cfg(target_os = "linux")]
fn main() -> std::process::ExitCode {
    use std::path::Path;
    use std::process::ExitCode;

    use harw_types::ContentDigest;

    let args: Vec<_> = std::env::args_os().skip(1).collect();
    let usage = "usage: harw-dod-owner --socket PATH --decision-dir PATH --mode notify
       harw-dod-owner handoff < CHECKPOINT
       harw-dod-owner handoff --confirm DIGEST < CHECKPOINT";
    if args.len() == 1 && args[0] == "--help" {
        println!("{usage}");
        return ExitCode::SUCCESS;
    }
    if let [socket_flag, socket, dir_flag, dir, mode_flag, mode] = args.as_slice()
        && socket_flag == "--socket"
        && dir_flag == "--decision-dir"
        && mode_flag == "--mode"
        && mode == "notify"
    {
        return match harw_runtime::dod_watch::serve_notify_owner(Path::new(socket), Path::new(dir))
        {
            Ok(()) => ExitCode::SUCCESS,
            Err(error) => {
                eprintln!("harw-dod-owner: {error}");
                ExitCode::FAILURE
            }
        };
    }
    // Offline and explicit: the first form only previews, the second publishes.
    let handoff = match args.as_slice() {
        [action] if action == "handoff" => Some(None),
        [action, flag, digest] if action == "handoff" && flag == "--confirm" => digest
            .to_str()
            .and_then(|text| text.parse::<ContentDigest>().ok())
            .map(Some),
        _ => None,
    };
    if let Some(confirm) = handoff {
        let report = harw_runtime::dod_watch::handoff_owner(std::io::stdin().lock(), confirm)
            .and_then(|report| Ok(serde_json::to_string(&report)?));
        return match report {
            Ok(report) => {
                println!("{report}");
                ExitCode::SUCCESS
            }
            Err(error) => {
                eprintln!("harw-dod-owner: {error}");
                ExitCode::FAILURE
            }
        };
    }
    eprintln!("{usage}");
    ExitCode::FAILURE
}

#[cfg(not(target_os = "linux"))]
fn main() -> std::process::ExitCode {
    eprintln!("harw-dod-owner requires Linux");
    std::process::ExitCode::FAILURE
}
