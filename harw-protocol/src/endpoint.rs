//! Closed, redacted observations over a separately negotiated Client Onion
//! visit. A verified viewer and a scoped grant are both necessary. There is
//! no text, provider argument, proxy, session mutation or log export method.
//! The only export is a bounded bundle of these closed values, which a person
//! reviews first. It names no device, session or approval and needs its own
//! right.
pub mod context;

use harw_types::{ApprovalId, ContentDigest, DeviceId, NodeId, SessionId, TenantId, TurnId};
use serde::{Deserialize, Serialize};

use crate::{HostedState, uia::AssistantInstanceId};

pub const FEATURE: &str = "endpoint.diagnostics.v1";
pub const METHOD: &str = "endpoint.exchange";
pub const MAX_PAGE_EVENTS: usize = 24;
pub const MAX_ENDPOINTS: usize = 12;
pub const MAX_LEASE_SECS: u16 = 600;
/// Upper bound for the events recorded under captures of one grant.
pub const MAX_CAPTURE_EVENTS: u16 = 512;
/// Every event of this closed schema is shorter, including two decimal u64s.
pub const MAX_EVENT_BYTES: u32 = 128;
/// The same for an event of a correlated capture.
pub const MAX_EVENT_V2_BYTES: u32 = 256;
/// Without a frame for this long after new data, a phone reports a stall.
pub const UI_STALL_MS: u64 = 3_000;
pub const MAX_CAPTURE_BYTES: u32 = 64 * 1024;
pub const INVITATION_SECS: u64 = 120;
/// Rows of one standing answer. Keeps it below the 8 KiB message limit.
pub const MAX_STANDING_ROWS: usize = 6;
/// Version of the exported file.
pub const BUNDLE_FORMAT: u16 = 1;
/// Compact size of a [`DiagnosticBundle`]. Keeps every answer with it, also
/// one inside a poll, below the 8 KiB message limit.
pub const MAX_BUNDLE_BYTES: usize = 6 * 1024;
/// Captures which one bundle describes.
pub const MAX_BUNDLE_CAPTURES: usize = 4;
/// Without a new step for this long a running turn counts as standing still.
/// The comparison of two sources uses the same limit.
pub const QUIET_MS: u64 = 10_000;

/// The verified directory with presence. Released hosts refuse a second
/// feature name in hello, so this name appears only in an acknowledgement.
pub const FEATURE_V2: &str = "endpoint.diagnostics.v2";
/// Offer v2 on this carrier using minor 6 and the original singleton name.
/// Only an ACK with this minor and both ordered features enables it. This is
/// not the general Session minor, which stays independent.
pub const V2_MINOR: u32 = 6;
/// Keeps a complete directory below the 8 KiB message limit of this visit.
pub const MAX_DIRECTORY_BYTES: usize = 7 * 1024;
const MAX_FEATURES: usize = 8;

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DiagnosticViewer {
    pub tenant: TenantId,
    pub device: DeviceId,
    pub node: NodeId,
    pub key_fingerprint: [u8; 32],
    pub membership_revision: u64,
}

fn visible_identifier(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 128
        && value.trim() == value
        && !value.chars().any(|c| {
            c.is_control() || matches!(c, '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
        })
}

impl DiagnosticViewer {
    #[must_use]
    pub fn valid(&self) -> bool {
        visible_identifier(self.tenant.as_str())
            && visible_identifier(self.device.as_str())
            && visible_identifier(self.node.as_str())
            && self.key_fingerprint != [0; 32]
            && self.membership_revision != 0
    }
}

/// The assistant for which the authenticated owner device reads, and the
/// revision of the owner's grant for it. This is the word of that device. It
/// proves nothing to the host and replaces no check of the viewer.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DiagnosticRequester {
    pub instance: AssistantInstanceId,
    pub grant_revision: u64,
}

impl DiagnosticRequester {
    #[must_use]
    pub fn valid(&self) -> bool {
        self.grant_revision != 0
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EndpointRef {
    pub node: NodeId,
    pub runtime_epoch: u64,
    pub grant_revision: u64,
    pub route_epoch: u64,
}

impl EndpointRef {
    #[must_use]
    pub fn valid(&self) -> bool {
        visible_identifier(self.node.as_str())
            && self.runtime_epoch != 0
            && self.grant_revision != 0
            && self.route_epoch != 0
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EndpointKind {
    Android,
    Server,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DiagnosticDomain {
    Stream,
    Chat,
    Onion,
    /// What the phone received and showed of the open chat: its display stages
    /// and the closed stages of the stream that feeds them. A stalled display
    /// can be told from a stalled stream only with both. Only a phone which
    /// knows correlated captures offers it.
    Ui,
}

/// Only a server or a phone with [`DiagnosticDomain::Ui`] knows correlated
/// captures. Any other phone would lose its whole share on such a command.
fn correlates(kind: EndpointKind, domain: DiagnosticDomain) -> bool {
    kind == EndpointKind::Server || domain == DiagnosticDomain::Ui
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EndpointDescriptor {
    pub target: EndpointRef,
    pub kind: EndpointKind,
    pub domain: DiagnosticDomain,
    pub allow_capture: bool,
    pub remaining_secs: u16,
}

impl EndpointDescriptor {
    #[must_use]
    pub fn valid(&self) -> bool {
        self.target.valid() && valid_duration(self.remaining_secs)
    }

    #[must_use]
    pub fn allows(&self, operation: &DiagnosticOperation) -> bool {
        self.valid()
            && operation.valid()
            && match operation {
                DiagnosticOperation::StartCapture { duration_secs, .. } => {
                    self.allow_capture && *duration_secs <= self.remaining_secs
                }
                DiagnosticOperation::StopCapture { .. }
                | DiagnosticOperation::CaptureStatus { .. } => self.allow_capture,
                DiagnosticOperation::Subscribe { duration_secs, .. } => {
                    *duration_secs <= self.remaining_secs
                }
                DiagnosticOperation::Inspect { .. } => self.kind == EndpointKind::Server,
                // Answered from a v2 descriptor only, never by the endpoint.
                // A v1 descriptor cannot state the limits of a capture, and a
                // v1 viewer cannot read the full inspection.
                DiagnosticOperation::Capabilities
                | DiagnosticOperation::StartCaptureV2 { .. }
                | DiagnosticOperation::InspectV2 { .. }
                | DiagnosticOperation::StartCorrelated { .. }
                | DiagnosticOperation::ReadCorrelated { .. }
                | DiagnosticOperation::BundlePreview { .. }
                | DiagnosticOperation::BundleExport { .. } => false,
                _ => true,
            }
    }

    /// Whether the exact terms behind this descriptor permit the operation.
    #[must_use]
    pub fn allows_under(&self, terms: &GrantTerms, operation: &DiagnosticOperation) -> bool {
        self.valid()
            && self.allow_capture == terms.rights.capture
            && terms.allows(operation)
            && match operation {
                DiagnosticOperation::StartCaptureV2 { duration_secs, .. } => {
                    *duration_secs <= self.remaining_secs
                }
                // A phone answers only for the session named in the terms.
                DiagnosticOperation::InspectV2 { .. } => {
                    self.kind == EndpointKind::Server || terms.session.is_some()
                }
                DiagnosticOperation::StartCorrelated { duration_secs, .. } => {
                    correlates(self.kind, self.domain) && *duration_secs <= self.remaining_secs
                }
                DiagnosticOperation::ReadCorrelated { .. } => correlates(self.kind, self.domain),
                DiagnosticOperation::BundlePreview { retention_secs, .. } => {
                    *retention_secs <= self.remaining_secs
                }
                DiagnosticOperation::BundleExport { .. } => true,
                _ => self.allows(operation),
            }
    }
}

/// The issuer's last observation of an endpoint, never a promise.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EndpointPresence {
    Reachable,
    Starting,
    Suspended,
    Offline,
    Unknown,
}

/// What an endpoint supports. This does not state what a viewer may do.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EndpointFeature {
    Snapshot,
    Subscribe,
    Capture,
    Inspect,
    Presence,
}

/// The exact rights offered to the authenticated viewer.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DiagnosticRights {
    pub read: bool,
    pub subscribe: bool,
    pub capture: bool,
    pub export: bool,
    /// Stated, but never granted. No operation acts on an endpoint.
    pub action: bool,
}

impl DiagnosticRights {
    #[must_use]
    pub fn valid(&self) -> bool {
        self.read && !self.action
    }
}

/// Where observations of a grant may go.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DiagnosticDestination {
    /// Shown on the reviewed viewing device.
    Viewer,
    /// A file which the viewing person explicitly saves.
    File,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DiagnosticSensitivity {
    /// States, attachment and timing. For a shared server session also its
    /// current stage and model request, whether the model is local or remote,
    /// id and kind of a pending approval, and counts of agents and jobs.
    Status,
    /// Also detailed progress stages during a capture.
    Progress,
}

/// Why a capture was requested. A closed name, never free text.
#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CapturePurpose {
    Stalled,
    Slow,
    Connection,
    Other,
}

/// Everything a grant permits until its deadline. The budgets cover all events
/// recorded under captures during the whole grant. Both are 0 without capture.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GrantTerms {
    pub rights: DiagnosticRights,
    pub destinations: Vec<DiagnosticDestination>,
    pub sensitivity: DiagnosticSensitivity,
    pub max_events: u16,
    pub max_bytes: u32,
    /// The one session of a phone which may be inspected, chosen on that
    /// phone. A server names its session elsewhere and leaves this empty. An
    /// older viewer refuses the field, so the host never passes it on.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session: Option<SessionId>,
}

impl GrantTerms {
    /// What a v1 offer has always meant.
    #[must_use]
    pub fn legacy(allow_capture: bool) -> Self {
        Self {
            rights: DiagnosticRights {
                read: true,
                subscribe: true,
                capture: allow_capture,
                export: false,
                action: false,
            },
            destinations: vec![DiagnosticDestination::Viewer],
            sensitivity: if allow_capture {
                DiagnosticSensitivity::Progress
            } else {
                DiagnosticSensitivity::Status
            },
            max_events: if allow_capture { MAX_CAPTURE_EVENTS } else { 0 },
            max_bytes: if allow_capture { MAX_CAPTURE_BYTES } else { 0 },
            session: None,
        }
    }

    #[must_use]
    pub fn valid(&self) -> bool {
        self.rights.valid()
            && self.destinations.len() <= 2
            && self
                .destinations
                .iter()
                .enumerate()
                .all(|(index, destination)| !self.destinations[..index].contains(destination))
            && self.destinations.contains(&DiagnosticDestination::Viewer)
            && self.rights.export == self.destinations.contains(&DiagnosticDestination::File)
            && self.rights.capture == (self.sensitivity == DiagnosticSensitivity::Progress)
            && if self.rights.capture {
                valid_budget(self.max_events, self.max_bytes)
            } else {
                self.max_events == 0 && self.max_bytes == 0
            }
            && self
                .session
                .as_ref()
                .is_none_or(|session| self.rights.read && visible_identifier(session.as_str()))
    }

    /// Rights and budgets only. The descriptor states the remaining time.
    #[must_use]
    pub fn allows(&self, operation: &DiagnosticOperation) -> bool {
        self.valid()
            && operation.valid()
            && match operation {
                DiagnosticOperation::StartCaptureV2 {
                    max_events,
                    max_bytes,
                    ..
                }
                | DiagnosticOperation::StartCorrelated {
                    max_events,
                    max_bytes,
                    ..
                } => {
                    self.rights.capture
                        && *max_events <= self.max_events
                        && *max_bytes <= self.max_bytes
                }
                DiagnosticOperation::StartCapture { .. }
                | DiagnosticOperation::StopCapture { .. }
                | DiagnosticOperation::CaptureStatus { .. }
                | DiagnosticOperation::ReadCorrelated { .. } => self.rights.capture,
                DiagnosticOperation::Subscribe { .. }
                | DiagnosticOperation::Next { .. }
                | DiagnosticOperation::Unsubscribe { .. } => self.rights.subscribe,
                DiagnosticOperation::Status
                | DiagnosticOperation::Snapshot { .. }
                | DiagnosticOperation::Capabilities => self.rights.read,
                DiagnosticOperation::Inspect { session }
                | DiagnosticOperation::InspectV2 { session } => {
                    self.rights.read && self.session.as_ref().is_none_or(|exact| exact == session)
                }
                // Valid terms with this right also name a file as destination.
                DiagnosticOperation::BundlePreview { .. }
                | DiagnosticOperation::BundleExport { .. } => self.rights.export,
            }
    }
}

/// Whether terms may stay until they are withdrawn. Export and action rights
/// never do.
fn valid_standing_terms(terms: &GrantTerms) -> bool {
    terms.valid()
        && !terms.rights.export
        && !terms.rights.action
        && terms.destinations == [DiagnosticDestination::Viewer]
}

/// A grant until withdrawal, chosen on the phone for one exact owner device.
/// The phone keeps it. Leases of at most [`MAX_LEASE_SECS`] stay underneath.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StandingGrant {
    pub id: u64,
    /// Compared as a whole. A device enrolled again never matches.
    pub viewer: DiagnosticViewer,
    pub domain: DiagnosticDomain,
    pub terms: GrantTerms,
    /// Unix milliseconds on the phone's clock.
    pub since: u64,
}

impl StandingGrant {
    /// The only terms which may stay until they are withdrawn.
    #[must_use]
    pub fn terms(allow_capture: bool, allow_subscribe: bool) -> GrantTerms {
        let mut terms = GrantTerms::legacy(allow_capture);
        terms.rights.subscribe = allow_subscribe;
        terms
    }

    #[must_use]
    pub fn valid(&self) -> bool {
        self.id != 0 && self.since != 0 && self.viewer.valid() && valid_standing_terms(&self.terms)
    }
}

/// Definite ends only. Anything undetermined is an error and ends nothing.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StandingEnd {
    /// Withdrawn on the viewing device.
    Withdrawn,
    /// The exact membership of the viewing device no longer exists.
    DeviceRevoked,
    /// It is no longer an owner device of the same owner.
    NotOwnerDevice,
}

/// What the viewing device sees of a standing grant it holds.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StandingRow {
    pub id: u64,
    pub node: NodeId,
    pub device: DeviceId,
    pub domain: DiagnosticDomain,
    pub terms: GrantTerms,
    /// Unix milliseconds on the phone's clock.
    pub since: u64,
    /// `None` while the phone is not connected.
    pub target: Option<EndpointRef>,
}

impl StandingRow {
    #[must_use]
    pub fn valid(&self) -> bool {
        self.id != 0
            && self.since != 0
            && visible_identifier(self.node.as_str())
            && visible_identifier(self.device.as_str())
            && valid_standing_terms(&self.terms)
            && self
                .target
                .as_ref()
                .is_none_or(|target| target.valid() && target.node == self.node)
    }
}

/// What is left to record. Shared by both producers so that a limit means the
/// same everywhere. The default is spent, so a missing limit permits nothing.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct CaptureBudget {
    events: u16,
    bytes: u32,
}

impl CaptureBudget {
    #[must_use]
    pub fn new(max_events: u16, max_bytes: u32) -> Self {
        Self {
            events: max_events,
            bytes: max_bytes,
        }
    }

    /// Account for one recorded event of either version by its serialized size.
    pub fn charge(&mut self, event: &impl Serialize) {
        let size = serde_json::to_vec(event)
            .ok()
            .and_then(|encoded| u32::try_from(encoded.len()).ok())
            .unwrap_or(MAX_EVENT_V2_BYTES);
        self.events = self.events.saturating_sub(1);
        self.bytes = self.bytes.saturating_sub(size);
    }

    /// An unspent budget always fits the next event and is never exceeded.
    #[must_use]
    pub fn spent(&self) -> bool {
        self.events == 0 || self.bytes < MAX_EVENT_BYTES
    }

    /// Like [`Self::spent`] for a correlated capture with its longer events.
    #[must_use]
    pub fn spent_v2(&self) -> bool {
        self.events == 0 || self.bytes < MAX_EVENT_V2_BYTES
    }
}

/// One directory row. The issuer takes every identity from its verified
/// membership, never from a statement of the endpoint. No route is included.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EndpointDescriptorV2 {
    pub target: EndpointRef,
    pub kind: EndpointKind,
    pub domain: DiagnosticDomain,
    pub tenant: TenantId,
    pub issuer: NodeId,
    pub owner: String,
    /// `None` for a server.
    pub device: Option<DeviceId>,
    pub protocol: u16,
    pub features: Vec<EndpointFeature>,
    pub presence: EndpointPresence,
    /// Unix milliseconds of the last verification on the issuer's clock.
    pub observed_at: u64,
    pub remaining_secs: u16,
    pub rights: DiagnosticRights,
}

fn valid_support(protocol: u16, features: &[EndpointFeature]) -> bool {
    (1..=2).contains(&protocol)
        && features.len() <= MAX_FEATURES
        && features
            .iter()
            .enumerate()
            .all(|(index, feature)| !features[..index].contains(feature))
}

impl EndpointDescriptorV2 {
    #[must_use]
    pub fn valid(&self) -> bool {
        self.target.valid()
            && visible_identifier(self.tenant.as_str())
            && visible_identifier(self.issuer.as_str())
            && visible_identifier(&self.owner)
            && match self.kind {
                EndpointKind::Android => self
                    .device
                    .as_ref()
                    .is_some_and(|device| visible_identifier(device.as_str())),
                EndpointKind::Server => self.device.is_none() && self.issuer == self.target.node,
            }
            && valid_support(self.protocol, &self.features)
            && self.observed_at != 0
            && valid_duration(self.remaining_secs)
            && match self.presence {
                EndpointPresence::Reachable => self.rights.valid(),
                _ => self.rights == DiagnosticRights::default(),
            }
    }

