#[path = "entry.rs"]
mod entry;
#[cfg(all(target_os = "linux", feature = "onion"))]
#[path = "managed.rs"]
mod managed;
#[path = "open_receipts.rs"]
mod open_receipts;
#[path = "pinned.rs"]
mod pinned;

#[cfg(all(target_os = "linux", feature = "onion"))]
use self::managed as backend;
#[cfg(not(all(target_os = "linux", feature = "onion")))]
use self::pinned as backend;
pub(crate) use entry::run;

fn resolve_terminal_alias(alias: &str) -> Result<crate::attach_cmd::Target, String> {
    crate::attach_cmd::resolve_target(&crate::cli::AttachArgs {
        host: Some(alias.to_owned()),
        socket: None,
        session: None,
        in_process: false,
        rollover_preflight: false,
        rollover_recover: None,
        rollover_fetch: false,
    })
}

fn require_pinned_alias(home: &std::path::Path, alias: &str) -> Result<(), String> {
    crate::attach_cmd::require_unmanaged_alias(home, alias)
}
