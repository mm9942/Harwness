//! Pinned and managed sessions lazily acquire bounded application carriers.
//! A failed domain never retries an RPC or falls back to the Session writer.

use std::{
    collections::{HashMap, HashSet, VecDeque},
    sync::Mutex,
    time::Duration,
};

use harw_protocol::{
    PortError,
    channel::{
        AttachmentChunk, AttachmentRead, AttachmentRef, ClientChannel, JobAction, JobControl,
        JobCursor, JobEvents, JobObservation, JobProgress, JobTable, JobView,
        METHOD_ATTACHMENT_READ, METHOD_JOB_CONTROL, METHOD_JOB_EVENTS, METHOD_JOB_TABLE,
    },
    session_wire::{
        FileReadParams, FileReadResult, MAX_CLIENT_MSG_ID_BYTES, MAX_OVERVIEW_ROWS,
        SESSION_FILE_CHUNK_BYTES,
    },
};
use harw_types::{ItemId, WorkId};
use serde::{Serialize, de::DeserializeOwned};

#[cfg(feature = "onion-files")]
use super::HelloAck;
use super::{
    Arc, CommandRunResult, Effect, JobTargetParams, JobsListParams, RemoteConnection, RemotePort,
    SessionId,
};

#[cfg(all(test, feature = "onion-files"))]
mod tests;

type Result<T> = std::result::Result<T, PortError>;
type FileKey = (SessionId, ItemId, u32);

#[derive(Default)]
pub(super) struct Observed {
    #[cfg(feature = "onion-files")]
    scope: std::sync::OnceLock<Arc<crate::conn::DomainVisit>>,
    #[cfg(feature = "onion")]
    platform: std::sync::OnceLock<crate::conn::PinnedDomains>,
    jobs: Mutex<HashMap<String, JobCursor>>,
    displayed: Mutex<VecDeque<JobCursor>>,
    decisions: Mutex<VecDeque<String>>,
    attachments: Mutex<HashMap<FileKey, AttachmentRef>>,
}

const MAX_DOWNLOADS: usize = 16;
const MAX_DISPLAYS: usize = 32;
const MAX_REQUESTS: usize = 256;
const CALL_DEADLINE: Duration = Duration::from_secs(60);

fn mismatch() -> PortError {
    PortError::Protocol("unverified client channel response".into())
}

fn stale() -> PortError {
    PortError::Denied("a current observation is required".into())
}

impl Observed {
    fn selection(&self, cursor: &JobCursor) -> Result<String> {
        #[cfg(feature = "onion-files")]
        {
            let visit = self.scope.get().ok_or_else(stale)?.purpose();
            let scope =
                serde_json::to_vec(&("harw.job-view/v1", visit, cursor)).map_err(|_| stale())?;
            Ok(harw_types::ContentDigest::of(&scope).to_string())
        }
        #[cfg(not(feature = "onion-files"))]
        {
            let _ = cursor;
            Err(stale())
        }
    }

    fn display(&self, cursor: JobCursor) -> Result<(String, JobProgress)> {
        let selection = self.selection(&cursor)?;
        let mut displayed = self.displayed.lock().map_err(|_| stale())?;
        let previous = displayed.iter().find(|row| row.work_id == cursor.work_id);
        let progress = cursor.progress(previous).ok_or_else(stale)?;
        displayed.retain(|row| row.work_id != cursor.work_id);
        if displayed.len() >= MAX_DISPLAYS {
            displayed.pop_front();
        }
        displayed.push_back(cursor);
        Ok((selection, progress))
    }

    fn take_displayed(&self, work_id: &str, selection: Option<&str>) -> Result<JobCursor> {
        let selection = selection.ok_or_else(stale)?;
        let mut displayed = self.displayed.lock().map_err(|_| stale())?;
        let index = displayed
            .iter()
            .position(|row| row.work_id.as_str() == work_id)
            .ok_or_else(stale)?;
        let row = &displayed[index];
        if self.selection(row)? != selection
            || self
                .jobs
                .lock()
                .map_err(|_| stale())?
                .get(work_id)
                .is_some_and(|latest| latest != row)
        {
            return Err(stale());
        }
        displayed.remove(index).ok_or_else(stale)
    }
}

fn exact_chunk(encoded: &str, remaining: u64) -> bool {
    let bytes = remaining.min(SESSION_FILE_CHUNK_BYTES as u64) as usize;
    let padding = (3 - bytes % 3) % 3;
    let body = encoded.as_bytes();
    if body.len() != bytes.div_ceil(3) * 4 {
        return false;
    }
    let (data, trailer) = body.split_at(body.len() - padding);
    data.iter()
        .all(|&b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'/'))
        && trailer.iter().all(|&b| b == b'=')
}