    #[must_use]
    pub fn to_v1(&self) -> EndpointDescriptor {
        EndpointDescriptor {
            target: self.target.clone(),
            kind: self.kind,
            domain: self.domain,
            allow_capture: self.rights.capture,
            remaining_secs: self.remaining_secs,
        }
    }

    /// Anything other than a reachable endpoint is a status only.
    #[must_use]
    pub fn allows(&self, operation: &DiagnosticOperation) -> bool {
        self.valid()
            && self.presence == EndpointPresence::Reachable
            && match operation {
                DiagnosticOperation::Capabilities => self.rights.read,
                DiagnosticOperation::Subscribe { .. }
                | DiagnosticOperation::Next { .. }
                | DiagnosticOperation::Unsubscribe { .. } => {
                    self.rights.subscribe && self.to_v1().allows(operation)
                }
                // The host checks the budgets against the terms of the grant.
                DiagnosticOperation::StartCaptureV2 { duration_secs, .. } => {
                    self.protocol >= 2
                        && self.rights.capture
                        && operation.valid()
                        && *duration_secs <= self.remaining_secs
                }
                DiagnosticOperation::StartCorrelated { duration_secs, .. } => {
                    self.protocol >= 2
                        && self.rights.capture
                        && operation.valid()
                        && correlates(self.kind, self.domain)
                        && *duration_secs <= self.remaining_secs
                }
                DiagnosticOperation::ReadCorrelated { .. } => {
                    self.protocol >= 2
                        && self.rights.capture
                        && operation.valid()
                        && correlates(self.kind, self.domain)
                }
                // The host checks the exact session of a phone against the
                // terms, as it does with the budgets.
                DiagnosticOperation::InspectV2 { .. } => {
                    self.protocol >= 2
                        && self.rights.read
                        && operation.valid()
                        && (self.kind == EndpointKind::Server
                            || self.features.contains(&EndpointFeature::Inspect))
                }
                DiagnosticOperation::BundlePreview { retention_secs, .. } => {
                    self.protocol >= 2
                        && self.rights.export
                        && operation.valid()
                        && *retention_secs <= self.remaining_secs
                }
                DiagnosticOperation::BundleExport { .. } => {
                    self.protocol >= 2 && self.rights.export && operation.valid()
                }
                _ => self.rights.read && self.to_v1().allows(operation),
            }
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case", deny_unknown_fields)]
pub enum DiagnosticOperation {
    #[serde(deserialize_with = "crate::wire::strict_empty")]
    Status,
    Snapshot {
        after: u64,
    },
    Subscribe {
        id: u64,
        after: u64,
        duration_secs: u16,
    },
    Next {
        id: u64,
        after: u64,
    },
    Unsubscribe {
        id: u64,
    },
    StartCapture {
        id: u64,
        duration_secs: u16,
    },
    StopCapture {
        id: u64,
    },
    CaptureStatus {
        id: u64,
    },
    Inspect {
        session: SessionId,
    },
    /// Read the exact rights of this viewer. Requires v2 and is answered by
    /// the issuer. It is never forwarded to an endpoint.
    #[serde(deserialize_with = "crate::wire::strict_empty")]
    Capabilities,
    /// A capture with a stated purpose and its own limits. Requires v2.
    StartCaptureV2 {
        id: u64,
        purpose: CapturePurpose,
        duration_secs: u16,
        max_events: u16,
        max_bytes: u32,
    },
    /// Everything known about one shared session. Requires v2, and a server or
    /// a phone whose terms name this session.
    InspectV2 {
        session: SessionId,
    },
    /// A capture on one of two compared sources. The viewer sends the same id
    /// to both. It ends like any other capture with that number. Only a server
    /// or a phone with [`DiagnosticDomain::Ui`] knows this and the next one.
    StartCorrelated {
        id: CorrelationId,
        purpose: CapturePurpose,
        duration_secs: u16,
        max_events: u16,
        max_bytes: u32,
    },
    /// Read what this source recorded since the correlated capture started,
    /// and its latest stages.
    ReadCorrelated {
        id: CorrelationId,
        after: u64,
    },
    /// Freeze one bundle at the source and deliver all of it for review. It
    /// replaces an earlier one and is kept for `retention_secs`. Without
    /// captures it holds every event which can be read now and describes the
    /// latest captures. Requires v2 and the export right.
    BundlePreview {
        captures: Vec<u64>,
        destination: DiagnosticDestination,
        retention_secs: u16,
    },
    /// Read exactly the frozen bundle with this digest. It is never built
    /// again from newer data.
    BundleExport {
        digest: ContentDigest,
    },
}

fn valid_duration(seconds: u16) -> bool {
    (1..=MAX_LEASE_SECS).contains(&seconds)
}

fn valid_budget(events: u16, bytes: u32) -> bool {
    (1..=MAX_CAPTURE_EVENTS).contains(&events)
        && (MAX_EVENT_BYTES..=MAX_CAPTURE_BYTES).contains(&bytes)
}

impl DiagnosticOperation {
    #[must_use]
    pub fn valid(&self) -> bool {
        match self {
            Self::Status | Self::Snapshot { .. } | Self::Capabilities => true,
            Self::Inspect { session } | Self::InspectV2 { session } => {
                visible_identifier(session.as_str())
            }
            Self::Subscribe {
                id, duration_secs, ..
            }
            | Self::StartCapture { id, duration_secs } => {
                *id != 0 && valid_duration(*duration_secs)
            }
            Self::StartCaptureV2 {
                id,
                duration_secs,
                max_events,
                max_bytes,
                ..
            } => {
                *id != 0 && valid_duration(*duration_secs) && valid_budget(*max_events, *max_bytes)
            }
            Self::Next { id, .. }
            | Self::Unsubscribe { id }
            | Self::CaptureStatus { id }
            | Self::StopCapture { id } => *id != 0,
            Self::StartCorrelated {
                id,
                duration_secs,
                max_events,
                max_bytes,
                ..
            } => {
                id.get() != 0
                    && valid_duration(*duration_secs)
                    && valid_budget(*max_events, *max_bytes)
                    && *max_bytes >= MAX_EVENT_V2_BYTES
            }
            Self::ReadCorrelated { id, .. } => id.get() != 0,
            Self::BundlePreview {
                captures,
                destination,
                retention_secs,
            } => {
                *destination == DiagnosticDestination::File
                    && valid_duration(*retention_secs)
                    && captures.len() <= MAX_BUNDLE_CAPTURES
                    && captures
                        .iter()
                        .enumerate()
                        .all(|(index, id)| *id != 0 && !captures[..index].contains(id))
            }
            Self::BundleExport { .. } => true,
        }
    }
}

/// Random and chosen by the viewer for one capture. It is the capture id on
/// every source and the key of its aliases.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct CorrelationId(u64);

impl CorrelationId {
    /// `None` for 0, which no capture has.
    #[must_use]
    pub fn new(value: u64) -> Option<Self> {
        (value != 0).then_some(Self(value))
    }

    #[must_use]
    pub const fn get(self) -> u64 {
        self.0
    }

    /// Computed at each source, so the raw ids never leave it. Both sources
    /// know the same ids and get the same alias. Without a turn it names the
    /// chat.
    #[must_use]
    pub fn alias(self, session: &SessionId, turn: Option<&TurnId>) -> CaptureAlias {
        let key = blake3::derive_key(
            "harw endpoint.diagnostics.v2 capture alias",
            &self.0.to_le_bytes(),
        );
        let session = session.as_str().as_bytes();
        let mut hasher = blake3::Hasher::new_keyed(&key);
        hasher.update(&(session.len() as u64).to_le_bytes());
        hasher.update(session);
        match turn {
            None => {
                hasher.update(&[0]);
            }
            Some(turn) => {
                hasher.update(&[1]);
                hasher.update(turn.as_str().as_bytes());
            }
        }
        let mut alias = [0; 8];
        alias.copy_from_slice(&hasher.finalize().as_bytes()[..8]);
        CaptureAlias(u64::from_le_bytes(alias))
    }
}

/// Stands for a chat or turn within one capture only. The next capture has
/// other aliases for the same chat.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct CaptureAlias(u64);

impl CaptureAlias {
    #[must_use]
    pub const fn get(self) -> u64 {
        self.0
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DiagnosticStage {
    Attached,
    Detached,
    TurnStarted,
    TurnCompleted,
    TurnAborted,
    TurnFailed,
    AnswerProgress,
    ReasoningProgress,
    Reattach,
    Refresh,
    EndOfStream,
    ConnectionError,
    ProtocolError,
    Revoked,
    Connecting,
    Connected,
    Cancelled,
    Disconnected,
    WaitingForApproval,
    WaitingForChild,
    Queued,
    Idle,
    ProviderRequestStarted,
    /// First output or usage seen from the provider, never a count or text.
    ProviderFirstByte,
    ProviderStreamFinished,
    /// The phone applied received data to the state of the chat.
    ReducerApplied,
    /// The phone showed a frame with that state.
    FrameRendered,
    /// Data was received or applied, but no frame followed for
    /// [`UI_STALL_MS`]. Measured by the phone itself.
    UiStalled,
}

impl DiagnosticStage {
    /// A released v1 viewer cannot parse them.
    #[must_use]
    pub const fn requires_v2(self) -> bool {
        self.is_provider() || self.is_ui()
    }

    /// The milestones of a model request.
    #[must_use]
    pub const fn is_provider(self) -> bool {
        matches!(
            self,
            Self::ProviderRequestStarted | Self::ProviderFirstByte | Self::ProviderStreamFinished
        )
    }

    /// What the display of a phone did.
    #[must_use]
    pub const fn is_ui(self) -> bool {
        matches!(
            self,
            Self::ReducerApplied | Self::FrameRendered | Self::UiStalled
        )
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DiagnosticEvent {
    /// Scoped to one authorized source domain and runtime epoch.
    pub sequence: u64,
    /// Relative to the local observation origin. Not a wall clock.
    pub elapsed_ms: u64,
    pub stage: DiagnosticStage,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CaptureState {
    Active,
    Stopped,
    Expired,
    Exhausted,
}

/// One observed value. Unknown is never reported as zero, false or none.
/// `age_ms` counts from the observation until the source answered.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "certainty", rename_all = "snake_case", deny_unknown_fields)]
pub enum Observed<T> {
    Known {
        value: T,
        age_ms: u64,
    },
    Unknown,
    /// Correct as far as it goes, but more may exist.
    Partial {
        value: T,
        age_ms: u64,
    },
    /// Belongs to an earlier turn or model round.
    Stale {
        value: T,
        age_ms: u64,
    },
}

impl<T> Observed<T> {
    #[must_use]
    pub fn value(&self) -> Option<&T> {
        match self {
            Self::Known { value, .. } | Self::Partial { value, .. } | Self::Stale { value, .. } => {
                Some(value)
            }
            Self::Unknown => None,
        }
    }

    #[must_use]
    pub fn age_ms(&self) -> Option<u64> {
        match self {
            Self::Known { age_ms, .. }
            | Self::Partial { age_ms, .. }
            | Self::Stale { age_ms, .. } => Some(*age_ms),
            Self::Unknown => None,
        }
    }

    /// Another form of the value with the same certainty and age.
    fn convert<U>(&self, form: impl FnOnce(&T) -> U) -> Observed<U> {
        match self {
            Self::Known { value, age_ms } => Observed::Known {
                value: form(value),
                age_ms: *age_ms,
            },
            Self::Unknown => Observed::Unknown,
            Self::Partial { value, age_ms } => Observed::Partial {
                value: form(value),
                age_ms: *age_ms,
            },
            Self::Stale { value, age_ms } => Observed::Stale {
                value: form(value),
                age_ms: *age_ms,
            },
        }
    }
}

/// Where an inspected session runs.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SessionOwner {
    Server,
    Device,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ApprovalClass {
    Command,
    Patch,
    Tool,
    Question,
}

/// Names the exact request, never its text or arguments. It cannot be
/// answered over this visit.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PendingApproval {
    pub id: ApprovalId,
    pub kind: ApprovalClass,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WorkCounts {
    pub running: u16,
    pub waiting: u16,
    pub done: u16,
    /// Includes timed out and cancelled work.
    pub failed: u16,
}

/// Where the model runs, without its name, URL or credential.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProviderClass {
    Local,
    Remote,
}

/// Why a session does not move. A closed name which every viewer derives by
/// itself. It is never sent.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WaitReason {
    Approval,
    Question,
    Child,
    Queue,
    /// The model request was sent, but nothing came back yet.
    ModelStart,
    /// The model answered and then went quiet.
    ModelOutput,
    /// The turn runs, but no new step was seen for [`QUIET_MS`].
    NoProgress,
    Connection,
    Interrupted,
    Failed,
    Closed,
}

/// The value unless it belongs to an earlier turn or model round.
fn current<T>(observed: &Observed<T>) -> Option<&T> {
    match observed {
        Observed::Stale { .. } => None,
        _ => observed.value(),
    }
}

/// Why the one shared session waits. No text, title or name of a tool,
/// model or provider is included.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SessionInspect {
    pub session: SessionId,
    pub owner: SessionOwner,
    /// Unix milliseconds on the source's clock. All ages count back from here.
    pub observed_at: u64,
    pub attached: Observed<bool>,
    pub state: Observed<HostedState>,
    pub stage: Observed<DiagnosticStage>,
    /// `value: None` states that nothing is pending.
    pub approval: Observed<Option<PendingApproval>>,
    pub workers: Observed<WorkCounts>,
    pub jobs: Observed<WorkCounts>,
    pub provider_class: Observed<ProviderClass>,
    /// The latest of the three provider milestones.
    pub provider_stage: Observed<DiagnosticStage>,
}

impl SessionInspect {
    #[must_use]
    pub fn valid(&self) -> bool {
        visible_identifier(self.session.as_str())
            && self.observed_at != 0
            && self
                .approval
                .value()
                .and_then(Option::as_ref)
                .is_none_or(|pending| visible_identifier(pending.id.as_str()))
            && self.stage.value().is_none_or(|stage| !stage.requires_v2())
            && self
                .provider_stage
                .value()
                .is_none_or(|stage| stage.is_provider())
    }

    /// The proven reason why the session does not move. `None` without one, so
    /// look at `state` to tell "not waiting" from "unknown". The age is the
    /// `last_event_age_ms` of the same answer.
    #[must_use]
    pub fn wait_reason(&self, last_event_age_ms: Option<u64>) -> Option<WaitReason> {
        let state = current(&self.state);
        match state {
            Some(HostedState::Closed) => return Some(WaitReason::Closed),
            Some(HostedState::Failed) => return Some(WaitReason::Failed),
            Some(HostedState::Interrupted) => return Some(WaitReason::Interrupted),
            _ => {}
        }
        let stage = current(&self.stage);
        if let Some(Some(pending)) = current(&self.approval) {
            return Some(match pending.kind {
                ApprovalClass::Question => WaitReason::Question,
                ApprovalClass::Command | ApprovalClass::Patch | ApprovalClass::Tool => {
                    WaitReason::Approval
                }
            });
        }
        if state == Some(&HostedState::WaitingForApproval)
            || stage == Some(&DiagnosticStage::WaitingForApproval)
        {
            return Some(WaitReason::Approval);
        }
        if state == Some(&HostedState::WaitingForChild) {
            return Some(WaitReason::Child);
        }
        if matches!(
            stage,
            Some(
                DiagnosticStage::Detached
                    | DiagnosticStage::Reattach
                    | DiagnosticStage::ConnectionError
                    | DiagnosticStage::Disconnected
            )
        ) {
            return Some(WaitReason::Connection);
        }
        match state {
            Some(HostedState::Queued { .. }) => Some(WaitReason::Queue),
            Some(HostedState::Running) => {
                let quiet = |age: Option<u64>| age.is_some_and(|age| age >= QUIET_MS);
                let model = current(&self.provider_stage);
                if model == Some(&DiagnosticStage::ProviderRequestStarted)
                    && quiet(self.provider_stage.age_ms())
                {
                    Some(WaitReason::ModelStart)
                } else if !quiet(last_event_age_ms) {
                    None
                } else if model == Some(&DiagnosticStage::ProviderFirstByte) {
                    Some(WaitReason::ModelOutput)
                } else {
                    Some(WaitReason::NoProgress)
                }
            }
            _ => None,
        }
    }
}

/// A [`SessionInspect`] for a file. It names neither the session nor the
/// approval.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BundleInspection {
    pub owner: SessionOwner,
    /// Unix milliseconds on the source's clock. All ages count back from here.
    pub observed_at: u64,
    pub attached: Observed<bool>,
    pub state: Observed<HostedState>,
    pub stage: Observed<DiagnosticStage>,
    /// `value: None` states that nothing is pending.
    pub approval: Observed<Option<ApprovalClass>>,
    pub workers: Observed<WorkCounts>,
    pub jobs: Observed<WorkCounts>,
    pub provider_class: Observed<ProviderClass>,
    pub provider_stage: Observed<DiagnosticStage>,
}

impl From<&SessionInspect> for BundleInspection {
    fn from(inspect: &SessionInspect) -> Self {
        Self {
            owner: inspect.owner,
            observed_at: inspect.observed_at,
            attached: inspect.attached,
            state: inspect.state.clone(),
            stage: inspect.stage,
            approval: inspect
                .approval
                .convert(|pending| pending.as_ref().map(|pending| pending.kind)),
            workers: inspect.workers,
            jobs: inspect.jobs,
            provider_class: inspect.provider_class,
            provider_stage: inspect.provider_stage,
        }
    }
}

/// What a bundle holds of one capture. Its events are those with
/// `after < sequence <= until`. The capture itself is not named.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BundleCapture {
    /// `None` if the viewer did not state it.
    pub purpose: Option<CapturePurpose>,
    pub state: CaptureState,
    pub after: u64,
    pub until: u64,
    /// Every one of its events is in the bundle.
    pub complete: bool,
}

impl BundleCapture {
    fn covered(&self, events: &[DiagnosticEvent]) -> bool {
        let held = events
            .iter()
            .filter(|event| event.sequence > self.after && event.sequence <= self.until)
            .count();
        u64::try_from(held).is_ok_and(|held| self.until.checked_sub(self.after) == Some(held))
    }
}

/// Where a bundle comes from and what is missing in it.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BundleManifest {
    /// [`BUNDLE_FORMAT`]
    pub format: u16,
    pub kind: EndpointKind,
    pub domain: DiagnosticDomain,
    pub runtime_epoch: u64,
    pub grant_revision: u64,
    /// Unix milliseconds on the source's clock. `None` means unknown.
    pub created_at: Option<u64>,
    /// The clock of the events when the bundle was frozen.
    pub elapsed_ms: u64,
    pub destination: DiagnosticDestination,
    /// How long the source keeps the frozen bundle.
    pub retention_secs: u16,
    pub captures: Vec<BundleCapture>,
    /// Events which the source itself no longer had.
    pub dropped: u64,
    /// The oldest events, left out for [`MAX_BUNDLE_BYTES`].
    pub omitted: u64,
    pub gap: bool,
}

/// The whole content of one exported file. Its types are closed. It holds no
/// text and no id of a device, owner, issuer, session, approval or capture.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DiagnosticBundle {
    pub manifest: BundleManifest,
    /// `None` if the source has observed no session.
    pub inspection: Option<BundleInspection>,
    pub events: Vec<DiagnosticEvent>,
}

