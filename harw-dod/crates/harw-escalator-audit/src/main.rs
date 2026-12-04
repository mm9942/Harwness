//! Publish retained outcomes while the deployed Escalator journal is quiescent.

#![forbid(unsafe_code)]

fn main() -> std::process::ExitCode {
    #[cfg(target_os = "linux")]
    {
        let args: Vec<_> = std::env::args_os().skip(1).take(2).collect();
        let outcome = match args.as_slice() {
            [] => harw_escalator_audit::publish_quiescent(),
            [mode] if mode == "--reconcile" => harw_escalator_audit::reconcile_installed(),
            _ => {
                eprintln!("usage: harw-escalator-audit [--reconcile]");
                return std::process::ExitCode::FAILURE;
            }
        };
        match outcome {
            Ok(()) => return std::process::ExitCode::SUCCESS,
            Err(error) => eprintln!("harw-escalator-audit: {error}"),
        }
    }
    #[cfg(not(target_os = "linux"))]
    eprintln!("harw-escalator-audit requires Linux");
    std::process::ExitCode::FAILURE
}