/// Cancel only the isolated visit if a call's owner disappears while awaiting
/// a response. This also frees the pending RPC slot on the actual transport.
struct Pending<'a>(Option<&'a RemoteConnection>);

impl Drop for Pending<'_> {
    fn drop(&mut self) {
        if let Some(connection) = self.0.take() {
            connection.abort_transport();
        }
    }
}

#[cfg(feature = "onion-files")]
fn options(channel: ClientChannel, anchor: &HelloAck) -> Result<crate::ConnectOptions> {
    let (_, label) = channel.domain_route().ok_or_else(stale)?;
    let mut options = crate::ConnectOptions::new(label);
    options.features = channel
        .domain_features()
        .iter()
        .filter(|name| anchor.features.iter().any(|granted| granted == **name))
        .map(|name| (*name).to_owned())
        .collect();
    let caps = anchor.granted.intersect(channel.domain_caps());
    if !channel.domain_hello(anchor.wire_minor, caps, &options.features) {
        return Err(stale());
    }
    options.requested_caps = Some(caps);
    let (bytes, items) = channel.domain_limits().ok_or_else(stale)?;
    options.limits.max_message_bytes = bytes;
    options.limits.max_frame_bytes = bytes;
    options.limits.max_in_flight = items;
    options.limits.response_buffer = items + 1;
    Ok(options)
}

impl RemotePort {
    /// True when bulk queries, attachments and optional operations use
    /// independently authorized visits. Their transport failure alone is not
    /// evidence of revocation or failure of the original Session connection.
    #[must_use]
    pub fn uses_isolated_domains(&self) -> bool {
        self.separate_domains()
    }

    pub(super) fn separate_domains(&self) -> bool {
        #[cfg(feature = "onion")]
        if self.rollover_monitor.is_some() {
            return true;
        }
        #[cfg(feature = "onion-files")]
        if self.connection.pinned_domains.is_some() {
            return true;
        }
        self.connection.isolated_domain.is_some()
    }

    /// Retain the platform's original network and VPN checks for optional
    /// channels associated with this managed Session. The verified owner,
    /// peer key, application schema and publication remain mandatory.
    #[cfg(feature = "onion")]
    #[must_use]
    pub fn with_managed_domains<F, Fut>(self, acquire: F) -> Self
    where
        F: Fn(
                ClientChannel,
                u64,
                crate::ConnectOptions,
                tokio::time::Instant,
                crate::ConnectCancellation,
            ) -> Fut
            + Send
            + Sync
            + 'static,
        Fut: std::future::Future<
                Output = std::result::Result<Arc<RemoteConnection>, crate::ConnectFailure>,
            > + Send
            + 'static,
    {
        if self.rollover_monitor.is_some() {
            let _ = self.observed.platform.set(Arc::new(
                move |channel, scope, options, deadline, cancel| {
                    let visit = acquire(channel, scope.purpose(), options, deadline, cancel);
                    Box::pin(async move {
                        visit.await.map_err(|_| {
                            PortError::Transport("isolated service unavailable".into())
                        })
                    })
                },
            ));
        }
        self
    }

    async fn domain(&self, channel: ClientChannel) -> Result<Arc<RemoteConnection>> {
        self.connection.require_live()?;
        #[cfg(feature = "onion-files")]
        if self.connection.isolated_domain.is_none() {
            let scope = match self.observed.scope.get() {
                Some(scope) => Arc::clone(scope),
                None => {
                    let scope = crate::conn::DomainVisit::acquire(&self.connection.domain_scope)?;
                    Arc::clone(self.observed.scope.get_or_init(|| scope))
                }
            };
            if self.connection.authenticated_key.is_none() {
                return Err(PortError::Revoked);
            }
            let anchor = self.connection.hello_ack();
            let options = options(channel, anchor)?;
            let deadline = tokio::time::Instant::now() + CALL_DEADLINE;
            let cancellation = crate::ConnectCancellation::new();
            // The same Session socket can be wrapped by multiple ports. Keep
            // the scope on that socket, not on a single RPC or UI handle.
            let connection = match &self.connection.pinned_domains {
                Some(acquire) => {
                    acquire(
                        channel,
                        scope.clone(),
                        options.clone(),
                        deadline,
                        cancellation,
                    )
                    .await?
                }
                #[cfg(feature = "onion")]
                None if self.rollover_monitor.is_some() => {
                    let owner = self.rollover.as_ref().ok_or(PortError::Revoked)?;
                    scope.retain_managed(channel, owner, &options)?;
                    if let Some(acquire) = self.observed.platform.get() {
                        acquire(
                            channel,
                            scope.clone(),
                            options.clone(),
                            deadline,
                            cancellation,
                        )
                        .await?
                    } else {
                        owner
                            .acquire_channel(
                                channel,
                                &scope.purpose().to_be_bytes(),
                                options.clone(),
                                deadline,
                                &cancellation,
                            )
                            .await
                            .map_err(|_| {
                                PortError::Transport("isolated service unavailable".into())
                            })?
                    }
                }
                None => return Err(stale()),
            };
            let hello = connection.hello_ack();
            if connection.isolated_domain != Some(channel)
                || connection.authenticated_node() != self.connection.authenticated_node()
                || connection.authenticated_key != self.connection.authenticated_key
                || hello.host_epoch != anchor.host_epoch
                || hello.wire_minor != anchor.wire_minor
                || hello.granted != options.requested_caps.ok_or_else(stale)?
                || hello.features.len() != options.features.len()
                || options
                    .features
                    .iter()
                    .any(|feature| !hello.features.contains(feature))
            {
                connection.abort_transport();
                return Err(PortError::Revoked);
            }
            self.connection.require_live()?;
            connection.require_live()?;
            return Ok(connection);
        }
        if self.connection.isolated_domain != Some(channel) {
            return Err(stale());
        }
        Ok(Arc::clone(&self.connection))
    }