/// The exact order of the file.
#[derive(Serialize)]
struct Document<'a> {
    digest: ContentDigest,
    bundle: &'a DiagnosticBundle,
}

impl DiagnosticBundle {
    /// Leave out the oldest events until the size limit is met, and state what
    /// is missing. `complete` and a needed `gap` are set here. `None` if even
    /// a bundle without events is too large, or if it is not valid.
    #[must_use]
    pub fn fit(
        manifest: BundleManifest,
        inspection: Option<BundleInspection>,
        events: Vec<DiagnosticEvent>,
    ) -> Option<Self> {
        let mut bundle = Self {
            manifest,
            inspection,
            events,
        };
        loop {
            for capture in &mut bundle.manifest.captures {
                capture.complete = capture.covered(&bundle.events);
            }
            bundle.manifest.gap |= bundle.incomplete();
            let excess = bundle.size()?.saturating_sub(MAX_BUNDLE_BYTES);
            if excess == 0 {
                break;
            }
            if bundle.events.is_empty() {
                return None;
            }
            // No event is longer, so this never leaves out one too many.
            let oldest = (excess / MAX_EVENT_BYTES as usize).clamp(1, bundle.events.len());
            bundle.events.drain(..oldest);
            bundle.manifest.omitted = bundle
                .manifest
                .omitted
                .saturating_add(u64::try_from(oldest).ok()?);
        }
        bundle.valid().then_some(bundle)
    }

    fn size(&self) -> Option<usize> {
        serde_json::to_vec(self).ok().map(|encoded| encoded.len())
    }

    fn incomplete(&self) -> bool {
        self.manifest.dropped > 0
            || self.manifest.omitted > 0
            || self.manifest.captures.iter().any(|row| !row.complete)
    }

    /// Names exactly this content. Both sides compute it from the compact form.
    #[must_use]
    pub fn digest(&self) -> Option<ContentDigest> {
        Some(ContentDigest::of(&serde_json::to_vec(self).ok()?))
    }

    #[must_use]
    pub fn valid(&self) -> bool {
        let manifest = &self.manifest;
        manifest.format == BUNDLE_FORMAT
            && manifest.destination == DiagnosticDestination::File
            && valid_duration(manifest.retention_secs)
            && manifest.created_at != Some(0)
            && manifest.captures.len() <= MAX_BUNDLE_CAPTURES
            && manifest.captures.iter().all(|capture| {
                capture.after <= capture.until && capture.complete == capture.covered(&self.events)
            })
            && self
                .events
                .windows(2)
                .all(|pair| pair[0].sequence < pair[1].sequence)
            && (manifest.gap || !self.incomplete())
            && self.size().is_some_and(|size| size <= MAX_BUNDLE_BYTES)
    }

    /// The exact text of the file. Every client shows and saves this one.
    #[must_use]
    pub fn document(&self) -> Option<String> {
        let mut text = serde_json::to_string_pretty(&Document {
            digest: self.digest()?,
            bundle: self,
        })
        .ok()?;
        text.push('\n');
        Some(text)
    }
}

/// An event of a correlated capture.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DiagnosticEventV2 {
    /// Random per recording origin. `sequence` and `elapsed_ms` compare only
    /// within one epoch.
    pub source_epoch: u64,
    pub sequence: u64,
    pub elapsed_ms: u64,
    /// Unix milliseconds on the source's clock. The clocks may differ, so
    /// never order by it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wall_time: Option<u64>,
    /// The event may have happened up to this much before `elapsed_ms`.
    /// `None` means unknown.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub uncertainty_ms: Option<u64>,
    /// The turn, or the chat if no turn is known. `None` if neither is known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub alias: Option<CaptureAlias>,
    pub stage: DiagnosticStage,
}

/// The latest stage per lane when the source answered, with its age on the
/// source's own clock. It may be older than the capture, because a freeze
/// starts before anyone looks. A source leaves a lane which it cannot measure
/// `Unknown`.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LastProgress {
    pub ui: Observed<DiagnosticStage>,
    pub stream: Observed<DiagnosticStage>,
    pub server: Observed<DiagnosticStage>,
}

impl LastProgress {
    #[must_use]
    pub fn valid(&self) -> bool {
        self.ui.value().is_none_or(|stage| stage.is_ui())
            && [self.stream, self.server]
                .iter()
                .all(|lane| lane.value().is_none_or(|stage| !stage.is_ui()))
    }
}

/// What one source of a correlated capture knows. The viewer relates two
/// sources only by its own send and receive times, which gives a range and
/// never an exact time.
///
/// A phone under a grant for [`DiagnosticDomain::Ui`]
/// - records its display stages at most 4 times per second and the closed
///   stream stages of the open chat,
/// - keeps `last.ui` and `last.stream` current even if it skips events,
/// - leaves `last.server` `Unknown`,
/// - uses a random epoch other than 0 for each window,
/// - answers only events recorded after the capture started.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CorrelatedPage {
    pub id: CorrelationId,
    pub source_epoch: u64,
    /// The source's monotonic clock when it answered.
    pub elapsed_ms: u64,
    /// The chat shown or shared now.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session: Option<CaptureAlias>,
    pub last: LastProgress,
    pub cursor: u64,
    pub gap: bool,
    pub remaining_secs: u16,
    pub events: Vec<DiagnosticEventV2>,
}

impl CorrelatedPage {
    fn valid_for(&self, id: CorrelationId, after: u64) -> bool {
        self.id == id
            && self.source_epoch != 0
            && valid_duration(self.remaining_secs)
            && self.last.valid()
            && self.events.len() <= MAX_PAGE_EVENTS
            && self.events.iter().all(|event| {
                event.source_epoch == self.source_epoch && event.elapsed_ms <= self.elapsed_ms
            })
            && continues(
                after,
                self.cursor,
                self.gap,
                self.events
                    .iter()
                    .map(|event| (event.sequence, event.elapsed_ms)),
            )
    }
}

/// Whether events, given by sequence and time, ascend from `after` to `cursor`.
fn continues(after: u64, cursor: u64, gap: bool, events: impl Iterator<Item = (u64, u64)>) -> bool {
    let mut last: Option<(u64, u64)> = None;
    for (sequence, elapsed_ms) in events {
        let ascends = match last {
            Some((earlier, until)) => sequence > earlier && elapsed_ms >= until,
            None => sequence > after,
        };
        if !ascends {
            return false;
        }
        last = Some((sequence, elapsed_ms));
    }
    (gap || cursor >= after) && last.is_none_or(|(sequence, _)| sequence == cursor)
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "result", rename_all = "snake_case", deny_unknown_fields)]
pub enum DiagnosticResult {
    Status {
        last_event_age_ms: Option<u64>,
        active_captures: u8,
        subscriptions: u8,
    },
    Events {
        cursor: u64,
        dropped: u64,
        gap: bool,
        remaining_secs: Option<u16>,
        events: Vec<DiagnosticEvent>,
    },
    Unsubscribed {
        id: u64,
    },
    Capture {
        id: u64,
        remaining_secs: u16,
        state: CaptureState,
    },
    Inspection {
        session: SessionId,
        state: HostedState,
        last_event_age_ms: Option<u64>,
    },
    Capabilities {
        protocol: u16,
        features: Vec<EndpointFeature>,
        terms: GrantTerms,
        remaining_secs: u16,
    },
    Unavailable,
    Conflict,
    Busy,
    InspectionV2 {
        last_event_age_ms: Option<u64>,
        inspect: Box<SessionInspect>,
    },
    Correlated {
        page: Box<CorrelatedPage>,
    },
    /// Answers both the preview and the export with the same frozen content.
    Bundle {
        digest: ContentDigest,
        bundle: Box<DiagnosticBundle>,
    },
}

impl DiagnosticResult {
    #[must_use]
    pub fn valid_for(&self, operation: &DiagnosticOperation) -> bool {
        use DiagnosticOperation as Op;
        if !operation.valid() {
            return false;
        }
        match (self, operation) {
            (Self::Unavailable | Self::Conflict | Self::Busy, _)
            | (Self::Status { .. }, Op::Status) => true,
            (Self::Inspection { session, .. }, Op::Inspect { session: expected }) => {
                session == expected
            }
            (Self::InspectionV2 { inspect, .. }, Op::InspectV2 { session }) => {
                inspect.session == *session && inspect.valid()
            }
            (Self::Unsubscribed { id }, Op::Unsubscribe { id: expected }) => id == expected,
            (
                Self::Capabilities {
                    protocol,
                    features,
                    terms,
                    remaining_secs,
                },
                Op::Capabilities,
            ) => {
                valid_support(*protocol, features)
                    && terms.valid()
                    && valid_duration(*remaining_secs)
            }
            (
                Self::Capture {
                    id,
                    state,
                    remaining_secs,
                },
                Op::StartCapture { id: expected, .. }
                | Op::StartCaptureV2 { id: expected, .. }
                | Op::StopCapture { id: expected }
                | Op::CaptureStatus { id: expected },
            ) => {
                id == expected
                    && match state {
                        CaptureState::Active => {
                            valid_duration(*remaining_secs)
                                && !matches!(operation, Op::StopCapture { .. })
                        }
                        _ => *remaining_secs == 0,
                    }
            }
            (
                Self::Events {
                    cursor,
                    gap,
                    remaining_secs,
                    events,
                    ..
                },
                Op::Snapshot { after } | Op::Subscribe { after, .. } | Op::Next { after, .. },
            ) => {
                events.len() <= MAX_PAGE_EVENTS
                    && match operation {
                        Op::Snapshot { .. } => remaining_secs.is_none(),
                        _ => remaining_secs.is_some_and(valid_duration),
                    }
                    && continues(
                        *after,
                        *cursor,
                        *gap,
                        events
                            .iter()
                            .map(|event| (event.sequence, event.elapsed_ms)),
                    )
            }
            // A read after the end says why it ended. No alias is computed
            // any more.
            (
                Self::Capture {
                    id,
                    state,
                    remaining_secs,
                },
                Op::StartCorrelated { id: expected, .. }
                | Op::ReadCorrelated { id: expected, .. },
            ) => {
                *id == expected.get()
                    && match state {
                        CaptureState::Active => {
                            valid_duration(*remaining_secs)
                                && matches!(operation, Op::StartCorrelated { .. })
                        }
                        _ => *remaining_secs == 0,
                    }
            }
            (Self::Correlated { page }, Op::ReadCorrelated { id, after }) => {
                page.valid_for(*id, *after)
            }
            (
                Self::Bundle { digest, bundle },
                Op::BundlePreview { .. } | Op::BundleExport { .. },
            ) => {
                bundle.valid()
                    && bundle.digest() == Some(*digest)
                    && match operation {
                        Op::BundlePreview {
                            captures,
                            destination,
                            retention_secs,
                        } => {
                            bundle.manifest.destination == *destination
                                && bundle.manifest.retention_secs == *retention_secs
                                && (captures.is_empty()
                                    || bundle.manifest.captures.len() == captures.len())
                        }
                        Op::BundleExport { digest: reviewed } => digest == reviewed,
                        _ => false,
                    }
            }
            _ => false,
        }
    }
}

/// One answer to one previously issued, bounded reverse request.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EndpointDelivery {
    pub sequence: u64,
    pub result: DiagnosticResult,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "request", rename_all = "snake_case", deny_unknown_fields)]
pub enum EndpointRequest {
    Discover,
    /// A short, one-use invitation to review an exact, enrolled viewer. It
    /// does not grant observation. Both parties must already authenticate.
    Invite {
        code: u64,
    },
    Review {
        code: u64,
    },
    Offer {
        code: u64,
        viewer: DiagnosticViewer,
        runtime_epoch: u64,
        grant_revision: u64,
        domain: DiagnosticDomain,
        allow_capture: bool,
        duration_secs: u16,
    },
    Poll {
        target: EndpointRef,
        completed: Option<EndpointDelivery>,
    },
    Query {
        target: EndpointRef,
        operation: DiagnosticOperation,
    },
    /// The directory with verified identities and presence.
    DiscoverV2,
    /// Sent by an endpoint about its own share. `Suspended` ends the share
    /// and leaves only a status until the original deadline.
    Announce {
        target: EndpointRef,
        presence: EndpointPresence,
    },
    /// Revoke an own share at once, without leaving a status.
    Withdraw {
        target: EndpointRef,
    },
    /// An offer with its exact terms. It is answered like [`Self::Offer`].
    OfferV2 {
        code: u64,
        viewer: DiagnosticViewer,
        runtime_epoch: u64,
        grant_revision: u64,
        domain: DiagnosticDomain,
        terms: GrantTerms,
        duration_secs: u16,
    },
    /// Asked by a phone. Which other owner devices of the same owner exist?
    /// An older host refuses this and the next three requests as unknown.
    StandingPeers,
    /// Sent by a phone for a grant it has already stored. The host verifies
    /// the viewer again. It is answered like [`Self::Offer`], with a lease of
    /// at most [`MAX_LEASE_SECS`] which every poll renews.
    ///
    /// [`EndpointResponse::StandingEnded`] is a direct answer only if the
    /// registry proves the end again each time: the viewer is revoked or no
    /// longer an owner device. A grant which its viewer gave up is answered
    /// with a share that no viewer can see or query, and the end follows at
    /// its first poll. Only then has the phone a target to acknowledge.
    OfferStanding {
        runtime_epoch: u64,
        grant_revision: u64,
        grant: StandingGrant,
    },
    /// Asked by a viewing device. Which standing grants does it hold?
    StandingGrants,
    /// Sent by the viewing device to give up a grant it holds.
    WithdrawStanding {
        id: u64,
    },
    /// This visit can read [`DiagnosticDomain::Ui`] and correlated captures.
    /// An older host refuses it as unknown. Without it the host leaves the
    /// rows of that domain out, because an older viewer would lose its whole
    /// directory with them.
    Extend,
    /// From now on this visit reads for an assistant of the same owner. It
    /// only takes requests away, see [`Self::fits_requester`], and holds until
    /// the visit ends. An older host refuses it as unknown.
    ActFor {
        requester: DiagnosticRequester,
    },
    /// Which session of this phone may the viewer inspect? Answered by the
    /// host from the grant, never by the phone. Ask only for a row with
    /// [`EndpointFeature::Inspect`]. An older host refuses it as unknown.
    SharedSession {
        target: EndpointRef,
    },
}

#[must_use]
pub fn valid_code(code: u64) -> bool {
    (1_000_000_000_000_000..10_000_000_000_000_000).contains(&code)
}

fn valid_offer(
    code: u64,
    viewer: &DiagnosticViewer,
    runtime_epoch: u64,
    grant_revision: u64,
    duration_secs: u16,
) -> bool {
    valid_code(code)
        && viewer.valid()
        && runtime_epoch != 0
        && grant_revision != 0
        && valid_duration(duration_secs)
}

