//! Dedicated Client Onion visits. A route is a transport selection only.
//! Every request still goes through its original application authorization.

use serde::{Deserialize, Serialize};

use super::{ClientChannel, is_dod_method, is_files_method};
use crate::{
    methods::*,
    session_wire::{
        ClientCaps, FileReadParams, HelloAck, JobDetail, JobsListResult, SessionFileRef, features,
    },
};
use harw_types::{ContentDigest, ItemId, SessionId, WorkId};

pub const METHOD_ATTACHMENT_READ: &str = "session.attachment.read.v1";
pub const METHOD_JOB_TABLE: &str = "jobs.table.v1";
pub const METHOD_JOB_EVENTS: &str = "jobs.events.v1";
pub const METHOD_JOB_CONTROL: &str = "jobs.control.v1";

/// The v1 subprotocols use the minor-5 Session schema. The RPC envelope's
/// own major/minor header is separate from this application negotiation.
pub const DOMAIN_WIRE_MINOR: u32 = 5;

/// Projects with their own memory are readable on the SessionQuery and
/// Attachments visits. Their owner also sees their jobs on JobEvents, where
/// observe is enough, and controls them on JobControl. The ordinary Session grants it together with
/// `project_memory_v1` to announce this; a client requests it on a visit only
/// then, so either side can be updated first. It never admits a `project.*`
/// method.
pub const PROJECT_MEMORY_VISITS_V1: &str = "project_memory_visits_v1";

pub const CLIENT_DOMAINS: [ClientChannel; 6] = [
    ClientChannel::SessionQuery,
    ClientChannel::Attachments,
    ClientChannel::JobControl,
    ClientChannel::JobEvents,
    ClientChannel::Library,
    ClientChannel::DodAction,
];

impl ClientChannel {
    #[must_use]
    pub const fn domain_route(self) -> Option<(&'static str, &'static str)> {
        Some(match self {
            Self::SessionQuery => ("/harw/session-query/v1", "harw.session-query.v1"),
            Self::Attachments => ("/harw/attachments/v1", "harw.attachments.v1"),
            Self::JobControl => ("/harw/job-control/v1", "harw.job-control.v1"),
            Self::JobEvents => ("/harw/job-events/v1", "harw.job-events.v1"),
            Self::Library => ("/harw/library/v1", "harw.library.v1"),
            Self::DodAction => ("/harw/dod-action/v1", "harw.dod-action.v1"),
            _ => return None,
        })
    }

    /// Keep route discovery and the upgrade table in lockstep. An unknown
    /// path must never be treated as an ordinary Session visit.
    #[must_use]
    pub fn from_session_path(path: &str) -> Option<Self> {
        [
            Self::Session,
            Self::Files,
            Self::Dod,
            Self::Assistant,
            Self::Endpoint,
        ]
        .into_iter()
        .chain(CLIENT_DOMAINS)
        .find(|channel| {
            channel
                .session_wire_route()
                .is_some_and(|(known, _)| path == known)
        })
    }

    pub(super) fn domain_method_allowed(self, method: &str) -> bool {
        if method == METHOD_SESSION_HELLO {
            return self.domain_route().is_some();
        }
        match self {
            Self::SessionQuery => matches!(
                method,
                METHOD_SESSION_HISTORY
                    | METHOD_SESSION_LIST
                    | METHOD_SESSION_PAGE
                    | METHOD_SESSION_PROJECTS
                    | METHOD_ARCHIVE_CHECKPOINT_PAGE
                    | METHOD_ARCHIVE_CHECKPOINT_DESCRIBE
                    | METHOD_ARCHIVE_CHECKPOINT_PREVIOUS
            ),
            Self::Attachments => matches!(
                method,
                METHOD_FILE_BEGIN
                    | METHOD_FILE_CHUNK
                    | METHOD_FILE_FINISH
                    | METHOD_ATTACHMENT_READ
                    | METHOD_SESSION_MEDIA_PREVIEW
                    | METHOD_MEDIA_GET
            ),
            Self::JobEvents => matches!(method, METHOD_JOB_TABLE | METHOD_JOB_EVENTS),
            Self::JobControl => method == METHOD_JOB_CONTROL,
            Self::Library => method == METHOD_CLOUD_LIBRARY,
            // The actor and pending question are refreshed on the same socket
            // that will send a decision. A plain DoD read cannot send one.
            Self::DodAction => matches!(
                method,
                METHOD_DOD_SNAPSHOT | METHOD_DOD_ASK_ANSWER | METHOD_DOD_ASK_RECEIPT
            ),
            _ => false,
        }
    }

