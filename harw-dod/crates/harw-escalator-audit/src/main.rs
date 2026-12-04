//! Publish retained outcomes while the deployed Escalator journal is quiescent.

#![forbid(unsafe_code)]

fn main() -> std::process::ExitCode {
    #[cfg(target_os = "linux")]
    {
        if std::env::args_os().len() != 1 {
            eprintln!("usage: harw-escalator-audit");
            return std::process::ExitCode::FAILURE;
        }
        match harw_escalator_audit::publish_quiescent() {
            Ok(()) => return std::process::ExitCode::SUCCESS,
            Err(error) => eprintln!("harw-escalator-audit: {error}"),
        }
    }
    #[cfg(not(target_os = "linux"))]
    eprintln!("harw-escalator-audit requires Linux");
    std::process::ExitCode::FAILURE
}