impl EndpointRequest {
    #[must_use]
    pub fn valid(&self) -> bool {
        match self {
            Self::Discover
            | Self::DiscoverV2
            | Self::StandingPeers
            | Self::StandingGrants
            | Self::Extend => true,
            Self::Invite { code } | Self::Review { code } => valid_code(*code),
            Self::Offer {
                code,
                viewer,
                runtime_epoch,
                grant_revision,
                domain,
                duration_secs,
                ..
            } => {
                *domain != DiagnosticDomain::Ui
                    && valid_offer(
                        *code,
                        viewer,
                        *runtime_epoch,
                        *grant_revision,
                        *duration_secs,
                    )
            }
            Self::OfferV2 {
                code,
                viewer,
                runtime_epoch,
                grant_revision,
                terms,
                duration_secs,
                ..
            } => {
                terms.valid()
                    && valid_offer(
                        *code,
                        viewer,
                        *runtime_epoch,
                        *grant_revision,
                        *duration_secs,
                    )
            }
            Self::Poll { target, completed } => {
                target.valid() && completed.as_ref().is_none_or(|d| d.sequence != 0)
            }
            Self::Query { target, operation } => target.valid() && operation.valid(),
            Self::Announce { target, presence } => {
                target.valid()
                    && matches!(
                        presence,
                        EndpointPresence::Starting | EndpointPresence::Suspended
                    )
            }
            Self::Withdraw { target } | Self::SharedSession { target } => target.valid(),
            Self::OfferStanding {
                runtime_epoch,
                grant_revision,
                grant,
            } => *runtime_epoch != 0 && *grant_revision != 0 && grant.valid(),
            Self::WithdrawStanding { id } => *id != 0,
            Self::ActFor { requester } => requester.valid(),
        }
    }

    /// Whether a visit may send this after [`Self::ActFor`]. It can read and
    /// record under grants which exist. It can neither create nor end one,
    /// and a bundle needs a person who reviews it.
    #[must_use]
    pub fn fits_requester(&self) -> bool {
        match self {
            Self::Discover
            | Self::DiscoverV2
            | Self::StandingGrants
            | Self::Extend
            | Self::ActFor { .. } => true,
            Self::Query { operation, .. } => match operation {
                DiagnosticOperation::Status
                | DiagnosticOperation::Inspect { .. }
                | DiagnosticOperation::InspectV2 { .. }
                | DiagnosticOperation::Capabilities
                | DiagnosticOperation::Snapshot { .. }
                | DiagnosticOperation::Subscribe { .. }
                | DiagnosticOperation::Next { .. }
                | DiagnosticOperation::Unsubscribe { .. }
                | DiagnosticOperation::StartCapture { .. }
                | DiagnosticOperation::StartCaptureV2 { .. }
                | DiagnosticOperation::StopCapture { .. }
                | DiagnosticOperation::CaptureStatus { .. }
                | DiagnosticOperation::StartCorrelated { .. }
                | DiagnosticOperation::ReadCorrelated { .. } => true,
                DiagnosticOperation::BundlePreview { .. }
                | DiagnosticOperation::BundleExport { .. } => false,
            },
            Self::Announce { .. }
            | Self::Withdraw { .. }
            | Self::Invite { .. }
            | Self::Review { .. }
            | Self::Offer { .. }
            | Self::OfferV2 { .. }
            | Self::Poll { .. }
            | Self::StandingPeers
            | Self::OfferStanding { .. }
            | Self::WithdrawStanding { .. }
            // A person names the session to an assistant.
            | Self::SharedSession { .. } => false,
        }
    }

    /// Whether this request may be sent only after [`FEATURE_V2`] was
    /// acknowledged on the same visit.
    #[must_use]
    pub fn requires_v2(&self) -> bool {
        matches!(
            self,
            Self::DiscoverV2
                | Self::Announce { .. }
                | Self::Withdraw { .. }
                | Self::OfferV2 { .. }
                | Self::StandingPeers
                | Self::OfferStanding { .. }
                | Self::StandingGrants
                | Self::WithdrawStanding { .. }
                | Self::Extend
                | Self::ActFor { .. }
                | Self::SharedSession { .. }
                | Self::Query {
                    operation: DiagnosticOperation::Capabilities
                        | DiagnosticOperation::StartCaptureV2 { .. }
                        | DiagnosticOperation::InspectV2 { .. }
                        | DiagnosticOperation::StartCorrelated { .. }
                        | DiagnosticOperation::ReadCorrelated { .. }
                        | DiagnosticOperation::BundlePreview { .. }
                        | DiagnosticOperation::BundleExport { .. },
                    ..
                }
        )
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "response", rename_all = "snake_case", deny_unknown_fields)]
pub enum EndpointResponse {
    Directory {
        viewer: DiagnosticViewer,
        endpoints: Vec<EndpointDescriptor>,
    },
    Invited,
    Review {
        viewer: DiagnosticViewer,
    },
    Offered {
        endpoint: EndpointDescriptor,
    },
    Idle {
        target: EndpointRef,
    },
    Command {
        target: EndpointRef,
        viewer: DiagnosticViewer,
        sequence: u64,
        operation: DiagnosticOperation,
    },
    Result {
        target: EndpointRef,
        result: DiagnosticResult,
    },
    DirectoryV2 {
        viewer: DiagnosticViewer,
        endpoints: Vec<EndpointDescriptorV2>,
        /// More rows exist than fit into one message.
        truncated: bool,
    },
    Announced {
        target: EndpointRef,
        presence: EndpointPresence,
    },
    Withdrawn {
        target: EndpointRef,
    },
    StandingPeers {
        /// The asking phone itself.
        phone: DiagnosticViewer,
        peers: Vec<DiagnosticViewer>,
        truncated: bool,
    },
    /// Answers a standing offer or a poll under it. The grant is over and the
    /// phone removes it.
    StandingEnded {
        id: u64,
        reason: StandingEnd,
    },
    StandingGrants {
        viewer: DiagnosticViewer,
        grants: Vec<StandingRow>,
        truncated: bool,
    },
    /// Access has ended here. Without `confirmed` the phone has not stored
    /// that yet, so repeat the request while it is connected. The phone
    /// confirms with [`EndpointRequest::Withdraw`] after a polled end. The
    /// host refuses the id until then, because an unconfirmed phone can offer
    /// it again. An offer of another grant by that phone also confirms.
    StandingWithdrawn {
        id: u64,
        confirmed: bool,
    },
    /// Rows of [`DiagnosticDomain::Ui`] are listed from now on.
    Extended,
    /// The visit now takes only what [`EndpointRequest::fits_requester`]
    /// allows.
    ActingFor,
    /// `None` states that the grant names no session.
    SharedSession {
        target: EndpointRef,
        session: Option<SessionId>,
    },
}

/// Whether an accepted share is exactly the one that was offered.
fn offered(
    endpoint: &EndpointDescriptor,
    runtime_epoch: u64,
    grant_revision: u64,
    domain: DiagnosticDomain,
    allow_capture: bool,
    duration_secs: u16,
) -> bool {
    endpoint.valid()
        && endpoint.kind == EndpointKind::Android
        && endpoint.target.runtime_epoch == runtime_epoch
        && endpoint.target.grant_revision == grant_revision
        && endpoint.domain == domain
        && endpoint.allow_capture == allow_capture
        && endpoint.remaining_secs <= duration_secs
}

impl EndpointResponse {
    /// Keep the given order and stop at the row or size limit. An oversized
    /// message would otherwise lose the whole directory.
    #[must_use]
    pub fn directory_v2(viewer: DiagnosticViewer, rows: Vec<EndpointDescriptorV2>) -> Self {
        let total = rows.len();
        let mut size = 0;
        let endpoints: Vec<_> = rows
            .into_iter()
            .take(MAX_ENDPOINTS)
            .take_while(|row| {
                serde_json::to_vec(row).is_ok_and(|encoded| {
                    size += encoded.len() + 1;
                    size <= MAX_DIRECTORY_BYTES
                })
            })
            .collect();
        Self::DirectoryV2 {
            viewer,
            truncated: endpoints.len() < total,
            endpoints,
        }
    }

    /// What a visit without [`FEATURE_V2`] may read. The newer stages
    /// are left out and the cursor still moves past every other event.
    #[must_use]
    pub fn for_v1(mut self) -> Self {
        if let Self::Result {
            result: DiagnosticResult::Events { cursor, events, .. },
            ..
        } = &mut self
            && events.iter().any(|event| event.stage.requires_v2())
        {
            events.retain(|event| !event.stage.requires_v2());
            if let Some(last) = events.last() {
                *cursor = last.sequence;
            }
        }
        self
    }

