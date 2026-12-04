#[path = "terminal_cmd/entry.rs"]
mod entry;
#[path = "terminal_cmd/open_receipts.rs"]
mod open_receipts;
#[path = "terminal_cmd/pinned.rs"]
mod pinned;

use self::pinned as backend;
pub(crate) use entry::run;

fn resolve_terminal_alias(alias: &str) -> Result<crate::attach_cmd::Target, String> {
    crate::attach_cmd::resolve_target(&crate::cli::AttachArgs {
        host: Some(alias.to_owned()),
        socket: None,
        session: None,
    })
}

fn require_pinned_alias(_home: &std::path::Path, _alias: &str) -> Result<(), String> {
    Ok(())
}