    pub(super) async fn domain_call<P: Serialize + Sync, T: DeserializeOwned>(
        &self,
        channel: ClientChannel,
        method: &'static str,
        params: &P,
    ) -> Result<T> {
        if !self.separate_domains() {
            // In-process, Unix and legacy direct clients preserve the original
            // SessionPort contract. Dedicated v1 methods cannot run there.
            if !ClientChannel::Session.admits_on_visit(method, false) {
                return Err(stale());
            }
            return self.connection.call(method, params, Effect::None).await;
        }
        if !channel.session_method_allowed(method) {
            return Err(stale());
        }
        let call = async {
            let connection = self.domain(channel).await?;
            let mut pending = Pending(Some(connection.as_ref()));
            let outcome = connection.call(method, params, Effect::None).await;
            pending.0 = None;
            self.connection.require_live()?;
            connection.require_live()?;
            outcome
        };
        tokio::time::timeout(CALL_DEADLINE, call)
            .await
            .map_err(|_| PortError::Transport("isolated request deadline exceeded".into()))?
    }

    pub(super) async fn query<P: Serialize + Sync, T: DeserializeOwned>(
        &self,
        method: &'static str,
        params: &P,
    ) -> Result<T> {
        self.domain_call(ClientChannel::SessionQuery, method, params)
            .await
    }

    pub(super) async fn attachment<P: Serialize + Sync, T: DeserializeOwned>(
        &self,
        method: &'static str,
        params: &P,
    ) -> Result<T> {
        self.domain_call(ClientChannel::Attachments, method, params)
            .await
    }

    pub(super) async fn checked_attachment(
        &self,
        input: AttachmentRead,
    ) -> Result<AttachmentChunk> {
        if input
            .expected
            .as_ref()
            .map_or(input.source.offset != 0, |pin| !pin.matches(&input.source))
        {
            return Err(stale());
        }
        let chunk: AttachmentChunk = self.attachment(METHOD_ATTACHMENT_READ, &input).await?;
        if !chunk.reference.matches(&input.source)
            || chunk.offset != input.source.offset
            || input
                .expected
                .as_ref()
                .is_some_and(|expected| *expected != chunk.reference)
            || !exact_chunk(
                &chunk.data_b64,
                chunk.reference.file.size_bytes - chunk.offset,
            )
        {
            return Err(mismatch());
        }
        Ok(chunk)
    }

    pub(super) async fn pinned_attachment(&self, source: FileReadParams) -> Result<FileReadResult> {
        let key = (
            source.session_id.clone(),
            source.item_id.clone(),
            source.attachment_index,
        );
        let expected = if source.offset == 0 {
            None
        } else {
            Some(
                self.observed
                    .attachments
                    .lock()
                    .map_err(|_| stale())?
                    .get(&key)
                    .cloned()
                    .ok_or_else(stale)?,
            )
        };
        let chunk = self
            .checked_attachment(AttachmentRead { source, expected })
            .await?;
        let mut files = self.observed.attachments.lock().map_err(|_| stale())?;
        if files
            .get(&key)
            .is_some_and(|existing| existing != &chunk.reference)
        {
            return Err(stale());
        }
        if chunk.reference.file.size_bytes - chunk.offset <= SESSION_FILE_CHUNK_BYTES as u64 {
            files.remove(&key);
        } else {
            if files.len() >= MAX_DOWNLOADS && !files.contains_key(&key) {
                return Err(PortError::Busy("too many pinned downloads".into()));
            }
            files.insert(key, chunk.reference.clone());
        }
        Ok(FileReadResult {
            file: chunk.reference.file,
            offset: chunk.offset,
            data_b64: chunk.data_b64,
        })
    }