    /// A managed Session is reserved for interactive traffic and actor-bound
    /// control. Older unmanaged endpoints keep their original session methods.
    #[must_use]
    pub fn admits_on_visit(self, method: &str, managed: bool) -> bool {
        if !self.session_method_allowed(method) {
            return false;
        }
        if self == Self::Session && matches!(method, METHOD_DOD_ASK_ANSWER | METHOD_DOD_ASK_RECEIPT)
        {
            return false;
        }
        if self != Self::Session || !managed || method == METHOD_SESSION_HELLO {
            return true;
        }
        !(is_files_method(method)
            || is_dod_method(method)
            || matches!(
                method,
                METHOD_FILE_READ
                    | METHOD_JOBS_LIST
                    | METHOD_JOBS_GET
                    | METHOD_JOBS_CANCEL
                    | METHOD_JOBS_RETRY
            )
            || CLIENT_DOMAINS
                .iter()
                .any(|channel| channel.domain_method_allowed(method)))
    }

    /// The caps are ceilings, separate from the application's grants.
    #[must_use]
    pub const fn domain_caps(self) -> ClientCaps {
        match self {
            Self::JobEvents | Self::DodAction => ClientCaps::OBSERVE,
            Self::SessionQuery | Self::Attachments | Self::JobControl | Self::Library => {
                ClientCaps {
                    steer: true,
                    ..ClientCaps::OBSERVE
                }
            }
            _ => ClientCaps::NONE,
        }
    }