    #[must_use]
    pub fn valid_for(&self, request: &EndpointRequest) -> bool {
        use EndpointRequest as Req;
        if !request.valid() {
            return false;
        }
        match (self, request) {
            (Self::Directory { viewer, endpoints }, Req::Discover) => {
                viewer.valid()
                    && endpoints.len() <= MAX_ENDPOINTS
                    && endpoints.iter().enumerate().all(|(index, endpoint)| {
                        endpoint.valid()
                            && !endpoints[..index]
                                .iter()
                                .any(|other| other.target == endpoint.target)
                    })
            }
            (Self::Invited, Req::Invite { .. })
            | (Self::Extended, Req::Extend)
            | (Self::ActingFor, Req::ActFor { .. }) => true,
            (Self::Review { viewer }, Req::Review { .. }) => viewer.valid(),
            (
                Self::Offered { endpoint },
                Req::Offer {
                    runtime_epoch,
                    grant_revision,
                    domain,
                    allow_capture,
                    duration_secs,
                    ..
                },
            ) => offered(
                endpoint,
                *runtime_epoch,
                *grant_revision,
                *domain,
                *allow_capture,
                *duration_secs,
            ),
            (
                Self::Offered { endpoint },
                Req::OfferV2 {
                    runtime_epoch,
                    grant_revision,
                    domain,
                    terms,
                    duration_secs,
                    ..
                },
            ) => offered(
                endpoint,
                *runtime_epoch,
                *grant_revision,
                *domain,
                terms.rights.capture,
                *duration_secs,
            ),
            (
                Self::Offered { endpoint },
                Req::OfferStanding {
                    runtime_epoch,
                    grant_revision,
                    grant,
                },
            ) => offered(
                endpoint,
                *runtime_epoch,
                *grant_revision,
                grant.domain,
                grant.terms.rights.capture,
                MAX_LEASE_SECS,
            ),
            (Self::StandingEnded { id, .. }, Req::OfferStanding { grant, .. }) => *id == grant.id,
            // A poll does not name its grant. The phone compares the id.
            (Self::StandingEnded { id, .. }, Req::Poll { .. }) => *id != 0,
            (Self::StandingPeers { phone, peers, .. }, Req::StandingPeers) => {
                phone.valid()
                    && peers.len() <= MAX_STANDING_ROWS
                    && peers.iter().enumerate().all(|(index, peer)| {
                        peer.valid()
                            && peer.tenant == phone.tenant
                            && peer.device != phone.device
                            && peer.node != phone.node
                            && peer.key_fingerprint != phone.key_fingerprint
                            && !peers[..index].contains(peer)
                    })
            }
            (Self::StandingGrants { viewer, grants, .. }, Req::StandingGrants) => {
                viewer.valid()
                    && grants.len() <= MAX_STANDING_ROWS
                    && grants.iter().enumerate().all(|(index, row)| {
                        row.valid()
                            && row.node != viewer.node
                            && row.device != viewer.device
                            && !grants[..index].iter().any(|other| other.id == row.id)
                    })
            }
            (Self::StandingWithdrawn { id, .. }, Req::WithdrawStanding { id: exact }) => {
                id == exact
            }
            (Self::Idle { target }, Req::Poll { target: exact, .. }) => target == exact,
            (
                Self::Command {
                    target,
                    viewer,
                    sequence,
                    operation,
                },
                Req::Poll { target: exact, .. },
            ) => {
                target == exact
                    && viewer.valid()
                    && *sequence != 0
                    && operation.valid()
                    // The phone compares the session of a full inspection with
                    // its own terms.
                    && !matches!(
                        operation,
                        DiagnosticOperation::Inspect { .. } | DiagnosticOperation::Capabilities
                    )
            }
            (
                Self::Result { target, result },
                Req::Query {
                    target: exact,
                    operation,
                },
            ) => target == exact && result.valid_for(operation),
            (
                Self::DirectoryV2 {
                    viewer, endpoints, ..
                },
                Req::DiscoverV2,
            ) => {
                viewer.valid()
                    && endpoints.len() <= MAX_ENDPOINTS
                    && endpoints.iter().enumerate().all(|(index, endpoint)| {
                        endpoint.valid()
                            && endpoint.tenant == viewer.tenant
                            && endpoint.issuer == endpoints[0].issuer
                            && endpoint.device.as_ref() != Some(&viewer.device)
                            && !endpoints[..index]
                                .iter()
                                .any(|other| other.target == endpoint.target)
                    })
            }
            (
                Self::Announced { target, presence },
                Req::Announce {
                    target: exact,
                    presence: expected,
                },
            ) => target == exact && presence == expected,
            (Self::Withdrawn { target }, Req::Withdraw { target: exact }) => target == exact,
            (Self::SharedSession { target, session }, Req::SharedSession { target: exact }) => {
                target == exact
                    && session
                        .as_ref()
                        .is_none_or(|session| visible_identifier(session.as_str()))
            }
            _ => false,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::channel::ClientChannel;

    #[test]
    fn empty_diagnostic_operations_keep_exact_wire_shape() {
        for (name,operation) in [("status",DiagnosticOperation::Status),("capabilities",DiagnosticOperation::Capabilities)] {
            let exact=serde_json::json!({"op":name});
            assert_eq!(serde_json::to_value(&operation).unwrap(),exact);
            assert_eq!(serde_json::from_value::<DiagnosticOperation>(exact).unwrap(),operation);
            for extra in [serde_json::json!(null),serde_json::json!({}),serde_json::json!("private")] {
                assert!(serde_json::from_value::<DiagnosticOperation>(serde_json::json!({"op":name,"selector":extra})).is_err());
            }
        }
    }

    #[test]
    fn exact_negotiation_bounds_and_no_free_form_payloads() {
        assert!(ClientChannel::Endpoint.session_method_allowed(METHOD));
        assert!(!ClientChannel::Assistant.session_method_allowed(METHOD));
        assert!(
            !ClientChannel::Endpoint
                .session_method_allowed(crate::methods::METHOD_ASSISTANT_PRESENTATION)
        );
        assert_eq!(
            ClientChannel::from_session_path("/harw/endpoint/v1"),
            Some(ClientChannel::Endpoint)
        );
        for other in [
            ClientChannel::Session,
            ClientChannel::Files,
            ClientChannel::Dod,
        ] {
            assert!(!other.session_method_allowed(METHOD));
        }
        for code in [0, 999_999_999_999_999, 10_000_000_000_000_000, u64::MAX] {
            assert!(!valid_code(code));
        }
        assert!(valid_code(1_000_000_000_000_000));
        assert!(
            !DiagnosticOperation::StartCapture {
                id: 1,
                duration_secs: 601
            }
            .valid()
        );
        assert!(
            !DiagnosticOperation::Subscribe {
                id: 0,
                after: 0,
                duration_secs: 20
            }
            .valid()
        );
        assert!(
            serde_json::from_str::<DiagnosticOperation>(r#"{"op":"status","text":"private"}"#)
                .is_err()
        );
        assert!(
            serde_json::from_str::<DiagnosticEvent>(
                r#"{"sequence":1,"elapsed_ms":1,"stage":"raw_log"}"#
            )
            .is_err()
        );
        assert!(
            serde_json::from_str::<DiagnosticEvent>(
                r#"{"sequence":1,"elapsed_ms":1,"stage":"attached","token":"redacted"}"#
            )
            .is_err()
        );
    }

    #[test]
    fn query_rejects_replaced_target_cursor_or_capture() -> Result<(), Box<dyn std::error::Error>> {
        let target = EndpointRef {
            node: NodeId::try_from_str("device")?,
            runtime_epoch: 3,
            grant_revision: 4,
            route_epoch: 5,
        };
        let operation = DiagnosticOperation::Snapshot { after: 20 };
        let request = EndpointRequest::Query {
            target: target.clone(),
            operation: operation.clone(),
        };
        let event = DiagnosticEvent {
            sequence: 21,
            elapsed_ms: 12,
            stage: DiagnosticStage::Connected,
        };
        let page = |events| DiagnosticResult::Events {
            cursor: 21,
            dropped: 0,
            gap: false,
            remaining_secs: None,
            events,
        };
        assert!(page(vec![event]).valid_for(&operation));
        assert!(!page(vec![event, event]).valid_for(&operation));
        assert!(!page(vec![event; MAX_PAGE_EVENTS + 1]).valid_for(&operation));
        let reply = EndpointResponse::Result {
            target: target.clone(),
            result: page(vec![event]),
        };
        assert!(reply.valid_for(&request));
        for updated in [
            EndpointRef {
                grant_revision: 5,
                ..target.clone()
            },
            EndpointRef {
                runtime_epoch: 4,
                ..target.clone()
            },
            EndpointRef {
                route_epoch: 6,
                ..target.clone()
            },
        ] {
            assert!(!reply.valid_for(&EndpointRequest::Query {
                target: updated,
                operation: operation.clone()
            }));
        }
        let receipt = DiagnosticResult::Capture {
            id: 1,
            state: CaptureState::Active,
            remaining_secs: 40,
        };
        assert!(receipt.valid_for(&DiagnosticOperation::CaptureStatus { id: 1 }));
        assert!(!receipt.valid_for(&DiagnosticOperation::CaptureStatus { id: 2 }));
        assert!(!receipt.valid_for(&DiagnosticOperation::StopCapture { id: 1 }));
        Ok(())
    }

    fn target(name: &str) -> Result<EndpointRef, Box<dyn std::error::Error>> {
        Ok(EndpointRef {
            node: NodeId::try_from_str(name)?,
            runtime_epoch: 3,
            grant_revision: 4,
            route_epoch: 5,
        })
    }

    fn viewer() -> Result<DiagnosticViewer, Box<dyn std::error::Error>> {
        Ok(DiagnosticViewer {
            tenant: TenantId::try_from_str("tenant")?,
            device: DeviceId::try_from_str("laptop")?,
            node: NodeId::try_from_str("laptop-node")?,
            key_fingerprint: [1; 32],
            membership_revision: 2,
        })
    }

    fn phone(name: &str) -> Result<EndpointDescriptorV2, Box<dyn std::error::Error>> {
        Ok(EndpointDescriptorV2 {
            target: target(name)?,
            kind: EndpointKind::Android,
            domain: DiagnosticDomain::Stream,
            tenant: TenantId::try_from_str("tenant")?,
            issuer: NodeId::try_from_str("gateway")?,
            owner: "owner".into(),
            device: Some(DeviceId::try_from_str(format!("{name}-device"))?),
            protocol: 2,
            features: vec![EndpointFeature::Snapshot, EndpointFeature::Presence],
            presence: EndpointPresence::Reachable,
            observed_at: 1_700_000_000_000,
            remaining_secs: 60,
            rights: GrantTerms::legacy(false).rights,
        })
    }

    fn limited(max_events: u16, max_bytes: u32) -> DiagnosticOperation {
        DiagnosticOperation::StartCaptureV2 {
            id: 7,
            purpose: CapturePurpose::Slow,
            duration_secs: 30,
            max_events,
            max_bytes,
        }
    }

    #[test]
    fn v1_bytes_stay_exact() -> Result<(), Box<dyn std::error::Error>> {
        let row = phone("phone")?.to_v1();
        let target =
            r#"{"node":"phone","runtime_epoch":3,"grant_revision":4,"route_epoch":5}"#.to_owned();
        assert_eq!(
            serde_json::to_string(&row)?,
            format!(
                r#"{{"target":{target},"kind":"android","domain":"stream","allow_capture":false,"remaining_secs":60}}"#
            )
        );
        assert_eq!(
            serde_json::to_string(&EndpointRequest::Discover)?,
            r#"{"request":"discover"}"#
        );
        assert_eq!(
            serde_json::to_string(&EndpointRequest::Query {
                target: row.target,
                operation: DiagnosticOperation::Status,
            })?,
            format!(r#"{{"request":"query","target":{target},"operation":{{"op":"status"}}}}"#)
        );
        assert_eq!(
            serde_json::to_string(&DiagnosticOperation::StartCapture {
                id: 7,
                duration_secs: 30,
            })?,
            r#"{"op":"start_capture","id":7,"duration_secs":30}"#
        );
        let offer = EndpointRequest::Offer {
            code: 1_000_000_000_000_000,
            viewer: viewer()?,
            runtime_epoch: 3,
            grant_revision: 4,
            domain: DiagnosticDomain::Stream,
            allow_capture: true,
            duration_secs: 60,
        };
        let key = ["1"; 32].join(",");
        assert_eq!(
            serde_json::to_string(&offer)?,
            format!(
                r#"{{"request":"offer","code":1000000000000000,"viewer":{{"tenant":"tenant","device":"laptop","node":"laptop-node","key_fingerprint":[{key}],"membership_revision":2}},"runtime_epoch":3,"grant_revision":4,"domain":"stream","allow_capture":true,"duration_secs":60}}"#
            )
        );
        assert!(offer.valid() && !offer.requires_v2());
        let answer = EndpointResponse::Offered {
            endpoint: EndpointDescriptor {
                allow_capture: true,
                ..phone("phone")?.to_v1()
            },
        };
        assert_eq!(
            serde_json::to_string(&answer)?,
            format!(
                r#"{{"response":"offered","endpoint":{{"target":{target},"kind":"android","domain":"stream","allow_capture":true,"remaining_secs":60}}}}"#
            )
        );
        assert!(answer.valid_for(&offer));
        Ok(())
    }

    #[test]
    fn terms_and_limits_need_v2_and_an_exact_right() -> Result<(), Box<dyn std::error::Error>> {
        let start = limited(100, 4096);
        assert_eq!(
            serde_json::to_string(&start)?,
            r#"{"op":"start_capture_v2","id":7,"purpose":"slow","duration_secs":30,"max_events":100,"max_bytes":4096}"#
        );
        let request = EndpointRequest::Query {
            target: target("phone")?,
            operation: start.clone(),
        };
        assert!(request.valid() && request.requires_v2());
        let mut row = phone("phone")?;
        assert!(!row.allows(&start));
        row.rights.capture = true;
        assert!(row.valid() && row.allows(&start));
        assert!(!row.to_v1().allows(&start));
        let terms = GrantTerms::legacy(true);
        assert!(row.to_v1().allows_under(&terms, &start));
        assert!(!row.to_v1().allows_under(&GrantTerms::legacy(false), &start));
        let mut ending = row.to_v1();
        ending.remaining_secs = 29;
        assert!(!ending.allows_under(&terms, &start));
        row.protocol = 1;
        assert!(row.valid() && !row.allows(&start));
        row.protocol = 2;
        row.rights.action = true;
        assert!(!row.valid());

        let offer = |terms: GrantTerms| {
            Ok::<_, Box<dyn std::error::Error>>(EndpointRequest::OfferV2 {
                code: 1_000_000_000_000_000,
                viewer: viewer()?,
                runtime_epoch: 3,
                grant_revision: 4,
                domain: DiagnosticDomain::Stream,
                terms,
                duration_secs: 60,
            })
        };
        let request = offer(GrantTerms::legacy(false))?;
        assert!(request.valid() && request.requires_v2());
        let answer = |allow_capture| {
            Ok::<_, Box<dyn std::error::Error>>(EndpointResponse::Offered {
                endpoint: EndpointDescriptor {
                    allow_capture,
                    ..phone("phone")?.to_v1()
                },
            })
        };
        assert!(answer(false)?.valid_for(&request));
        assert!(!answer(true)?.valid_for(&request));
        let mut unbounded = GrantTerms::legacy(true);
        unbounded.max_events = 0;
        assert!(!offer(unbounded)?.valid());
        Ok(())
    }

    #[test]
    fn terms_state_each_right_and_limit_consistently() {
        use DiagnosticOperation as Op;
        let full = GrantTerms::legacy(true);
        assert!(full.valid() && GrantTerms::legacy(false).valid());
        let mut export = full.clone();
        export.rights.export = true;
        assert!(!export.valid());
        export.destinations.push(DiagnosticDestination::File);
        assert!(export.valid());
        let changes: [fn(&mut GrantTerms); 11] = [
            |terms| terms.rights.action = true,
            |terms| terms.rights.read = false,
            |terms| terms.rights.capture = false,
            |terms| terms.sensitivity = DiagnosticSensitivity::Status,
            |terms| terms.destinations.clear(),
            |terms| terms.destinations.push(DiagnosticDestination::Viewer),
            |terms| terms.destinations.push(DiagnosticDestination::File),
            |terms| terms.max_events = 0,
            |terms| terms.max_events = MAX_CAPTURE_EVENTS + 1,
            |terms| terms.max_bytes = MAX_EVENT_BYTES - 1,
            |terms| terms.max_bytes = MAX_CAPTURE_BYTES + 1,
        ];
        for change in changes {
            let mut terms = full.clone();
            change(&mut terms);
            assert!(!terms.valid() && !terms.allows(&Op::Status));
        }

        let mut terms = full;
        terms.max_events = 100;
        terms.max_bytes = 4096;
        assert!(terms.allows(&limited(100, 4096)));
        assert!(!terms.allows(&limited(101, 4096)));
        assert!(!terms.allows(&limited(100, 4097)));
        assert!(!limited(0, 4096).valid() && !limited(1, 0).valid());
        terms.rights.subscribe = false;
        for operation in [
            Op::Subscribe {
                id: 1,
                after: 0,
                duration_secs: 5,
            },
            Op::Next { id: 1, after: 0 },
            Op::Unsubscribe { id: 1 },
        ] {
            assert!(!terms.allows(&operation));
            assert!(GrantTerms::legacy(false).allows(&operation));
        }
        for operation in [
            Op::StartCapture {
                id: 1,
                duration_secs: 5,
            },
            Op::StopCapture { id: 1 },
            Op::CaptureStatus { id: 1 },
        ] {
            assert!(terms.allows(&operation));
            assert!(!GrantTerms::legacy(false).allows(&operation));
        }
        assert!(terms.allows(&Op::Snapshot { after: 0 }) && terms.allows(&Op::Capabilities));
    }

    fn inspection(session: &str) -> Result<SessionInspect, Box<dyn std::error::Error>> {
        Ok(SessionInspect {
            session: SessionId::try_from_str(session)?,
            owner: SessionOwner::Server,
            observed_at: 1_700_000_000_000,
            attached: Observed::Known {
                value: false,
                age_ms: 0,
            },
            state: Observed::Known {
                value: HostedState::WaitingForApproval,
                age_ms: 0,
            },
            stage: Observed::Known {
                value: DiagnosticStage::WaitingForApproval,
                age_ms: 0,
            },
            approval: Observed::Known {
                value: Some(PendingApproval {
                    id: ApprovalId::try_from_str("approval")?,
                    kind: ApprovalClass::Command,
                }),
                age_ms: 0,
            },
            workers: Observed::Unknown,
            jobs: Observed::Partial {
                value: WorkCounts::default(),
                age_ms: 0,
            },
            provider_class: Observed::Unknown,
            provider_stage: Observed::Stale {
                value: DiagnosticStage::ProviderStreamFinished,
                age_ms: 1200,
            },
        })
    }

    #[test]
    fn the_short_inspection_stays_exact() -> Result<(), Box<dyn std::error::Error>> {
        let session = SessionId::try_from_str("session")?;
        let operation = DiagnosticOperation::Inspect {
            session: session.clone(),
        };
        assert_eq!(
            serde_json::to_string(&operation)?,
            r#"{"op":"inspect","session":"session"}"#
        );
        let reply = DiagnosticResult::Inspection {
            session,
            state: HostedState::Queued { depth: 2 },
            last_event_age_ms: Some(7),
        };
        assert_eq!(
            serde_json::to_string(&reply)?,
            r#"{"result":"inspection","session":"session","state":{"state":"queued","depth":2},"last_event_age_ms":7}"#
        );
        assert!(reply.valid_for(&operation));
        Ok(())
    }

    #[test]
    fn a_full_inspection_needs_v2_and_a_readable_server() -> Result<(), Box<dyn std::error::Error>>
    {
        let operation = DiagnosticOperation::InspectV2 {
            session: SessionId::try_from_str("session")?,
        };
        assert_eq!(
            serde_json::to_string(&operation)?,
            r#"{"op":"inspect_v2","session":"session"}"#
        );
        let phone = phone("phone")?;
        assert!(phone.valid() && !phone.allows(&operation));
        let terms = GrantTerms::legacy(false);
        assert!(!phone.to_v1().allows_under(&terms, &operation));
        let mut row = EndpointDescriptorV2 {
            kind: EndpointKind::Server,
            device: None,
            issuer: phone.target.node.clone(),
            ..phone
        };
        assert!(row.valid() && row.allows(&operation));
        assert!(!row.to_v1().allows(&operation));
        assert!(row.to_v1().allows_under(&terms, &operation));
        let mut unreadable = terms;
        unreadable.rights.read = false;
        assert!(!unreadable.allows(&operation));
        assert!(!row.to_v1().allows_under(&unreadable, &operation));
        row.protocol = 1;
        assert!(row.valid() && !row.allows(&operation));

        let request = EndpointRequest::Query {
            target: row.target.clone(),
            operation: operation.clone(),
        };
        assert!(request.valid() && request.requires_v2());
        let poll = EndpointRequest::Poll {
            target: row.target.clone(),
            completed: None,
        };
        // Only a phone polls. It compares the session with its own terms.
        for (operation, allowed) in [
            (operation, true),
            (
                DiagnosticOperation::Inspect {
                    session: SessionId::try_from_str("session")?,
                },
                false,
            ),
            (DiagnosticOperation::Capabilities, false),
        ] {
            let command = EndpointResponse::Command {
                target: row.target.clone(),
                viewer: viewer()?,
                sequence: 1,
                operation,
            };
            assert_eq!(command.valid_for(&poll), allowed);
        }
        Ok(())
    }

    fn naming(session: &str) -> Result<GrantTerms, Box<dyn std::error::Error>> {
        Ok(GrantTerms {
            session: Some(SessionId::try_from_str(session)?),
            ..GrantTerms::legacy(false)
        })
    }

    #[test]
    fn terms_without_a_session_keep_their_bytes() -> Result<(), Box<dyn std::error::Error>> {
        let rights =
            r#""rights":{"read":true,"subscribe":true,"capture":false,"export":false,"action":false}"#;
        let rest = r#""destinations":["viewer"],"sensitivity":"status","max_events":0,"max_bytes":0"#;
        assert_eq!(
            serde_json::to_string(&GrantTerms::legacy(false))?,
            format!("{{{rights},{rest}}}")
        );
        let terms = naming("session")?;
        let text = serde_json::to_string(&terms)?;
        assert_eq!(text, format!(r#"{{{rights},{rest},"session":"session"}}"#));
        assert_eq!(serde_json::from_str::<GrantTerms>(&text)?, terms);
        assert_eq!(
            serde_json::from_str::<GrantTerms>(&format!("{{{rights},{rest}}}"))?,
            GrantTerms::legacy(false)
        );
        Ok(())
    }

    #[test]
    fn a_phone_is_inspected_for_the_one_named_session_only()
    -> Result<(), Box<dyn std::error::Error>> {
        let full = |session: &str| {
            Ok::<_, Box<dyn std::error::Error>>(DiagnosticOperation::InspectV2 {
                session: SessionId::try_from_str(session)?,
            })
        };
        let short = DiagnosticOperation::Inspect {
            session: SessionId::try_from_str("session")?,
        };
        let terms = naming("session")?;
        assert!(terms.valid() && terms.allows(&full("session")?));
        assert!(!terms.allows(&full("other")?));
        assert!(terms.allows(&DiagnosticOperation::Status));
        for wrong in ["a\nb", " session"] {
            assert!(!naming(wrong).is_ok_and(|terms| terms.valid()));
        }
        let mut unreadable = terms.clone();
        unreadable.rights.read = false;
        assert!(!unreadable.valid() && !unreadable.allows(&full("session")?));

        let mut row = phone("phone")?;
        let v1 = row.to_v1();
        assert!(v1.allows_under(&terms, &full("session")?));
        assert!(!v1.allows_under(&terms, &full("other")?));
        assert!(!v1.allows_under(&terms, &short));
        assert!(!v1.allows_under(&GrantTerms::legacy(false), &full("session")?));
        assert!(!v1.allows(&short) && !v1.allows(&full("session")?));

        assert!(!row.allows(&full("session")?));
        row.features.push(EndpointFeature::Inspect);
        assert!(row.valid() && row.allows(&full("session")?) && !row.allows(&short));
        row.protocol = 1;
        assert!(!row.allows(&full("session")?));

        let grant = StandingGrant {
            terms,
            ..standing(false)?
        };
        assert!(grant.valid() && offer_standing(grant).valid());
        Ok(())
    }

    #[test]
    fn the_host_names_the_shared_session_of_one_target() -> Result<(), Box<dyn std::error::Error>> {
        let request = EndpointRequest::SharedSession {
            target: target("phone")?,
        };
        let reference = r#"{"node":"phone","runtime_epoch":3,"grant_revision":4,"route_epoch":5}"#;
        assert_eq!(
            serde_json::to_string(&request)?,
            format!(r#"{{"request":"shared_session","target":{reference}}}"#)
        );
        assert!(request.valid() && request.requires_v2());
        let answer = |name: &str, session| {
            Ok::<_, Box<dyn std::error::Error>>(EndpointResponse::SharedSession {
                target: target(name)?,
                session,
            })
        };
        let session = SessionId::try_from_str("session")?;
        let named = answer("phone", Some(session.clone()))?;
        assert_eq!(
            serde_json::to_string(&named)?,
            format!(r#"{{"response":"shared_session","target":{reference},"session":"session"}}"#)
        );
        assert!(named.valid_for(&request) && answer("phone", None)?.valid_for(&request));
        assert!(!answer("other", Some(session))?.valid_for(&request));
        assert!(!named.valid_for(&EndpointRequest::Withdraw {
            target: target("phone")?,
        }));
        Ok(())
    }

    #[test]
    fn a_wait_reason_needs_a_current_proof() -> Result<(), Box<dyn std::error::Error>> {
        use DiagnosticStage as Stage;
        use WaitReason as Reason;
        fn known<T>(value: T) -> Observed<T> {
            Observed::Known { value, age_ms: 0 }
        }
        let of = |state, stage| {
            Ok::<_, Box<dyn std::error::Error>>(SessionInspect {
                state,
                stage,
                approval: Observed::Unknown,
                jobs: Observed::Unknown,
                provider_stage: Observed::Unknown,
                ..inspection("session")?
            })
        };
        for (state, reason) in [
            (HostedState::Idle, None),
            (HostedState::Running, None),
            (HostedState::WaitingForApproval, Some(Reason::Approval)),
            (HostedState::WaitingForChild, Some(Reason::Child)),
            (HostedState::Queued { depth: 2 }, Some(Reason::Queue)),
            (HostedState::Interrupted, Some(Reason::Interrupted)),
            (HostedState::Failed, Some(Reason::Failed)),
            (HostedState::Closed, Some(Reason::Closed)),
        ] {
            let inspect = of(known(state), Observed::Unknown)?;
            assert_eq!(inspect.wait_reason(None), reason);
        }
        assert_eq!(
            of(Observed::Unknown, Observed::Unknown)?.wait_reason(Some(u64::MAX)),
            None
        );
        let stale = of(
            Observed::Stale {
                value: HostedState::Failed,
                age_ms: 0,
            },
            Observed::Stale {
                value: Stage::ConnectionError,
                age_ms: 0,
            },
        )?;
        assert_eq!(stale.wait_reason(Some(QUIET_MS)), None);

        for stage in [
            Stage::Detached,
            Stage::Reattach,
            Stage::ConnectionError,
            Stage::Disconnected,
        ] {
            let inspect = of(Observed::Unknown, known(stage))?;
            assert_eq!(inspect.wait_reason(None), Some(Reason::Connection));
        }

        let mut waiting = of(known(HostedState::Running), Observed::Unknown)?;
        for (kind, reason) in [
            (ApprovalClass::Question, Reason::Question),
            (ApprovalClass::Command, Reason::Approval),
            (ApprovalClass::Patch, Reason::Approval),
            (ApprovalClass::Tool, Reason::Approval),
        ] {
            let pending = Some(PendingApproval {
                id: ApprovalId::try_from_str("approval")?,
                kind,
            });
            waiting.approval = Observed::Partial {
                value: pending.clone(),
                age_ms: 0,
            };
            assert_eq!(waiting.wait_reason(None), Some(reason));
            waiting.approval = Observed::Stale {
                value: pending,
                age_ms: 0,
            };
            assert_eq!(waiting.wait_reason(None), None);
        }

        let mut running = of(known(HostedState::Running), Observed::Unknown)?;
        assert_eq!(running.wait_reason(Some(QUIET_MS - 1)), None);
        assert_eq!(
            running.wait_reason(Some(QUIET_MS)),
            Some(Reason::NoProgress)
        );
        let model = |value, age_ms| Observed::Known { value, age_ms };
        running.provider_stage = model(Stage::ProviderRequestStarted, QUIET_MS - 1);
        assert_eq!(running.wait_reason(None), None);
        running.provider_stage = model(Stage::ProviderRequestStarted, QUIET_MS);
        assert_eq!(running.wait_reason(None), Some(Reason::ModelStart));
        running.provider_stage = model(Stage::ProviderFirstByte, QUIET_MS);
        assert_eq!(running.wait_reason(Some(0)), None);
        assert_eq!(
            running.wait_reason(Some(QUIET_MS)),
            Some(Reason::ModelOutput)
        );
        running.provider_stage = Observed::Stale {
            value: Stage::ProviderRequestStarted,
            age_ms: QUIET_MS,
        };
        assert_eq!(
            running.wait_reason(Some(QUIET_MS)),
            Some(Reason::NoProgress)
        );
        Ok(())
    }

    #[test]
    fn an_inspection_names_its_session_and_only_its_own_stages()
    -> Result<(), Box<dyn std::error::Error>> {
        let operation = DiagnosticOperation::InspectV2 {
            session: SessionId::try_from_str("session")?,
        };
        let valid = |inspect: SessionInspect| {
            DiagnosticResult::InspectionV2 {
                last_event_age_ms: None,
                inspect: Box::new(inspect),
            }
            .valid_for(&operation)
        };
        assert!(valid(inspection("session")?));
        assert!(!valid(inspection("other")?));
        let known = |value| Observed::Known { value, age_ms: 0 };
        let mut wrong = inspection("session")?;
        wrong.stage = known(DiagnosticStage::ProviderFirstByte);
        assert!(!valid(wrong));
        let mut wrong = inspection("session")?;
        wrong.provider_stage = known(DiagnosticStage::AnswerProgress);
        assert!(!valid(wrong));
        let mut wrong = inspection("session")?;
        wrong.observed_at = 0;
        assert!(!valid(wrong));
        Ok(())
    }

    #[test]
    fn an_unknown_value_is_neither_zero_nor_none() -> Result<(), Box<dyn std::error::Error>> {
        let inspect = inspection("session")?;
        let reply = DiagnosticResult::InspectionV2 {
            last_event_age_ms: None,
            inspect: Box::new(inspect.clone()),
        };
        let encoded = serde_json::to_string(&reply)?;
        assert_eq!(serde_json::from_str::<DiagnosticResult>(&encoded)?, reply);
        assert_eq!(
            serde_json::to_string(&inspect.workers)?,
            r#"{"certainty":"unknown"}"#
        );
        assert_eq!(inspect.workers.value(), None);
        assert_eq!(inspect.workers.age_ms(), None);
        assert_eq!(inspect.jobs.value(), Some(&WorkCounts::default()));
        assert_eq!(inspect.provider_stage.age_ms(), Some(1200));
        let none: Observed<Option<PendingApproval>> = Observed::Known {
            value: None,
            age_ms: 0,
        };
        let encoded = serde_json::to_string(&none)?;
        assert_eq!(encoded, r#"{"certainty":"known","value":null,"age_ms":0}"#);
        assert_eq!(
            serde_json::from_str::<Observed<Option<PendingApproval>>>(&encoded)?,
            none
        );
        assert_ne!(none, Observed::Unknown);
        Ok(())
    }

    #[test]
    fn a_v1_page_leaves_out_milestones_and_still_advances() -> Result<(), Box<dyn std::error::Error>>
    {
        use DiagnosticStage::{Idle, ProviderFirstByte, ProviderRequestStarted, TurnStarted};
        let target = target("server")?;
        let request = EndpointRequest::Query {
            target: target.clone(),
            operation: DiagnosticOperation::Snapshot { after: 4 },
        };
        for (stages, cursor, left) in [
            (vec![TurnStarted, Idle], 6, 2),
            (vec![TurnStarted, ProviderRequestStarted, Idle], 7, 2),
            (vec![TurnStarted, ProviderRequestStarted], 5, 1),
            (vec![ProviderRequestStarted, ProviderFirstByte], 6, 0),
        ] {
            let events: Vec<_> = (5..)
                .zip(stages)
                .map(|(sequence, stage)| DiagnosticEvent {
                    sequence,
                    elapsed_ms: sequence,
                    stage,
                })
                .collect();
            let page = EndpointResponse::Result {
                target: target.clone(),
                result: DiagnosticResult::Events {
                    cursor: events.last().map_or(4, |event| event.sequence),
                    dropped: 0,
                    gap: false,
                    remaining_secs: None,
                    events,
                },
            }
            .for_v1();
            assert!(page.valid_for(&request));
            let EndpointResponse::Result {
                result:
                    DiagnosticResult::Events {
                        cursor: moved,
                        events,
                        ..
                    },
                ..
            } = page
            else {
                return Err("page".into());
            };
            assert_eq!((moved, events.len()), (cursor, left));
            assert!(events.iter().all(|event| !event.stage.requires_v2()));
        }
        Ok(())
    }

    #[test]
    fn a_budget_ends_by_events_or_bytes_and_is_never_exceeded()
    -> Result<(), Box<dyn std::error::Error>> {
        let event = DiagnosticEvent {
            sequence: u64::MAX,
            elapsed_ms: u64::MAX,
            stage: DiagnosticStage::WaitingForApproval,
        };
        let size = u32::try_from(serde_json::to_vec(&event)?.len())?;
        assert!(size < MAX_EVENT_BYTES);
        assert!(CaptureBudget::default().spent());
        let mut budget = CaptureBudget::new(2, MAX_CAPTURE_BYTES);
        budget.charge(&event);
        assert!(!budget.spent());
        budget.charge(&event);
        assert!(budget.spent());
        let mut budget = CaptureBudget::new(MAX_CAPTURE_EVENTS, 300);
        let mut recorded = 0;
        while !budget.spent() {
            budget.charge(&event);
            recorded += size;
        }
        assert!(recorded > 0 && recorded <= 300);
        Ok(())
    }

    #[test]
    fn only_a_reachable_row_carries_rights() -> Result<(), Box<dyn std::error::Error>> {
        let row = phone("phone")?;
        assert!(row.valid());
        assert!(row.allows(&DiagnosticOperation::Capabilities));
        assert!(row.allows(&DiagnosticOperation::Status));
        assert!(!row.allows(&DiagnosticOperation::StopCapture { id: 1 }));
        assert!(!row.to_v1().allows(&DiagnosticOperation::Capabilities));
        for presence in [
            EndpointPresence::Starting,
            EndpointPresence::Suspended,
            EndpointPresence::Offline,
            EndpointPresence::Unknown,
        ] {
            let mut status = EndpointDescriptorV2 {
                presence,
                ..row.clone()
            };
            assert!(!status.valid());
            status.rights = DiagnosticRights::default();
            assert!(status.valid());
            assert!(!status.allows(&DiagnosticOperation::Status));
            assert!(!status.allows(&DiagnosticOperation::Capabilities));
        }
        for invalid in [
            EndpointDescriptorV2 {
                device: None,
                ..row.clone()
            },
            EndpointDescriptorV2 {
                observed_at: 0,
                ..row.clone()
            },
            EndpointDescriptorV2 {
                features: vec![EndpointFeature::Snapshot; 2],
                ..row.clone()
            },
            EndpointDescriptorV2 {
                kind: EndpointKind::Server,
                device: None,
                ..row
            },
        ] {
            assert!(!invalid.valid());
        }
        Ok(())
    }

    #[test]
    fn announcements_are_limited_and_v2_requests_are_marked()
    -> Result<(), Box<dyn std::error::Error>> {
        let target = target("phone")?;
        for (presence, allowed) in [
            (EndpointPresence::Starting, true),
            (EndpointPresence::Suspended, true),
            (EndpointPresence::Reachable, false),
            (EndpointPresence::Offline, false),
            (EndpointPresence::Unknown, false),
        ] {
            let request = EndpointRequest::Announce {
                target: target.clone(),
                presence,
            };
            assert_eq!(request.valid(), allowed);
            assert!(request.requires_v2());
        }
        let capabilities = EndpointRequest::Query {
            target: target.clone(),
            operation: DiagnosticOperation::Capabilities,
        };
        assert!(capabilities.requires_v2());
        assert!(EndpointRequest::DiscoverV2.requires_v2());
        assert!(!EndpointRequest::Discover.requires_v2());
        let command = EndpointResponse::Command {
            target: target.clone(),
            viewer: viewer()?,
            sequence: 1,
            operation: DiagnosticOperation::Capabilities,
        };
        assert!(!command.valid_for(&EndpointRequest::Poll {
            target,
            completed: None,
        }));
        Ok(())
    }

    #[test]
    fn directory_is_bounded_and_bound_to_the_viewer() -> Result<(), Box<dyn std::error::Error>> {
        let valid = |rows| {
            Ok::<_, Box<dyn std::error::Error>>(
                EndpointResponse::directory_v2(viewer()?, rows)
                    .valid_for(&EndpointRequest::DiscoverV2),
            )
        };
        let (first, second) = (phone("first")?, phone("second")?);
        assert!(valid(vec![first.clone(), second.clone()])?);
        assert!(!valid(vec![first.clone(), first.clone()])?);
        for foreign in [
            EndpointDescriptorV2 {
                tenant: TenantId::try_from_str("other")?,
                ..second.clone()
            },
            EndpointDescriptorV2 {
                issuer: NodeId::try_from_str("other")?,
                ..second.clone()
            },
            EndpointDescriptorV2 {
                device: Some(viewer()?.device),
                ..second
            },
        ] {
            assert!(!valid(vec![first.clone(), foreign])?);
        }

        let wide = "w".repeat(120);
        let rows = (0..MAX_ENDPOINTS)
            .map(|index| {
                Ok::<_, Box<dyn std::error::Error>>(EndpointDescriptorV2 {
                    owner: wide.clone(),
                    issuer: NodeId::try_from_str(wide.clone())?,
                    ..phone(&format!("{index:02}{}", "p".repeat(110)))?
                })
            })
            .collect::<Result<Vec<_>, _>>()?;
        let EndpointResponse::DirectoryV2 {
            endpoints,
            truncated,
            ..
        } = EndpointResponse::directory_v2(viewer()?, rows.clone())
        else {
            return Err("directory".into());
        };
        assert!(truncated);
        assert!(!endpoints.is_empty() && endpoints.len() < rows.len());
        assert_eq!(endpoints, rows[..endpoints.len()]);
        let size: usize = endpoints
            .iter()
            .map(|row| serde_json::to_vec(row).map(|encoded| encoded.len() + 1))
            .sum::<Result<_, _>>()?;
        assert!(size <= MAX_DIRECTORY_BYTES);
        let EndpointResponse::DirectoryV2 { truncated, .. } =
            EndpointResponse::directory_v2(viewer()?, vec![first])
        else {
            return Err("directory".into());
        };
        assert!(!truncated);
        Ok(())
    }

    fn standing(allow_capture: bool) -> Result<StandingGrant, Box<dyn std::error::Error>> {
        Ok(StandingGrant {
            id: 11,
            viewer: viewer()?,
            domain: DiagnosticDomain::Stream,
            terms: StandingGrant::terms(allow_capture, true),
            since: 1_700_000_000_000,
        })
    }

    fn offer_standing(grant: StandingGrant) -> EndpointRequest {
        EndpointRequest::OfferStanding {
            runtime_epoch: 3,
            grant_revision: 4,
            grant,
        }
    }

    #[test]
    fn standing_requests_round_trip_and_need_v2() -> Result<(), Box<dyn std::error::Error>> {
        for (request, name) in [
            (EndpointRequest::StandingPeers, "standing_peers"),
            (offer_standing(standing(true)?), "offer_standing"),
            (EndpointRequest::StandingGrants, "standing_grants"),
            (
                EndpointRequest::WithdrawStanding { id: 11 },
                "withdraw_standing",
            ),
        ] {
            assert!(request.valid() && request.requires_v2());
            let encoded = serde_json::to_string(&request)?;
            assert!(encoded.starts_with(&format!(r#"{{"request":"{name}""#)));
            assert_eq!(serde_json::from_str::<EndpointRequest>(&encoded)?, request);
        }
        assert!(!EndpointRequest::WithdrawStanding { id: 0 }.valid());
        for (runtime_epoch, grant_revision) in [(0, 4), (3, 0)] {
            assert!(
                !EndpointRequest::OfferStanding {
                    runtime_epoch,
                    grant_revision,
                    grant: standing(false)?,
                }
                .valid()
            );
        }
        Ok(())
    }

    #[test]
    fn a_standing_grant_never_includes_export_or_action() -> Result<(), Box<dyn std::error::Error>>
    {
        let grant = standing(true)?;
        assert!(grant.valid() && grant.terms == GrantTerms::legacy(true));
        assert!(!StandingGrant::terms(false, false).rights.subscribe);
        let changes: [fn(&mut StandingGrant); 6] = [
            |grant| grant.id = 0,
            |grant| grant.since = 0,
            |grant| grant.viewer.membership_revision = 0,
            |grant| grant.terms.rights.action = true,
            |grant| grant.terms.rights.export = true,
            // Consistent terms, which an invitation may still grant.
            |grant| {
                grant.terms.rights.export = true;
                grant.terms.destinations.push(DiagnosticDestination::File);
            },
        ];
        for change in changes {
            let mut wrong = grant.clone();
            change(&mut wrong);
            assert!(!wrong.valid() && !offer_standing(wrong).valid());
        }
        Ok(())
    }

    #[test]
    fn a_standing_offer_gets_a_short_lease_or_its_own_end() -> Result<(), Box<dyn std::error::Error>>
    {
        let request = offer_standing(standing(false)?);
        let answer = |change: fn(&mut EndpointDescriptor)| {
            let mut endpoint = phone("phone")?.to_v1();
            change(&mut endpoint);
            Ok::<_, Box<dyn std::error::Error>>(EndpointResponse::Offered { endpoint })
        };
        assert!(answer(|_| {})?.valid_for(&request));
        assert!(answer(|endpoint| endpoint.remaining_secs = MAX_LEASE_SECS)?.valid_for(&request));
        let changes: [fn(&mut EndpointDescriptor); 4] = [
            |endpoint| endpoint.remaining_secs = MAX_LEASE_SECS + 1,
            |endpoint| endpoint.allow_capture = true,
            |endpoint| endpoint.domain = DiagnosticDomain::Chat,
            |endpoint| endpoint.target.grant_revision = 5,
        ];
        for change in changes {
            assert!(!answer(change)?.valid_for(&request));
        }
        let ended = |id| EndpointResponse::StandingEnded {
            id,
            reason: StandingEnd::Withdrawn,
        };
        let poll = EndpointRequest::Poll {
            target: target("phone")?,
            completed: None,
        };
        assert!(ended(11).valid_for(&request) && !ended(12).valid_for(&request));
        assert!(ended(11).valid_for(&poll) && !ended(0).valid_for(&poll));
        assert!(!ended(11).valid_for(&EndpointRequest::Withdraw {
            target: target("phone")?,
        }));
        let encoded = serde_json::to_string(&ended(11))?;
        assert_eq!(
            encoded,
            r#"{"response":"standing_ended","id":11,"reason":"withdrawn"}"#
        );
        Ok(())
    }

    #[test]
    fn only_other_devices_of_the_same_tenant_are_peers() -> Result<(), Box<dyn std::error::Error>> {
        let phone = DiagnosticViewer {
            device: DeviceId::try_from_str("phone-device")?,
            node: NodeId::try_from_str("phone")?,
            key_fingerprint: [2; 32],
            ..viewer()?
        };
        let valid = |peers: Vec<DiagnosticViewer>| {
            EndpointResponse::StandingPeers {
                phone: phone.clone(),
                peers,
                truncated: false,
            }
            .valid_for(&EndpointRequest::StandingPeers)
        };
        let peer = viewer()?;
        assert!(valid(Vec::new()) && valid(vec![peer.clone()]));
        assert!(!valid(vec![peer.clone(), peer.clone()]));
        for foreign in [
            DiagnosticViewer {
                tenant: TenantId::try_from_str("other")?,
                ..peer.clone()
            },
            DiagnosticViewer {
                device: phone.device.clone(),
                ..peer.clone()
            },
            DiagnosticViewer {
                node: phone.node.clone(),
                ..peer.clone()
            },
            DiagnosticViewer {
                key_fingerprint: phone.key_fingerprint,
                ..peer.clone()
            },
        ] {
            assert!(!valid(vec![foreign]));
        }
        let many = |count: usize| {
            (0..count)
                .map(|index| {
                    Ok::<_, Box<dyn std::error::Error>>(DiagnosticViewer {
                        node: NodeId::try_from_str(format!("node-{index}"))?,
                        ..peer.clone()
                    })
                })
                .collect::<Result<Vec<_>, _>>()
        };
        assert!(valid(many(MAX_STANDING_ROWS)?));
        assert!(!valid(many(MAX_STANDING_ROWS + 1)?));
        Ok(())
    }

    #[test]
    fn a_viewer_sees_and_ends_only_its_own_standing_grants()
    -> Result<(), Box<dyn std::error::Error>> {
        let row = StandingRow {
            id: 11,
            node: NodeId::try_from_str("phone")?,
            device: DeviceId::try_from_str("phone-device")?,
            domain: DiagnosticDomain::Stream,
            terms: StandingGrant::terms(true, true),
            since: 1_700_000_000_000,
            target: None,
        };
        let holder = viewer()?;
        let valid = |grants: Vec<StandingRow>| {
            EndpointResponse::StandingGrants {
                viewer: holder.clone(),
                grants,
                truncated: false,
            }
            .valid_for(&EndpointRequest::StandingGrants)
        };
        assert!(valid(vec![row.clone()]));
        assert!(valid(vec![StandingRow {
            target: Some(target("phone")?),
            ..row.clone()
        }]));
        assert!(!valid(vec![row.clone(), row.clone()]));
        for wrong in [
            StandingRow {
                target: Some(target("other")?),
                ..row.clone()
            },
            StandingRow {
                device: holder.device.clone(),
                ..row.clone()
            },
            StandingRow {
                since: 0,
                ..row.clone()
            },
        ] {
            assert!(!valid(vec![wrong]));
        }
        let withdrawn = EndpointResponse::StandingWithdrawn {
            id: 11,
            confirmed: false,
        };
        assert!(withdrawn.valid_for(&EndpointRequest::WithdrawStanding { id: 11 }));
        assert!(!withdrawn.valid_for(&EndpointRequest::WithdrawStanding { id: 12 }));
        Ok(())
    }

    #[test]
    fn full_standing_answers_fit_one_message() -> Result<(), Box<dyn std::error::Error>> {
        let wide = |index: usize| format!("{index}{}", "w".repeat(127));
        let member = |index: usize| {
            Ok::<_, Box<dyn std::error::Error>>(DiagnosticViewer {
                tenant: TenantId::try_from_str(wide(0))?,
                device: DeviceId::try_from_str(wide(index))?,
                node: NodeId::try_from_str(wide(index))?,
                key_fingerprint: [200 + u8::try_from(index)?; 32],
                membership_revision: u64::MAX,
            })
        };
        let peers = EndpointResponse::StandingPeers {
            phone: member(0)?,
            peers: (1..=MAX_STANDING_ROWS)
                .map(member)
                .collect::<Result<_, _>>()?,
            truncated: true,
        };
        let grants = EndpointResponse::StandingGrants {
            viewer: member(0)?,
            grants: (1..=MAX_STANDING_ROWS)
                .map(|index| {
                    let peer = member(index)?;
                    Ok::<_, Box<dyn std::error::Error>>(StandingRow {
                        id: u64::MAX - u64::try_from(index)?,
                        target: Some(EndpointRef {
                            node: peer.node.clone(),
                            runtime_epoch: u64::MAX,
                            grant_revision: u64::MAX,
                            route_epoch: u64::MAX,
                        }),
                        node: peer.node,
                        device: peer.device,
                        domain: DiagnosticDomain::Stream,
                        terms: StandingGrant::terms(true, true),
                        since: u64::MAX,
                    })
                })
                .collect::<Result<_, _>>()?,
            truncated: true,
        };
        assert!(peers.valid_for(&EndpointRequest::StandingPeers));
        assert!(grants.valid_for(&EndpointRequest::StandingGrants));
        for answer in [peers, grants] {
            assert!(serde_json::to_vec(&answer)?.len() <= MAX_DIRECTORY_BYTES);
        }
        Ok(())
    }

    fn session(name: &str) -> Result<SessionId, Box<dyn std::error::Error>> {
        Ok(SessionId::try_from_str(name)?)
    }

    fn correlation(value: u64) -> Result<CorrelationId, Box<dyn std::error::Error>> {
        Ok(CorrelationId::new(value).ok_or("zero")?)
    }

    fn correlated_start(id: CorrelationId, max_bytes: u32) -> DiagnosticOperation {
        DiagnosticOperation::StartCorrelated {
            id,
            purpose: CapturePurpose::Stalled,
            duration_secs: 30,
            max_events: 100,
            max_bytes,
        }
    }

    fn correlated_page(id: CorrelationId) -> Result<CorrelatedPage, Box<dyn std::error::Error>> {
        let chat = session("private-session")?;
        let turn = TurnId::try_from_str("private-turn")?;
        let event = |sequence, stage| DiagnosticEventV2 {
            source_epoch: 9,
            sequence,
            elapsed_ms: sequence * 100,
            wall_time: None,
            uncertainty_ms: Some(300),
            alias: Some(id.alias(&chat, Some(&turn))),
            stage,
        };
        Ok(CorrelatedPage {
            id,
            source_epoch: 9,
            elapsed_ms: 5_000,
            session: Some(id.alias(&chat, None)),
            last: LastProgress {
                ui: Observed::Known {
                    value: DiagnosticStage::UiStalled,
                    age_ms: 40,
                },
                stream: Observed::Known {
                    value: DiagnosticStage::AnswerProgress,
                    age_ms: 40,
                },
                server: Observed::Unknown,
            },
            cursor: 6,
            gap: false,
            remaining_secs: 20,
            events: vec![
                event(5, DiagnosticStage::ReducerApplied),
                event(6, DiagnosticStage::UiStalled),
            ],
        })
    }

    #[test]
    fn an_alias_is_the_same_at_both_sources_and_only_there()
    -> Result<(), Box<dyn std::error::Error>> {
        let (id, next) = (correlation(7)?, correlation(8)?);
        let (chat, other) = (session("chat")?, session("other")?);
        let (turn, later) = (
            TurnId::try_from_str("turn")?,
            TurnId::try_from_str("later")?,
        );
        let alias = id.alias(&chat, Some(&turn));
        assert_eq!(alias, correlation(7)?.alias(&chat, Some(&turn)));
        for foreign in [
            next.alias(&chat, Some(&turn)),
            id.alias(&other, Some(&turn)),
            id.alias(&chat, Some(&later)),
            id.alias(&chat, None),
            // The length keeps a shifted boundary apart.
            id.alias(&session("cha")?, Some(&TurnId::try_from_str("tturn")?)),
        ] {
            assert_ne!(alias, foreign);
        }
        assert!(CorrelationId::new(0).is_none());
        Ok(())
    }

    #[test]
    fn a_correlated_page_names_neither_chat_nor_turn() -> Result<(), Box<dyn std::error::Error>> {
        let id = correlation(7)?;
        let reply = DiagnosticResult::Correlated {
            page: Box::new(correlated_page(id)?),
        };
        let encoded = serde_json::to_string(&reply)?;
        assert!(!encoded.contains("private"));
        assert!(!encoded.contains("wall_time"));
        assert_eq!(serde_json::from_str::<DiagnosticResult>(&encoded)?, reply);
        assert_eq!(
            serde_json::to_string(&DiagnosticOperation::ReadCorrelated { id, after: 4 })?,
            r#"{"op":"read_correlated","id":7,"after":4}"#
        );
        Ok(())
    }

    #[test]
    fn a_correlated_page_is_one_ordered_answer() -> Result<(), Box<dyn std::error::Error>> {
        let id = correlation(7)?;
        let read = DiagnosticOperation::ReadCorrelated { id, after: 4 };
        let valid = |page: CorrelatedPage| {
            DiagnosticResult::Correlated {
                page: Box::new(page),
            }
            .valid_for(&read)
        };
        assert!(valid(correlated_page(id)?));
        assert!(!valid(correlated_page(correlation(8)?)?));
        let changes: [fn(&mut CorrelatedPage); 11] = [
            |page| page.source_epoch = 0,
            |page| page.events[0].source_epoch = 8,
            |page| page.elapsed_ms = 599,
            |page| page.remaining_secs = 0,
            |page| page.cursor = 7,
            |page| page.events[0].sequence = 4,
            |page| page.events.swap(0, 1),
            |page| page.events = vec![page.events[0]; MAX_PAGE_EVENTS + 1],
            |page| {
                page.last.ui = Observed::Known {
                    value: DiagnosticStage::AnswerProgress,
                    age_ms: 0,
                }
            },
            |page| page.last.stream = page.last.ui,
            |page| page.last.server = page.last.ui,
        ];
        for change in changes {
            let mut page = correlated_page(id)?;
            change(&mut page);
            assert!(!valid(page));
        }
        let mut empty = correlated_page(id)?;
        empty.events.clear();
        empty.cursor = 4;
        assert!(valid(empty.clone()));
        empty.cursor = 3;
        assert!(!valid(empty.clone()));
        empty.gap = true;
        assert!(valid(empty));
        Ok(())
    }

    #[test]
    fn an_ended_correlated_capture_says_why() -> Result<(), Box<dyn std::error::Error>> {
        let id = correlation(7)?;
        let start = correlated_start(id, 4096);
        let read = DiagnosticOperation::ReadCorrelated { id, after: 0 };
        let receipt = |id, state, remaining_secs| DiagnosticResult::Capture {
            id,
            remaining_secs,
            state,
        };
        let active = receipt(7, CaptureState::Active, 30);
        assert!(active.valid_for(&start) && !active.valid_for(&read));
        let ended = receipt(7, CaptureState::Exhausted, 0);
        assert!(ended.valid_for(&start) && ended.valid_for(&read));
        for wrong in [
            receipt(8, CaptureState::Stopped, 0),
            receipt(7, CaptureState::Stopped, 1),
        ] {
            assert!(!wrong.valid_for(&start) && !wrong.valid_for(&read));
        }
        assert!(
            !DiagnosticResult::Correlated {
                page: Box::new(correlated_page(id)?),
            }
            .valid_for(&start)
        );
        // Every other operation on the capture uses the same number.
        assert!(ended.valid_for(&DiagnosticOperation::StopCapture { id: id.get() }));
        Ok(())
    }

    #[test]
    fn only_a_server_or_a_ui_phone_is_compared() -> Result<(), Box<dyn std::error::Error>> {
        let id = correlation(7)?;
        let terms = GrantTerms::legacy(true);
        let start = correlated_start(id, terms.max_bytes);
        let read = DiagnosticOperation::ReadCorrelated { id, after: 0 };
        let mut stream = phone("phone")?;
        stream.rights = terms.rights;
        let ui = EndpointDescriptorV2 {
            domain: DiagnosticDomain::Ui,
            ..stream.clone()
        };
        let server = EndpointDescriptorV2 {
            kind: EndpointKind::Server,
            domain: DiagnosticDomain::Chat,
            device: None,
            issuer: stream.target.node.clone(),
            ..stream.clone()
        };
        for (row, allowed) in [(&stream, false), (&ui, true), (&server, true)] {
            assert!(row.valid());
            for operation in [&start, &read] {
                assert_eq!(row.allows(operation), allowed);
                assert_eq!(row.to_v1().allows_under(&terms, operation), allowed);
                assert!(!row.to_v1().allows(operation));
                let older = EndpointDescriptorV2 {
                    protocol: 1,
                    ..row.clone()
                };
                assert!(older.valid() && !older.allows(operation));
                let mut unrecorded = row.clone();
                unrecorded.rights.capture = false;
                assert!(!unrecorded.allows(operation));
                assert!(
                    !unrecorded
                        .to_v1()
                        .allows_under(&GrantTerms::legacy(false), operation)
                );
            }
        }
        let mut ending = ui;
        ending.remaining_secs = 29;
        assert!(!ending.allows(&start) && !ending.to_v1().allows_under(&terms, &start));
        assert!(ending.allows(&read));

        assert!(correlated_start(id, MAX_EVENT_V2_BYTES).valid());
        assert!(!correlated_start(id, MAX_EVENT_V2_BYTES - 1).valid());
        assert!(!correlated_start(CorrelationId(0), 4096).valid());
        let mut narrow = terms;
        narrow.max_events = 99;
        assert!(!narrow.allows(&start));
        Ok(())
    }

    #[test]
    fn a_viewer_asks_for_the_ui_domain_first() -> Result<(), Box<dyn std::error::Error>> {
        assert_eq!(
            serde_json::to_string(&EndpointRequest::Extend)?,
            r#"{"request":"extend"}"#
        );
        assert!(EndpointRequest::Extend.valid() && EndpointRequest::Extend.requires_v2());
        assert!(EndpointResponse::Extended.valid_for(&EndpointRequest::Extend));
        assert!(!EndpointResponse::Extended.valid_for(&EndpointRequest::DiscoverV2));
        assert!(!EndpointResponse::Invited.valid_for(&EndpointRequest::Extend));
        for operation in [
            correlated_start(correlation(7)?, 4096),
            DiagnosticOperation::ReadCorrelated {
                id: correlation(7)?,
                after: 0,
            },
        ] {
            let request = EndpointRequest::Query {
                target: target("phone")?,
                operation: operation.clone(),
            };
            assert!(request.valid() && request.requires_v2());
            assert!(
                EndpointResponse::Command {
                    target: target("phone")?,
                    viewer: viewer()?,
                    sequence: 1,
                    operation,
                }
                .valid_for(&EndpointRequest::Poll {
                    target: target("phone")?,
                    completed: None,
                })
            );
        }
        // A v1 offer reaches viewers which do not know the domain.
        for (domain, allowed) in [
            (DiagnosticDomain::Stream, true),
            (DiagnosticDomain::Ui, false),
        ] {
            let offer = EndpointRequest::Offer {
                code: 1_000_000_000_000_000,
                viewer: viewer()?,
                runtime_epoch: 3,
                grant_revision: 4,
                domain,
                allow_capture: true,
                duration_secs: 60,
            };
            assert_eq!(offer.valid(), allowed);
        }
        let mut grant = standing(true)?;
        grant.domain = DiagnosticDomain::Ui;
        assert!(offer_standing(grant).valid());
        Ok(())
    }

    #[test]
    fn an_assistant_visit_reads_but_shares_and_exports_nothing()
    -> Result<(), Box<dyn std::error::Error>> {
        use DiagnosticOperation as Op;
        use EndpointRequest as Req;
        let act = |grant_revision| {
            Ok::<_, Box<dyn std::error::Error>>(Req::ActFor {
                requester: DiagnosticRequester {
                    instance: AssistantInstanceId::parse("helper")?,
                    grant_revision,
                },
            })
        };
        let request = act(4)?;
        assert_eq!(
            serde_json::to_string(&request)?,
            r#"{"request":"act_for","requester":{"instance":"helper","grant_revision":4}}"#
        );
        for refused in [
            r#"{"request":"act_for","requester":{"instance":"a b","grant_revision":4}}"#,
            r#"{"request":"act_for","requester":{"instance":"helper","grant_revision":4,"name":"x"}}"#,
        ] {
            assert!(serde_json::from_str::<Req>(refused).is_err());
        }
        assert!(request.valid() && request.requires_v2() && !act(0)?.valid());
        assert_eq!(
            serde_json::to_string(&EndpointResponse::ActingFor)?,
            r#"{"response":"acting_for"}"#
        );
        assert!(EndpointResponse::ActingFor.valid_for(&request));
        assert!(!EndpointResponse::ActingFor.valid_for(&act(0)?));
        assert!(!EndpointResponse::ActingFor.valid_for(&Req::Extend));
        assert!(!EndpointResponse::Extended.valid_for(&request));

        let session = || SessionId::try_from_str("session");
        let id = correlation(7)?;
        for (operation, fits) in [
            (Op::Status, true),
            (Op::Snapshot { after: 0 }, true),
            (
                Op::Subscribe {
                    id: 7,
                    after: 0,
                    duration_secs: 5,
                },
                true,
            ),
            (Op::Next { id: 7, after: 0 }, true),
            (Op::Unsubscribe { id: 7 }, true),
            (
                Op::StartCapture {
                    id: 7,
                    duration_secs: 5,
                },
                true,
            ),
            (Op::StopCapture { id: 7 }, true),
            (Op::CaptureStatus { id: 7 }, true),
            (
                Op::Inspect {
                    session: session()?,
                },
                true,
            ),
            (Op::Capabilities, true),
            (
                Op::StartCaptureV2 {
                    id: 7,
                    purpose: CapturePurpose::Stalled,
                    duration_secs: 5,
                    max_events: 10,
                    max_bytes: 1280,
                },
                true,
            ),
            (
                Op::InspectV2 {
                    session: session()?,
                },
                true,
            ),
            (correlated_start(id, 4096), true),
            (Op::ReadCorrelated { id, after: 0 }, true),
            (
                Op::BundlePreview {
                    captures: Vec::new(),
                    destination: DiagnosticDestination::File,
                    retention_secs: 30,
                },
                false,
            ),
            (
                Op::BundleExport {
                    digest: ContentDigest::of(b"bundle"),
                },
                false,
            ),
        ] {
            let request = Req::Query {
                target: target("phone")?,
                operation,
            };
            assert!(request.valid());
            assert_eq!(request.fits_requester(), fits, "{request:?}");
        }
        for request in [
            Req::Discover,
            Req::DiscoverV2,
            Req::StandingGrants,
            Req::Extend,
            request,
        ] {
            assert!(request.fits_requester());
        }
        let code = 1_000_000_000_000_000;
        for request in [
            Req::Invite { code },
            Req::Review { code },
            Req::Offer {
                code,
                viewer: viewer()?,
                runtime_epoch: 3,
                grant_revision: 4,
                domain: DiagnosticDomain::Stream,
                allow_capture: true,
                duration_secs: 60,
            },
            Req::OfferV2 {
                code,
                viewer: viewer()?,
                runtime_epoch: 3,
                grant_revision: 4,
                domain: DiagnosticDomain::Stream,
                terms: GrantTerms::legacy(true),
                duration_secs: 60,
            },
            Req::Poll {
                target: target("phone")?,
                completed: None,
            },
            Req::Announce {
                target: target("phone")?,
                presence: EndpointPresence::Suspended,
            },
            Req::Withdraw {
                target: target("phone")?,
            },
            Req::StandingPeers,
            offer_standing(standing(true)?),
            Req::WithdrawStanding { id: 7 },
            Req::SharedSession {
                target: target("phone")?,
            },
        ] {
            assert!(request.valid() && !request.fits_requester(), "{request:?}");
        }
        Ok(())
    }

    #[test]
    fn display_stages_are_newer_but_no_provider_milestones()
    -> Result<(), Box<dyn std::error::Error>> {
        let known = |value| Observed::Known { value, age_ms: 0 };
        for stage in [
            DiagnosticStage::ReducerApplied,
            DiagnosticStage::FrameRendered,
            DiagnosticStage::UiStalled,
        ] {
            assert!(stage.is_ui() && stage.requires_v2() && !stage.is_provider());
            let mut inspect = inspection("session")?;
            inspect.stage = known(stage);
            assert!(!inspect.valid());
            let mut inspect = inspection("session")?;
            inspect.provider_stage = known(stage);
            assert!(!inspect.valid());
        }
        assert!(DiagnosticStage::ProviderFirstByte.requires_v2());
        assert!(!DiagnosticStage::ProviderFirstByte.is_ui());
        assert!(!DiagnosticStage::AnswerProgress.requires_v2());
        Ok(())
    }

    #[test]
    fn a_full_correlated_page_fits_one_message() -> Result<(), Box<dyn std::error::Error>> {
        let id = CorrelationId(u64::MAX);
        let stage = DiagnosticStage::ProviderStreamFinished;
        let events: Vec<_> = (0..MAX_PAGE_EVENTS as u64)
            .rev()
            .map(|back| DiagnosticEventV2 {
                source_epoch: u64::MAX,
                sequence: u64::MAX - back,
                elapsed_ms: u64::MAX,
                wall_time: Some(u64::MAX),
                uncertainty_ms: Some(u64::MAX),
                alias: Some(CaptureAlias(u64::MAX)),
                stage,
            })
            .collect();
        for event in &events {
            assert!(serde_json::to_vec(event)?.len() <= MAX_EVENT_V2_BYTES as usize);
        }
        let lane = |value| Observed::Partial {
            value,
            age_ms: u64::MAX,
        };
        let exact = EndpointRef {
            node: NodeId::try_from_str("n".repeat(128))?,
            runtime_epoch: u64::MAX,
            grant_revision: u64::MAX,
            route_epoch: u64::MAX,
        };
        let reply = EndpointResponse::Result {
            target: exact.clone(),
            result: DiagnosticResult::Correlated {
                page: Box::new(CorrelatedPage {
                    id,
                    source_epoch: u64::MAX,
                    elapsed_ms: u64::MAX,
                    session: Some(CaptureAlias(u64::MAX)),
                    last: LastProgress {
                        ui: lane(DiagnosticStage::ReducerApplied),
                        stream: lane(stage),
                        server: lane(stage),
                    },
                    cursor: u64::MAX,
                    gap: false,
                    remaining_secs: MAX_LEASE_SECS,
                    events,
                }),
            },
        };
        assert!(reply.valid_for(&EndpointRequest::Query {
            target: exact,
            operation: DiagnosticOperation::ReadCorrelated { id, after: 0 },
        }));
        assert!(serde_json::to_vec(&reply)?.len() < 7_680);
        Ok(())
    }

    #[test]
    fn a_longer_event_never_exceeds_the_budget() -> Result<(), Box<dyn std::error::Error>> {
        let event = correlated_page(correlation(7)?)?.events[0];
        let size = u32::try_from(serde_json::to_vec(&event)?.len())?;
        let mut budget = CaptureBudget::new(MAX_CAPTURE_EVENTS, 600);
        let mut recorded = 0;
        while !budget.spent_v2() {
            budget.charge(&event);
            recorded += size;
        }
        assert!(recorded > 0 && recorded <= 600);
        assert!(CaptureBudget::new(1, MAX_EVENT_V2_BYTES - 1).spent_v2());
        assert!(!CaptureBudget::new(1, MAX_EVENT_V2_BYTES - 1).spent());
        Ok(())
    }

    fn exporting(allow_capture: bool) -> GrantTerms {
        let mut terms = GrantTerms::legacy(allow_capture);
        terms.rights.export = true;
        terms.destinations.push(DiagnosticDestination::File);
        terms
    }

    fn preview(captures: Vec<u64>, retention_secs: u16) -> DiagnosticOperation {
        DiagnosticOperation::BundlePreview {
            captures,
            destination: DiagnosticDestination::File,
            retention_secs,
        }
    }

    fn manifest(captures: Vec<BundleCapture>) -> BundleManifest {
        BundleManifest {
            format: BUNDLE_FORMAT,
            kind: EndpointKind::Server,
            domain: DiagnosticDomain::Chat,
            runtime_epoch: 3,
            grant_revision: 4,
            created_at: Some(1_700_000_000_000),
            elapsed_ms: 9_000,
            destination: DiagnosticDestination::File,
            retention_secs: 30,
            captures,
            dropped: 0,
            omitted: 0,
            gap: false,
        }
    }

    fn covering(after: u64, until: u64) -> BundleCapture {
        BundleCapture {
            purpose: Some(CapturePurpose::Slow),
            state: CaptureState::Stopped,
            after,
            until,
            complete: false,
        }
    }

    fn recorded(sequences: std::ops::RangeInclusive<u64>) -> Vec<DiagnosticEvent> {
        sequences
            .map(|sequence| DiagnosticEvent {
                sequence,
                elapsed_ms: sequence,
                stage: DiagnosticStage::WaitingForApproval,
            })
            .collect()
    }

    #[test]
    fn a_bundle_needs_v2_and_its_own_right() -> Result<(), Box<dyn std::error::Error>> {
        let digest = ContentDigest::of(b"bundle");
        let export = DiagnosticOperation::BundleExport { digest };
        assert_eq!(
            serde_json::to_string(&preview(vec![7], 30))?,
            r#"{"op":"bundle_preview","captures":[7],"destination":"file","retention_secs":30}"#
        );
        assert_eq!(
            serde_json::to_string(&export)?,
            format!(r#"{{"op":"bundle_export","digest":"{digest}"}}"#)
        );
        let terms = exporting(false);
        assert!(terms.valid() && !valid_standing_terms(&terms));
        let mut row = phone("phone")?;
        for operation in [preview(Vec::new(), 30), export] {
            let encoded = serde_json::to_string(&operation)?;
            assert_eq!(
                serde_json::from_str::<DiagnosticOperation>(&encoded)?,
                operation
            );
            let request = EndpointRequest::Query {
                target: row.target.clone(),
                operation: operation.clone(),
            };
            assert!(request.valid() && request.requires_v2());
            row.rights = terms.rights;
            assert!(row.valid() && row.allows(&operation));
            assert!(row.to_v1().allows_under(&terms, &operation));
            // Neither a v1 row, older terms nor an older endpoint export.
            assert!(!row.to_v1().allows(&operation));
            assert!(
                !row.to_v1()
                    .allows_under(&GrantTerms::legacy(false), &operation)
            );
            row.protocol = 1;
            assert!(!row.allows(&operation));
            row.protocol = 2;
            row.rights.export = false;
            assert!(row.valid() && !row.allows(&operation));
        }
        row.rights = terms.rights;
        for (retention, allowed) in [(60, true), (61, false)] {
            let operation = preview(Vec::new(), retention);
            assert!(operation.valid());
            assert_eq!(row.allows(&operation), allowed);
            assert_eq!(row.to_v1().allows_under(&terms, &operation), allowed);
        }
        for wrong in [
            preview(vec![7, 7], 30),
            preview(vec![0], 30),
            preview(vec![1, 2, 3, 4, 5], 30),
            preview(Vec::new(), 0),
            preview(Vec::new(), MAX_LEASE_SECS + 1),
            DiagnosticOperation::BundlePreview {
                captures: Vec::new(),
                destination: DiagnosticDestination::Viewer,
                retention_secs: 30,
            },
        ] {
            assert!(!wrong.valid() && !terms.allows(&wrong));
        }
        assert!(preview(vec![1, 2, 3, 4], 30).valid());
        Ok(())
    }

    #[test]
    fn an_answer_is_exactly_the_reviewed_bundle() -> Result<(), Box<dyn std::error::Error>> {
        let bundle = DiagnosticBundle::fit(manifest(vec![covering(1, 3)]), None, recorded(1..=3))
            .ok_or("bundle")?;
        assert!(bundle.manifest.captures[0].complete && !bundle.manifest.gap);
        let digest = bundle.digest().ok_or("digest")?;
        let answer = |digest, bundle: &DiagnosticBundle| DiagnosticResult::Bundle {
            digest,
            bundle: Box::new(bundle.clone()),
        };
        let reply = answer(digest, &bundle);
        let encoded = serde_json::to_string(&reply)?;
        assert_eq!(serde_json::from_str::<DiagnosticResult>(&encoded)?, reply);
        assert!(reply.valid_for(&preview(vec![7], 30)));
        assert!(reply.valid_for(&preview(Vec::new(), 30)));
        assert!(reply.valid_for(&DiagnosticOperation::BundleExport { digest }));
        for other in [
            preview(vec![7], 31),
            preview(vec![7, 8], 30),
            DiagnosticOperation::BundleExport {
                digest: ContentDigest::of(b"other"),
            },
            DiagnosticOperation::Status,
        ] {
            assert!(!reply.valid_for(&other));
        }
        let operation = preview(Vec::new(), 30);
        assert!(!answer(ContentDigest::of(b"other"), &bundle).valid_for(&operation));
        let changes: [fn(&mut DiagnosticBundle); 8] = [
            |bundle| bundle.manifest.format = 2,
            |bundle| bundle.manifest.destination = DiagnosticDestination::Viewer,
            |bundle| bundle.manifest.created_at = Some(0),
            |bundle| bundle.manifest.dropped = 1,
            |bundle| bundle.manifest.omitted = 1,
            |bundle| bundle.manifest.captures[0].until = 0,
            |bundle| bundle.manifest.captures[0].complete = false,
            |bundle| bundle.events.swap(0, 1),
        ];
        for change in changes {
            let mut wrong = bundle.clone();
            change(&mut wrong);
            assert!(!wrong.valid());
            // Also with the digest of the changed content.
            let own = wrong.digest().ok_or("digest")?;
            assert!(!answer(own, &wrong).valid_for(&operation));
        }
        let mut later = bundle;
        later.manifest.elapsed_ms += 1;
        assert!(later.valid() && !answer(digest, &later).valid_for(&operation));
        Ok(())
    }

    #[test]
    fn a_bundle_keeps_the_newest_events_and_counts_the_others()
    -> Result<(), Box<dyn std::error::Error>> {
        let all = recorded(1..=128);
        let bundle = DiagnosticBundle::fit(
            manifest(vec![covering(0, 5), covering(120, 128)]),
            None,
            all.clone(),
        )
        .ok_or("bundle")?;
        let kept = bundle.events.len();
        assert!(kept > 0 && kept < all.len());
        assert_eq!(bundle.events, all[all.len() - kept..]);
        assert_eq!(bundle.manifest.omitted, u64::try_from(all.len() - kept)?);
        assert!(bundle.manifest.gap && bundle.valid());
        assert!(!bundle.manifest.captures[0].complete);
        assert!(bundle.manifest.captures[1].complete);
        let size = serde_json::to_vec(&bundle)?.len();
        assert!(size <= MAX_BUNDLE_BYTES && size + 2 * MAX_EVENT_BYTES as usize > MAX_BUNDLE_BYTES);

        let mut lost = manifest(Vec::new());
        lost.dropped = 1;
        let lost = DiagnosticBundle::fit(lost, None, Vec::new()).ok_or("empty")?;
        assert!(lost.manifest.gap && lost.manifest.omitted == 0);
        let many = manifest(vec![covering(u64::MAX, u64::MAX); 60]);
        assert!(DiagnosticBundle::fit(many, None, Vec::new()).is_none());
        Ok(())
    }

    #[test]
    fn a_file_names_neither_session_nor_approval_and_keeps_unknown()
    -> Result<(), Box<dyn std::error::Error>> {
        let mut source = inspection("private-session")?;
        source.approval = Observed::Stale {
            value: Some(PendingApproval {
                id: ApprovalId::try_from_str("private-approval")?,
                kind: ApprovalClass::Command,
            }),
            age_ms: 70,
        };
        let mut unknown = manifest(Vec::new());
        unknown.created_at = None;
        let bundle = DiagnosticBundle::fit(unknown, Some((&source).into()), recorded(1..=2))
            .ok_or("bundle")?;
        let text = bundle.document().ok_or("document")?;
        assert!(!text.contains("private"));
        assert!(text.ends_with("}\n"));
        let file: serde_json::Value = serde_json::from_str(&text)?;
        assert_eq!(
            file["digest"],
            serde_json::json!(bundle.digest().ok_or("digest")?)
        );
        let content = &file["bundle"];
        assert_eq!(
            content["manifest"].get("created_at"),
            Some(&serde_json::Value::Null)
        );
        assert_eq!(
            content["inspection"]["approval"],
            serde_json::json!({"certainty":"stale", "value":"command", "age_ms":70})
        );
        assert_eq!(
            content["inspection"]["workers"],
            serde_json::json!({"certainty":"unknown"})
        );
        assert_eq!(
            content["inspection"]["provider_stage"]["age_ms"],
            serde_json::json!(1200)
        );
        let read: DiagnosticBundle = serde_json::from_value(content.clone())?;
        assert_eq!(read, bundle);
        // Nothing observed is stated as such.
        let empty = DiagnosticBundle::fit(manifest(Vec::new()), None, Vec::new());
        let text = empty.and_then(|bundle| bundle.document()).ok_or("empty")?;
        assert!(text.contains(r#""inspection": null"#));
        Ok(())
    }

    #[test]
    fn a_full_bundle_fits_one_message_in_both_directions() -> Result<(), Box<dyn std::error::Error>>
    {
        let limit = crate::channel::MAX_ASSISTANT_PRESENTATION_MESSAGE_BYTES;
        let events: Vec<_> = (0..128)
            .rev()
            .map(|back| DiagnosticEvent {
                sequence: u64::MAX - back,
                elapsed_ms: u64::MAX,
                stage: DiagnosticStage::ProviderStreamFinished,
            })
            .collect();
        let mut wide = manifest(vec![covering(u64::MAX - 128, u64::MAX); MAX_BUNDLE_CAPTURES]);
        wide.runtime_epoch = u64::MAX;
        wide.grant_revision = u64::MAX;
        wide.created_at = Some(u64::MAX);
        wide.elapsed_ms = u64::MAX;
        wide.dropped = u64::MAX;
        wide.retention_secs = MAX_LEASE_SECS;
        let bundle = DiagnosticBundle::fit(wide, Some((&inspection("session")?).into()), events)
            .ok_or("bundle")?;
        let digest = bundle.digest().ok_or("digest")?;
        let result = DiagnosticResult::Bundle {
            digest,
            bundle: Box::new(bundle),
        };
        let exact = EndpointRef {
            node: NodeId::try_from_str("n".repeat(128))?,
            runtime_epoch: u64::MAX,
            grant_revision: u64::MAX,
            route_epoch: u64::MAX,
        };
        let poll = EndpointRequest::Poll {
            target: exact.clone(),
            completed: Some(EndpointDelivery {
                sequence: u64::MAX,
                result: result.clone(),
            }),
        };
        let answer = EndpointResponse::Result {
            target: exact.clone(),
            result,
        };
        assert!(poll.valid());
        assert!(answer.valid_for(&EndpointRequest::Query {
            target: exact,
            operation: DiagnosticOperation::BundleExport { digest },
        }));
        // Leaves room for the outer envelope of the channel.
        for size in [
            serde_json::to_vec(&poll)?.len(),
            serde_json::to_vec(&answer)?.len(),
        ] {
            assert!(size + 512 < limit);
        }
        Ok(())
    }
}