    pub(super) async fn checked_table(&self, params: JobsListParams) -> Result<JobTable> {
        let table: JobTable = self
            .domain_call(ClientChannel::JobEvents, METHOD_JOB_TABLE, &params)
            .await?;
        if table.cursors.len() != table.snapshot.jobs.len()
            || table.cursors.len() > MAX_OVERVIEW_ROWS as usize
        {
            return Err(mismatch());
        }
        let mut ids = HashSet::new();
        for (row, cursor) in table.snapshot.jobs.iter().zip(&table.cursors) {
            if row.work_id != cursor.work_id.as_str()
                || row.attempts != cursor.attempt
                || !ids.insert(&row.work_id)
            {
                return Err(mismatch());
            }
        }
        let mut observed = self.observed.jobs.lock().map_err(|_| stale())?;
        for cursor in &table.cursors {
            if cursor
                .progress(observed.get(cursor.work_id.as_str()))
                .is_none()
            {
                return Err(stale());
            }
        }
        *observed = table
            .cursors
            .iter()
            .map(|pos| (pos.work_id.to_string(), pos.clone()))
            .collect();
        Ok(table)
    }

    pub(super) async fn checked_events(&self, request: JobEvents) -> Result<JobObservation> {
        let response: JobObservation = self
            .domain_call(ClientChannel::JobEvents, METHOD_JOB_EVENTS, &request)
            .await?;
        let cursor = &response.cursor;
        if cursor.work_id != request.work_id
            || cursor.work_id.as_str() != response.detail.job.work_id
            || cursor.attempt != response.detail.job.attempts
            || cursor.progress(request.after.as_ref()) != Some(response.progress)
        {
            return Err(mismatch());
        }
        let mut observed = self.observed.jobs.lock().map_err(|_| stale())?;
        if cursor
            .progress(observed.get(cursor.work_id.as_str()))
            .is_none()
        {
            return Err(stale());
        }
        if observed.len() >= 2 * MAX_OVERVIEW_ROWS as usize
            && !observed.contains_key(cursor.work_id.as_str())
        {
            return Err(PortError::Busy("refresh the job table".into()));
        }
        observed.insert(cursor.work_id.to_string(), cursor.clone());
        Ok(response)
    }

    pub(super) async fn observed_detail(&self, params: JobTargetParams) -> Result<JobView> {
        // The list polls independently. A later list must not mask a gap
        // since this detail view last displayed the job.
        let after = self
            .observed
            .displayed
            .lock()
            .map_err(|_| stale())?
            .iter()
            .find(|row| row.work_id.as_str() == params.work_id)
            .cloned();
        let work_id = WorkId::try_from_str(params.work_id).map_err(|_| stale())?;
        let row = self.checked_events(JobEvents { work_id, after }).await?;
        let (selection, progress) = self.observed.display(row.cursor)?;
        Ok(JobView {
            detail: row.detail,
            selection: Some(selection),
            progress: Some(progress),
        })
    }

    pub(super) async fn observed_control(
        &self,
        params: JobTargetParams,
        action: JobAction,
        selection: Option<String>,
    ) -> Result<CommandRunResult> {
        // Never fetch a new target for an old click, even when the previous
        // reply was lost. A fresh observation and explicit decision are needed.
        let expected = self
            .observed
            .take_displayed(&params.work_id, selection.as_deref())?;
        self.checked_control(JobControl {
            expected,
            action,
            client_msg_id: params.client_msg_id,
        })
        .await
    }

    pub(super) async fn checked_control(&self, request: JobControl) -> Result<CommandRunResult> {
        if request.client_msg_id.trim().is_empty()
            || request.client_msg_id.len() > MAX_CLIENT_MSG_ID_BYTES
            || request.client_msg_id.chars().any(char::is_control)
        {
            return Err(stale());
        }
        {
            let mut decisions = self.observed.decisions.lock().map_err(|_| stale())?;
            if decisions.contains(&request.client_msg_id) {
                return Err(stale());
            }
            if decisions.len() >= MAX_REQUESTS {
                decisions.pop_front();
            }
            decisions.push_back(request.client_msg_id.clone());
        }
        let result: CommandRunResult = self
            .domain_call(ClientChannel::JobControl, METHOD_JOB_CONTROL, &request)
            .await?;
        if result.ok {
            let data = result.data.as_ref().ok_or_else(mismatch)?;
            if data["request"] != request.client_msg_id
                || data["expected"]
                    != serde_json::to_value(&request.expected).map_err(|_| mismatch())?
                || data["revision"].as_u64()
                    != Some(
                        request
                            .expected
                            .revision
                            .checked_add(1)
                            .ok_or_else(mismatch)?,
                    )
            {
                return Err(mismatch());
            }
        }
        Ok(result)
    }
}