    #[must_use]
    pub const fn domain_features(self) -> &'static [&'static str] {
        use features::*;
        match self {
            Self::SessionQuery => &[
                PROJECTS,
                BACKGROUND_RESULTS_V1,
                ARCHIVE_CHECKPOINT_V1,
                ARCHIVE_RETAINED_REWRITE_V1,
                SESSION_DREAM_ROWS_V1,
                SESSION_SYSTEM_ROWS_V1,
                PROJECT_MEMORY_VISITS_V1,
            ],
            Self::Attachments => &[
                SESSION_FILES_V1,
                SESSION_MEDIA_PREVIEW_V1,
                MEDIA,
                PROJECT_MEMORY_VISITS_V1,
            ],
            Self::JobControl | Self::JobEvents => &[OVERVIEW, PROJECT_MEMORY_VISITS_V1],
            Self::Library => &[CLOUD_LIBRARY_V1],
            Self::DodAction => &[
                DOD_READ_V1,
                DOD_INBOX_V1,
                DOD_ANSWER_V1,
                DOD_ANSWER_RECEIPT_V1,
                DOD_INBOX_PAGES_V1,
            ],
            _ => &[],
        }
    }

    /// Check both the client's request and the server's actual negotiated
    /// subset. No other methods, approval capability or gateway grants.
    #[must_use]
    pub fn domain_hello(self, wire_minor: u32, caps: ClientCaps, features: &[String]) -> bool {
        use crate::session_wire::features::*;
        let allowed = self.domain_features();
        let has = |name: &str| features.iter().any(|entry| entry == name);
        if wire_minor != DOMAIN_WIRE_MINOR
            || !caps.observe
            || caps != caps.intersect(self.domain_caps())
            || features.len() > allowed.len()
            || features
                .iter()
                .enumerate()
                .any(|(i, name)| !allowed.contains(&name.as_str()) || features[..i].contains(name))
        {
            return false;
        }
        match self {
            // Session page rows project whether the original actor can
            // continue a session. No mutation methods exist on this route.
            Self::SessionQuery => {
                (!has(ARCHIVE_CHECKPOINT_V1) || caps.steer)
                    && (!has(ARCHIVE_RETAINED_REWRITE_V1) || has(ARCHIVE_CHECKPOINT_V1))
                    && (!has(PROJECT_MEMORY_VISITS_V1) || caps.steer)
            }
            // Visibility alone opens no attachment visit.
            Self::Attachments => {
                features.iter().any(|name| name != PROJECT_MEMORY_VISITS_V1)
                    && (!has(PROJECT_MEMORY_VISITS_V1) || caps.steer)
            }
            Self::JobEvents => has(OVERVIEW),
            Self::JobControl => caps.steer && has(OVERVIEW),
            Self::Library => caps.steer && has(CLOUD_LIBRARY_V1),
            Self::DodAction => has(DOD_READ_V1) && has(DOD_INBOX_V1) && has(DOD_ANSWER_V1),
            _ => false,
        }
    }

    /// Dedicated summary visits accept a closed, read-only subset on both
    /// sides of hello. A missing capabilities field asks for the full ceiling.
    #[must_use]
    pub fn dod_overview_hello(
        self,
        minor: u32,
        caps: Option<ClientCaps>,
        names: &[String],
    ) -> bool {
        use crate::session_wire::features::*;
        let has = |needle: &str| names.iter().any(|name| name == needle);
        self == Self::Dod
            && minor == DOMAIN_WIRE_MINOR
            && caps == Some(ClientCaps::OBSERVE)
            && names.len() <= 4
            && names.iter().enumerate().all(|(i, name)| {
                matches!(
                    name.as_str(),
                    DOD_READ_V1 | DOD_OVERVIEW_V1 | DOD_INBOX_V1 | DOD_ASSIGNED_V1
                ) && !names[..i].contains(name)
            })
            && has(DOD_READ_V1)
            && has(DOD_OVERVIEW_V1)
            && (!has(DOD_ASSIGNED_V1) || has(DOD_INBOX_V1))
    }

    /// A separate DoD visit for this device's registration. Neither the
    /// ordinary read nor the decision features are part of this exchange.
    #[must_use]
    pub fn dod_wake_hello(self, minor: u32, caps: Option<ClientCaps>, names: &[String]) -> bool {
        self == Self::Dod
            && minor == DOMAIN_WIRE_MINOR
            && caps == Some(ClientCaps::OBSERVE)
            && matches!(names, [only] if only == features::DOD_WAKE_V1)
    }

    /// An admitted path never stands in for a method's own negotiation.
    #[must_use]
    pub fn negotiated_domain_method(self, method: &str, ack: &HelloAck) -> bool {
        use crate::session_wire::features::*;
        if self == Self::Dod {
            return ack.host_epoch > 0
                && match method {
                    METHOD_DOD_OVERVIEW => {
                        self.dod_overview_hello(ack.wire_minor, Some(ack.granted), &ack.features)
                    }
                    METHOD_DOD_WAKE => {
                        self.dod_wake_hello(ack.wire_minor, Some(ack.granted), &ack.features)
                    }
                    _ => false,
                };
        }
        if method == METHOD_SESSION_HELLO
            || !self.domain_method_allowed(method)
            || !self.domain_hello(ack.wire_minor, ack.granted, &ack.features)
        {
            return false;
        }
        let has = |feature: &str| ack.features.iter().any(|name| name == feature);
        match method {
            METHOD_SESSION_PROJECTS => has(PROJECTS),
            METHOD_ARCHIVE_CHECKPOINT_PAGE
            | METHOD_ARCHIVE_CHECKPOINT_DESCRIBE
            | METHOD_ARCHIVE_CHECKPOINT_PREVIOUS => has(ARCHIVE_CHECKPOINT_V1),
            METHOD_FILE_BEGIN | METHOD_FILE_CHUNK | METHOD_FILE_FINISH => {
                ack.granted.steer && has(SESSION_FILES_V1)
            }
            METHOD_ATTACHMENT_READ => has(SESSION_FILES_V1),
            METHOD_SESSION_MEDIA_PREVIEW => has(SESSION_MEDIA_PREVIEW_V1),
            METHOD_MEDIA_GET => has(MEDIA),
            METHOD_DOD_ASK_RECEIPT => has(DOD_ANSWER_RECEIPT_V1),
            _ => true,
        }
    }

    /// Both peers enforce the same upper bounds, including on upgrade.
    #[must_use]
    pub const fn domain_limits(self) -> Option<(usize, usize)> {
        match self {
            Self::JobControl => Some((16 * 1024, 1)),
            Self::JobEvents => Some((512 * 1024, 2)),
            Self::Attachments | Self::SessionQuery | Self::Library => Some((1024 * 1024, 2)),
            Self::DodAction => Some((1024 * 1024, 1)),
            _ => None,
        }
    }
}

