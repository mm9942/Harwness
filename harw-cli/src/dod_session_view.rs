//! Operator DoD projection for the authenticated session listeners.

pub(crate) fn snapshot(
    home: &std::path::Path,
    request: harw_protocol::dod::SnapshotRequest,
    options: harw_session_host::dod_read::DodReadOptions,
    owner: Option<&harw_runtime::dod_watch::DodOwnerHandle>,
) -> Result<harw_protocol::dod::Snapshot, harw_protocol::PortError> {
    use harw_runtime::dod_watch::{DodOwnerHandle, DodOwnerReadOptions};

    DodOwnerHandle::snapshot(
        owner,
        home,
        request,
        DodOwnerReadOptions {
            question_paging: options.question_paging,
            actor: options.actor,
        },
    )
}
