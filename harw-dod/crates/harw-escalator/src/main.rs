#![forbid(unsafe_code)]

#[cfg(any(test, target_os = "linux"))]
mod authority;
#[cfg(target_os = "linux")]
mod journal;
#[cfg(target_os = "linux")]
mod service;
#[cfg(target_os = "linux")]
mod wire;

fn main() -> std::process::ExitCode {
    #[cfg(target_os = "linux")]
    match service::run() {
        Ok(()) => return std::process::ExitCode::SUCCESS,
        Err(error) => eprintln!("harw-escalator: {error}"),
    }
    #[cfg(not(target_os = "linux"))]
    eprintln!("harw-escalator requires Linux");
    std::process::ExitCode::FAILURE
}