/// A verified, untrusted attachment at one immutable transcript occurrence.
/// The audience is derived by the host. This value confers no read grant.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AttachmentRef {
    pub session_id: SessionId,
    pub generation: u32,
    pub sequence: u64,
    pub origin: ContentDigest,
    pub item_id: ItemId,
    pub attachment_index: u32,
    pub file: SessionFileRef,
    pub audience: ContentDigest,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AttachmentRead {
    pub source: FileReadParams,
    /// Absent only for the initial chunk, subsequently echoed exactly.
    pub expected: Option<AttachmentRef>,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AttachmentChunk {
    pub reference: AttachmentRef,
    pub offset: u64,
    pub data_b64: String,
}

impl AttachmentRef {
    #[must_use]
    pub fn matches(&self, source: &FileReadParams) -> bool {
        self.session_id == source.session_id
            && self.item_id == source.item_id
            && self.attachment_index == source.attachment_index
            && (self.attachment_index as usize) < crate::session_wire::MAX_SUBMIT_FILES
            && self.file.file_id.len() == 64
            && self.file.file_id.bytes().all(|b| b.is_ascii_hexdigit())
            && self.file.size_bytes <= crate::session_wire::MAX_SESSION_FILE_BYTES
            && !self.file.name.trim().is_empty()
            && self.file.name.len() <= 255
            && !self.file.name.chars().any(char::is_control)
            && !self.file.mime.trim().is_empty()
            && self.file.mime.len() <= 255
            && self
                .file
                .mime
                .bytes()
                .all(|b| b.is_ascii() && !b.is_ascii_control())
            && self.file.sha256.len() == 64
            && self.file.sha256.bytes().all(|b| b.is_ascii_hexdigit())
            && source.offset <= self.file.size_bytes
    }
}

/// Observed identity and monotone position. The server independently checks
/// immutable scope, attempt and revision under the job record lock.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct JobCursor {
    pub work_id: WorkId,
    pub source: ContentDigest,
    pub attempt: u32,
    pub lease_epoch: u64,
    pub revision: u64,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct JobTable {
    pub snapshot: JobsListResult,
    pub cursors: Vec<JobCursor>,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct JobEvents {
    pub work_id: WorkId,
    pub after: Option<JobCursor>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum JobProgress {
    Initial,
    Unchanged,
    Next,
    Gap,
    AttemptChanged,
    AttemptChangedWithGap,
}

impl JobCursor {
    /// A snapshot can recover a gap but must never claim to be a complete
    /// stream of transitions. Reversed and foreign cursors are refused.
    #[must_use]
    pub fn progress(&self, after: Option<&Self>) -> Option<JobProgress> {
        let Some(after) = after else {
            return Some(JobProgress::Initial);
        };
        if self.work_id != after.work_id
            || self.source != after.source
            || self.revision < after.revision
            || self.attempt < after.attempt
            || self.lease_epoch < after.lease_epoch
        {
            return None;
        }
        if self.revision == after.revision {
            return (self == after).then_some(JobProgress::Unchanged);
        }
        if self.attempt != after.attempt || self.lease_epoch != after.lease_epoch {
            return Some(if self.revision - after.revision == 1 {
                JobProgress::AttemptChanged
            } else {
                JobProgress::AttemptChangedWithGap
            });
        }
        Some(if self.revision - after.revision == 1 {
            JobProgress::Next
        } else {
            JobProgress::Gap
        })
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct JobObservation {
    pub cursor: JobCursor,
    pub progress: JobProgress,
    pub detail: JobDetail,
}

/// Local projection for a human confirmation dialog. The selection identifies
/// the displayed observation on this client visit. It never travels on the wire
/// or replaces the authoritative cursor and server-side authorization.
pub struct JobView {
    pub detail: JobDetail,
    pub selection: Option<String>,
    pub progress: Option<JobProgress>,
}

impl From<JobDetail> for JobView {
    fn from(detail: JobDetail) -> Self {
        Self {
            detail,
            selection: None,
            progress: None,
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum JobAction {
    Cancel,
    Retry,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct JobControl {
    pub expected: JobCursor,
    pub action: JobAction,
    pub client_msg_id: String,
}

#[cfg(test)]
mod tests;
