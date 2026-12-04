//! Publish retained outcomes while the deployed Escalator journal is quiescent.

#![forbid(unsafe_code)]

#[cfg(target_os = "linux")]
mod installed;
#[cfg(target_os = "linux")]
mod journal;

fn main() -> std::process::ExitCode {
    #[cfg(target_os = "linux")]
    match installed::publish() {
        Ok(()) => return std::process::ExitCode::SUCCESS,
        Err(error) => eprintln!("harw-escalator-audit: {error}"),
    }
    #[cfg(not(target_os = "linux"))]
    eprintln!("harw-escalator-audit requires Linux");
    std::process::ExitCode::FAILURE
}
