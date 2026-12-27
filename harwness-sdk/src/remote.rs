//! Entfernte Sitzungen: dieselbe Konversation in einem anderen Prozess.
//!
//! # Beschreibung
//! Ein `harw gateway --session-socket` hostet Sitzungen und spricht
//! `harw.session.v1` (WebSocket über einen Unix-Socket). [`RemoteHarwness`]
//! verbindet sich damit oder mit einem gepinnten Knoten. [`RemoteSession`]
//! ist eine angehängte Sitzung. Die
//! Fläche gleicht der lokalen [`crate::Session`]: [`RemoteSession::send`]
//! fährt einen Turn zu Ende und liefert einen [`TurnReport`], die Ereignisse
//! sind dieselben [`SdkEvent`], Freigaben beantwortet derselbe
//! [`ApprovalHandler`]. Kein interner Protokolltyp erscheint in einer Signatur.
//!
//! # Was `send` kapselt
//! - **Absenden:** ein Prompt trägt einen Idempotenzschlüssel, der einen
//!   Neustart des Clients übersteht (Epoche aus Startzeit und Zähler); steht
//!   der Verlauf inzwischen weiter (`Stale`), wird mit dem neuen Stand erneut
//!   abgesendet.
//! - **Freigabe:** hält der Turn an, fragt `send` den [`ApprovalHandler`] und
//!   meldet die Entscheidung. Der Host entscheidet, wer freigeben darf; nur
//!   wenn er das Recht `approve` erteilt hat ([`RemoteSession::may_approve`]),
//!   wird der Handler gefragt. Sonst wartet der Turn auf ein anderes Gerät.
//!   Gewinnt dort jemand anderes, ist das kein Fehler.
//! - **Strom:** verliert der Strom seine Position (`Lagged`, `Resync`), hängt
//!   sich die Sitzung ab dem Stand des Hosts neu an; Wiedergabe-Frames älterer
//!   Positionen zählen nicht als Ereignisse dieses Turns.
//! - **Anhänge:** [`RemoteSession::send_with_attachments`] lädt Dateien und
//!   Bilder zuerst hoch und sendet den Prompt danach genau einmal. Wechselt die
//!   Verbindung dazwischen, geht es dort weiter, wo der Host steht.
//!
//! # Grenzen
//! - Anhänge brauchen [`RemoteBuilder::with_attachments`] und die Zusage des
//!   Hosts; sonst wird nichts gesendet, auch kein Prompt ohne sie.
//!   [`RemoteSession::attachments`] kennt nur Nachrichten, die diese Sitzung
//!   seit dem Anhängen gesehen hat, samt der mitgelieferten letzten Einträge.
//! - `send` setzt voraus, dass kein anderer Client gleichzeitig Turns derselben
//!   Sitzung fährt. Steht der eigene Prompt hinter laufenden Turns, wartet
//!   `send` auf deren Ende mit.
//! - Eine Knotenverbindung wird vor ihrer Grenze erneuert. Sitzungen ziehen
//!   beim nächsten Aufruf oder während eines laufenden `send` um, ab dem
//!   letzten Stand und nur bei derselben Host-Epoche; erneut gesendet wird
//!   nichts. Scheitert die Erneuerung, bleibt die alte Verbindung. Ein
//!   ungeplanter Verlust beendet `send` weiterhin mit einem Fehler.
//!
//! # Nebenläufigkeit
//! [`RemoteHarwness`] ist billig klonbar. `send` nimmt `&mut self`: eine
//! [`RemoteSession`] fährt nie zwei Turns zugleich.

use std::collections::{HashSet, VecDeque};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use harw_protocol::session_wire::{
    ApprovalRespondParams, AttachParams, CreateInParams, CreateParams, Cursor, DEFAULT_TAIL_ITEMS,
    ForkFrom, FrameEnvelope, InterruptParams, SessionFrame, SessionSummary, StreamProfile,
    SubmitImage, SubmitParams,
};
use harw_protocol::{FrameSource, PortError, SessionPort};
use harw_session_client::{
    AnsweredSet, IdempotencyKeys, MAX_SUBMIT_ATTEMPTS, RespondStep, StreamTracker, SubmitStep,
    TurnEnd, TurnTally, describe, hosted_state_word, interpret_respond, interpret_submit, review,
};
use harw_session_remote::{ConnectOptions, RemotePort, RoutePolicy, connect_unix};
use harw_types::ApprovalId;

use crate::approval::{ApprovalHandler, ApprovalRequest, Decision, default_handler};
use crate::error::{Result, SdkError};
use crate::event::{EventSource, SdkEvent, Usage, map_stream_event};
use crate::ids::SessionId;
use crate::remote_error::call_error;
use crate::session::{TurnReport, TurnStatus};
use crate::{ConnectionProfile, NodeContext, RemoteCallErrorKind, RemoteSessionRef, RemoteSource};

mod attachments;
mod control;
mod plan_status;
mod project_memory;
mod renewal;
mod views;
pub use attachments::{OutgoingAttachment, RemoteAttachment};
pub use plan_status::{ObservedGoalV1, ObservedKanbanV1, ObservedPlanV1, PlanStatusSnapshotV1};
pub use project_memory::{
    IsolatedMemoryV1, NewProjectV1, PendingProjectCreationV1, PendingProjectMemoryChangeV1,
    ProjectCreateRefusalV1, ProjectCreationV1, ProjectFolderDecisionV1, ProjectMemoryChangeV1,
    ProjectMemorySettingsV1, ProjectMemorySourceV1, ProjectMemoryUpdateV1, ProjectMemoryV1,
    ProjectNameV1, ProjectSourcePinV1,
};
pub use views::{
    AgentGraphV1, AgentJobV1, AgentNodeV1, ObservationCursorV1, ObservationPageV1,
    ProjectMemoryStateV1, SessionRowV1, WorkspaceV1,
};

/// Eine Sitzung des Hosts, wie `sessions` sie auflistet.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct RemoteSessionInfo {
    /// Kennung der Sitzung.
    pub id: SessionId,
    /// Titel, falls gesetzt.
    pub title: Option<String>,
    /// Zustand in Kurzform: `idle`, `running`, `waiting_for_approval`,
    /// `waiting_for_child`, `queued`, `interrupted`, `failed`, `closed`
    /// (oder `unknown` für künftige Zustände).
    pub state: String,
    /// Wie viele Clients gerade angehängt sind.
    pub attached: u32,
    reference: RemoteSessionRef,
}

impl RemoteSessionInfo {
    /// A reference to the session observed in this list entry.
    #[must_use]
    pub fn session_ref(&self) -> RemoteSessionRef {
        self.reference.clone()
    }
}

/// Übersetzt einen Portfehler an der Grenze in den SDK-Fehler.
fn session_error(error: PortError) -> SdkError {
    SdkError::Session {
        detail: error.to_string(),
    }
}

/// Baut eine [`RemoteHarwness`]; siehe [`RemoteHarwness::builder`].
pub struct RemoteBuilder {
    plan_status: bool,
    session_views: bool,
    session_management: bool,
    project_memory: bool,
    attachments: bool,
    target: Option<RemoteTarget>,
    transport: Option<crate::TransportProfile>,
    label: String,
    approvals: Arc<dyn ApprovalHandler>,
    compact: bool,
    turn_timeout: Option<Duration>,
}

#[derive(Clone)]
enum RemoteTarget {
    Unix(PathBuf),
    Node {
        context: NodeContext,
        profile: ConnectionProfile,
        route: RoutePolicy,
    },
    #[cfg(feature = "onion")]
    Managed(crate::ManagedRolloverTarget),
}

impl RemoteTarget {
    fn is_onion(&self) -> bool {
        match self {
            Self::Node { route, .. } => *route == RoutePolicy::OnionOnly,
            #[cfg(feature = "onion")]
            Self::Managed(_) => true,
            Self::Unix(_) => false,
        }
    }
}

/// Wählt die Route einmal; auch die Erneuerung nimmt diesen Weg.
async fn dial(target: RemoteTarget, options: ConnectOptions) -> Result<(RemotePort, RemoteSource)> {
    Ok(match target {
        RemoteTarget::Unix(socket) => (
            RemotePort::new(connect_unix(socket, options).await.map_err(|error| {
                SdkError::Session {
                    detail: error.to_string(),
                }
            })?),
            RemoteSource::local(),
        ),
        RemoteTarget::Node {
            context,
            profile,
            route,
        } => {
            let (connection, origin) = context.connect(&profile, route, options).await?;
            (RemotePort::new(connection), origin)
        }
        #[cfg(feature = "onion")]
        RemoteTarget::Managed(target) => target.connect(options).await?,
    })
}

impl std::fmt::Debug for RemoteBuilder {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let route = self.target.as_ref().map(|target| match target {
            RemoteTarget::Unix(_) => "unix",
            #[cfg(feature = "onion")]
            RemoteTarget::Managed(_) => "managed onion",
            RemoteTarget::Node { route, .. } => match route {
                RoutePolicy::DirectOptIn => "direct",
                RoutePolicy::OnionOnly => "onion",
                _ => "unknown",
            },
        });
        f.debug_struct("RemoteBuilder")
            .field("route", &route)
            .field("label", &self.label)
            .finish_non_exhaustive()
    }
}

#[cfg(test)]
mod transport_profile_tests {
    use super::*;
    use crate::TransportProfile;

    #[tokio::test]
    async fn a_bundled_client_profile_refuses_unix_before_dial() {
        let result = RemoteHarwness::builder()
            .socket("/unused-harw-socket")
            .require_transport(TransportProfile::Client)
            .connect()
            .await;
        assert!(matches!(result, Err(SdkError::Config { detail })
            if detail.contains("requires an explicitly configured Onion client route")));
    }
}

impl RemoteBuilder {
    /// Offer the separate, read-only plan status feature. This does not opt
    /// in to workspace browsing, assistant commands or any job control.
    #[must_use]
    pub fn with_plan_status(mut self) -> Self {
        self.plan_status = true;
        self
    }

    /// Opt in to workspace/session pages and agent observations on this
    /// connection. This only negotiates existing features. The host must
    /// grant observation and authorize each subsequent read independently.
    #[must_use]
    pub fn with_session_views(mut self) -> Self {
        self.session_views = true;
        self
    }

    /// Opt in to renaming and moving sessions on this connection. This only
    /// offers existing features; the host decides on every call. It does not
    /// enable the views of [`Self::with_session_views`].
    #[must_use]
    pub fn with_session_management(mut self) -> Self {
        self.session_management = true;
        self
    }

    /// Opt in to sending files and images and to reading them back on this
    /// connection. This only offers existing features; the host decides on
    /// every call.
    #[must_use]
    pub fn with_attachments(mut self) -> Self {
        self.attachments = true;
        self
    }

    /// Requires the selected route to satisfy a verified bundle's transport
    /// requirement. The builder still needs an independently configured
    /// target and trusted peer pins.
    #[must_use]
    pub fn require_transport(mut self, profile: crate::TransportProfile) -> Self {
        self.transport = Some(profile);
        self
    }

    /// Wählt den Unix-Socket des Hosts, z. B.
    /// `$XDG_RUNTIME_DIR/harw/session.sock`, als einzige Verbindungsroute.
    #[must_use]
    pub fn socket(mut self, path: impl Into<PathBuf>) -> Self {
        self.target = Some(RemoteTarget::Unix(path.into()));
        self
    }

    /// Selects the profile's direct IP route. The context must trust its pin.
    /// This explicitly enables a direct connection and replaces a prior route.
    #[must_use]
    pub fn direct(mut self, context: &NodeContext, profile: &ConnectionProfile) -> Self {
        self.target = Some(RemoteTarget::Node {
            context: context.clone(),
            profile: profile.clone(),
            route: RoutePolicy::DirectOptIn,
        });
        self
    }

    /// Selects the profile's Onion route exclusively, replacing a prior route.
    /// The context must trust its pin and have Onion storage configured.
    #[cfg(feature = "onion")]
    #[must_use]
    pub fn onion(mut self, context: &NodeContext, profile: &ConnectionProfile) -> Self {
        self.target = Some(RemoteTarget::Node {
            context: context.clone(),
            profile: profile.clone(),
            route: RoutePolicy::OnionOnly,
        });
        self
    }

    /// Use the exact independently enrolled managed Onion route. The
    /// durable pin is checked when connecting and an enrolled handover can
    /// be applied before acquiring the Session connection.
    #[cfg(feature = "onion")]
    #[must_use]
    pub fn managed_onion(mut self, target: &crate::ManagedRolloverTarget) -> Self {
        self.target = Some(RemoteTarget::Managed(target.clone()));
        self
    }

    /// Anzeigename dieses Clients (Anwesenheit und Protokoll des Hosts).
    #[must_use]
    pub fn label(mut self, label: impl Into<String>) -> Self {
        self.label = label.into();
        self
    }

    /// Beantwortet Freigaben; Vorgabe [`crate::AutoDeny`].
    #[must_use]
    pub fn approval_handler(mut self, handler: impl ApprovalHandler) -> Self {
        self.approvals = Arc::new(handler);
        self
    }

    /// Fordert das schmale Profil an (kein Reasoning und keine Kind-Deltas,
    /// zusammengefasster Text); gedacht für Telefone und schmale Leitungen.
    #[must_use]
    pub fn compact(mut self, compact: bool) -> Self {
        self.compact = compact;
        self
    }

    /// Obergrenze für einen ganzen [`RemoteSession::send`]; Vorgabe keine.
    /// Schützt davor, dass ein Turn ewig auf ein anderes Gerät wartet.
    #[must_use]
    pub fn turn_timeout(mut self, timeout: Duration) -> Self {
        self.turn_timeout = Some(timeout);
        self
    }

    /// Verbindet sich, hebt die Verbindung auf `harw.session.v1` und führt
    /// `session.hello` aus.
    ///
    /// # Fehler
    /// [`SdkError::InvalidInput`] ohne gewählte Route, [`SdkError::Session`]
    /// bei einem Unix-Verbindungsfehler und [`SdkError::RemoteConnect`] mit
    /// der Fehlerklasse bei einer authentifizierten Knotenverbindung.
    pub async fn connect(self) -> Result<RemoteHarwness> {
        let mut options = ConnectOptions::new(self.label.clone()).with_background_results();
        if self.plan_status {
            options
                .features
                .push(harw_protocol::session_wire::features::PLAN_STATUS_V1.to_owned());
        }
        if self.session_views {
            use harw_protocol::session_wire::features;
            options.features.extend([
                features::PROJECTS.to_owned(),
                features::OVERVIEW.to_owned(),
                features::AGENT_GRAPH_V1.to_owned(),
            ]);
        }
        if self.session_management {
            use harw_protocol::session_wire::features;
            // The host grants the assignment feature only together with projects.
            if !options
                .features
                .iter()
                .any(|name| name == features::PROJECTS)
            {
                options.features.push(features::PROJECTS.to_owned());
            }
            options
                .features
                .push(features::EXISTING_PROJECT_ASSIGNMENT_V1.to_owned());
        }
        if self.project_memory {
            options
                .features
                .push(harw_protocol::session_wire::features::PROJECT_MEMORY_V1.to_owned());
            options
                .features
                .push(harw_protocol::channel::PROJECT_MEMORY_VISITS_V1.to_owned());
        }
        if self.attachments {
            for feature in harw_session_client::attachment_features() {
                if !options.features.iter().any(|name| name == feature) {
                    options.features.push(feature.to_owned());
                }
            }
        }
        let target = self
            .target
            .ok_or_else(|| SdkError::invalid("socket", "a connection route must be set"))?;
        if let Some(profile) = self.transport {
            if profile != crate::TransportProfile::Client {
                return Err(SdkError::Config {
                    detail: format!(
                        "embedded transport profile {} is unsupported by the remote SDK client",
                        profile.as_str()
                    ),
                });
            }
            if !target.is_onion() {
                return Err(SdkError::Config {
                    detail: "the embedded client profile requires an explicitly configured Onion client route"
                        .to_owned(),
                });
            }
        }
        let (port, origin) = dial(target.clone(), options.clone()).await?;
        let views =
            views::ViewGrants::negotiated(self.session_views, port.connection().hello_ack());
        let manage = control::ManageGrants::negotiated(
            self.session_management,
            port.connection().hello_ack(),
        );
        let project_memory = project_memory::ProjectMemoryGrant::negotiated(
            self.project_memory,
            port.connection().hello_ack(),
        );
        let attachment_rights = attachments::AttachmentRights::negotiated(
            self.attachments,
            port.connection().hello_ack(),
        );
        let link = renewal::spawn(port, origin.clone(), move || {
            dial(target.clone(), options.clone())
        });
        Ok(RemoteHarwness {
            views,
            manage,
            project_memory,
            attachment_rights,
            link,
            origin,
            approvals: self.approvals,
            label: self.label,
            compact: self.compact,
            turn_timeout: self.turn_timeout,
        })
    }
}

/// Eine Verbindung zu einem Host, der Sitzungen bereitstellt.
#[derive(Clone)]
pub struct RemoteHarwness {
    views: views::ViewGrants,
    manage: control::ManageGrants,
    project_memory: project_memory::ProjectMemoryGrant,
    attachment_rights: attachments::AttachmentRights,
    link: renewal::Link,
    origin: RemoteSource,
    approvals: Arc<dyn ApprovalHandler>,
    label: String,
    compact: bool,
    turn_timeout: Option<Duration>,
}

impl std::fmt::Debug for RemoteHarwness {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RemoteHarwness")
            .field("label", &self.label)
            .finish_non_exhaustive()
    }
}

impl RemoteHarwness {
    /// Beginnt eine Verbindung.
    #[must_use]
    pub fn builder() -> RemoteBuilder {
        RemoteBuilder {
            plan_status: false,
            session_views: false,
            session_management: false,
            project_memory: false,
            attachments: false,
            target: None,
            transport: None,
            label: "harwness-sdk".to_owned(),
            approvals: default_handler(),
            compact: false,
            turn_timeout: None,
        }
    }

    /// The source scope used by this connected client and its clones.
    #[must_use]
    pub fn source(&self) -> &RemoteSource {
        &self.origin
    }

    /// Der aktuelle Port für Aufrufe ohne eigenen Sitzungsstrom.
    fn port(&self) -> Arc<dyn SessionPort> {
        renewal::current(&self.link)
    }

    /// Pin the current transport for one approved job and chat session.
    /// The native caller must check its installation grant for every operation.
    #[must_use]
    pub fn paired_app_port(&self, job: harw_types::WorkId, session: harw_types::SessionId) -> PairedAppPort {
        PairedAppPort { port: self.port(), link: self.link.clone(), job, session }
    }

    /// Die Sitzungen, die der Host kennt und die dieser Client sehen darf.
    ///
    /// # Fehler
    /// [`SdkError::Session`] oder [`SdkError::RemoteCall`] bei einem
    /// Verbindungs- oder Zugriffsfehler.
    pub async fn sessions(&self) -> Result<Vec<RemoteSessionInfo>> {
        let list = self
            .port()
            .list()
            .await
            .map_err(|error| call_error(&self.origin, error, session_error))?;
        Ok(list
            .into_iter()
            .map(|summary| {
                let reference = self.session_ref(&summary.session_id);
                RemoteSessionInfo {
                    id: reference.id().clone(),
                    title: summary.title,
                    state: hosted_state_word(&summary.state).to_owned(),
                    attached: summary.attached,
                    reference,
                }
            })
            .collect())
    }

    /// Legt eine neue Sitzung an und hängt sich an.
    ///
    /// # Fehler
    /// [`SdkError::Session`] oder [`SdkError::RemoteCall`] bei einem
    /// fehlgeschlagenen Create-Aufruf. [`SdkError::RemoteAttachAfterCreate`]
    /// enthält die Referenz, wenn der Host das Anlegen bestätigt hat und
    /// das anschließende Anhängen fehlgeschlagen ist.
    pub async fn create_session(&self, title: Option<&str>) -> Result<RemoteSession> {
        self.create(title, None).await
    }

    /// Creates a session in a project of the host and attaches to it.
    ///
    /// `workspace_key` is the opaque key the host lists in [`WorkspaceV1`] and
    /// [`SessionRowV1::workspace_key`], never a path or a label. The host
    /// decides on every call whether this client may create there.
    ///
    /// Sends one create request and never retries it. Dropping the future
    /// after the request was sent leaves the outcome unknown.
    ///
    /// # Errors
    /// [`SdkError::InvalidInput`] for an empty key or one over 128 bytes,
    /// before any request.
    ///
    /// [`SdkError::RemoteCall`] with [`RemoteCallErrorKind::Transport`] or
    /// [`RemoteCallErrorKind::Protocol`], on a local socket as well, means the
    /// outcome is unknown: the session may exist. Look at [`Self::sessions`]
    /// and repeat only when the user decides so.
    ///
    /// Every other [`SdkError::RemoteCall`] kind, and [`SdkError::Session`] on
    /// a local socket, means the host refused or nothing was sent.
    ///
    /// [`SdkError::RemoteAttachAfterCreate`] carries the new reference when
    /// the session exists but attaching failed. Use [`Self::attach_ref`] with
    /// it instead of creating again.
    pub async fn create_session_in(
        &self,
        workspace_key: &str,
        title: Option<&str>,
    ) -> Result<RemoteSession> {
        if workspace_key.trim().is_empty() || workspace_key.len() > MAX_WORKSPACE_KEY_BYTES {
            return Err(SdkError::invalid(
                "workspace_key",
                "must be non-empty and at most 128 bytes",
            ));
        }
        let created = self
            .port()
            .create_in(CreateInParams {
                project_key: workspace_key.to_owned(),
                title: title.map(str::to_owned),
            })
            .await
            .map_err(|error| match error {
                // The session may exist. Unlike other calls this stays typed
                // on a local socket too.
                PortError::Transport(_) | PortError::Protocol(_) => {
                    SdkError::RemoteCall(RemoteCallErrorKind::from_port(error))
                }
                error => call_error(&self.origin, error, session_error),
            })?;
        self.attach_created(created).await
    }

    /// Creates a session that starts with the conversation of `source` before
    /// the user message `before_item` (that message is not included), and
    /// attaches to it. The source session is not changed.
    ///
    /// Sends one request and never retries it: after a transport failure the
    /// outcome is unknown. A host refuses without a shared profile, and when
    /// it has not run a turn of the source since its start.
    ///
    /// # Errors
    /// [`SdkError::ForeignSessionSource`] for another client's reference and
    /// [`SdkError::InvalidInput`] for a `before_item` that is not 1 to 128
    /// printable ASCII characters without spaces; both are checked before any
    /// request. [`SdkError::Session`] or [`SdkError::RemoteCall`] when the
    /// request fails. [`SdkError::RemoteAttachAfterCreate`] carries the new
    /// reference when the host confirmed the fork but attaching failed.
    pub async fn fork_session(
        &self,
        source: &RemoteSessionRef,
        before_item: &str,
        title: Option<&str>,
    ) -> Result<RemoteSession> {
        if self.source() != source.source() {
            return Err(SdkError::ForeignSessionSource);
        }
        if !(1..=MAX_ITEM_ID_BYTES).contains(&before_item.len())
            || !before_item.bytes().all(|byte| byte.is_ascii_graphic())
        {
            return Err(SdkError::invalid(
                "before_item",
                "must be 1 to 128 printable ASCII characters without spaces",
            ));
        }
        let fork = ForkFrom {
            session_id: source.id().to_core()?,
            before_item: before_item.to_owned(),
            displayed: None,
        };
        self.create(title, Some(fork)).await
    }

    async fn create(
        &self,
        title: Option<&str>,
        fork_from: Option<ForkFrom>,
    ) -> Result<RemoteSession> {
        let created = self
            .port()
            .create(CreateParams {
                workspace: None,
                title: title.map(str::to_owned),
                fork_from,
            })
            .await
            .map_err(|error| call_error(&self.origin, error, session_error))?;
        self.attach_created(created).await
    }

    /// Attaches to a session the host just confirmed as created.
    async fn attach_created(&self, created: SessionSummary) -> Result<RemoteSession> {
        let session = self.session_ref(&created.session_id);
        self.open(created.session_id, None).await.map_err(|error| {
            SdkError::RemoteAttachAfterCreate {
                session,
                kind: RemoteCallErrorKind::from_port(error),
            }
        })
    }

    /// Hängt sich anhand einer ausdrücklich gewählten Kennung an eine
    /// vorhandene Sitzung dieses Hosts an.
    ///
    /// Verwende [`Self::attach_ref`], wenn die Kennung von einem anderen
    /// SDK-Sitzungsgriff oder einer Sitzungsliste stammt.
    ///
    /// # Fehler
    /// [`SdkError::InvalidInput`] bei einer ungültigen Kennung;
    /// [`SdkError::Session`] oder [`SdkError::RemoteCall`], wenn der Host
    /// ablehnt oder die Sitzung nicht kennt.
    pub async fn attach(&self, id: &SessionId) -> Result<RemoteSession> {
        self.open(id.to_core()?, None)
            .await
            .map_err(|error| call_error(&self.origin, error, session_error))
    }

    /// Attaches using a session reference issued by this client or its clone.
    ///
    /// # Errors
    /// [`SdkError::ForeignSessionSource`] for a different client scope.
    /// This check runs before sending any request to the host.
    pub async fn attach_ref(&self, session: &RemoteSessionRef) -> Result<RemoteSession> {
        if self.source() != session.source() {
            return Err(SdkError::ForeignSessionSource);
        }
        self.attach(session.id()).await
    }

    fn session_ref(&self, id: &harw_types::SessionId) -> RemoteSessionRef {
        RemoteSessionRef::new(SessionId::from_core(id), self.origin.clone())
    }

    async fn open(
        &self,
        session: harw_types::SessionId,
        from: Option<Cursor>,
    ) -> Result<RemoteSession, PortError> {
        let mut link = self.link.clone();
        let port = Arc::clone(&link.borrow_and_update());
        let (ack, source) = port
            .attach(AttachParams {
                session_id: session.clone(),
                from,
                profile: if self.compact {
                    StreamProfile::Compact
                } else {
                    StreamProfile::Full
                },
                tail_items: DEFAULT_TAIL_ITEMS,
            })
            .await?;
        Ok(RemoteSession {
            id: SessionId::from_core(&session),
            origin: self.origin.clone(),
            wire_id: session,
            port,
            link,
            host_epoch: ack.host_epoch,
            observed: ack.head,
            live_seen: None,
            seen_items: HashSet::new(),
            seen_attachments: attachments::SeenAttachments::default(),
            approvals: Arc::clone(&self.approvals),
            compact: self.compact,
            turn_timeout: self.turn_timeout,
            source: Some(source),
            stream_end: None,
            tracker: StreamTracker::new(ack.head),
            resume: None,
            may_approve: ack.granted.approve,
            may_control: ack.granted.control,
            attachment_rights: self.attachment_rights,
            answered: AnsweredSet::new(),
            keys: IdempotencyKeys::new(&self.label),
            stash: VecDeque::new(),
        })
    }
}

/// Begrenzt einen ganzen Turn, falls `limit` gesetzt ist.
async fn within<T>(limit: Option<Duration>, work: impl Future<Output = Result<T>>) -> Result<T> {
    match limit {
        Some(limit) => tokio::time::timeout(limit, work)
            .await
            .map_err(|_| SdkError::Turn {
                detail: format!("the turn did not finish within {limit:?}"),
            })?,
        None => work.await,
    }
}

/// Longest item ID a host accepts as a fork boundary.
const MAX_ITEM_ID_BYTES: usize = 128;

/// Longest project key accepted by the host.
const MAX_WORKSPACE_KEY_BYTES: usize = 128;

/// Obergrenze für das Anhängen am Nachfolger einer erneuerten Verbindung.
const RENEWAL_ATTACH_TIMEOUT: Duration = Duration::from_secs(12);

/// Was während eines Turns eingesammelt wird: die Zählung der Wurzelsitzung
/// (aus `harw-session-client`) und wie viele Freigaben vorgelegt wurden.
#[derive(Default)]
struct Run {
    tally: TurnTally,
    approvals: u32,
}

/// Eine angehängte Sitzung eines Hosts.
pub struct RemoteSession {
    id: SessionId,
    origin: RemoteSource,
    wire_id: harw_types::SessionId,
    /// Der Port, an dem `source` hängt.
    port: Arc<dyn SessionPort>,
    /// Der veröffentlichte Port; nach einer Erneuerung ein anderer als `port`.
    link: renewal::Link,
    /// Nur ein Nachfolger mit derselben Host-Epoche wird angenommen.
    host_epoch: u64,
    /// Position des letzten verarbeiteten Ereignisses.
    observed: Cursor,
    /// Zuletzt verarbeitetes Ereignis (Generation, Live-Index, Identität); ein
    /// Nachfolger wiederholt es mit höherem `durable`.
    live_seen: Option<(u32, u32, String)>,
    /// Kennungen verarbeiteter Einträge; die Wiedergabe liefert sie unter
    /// einer anderen Turn-Kennung erneut.
    seen_items: HashSet<harw_types::ItemId>,
    /// Dateien und Bilder der gesehenen Nachrichten.
    seen_attachments: attachments::SeenAttachments,
    approvals: Arc<dyn ApprovalHandler>,
    compact: bool,
    turn_timeout: Option<Duration>,
    source: Option<Box<dyn FrameSource>>,
    // The terminal reason of this authenticated attachment survives stream exhaustion.
    stream_end: Option<RemoteCallErrorKind>,
    /// Welche Ereignisse neu sind und welche Wiedergabe (siehe
    /// [`StreamTracker`]: ein Ereignis **auf** dem Stand des Anhängens ist neu,
    /// Wiedergabe liegt davor).
    tracker: StreamTracker,
    /// Wohin neu angehängt wird, solange keine Quelle da ist.
    resume: Option<Cursor>,
    may_approve: bool,
    may_control: bool,
    attachment_rights: attachments::AttachmentRights,
    answered: AnsweredSet,
    keys: IdempotencyKeys,
    /// Frames, die beim Leeren des Stroms auftauchten und beachtet werden
    /// müssen (Freigaben, Neuaufbau): sie gehen vor neuen Frames durch
    /// [`Self::on_frame`].
    stash: VecDeque<FrameEnvelope>,
}

impl std::fmt::Debug for RemoteSession {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RemoteSession")
            .field("id", &self.id)
            .finish_non_exhaustive()
    }
}

impl RemoteSession {
    /// Die Kennung der Sitzung.
    #[must_use]
    pub fn id(&self) -> &SessionId {
        &self.id
    }

    /// A reference to this session in the originating client scope.
    #[must_use]
    pub fn session_ref(&self) -> RemoteSessionRef {
        RemoteSessionRef::new(self.id.clone(), self.origin.clone())
    }

    /// `true`, wenn der Host diesem Client das Recht `approve` erteilt hat.
    /// Nur dann fragt [`Self::send`] den [`ApprovalHandler`]; sonst muss ein
    /// anderes Gerät entscheiden.
    #[must_use]
    pub fn may_approve(&self) -> bool {
        self.may_approve
    }

    /// Sendet einen Prompt und wartet, bis der Turn endet.
    ///
    /// # Fehler
    /// [`SdkError::Turn`], wenn der Host ablehnt, die Warteschlange voll ist
    /// oder die Zeitgrenze überschritten wird; [`SdkError::Session`] bei
    /// einem Verbindungsfehler; [`SdkError::Approval`], wenn eine
    /// Entscheidung nicht zugestellt werden kann. Fehler von Aufrufen oder
    /// Ereignisströmen authentifizierter Knotenverbindungen werden als
    /// [`SdkError::RemoteCall`] gemeldet.
    pub async fn send(&mut self, text: impl Into<String>) -> Result<TurnReport> {
        self.send_with(text, |_| {}).await
    }

    /// Wie [`Self::send`], und meldet jedes Ereignis des Turns (Wurzel und
    /// Kind-Agenten) an `on_event`.
    ///
    /// # Fehler
    /// Wie [`Self::send`].
    pub async fn send_with<F>(
        &mut self,
        text: impl Into<String>,
        mut on_event: F,
    ) -> Result<TurnReport>
    where
        F: FnMut(&SdkEvent),
    {
        let text = text.into();
        within(
            self.turn_timeout,
            self.run_turn(text, Vec::new(), Vec::new(), &mut on_event),
        )
        .await
    }

    /// Hängt die Sitzung beim Host ab und lässt die Verbindung los. Die
    /// Sitzung selbst läuft weiter; ein neues [`RemoteHarwness::attach`]
    /// setzt dort an. Wer die Sitzung nur fallen lässt, hängt sich nicht ab:
    /// der Host merkt es erst, wenn der Strom bricht.
    ///
    /// # Fehler
    /// [`SdkError::Session`] oder [`SdkError::RemoteCall`], wenn der Host
    /// das Abhängen nicht bestätigt.
    pub async fn detach(mut self) -> Result<()> {
        self.follow().await;
        self.source = None;
        self.port
            .detach(self.wire_id.clone())
            .await
            .map_err(|error| call_error(&self.origin, error, session_error))
    }

    /// Bricht den laufenden Turn ab.
    ///
    /// # Fehler
    /// [`SdkError::Turn`] oder [`SdkError::RemoteCall`], wenn der Host
    /// ablehnt oder die Verbindung fehlschlägt.
    pub async fn cancel(&self) -> Result<()> {
        // Ohne `&mut self` zieht die Sitzung nicht um; nach dem Auslaufen der
        // alten Verbindung lebt nur noch die veröffentlichte.
        renewal::current(&self.link)
            .interrupt(InterruptParams {
                session_id: self.wire_id.clone(),
                turn_id: None,
            })
            .await
            .map_err(|error| {
                call_error(&self.origin, error, |error| SdkError::Turn {
                    detail: error.to_string(),
                })
            })
    }

    async fn run_turn(
        &mut self,
        text: String,
        images: Vec<SubmitImage>,
        files: Vec<String>,
        on_event: &mut dyn FnMut(&SdkEvent),
    ) -> Result<TurnReport> {
        self.drain().await?;
        let ahead = self.submit(text, images, files).await?;
        // Die Ereignisse der Turns davor gehören nicht zu diesem Turn.
        let mut run = Run {
            tally: TurnTally::behind(ahead),
            ..Run::default()
        };
        while run.tally.finished() < 1 {
            let envelope = self.next_frame().await?;
            self.on_frame(envelope, &mut run, on_event).await?;
        }
        let summary = run.tally.summary();
        Ok(TurnReport {
            session_id: self.id.clone(),
            remote_session: Some(self.session_ref()),
            status: status_of(summary.end),
            text: summary.text,
            usage: summary
                .usage
                .as_ref()
                .map(Usage::from_core)
                .unwrap_or_default(),
            tool_calls: summary.tool_calls,
            approvals: run.approvals,
        })
    }

    /// Verbraucht bereits wartende Frames (Wiedergabe beim Anhängen, Ereignisse
    /// anderer Clients) und merkt sich ihre Position.
    async fn drain(&mut self) -> Result<()> {
        if let Some(kind) = self.stream_end {
            return Err(SdkError::RemoteCall(kind));
        }
        self.follow().await;
        // Frames a move left over from an abandoned turn are old by now; they
        // must not end the next one.
        for envelope in std::mem::take(&mut self.stash) {
            self.check_frame(&envelope)?;
            if matches!(
                envelope.frame,
                SessionFrame::Turn(_) | SessionFrame::Child { .. }
            ) {
                self.admit(&envelope, false);
            } else {
                self.stash.push_back(envelope);
            }
        }
        let authenticated = !self.origin.is_local();
        while let Some(source) = self.source.as_mut() {
            let item = tokio::time::timeout(Duration::ZERO, source.next()).await;
            let envelope = match item {
                Ok(Ok(Some(envelope))) => envelope,
                Ok(Err(error)) if authenticated => {
                    if matches!(error, PortError::Transport(_)) && self.follow().await {
                        continue;
                    }
                    return Err(self.end_stream(RemoteCallErrorKind::from_port(error)));
                }
                Ok(Ok(None)) if authenticated => {
                    // A queued Lagged marker will reattach this subscription.
                    if self
                        .stash
                        .back()
                        .is_some_and(|frame| matches!(frame.frame, SessionFrame::Lagged { .. }))
                    {
                        break;
                    }
                    if self.follow().await {
                        continue;
                    }
                    return Err(self.end_stream(RemoteCallErrorKind::Transport));
                }
                _ => break,
            };
            self.check_frame(&envelope)?;
            match envelope.frame {
                SessionFrame::Turn(_) | SessionFrame::Child { .. } => {
                    self.admit(&envelope, false);
                }
                // Eine offene Freigabe oder ein Neuaufbau darf nicht verloren
                // gehen, nur weil sie vor dem Absenden eintraf.
                SessionFrame::ApprovalRequested(_)
                | SessionFrame::Resync { .. }
                | SessionFrame::Lagged { .. } => self.stash.push_back(envelope),
                _ => {}
            }
        }
        Ok(())
    }

    fn check_frame(&mut self, envelope: &FrameEnvelope) -> Result<()> {
        if envelope.session_id != self.wire_id {
            return Err(self.end_stream(RemoteCallErrorKind::Protocol));
        }
        let kind = match &envelope.frame {
            SessionFrame::Revoked => RemoteCallErrorKind::AuthorityRevoked,
            SessionFrame::HostDraining { .. } if !self.origin.is_local() => {
                RemoteCallErrorKind::Transport
            }
            _ => return Ok(()),
        };
        Err(self.end_stream(kind))
    }

    /// Ob ein Turn- oder Kind-Ereignis neu ist; dann wird es gemerkt. Nach
    /// einem Umzug liefert der Nachfolger Verarbeitetes mit höherem `durable`
    /// erneut, das der Cursorvergleich des [`StreamTracker`] nicht erkennt.
    /// `ahead`: Turns vor dem eigenen laufen noch.
    fn admit(&mut self, envelope: &FrameEnvelope, ahead: bool) -> bool {
        // Before the replay check: older messages have attachments too.
        self.seen_attachments.observe(&envelope.frame);
        let cursor = envelope.cursor;
        let identity = frame_identity(&envelope.frame);
        // A live index names one event of this host; replayed records have 0.
        // A root delta has its index to itself, and a merged delta carries the
        // index of its last part, so its content need not match the replay.
        let delta = cursor.live > 0
            && matches!(
                &envelope.frame,
                SessionFrame::Turn(
                    harw_protocol::TurnEvent::AssistantDelta { .. }
                        | harw_protocol::TurnEvent::ReasoningDelta { .. }
                )
            );
        let repeated = self
            .live_seen
            .as_ref()
            .is_some_and(|(generation, live, seen)| {
                *generation == cursor.generation
                    && ((cursor.live == *live && (delta || identity == *seen))
                        || (cursor.live > 0 && cursor.live < *live))
            });
        if repeated {
            self.advance(cursor);
            return false;
        }
        let item = match &envelope.frame {
            SessionFrame::Turn(harw_protocol::TurnEvent::ItemAdded { turn_id, item })
            | SessionFrame::Child {
                event: harw_protocol::TurnEvent::ItemAdded { turn_id, item },
                ..
            } => Some((turn_id, item)),
            _ => None,
        };
        if item.is_some_and(|(_, item)| self.seen_items.contains(item.id()))
            || !self.tracker.accept_event(&cursor, &identity)
        {
            return false;
        }
        self.advance(cursor);
        // A record replayed while turns are still ahead is not reported, nor is
        // a replayed background result (`map_turn_event` wants its own turn
        // id); their live copies must stay new.
        if let Some((turn_id, item)) = item
            && !(turn_id.as_str().starts_with("replay-")
                && (ahead || matches!(item, harw_protocol::TurnItem::BackgroundResult(_))))
        {
            self.seen_items.insert(item.id().clone());
        }
        if self.live_seen.as_ref().is_none_or(|(generation, live, _)| {
            *generation != cursor.generation || cursor.live >= *live
        }) {
            self.live_seen = Some((cursor.generation, cursor.live, identity));
        }
        true
    }

    /// Merkt die Position; ein wiedergegebener Eintrag (Live-Index 0) darf den
    /// Live-Stand nicht zurücksetzen.
    fn advance(&mut self, cursor: Cursor) {
        if cursor.generation == self.observed.generation {
            self.observed.durable = self.observed.durable.max(cursor.durable);
            self.observed.live = self.observed.live.max(cursor.live);
        } else {
            self.observed = self.observed.max(cursor);
        }
    }

    fn end_stream(&mut self, kind: RemoteCallErrorKind) -> SdkError {
        self.source = None;
        self.stream_end = Some(kind);
        SdkError::RemoteCall(kind)
    }

    /// Sendet den Prompt; wiederholt bei veraltetem Stand (derselbe Schlüssel).
    /// Liefert, wie viele Turns vor dem eigenen laufen oder warten.
    async fn submit(
        &mut self,
        text: String,
        images: Vec<SubmitImage>,
        files: Vec<String>,
    ) -> Result<usize> {
        let key = self.keys.next_key();
        for attempt in 0..MAX_SUBMIT_ATTEMPTS {
            if attempt > 0 && !self.origin.is_local() {
                // A terminal marker can arrive while a submit awaits its Stale reply.
                self.drain().await?;
            }
            let result = self
                .port
                .submit(SubmitParams {
                    files: files.clone(),
                    session_id: self.wire_id.clone(),
                    text: text.clone(),
                    expect_head: self.tracker.expect_head(),
                    client_msg_id: key.clone(),
                    force: false,
                    images: images.clone(),
                    rewind_before: None,
                })
                .await
                .map_err(|error| {
                    call_error(&self.origin, error, |error| SdkError::Turn {
                        detail: error.to_string(),
                    })
                })?;
            match interpret_submit(result) {
                SubmitStep::Accepted { ahead } => return Ok(ahead),
                SubmitStep::Retry { head } => self.tracker.moved_to(head),
                SubmitStep::Refused(refusal) => {
                    return Err(SdkError::Turn {
                        detail: refusal.to_string(),
                    });
                }
            }
        }
        Err(SdkError::Turn {
            detail: "the session kept moving; the prompt could not be sent".to_owned(),
        })
    }

    async fn next_frame(&mut self) -> Result<FrameEnvelope> {
        loop {
            if let Some(stashed) = self.stash.pop_front() {
                return Ok(stashed);
            }
            if self.source.is_none() {
                let from = self.resume.take();
                self.reattach(from).await?;
            }
            let item = {
                let source = self.source.as_mut().ok_or_else(|| SdkError::Session {
                    detail: "the session is not attached".to_owned(),
                })?;
                // `FrameSource::next` is cancel-safe.
                // Waiting frames go first; the move happens when the old
                // stream is idle or lost.
                tokio::select! {
                    biased;
                    item = source.next() => Some(item),
                    () = renewal::moved(&mut self.link) => None,
                }
            };
            let Some(item) = item else {
                self.follow_in_turn().await;
                continue;
            };
            let lost = matches!(&item, Ok(None) | Err(PortError::Transport(_)));
            if lost && !self.origin.is_local() && self.follow_in_turn().await {
                continue;
            }
            return match item {
                Ok(Some(envelope)) => Ok(envelope),
                Ok(None) if !self.origin.is_local() => {
                    Err(self.end_stream(RemoteCallErrorKind::Transport))
                }
                Err(error) if !self.origin.is_local() => {
                    Err(self.end_stream(RemoteCallErrorKind::from_port(error)))
                }
                Ok(None) => {
                    self.source = None;
                    Err(SdkError::Session {
                        detail: "the host closed the session stream".to_owned(),
                    })
                }
                Err(error) => {
                    self.source = None;
                    Err(session_error(error))
                }
            };
        }
    }

    /// Umzug zwischen zwei Turns, siehe [`Self::switch`].
    async fn follow(&mut self) -> bool {
        self.switch().await.is_some()
    }

    /// Umzug während eines Turns: was am alten Strom schon wartet, geht nicht
    /// verloren (der Nachfolger gibt ein beendetes Turn-Ende nicht wieder).
    async fn follow_in_turn(&mut self) -> bool {
        let Some(old) = self.switch().await else {
            return false;
        };
        if let Some(mut old) = old {
            while let Ok(Ok(Some(frame))) = tokio::time::timeout(Duration::ZERO, old.next()).await {
                if matches!(
                    frame.frame,
                    SessionFrame::Turn(_)
                        | SessionFrame::Child { .. }
                        | SessionFrame::ApprovalRequested(_)
                        | SessionFrame::Revoked
                ) {
                    self.stash.push_back(frame);
                }
            }
        }
        true
    }

    /// Zieht die Sitzung auf den veröffentlichten Nachfolger um, ab dem letzten
    /// Stand, und liefert den alten Strom. `None`, wenn es keinen Nachfolger
    /// gibt oder er abgelehnt wird; dann bleibt alles unverändert. Gesendet
    /// wird nur `session.attach`. Rechte werden dabei höchstens enger.
    async fn switch(&mut self) -> Option<Option<Box<dyn FrameSource>>> {
        if self.stream_end.is_some() {
            return None;
        }
        let port = renewal::current(&self.link);
        if Arc::ptr_eq(&port, &self.port) {
            return None;
        }
        let params = self.attach_params(Some(self.resume.unwrap_or(self.observed)));
        // State changes only after this await, so a cancelled turn keeps it.
        let attached = tokio::time::timeout(RENEWAL_ATTACH_TIMEOUT, port.attach(params)).await;
        let Ok(Ok((ack, source))) = attached else {
            return None;
        };
        if ack.session.session_id != self.wire_id
            || ack.host_epoch != self.host_epoch
            || !ack.granted.observe
        {
            return None;
        }
        self.port = port;
        let old = self.source.replace(source);
        self.may_approve &= ack.granted.approve;
        self.may_control &= ack.granted.control;
        // Loss markers belong to the old attachment. Unread frames of an
        // earlier move stay, unless a pending loss replays them anyway.
        let lost = self.resume.is_some();
        self.stash.retain(|frame| match frame.frame {
            SessionFrame::ApprovalRequested(_) | SessionFrame::Revoked => true,
            SessionFrame::Resync { .. } | SessionFrame::Lagged { .. } => false,
            _ => !lost,
        });
        // Without a pending loss the tracker and `admit` keep what they saw,
        // which filters the events replayed at the boundary.
        if let Some(from) = self.resume.take() {
            self.tracker.reattached(Some(from), ack.head);
            self.observed = from;
            self.live_seen = None;
        }
        Some(old)
    }

    fn attach_params(&self, from: Option<Cursor>) -> AttachParams {
        AttachParams {
            session_id: self.wire_id.clone(),
            from,
            profile: if self.compact {
                StreamProfile::Compact
            } else {
                StreamProfile::Full
            },
            tail_items: DEFAULT_TAIL_ITEMS,
        }
    }

    /// Hängt sich neu an; ein Fehlschlag lässt keine Quelle zurück und merkt
    /// sich das Ziel, damit der nächste Versuch es noch kennt.
    async fn reattach(&mut self, from: Option<Cursor>) -> Result<()> {
        self.source = None;
        self.resume = from;
        let (ack, source) = self
            .port
            .attach(self.attach_params(from))
            .await
            .map_err(|error| call_error(&self.origin, error, session_error))?;
        self.may_approve = ack.granted.approve;
        self.may_control = ack.granted.control;
        self.tracker.reattached(from, ack.head);
        self.observed = from.unwrap_or(ack.head);
        self.live_seen = None;
        self.source = Some(source);
        self.resume = None;
        Ok(())
    }

    async fn on_frame(
        &mut self,
        envelope: FrameEnvelope,
        run: &mut Run,
        on_event: &mut dyn FnMut(&SdkEvent),
    ) -> Result<()> {
        self.check_frame(&envelope)?;
        if matches!(
            &envelope.frame,
            SessionFrame::Turn(_) | SessionFrame::Child { .. }
        ) && !self.admit(&envelope, run.tally.is_ahead())
        {
            return Ok(());
        }
        let plan = harw_protocol::session_projection::PlanUpdateV1::from_frame(&envelope);
        match envelope.frame {
            SessionFrame::Turn(event) => {
                let ours = !run.tally.is_ahead();
                run.tally.apply_root(&event);
                if !ours {
                    return Ok(());
                }
                let source = EventSource {
                    session_id: self.id.clone(),
                    parent: None,
                    role: "assistant".to_owned(),
                    remote_source: Some(self.origin.clone()),
                };
                if let Some(mapped) = map_stream_event(source, event, plan) {
                    on_event(&mapped);
                }
            }
            SessionFrame::Child {
                agent,
                parent,
                role,
                event,
            } => {
                if run.tally.is_ahead() {
                    return Ok(());
                }
                let source = EventSource {
                    session_id: SessionId::from_core(&agent),
                    parent: Some(
                        parent
                            .as_ref()
                            .map_or_else(|| self.id.clone(), SessionId::from_core),
                    ),
                    role,
                    remote_source: Some(self.origin.clone()),
                };
                if let Some(mapped) = map_stream_event(source, event, plan) {
                    on_event(&mapped);
                }
            }
            SessionFrame::Snapshot { assistant_text, .. } => {
                run.tally.apply_snapshot(&assistant_text);
            }
            SessionFrame::ApprovalRequested(request) => self.approve(&request, run).await?,
            SessionFrame::Resync { head, .. } => self.reattach(Some(head)).await?,
            SessionFrame::Lagged { resume_from } => self.reattach(Some(resume_from)).await?,
            _ => {}
        }
        Ok(())
    }

    /// Fragt den Handler und meldet die Entscheidung.
    async fn approve(
        &mut self,
        request: &harw_protocol::ApprovalRequest,
        run: &mut Run,
    ) -> Result<()> {
        if !self.may_approve || !self.answered.first_time(request.id.as_str()) {
            return Ok(());
        }
        run.approvals += 1;
        let asked = to_sdk_request(self.session_ref(), describe(request));
        let (decision, reason) = match self.approvals.decide(&asked).await {
            Decision::Approve => review(true, None),
            Decision::Deny { reason } => review(false, Some(reason)),
            #[allow(unreachable_patterns)]
            _ => review(false, Some("denied".to_owned())),
        };
        // A slow decision goes out once, on the live attachment. A successor
        // without the right leaves it to another device.
        self.follow_in_turn().await;
        if !self.may_approve {
            return Ok(());
        }
        let answer = self
            .port
            .respond(ApprovalRespondParams {
                request_id: ApprovalId::from_str(request.id.as_str()),
                decision,
                reason,
            })
            .await
            .map_err(|error| {
                // Die Entscheidung kam nicht an: eine Wiederholung der Anfrage
                // nach dem Neuanhängen muss wieder beantwortet werden.
                self.answered.forget(request.id.as_str());
                call_error(&self.origin, error, |error| SdkError::Approval {
                    detail: error.to_string(),
                })
            })?;
        match interpret_respond(answer) {
            // Ein anderes Gerät war schneller oder die Frist lief ab: der Turn
            // geht trotzdem weiter, das ist kein Fehler dieses Clients.
            RespondStep::Settled => Ok(()),
            RespondStep::Refused(reason) => Err(SdkError::Approval {
                detail: format!("not allowed to decide: {reason}"),
            }),
            RespondStep::Unknown => Err(SdkError::Approval {
                detail: "the host answered with an unknown result".to_owned(),
            }),
        }
    }
}

/// Die Identität eines Frames für [`StreamTracker::accept_event`]: zwei Frames
/// mit gleichem Cursor (letzte Wiedergabe, erstes Live-Ereignis) sind nur dann
/// dasselbe Ereignis, wenn auch ihr Inhalt gleich ist.
fn frame_identity(frame: &SessionFrame) -> String {
    serde_json::to_string(frame).unwrap_or_default()
}

/// Der Ausgang eines Turns als SDK-Status.
fn status_of(end: TurnEnd) -> TurnStatus {
    match end {
        TurnEnd::Completed => TurnStatus::Completed,
        TurnEnd::Aborted => TurnStatus::Cancelled {
            reason: "user".to_owned(),
        },
        TurnEnd::Failed(reason) => TurnStatus::Failed { reason },
    }
}

/// Die Beschreibung einer Freigabeanfrage des Hosts in der SDK-Form.
fn to_sdk_request(
    session: RemoteSessionRef,
    asked: harw_session_client::ApprovalSummary,
) -> ApprovalRequest {
    ApprovalRequest {
        session_id: session.id().clone(),
        remote_session: Some(session),
        request_id: asked.request_id,
        call_id: asked.call_id,
        tool: asked.tool,
        arguments: asked.arguments,
        // Der volle Fragetext des Hosts; ein leerer Text ist kein Grund.
        reason: Some(asked.summary).filter(|text| !text.trim().is_empty()),
    }
}

#[cfg(test)]
mod tests {
    mod attachment_transfer;

    use super::*;
    use harw_protocol::session_wire::{RespondResult, SubmitResult};
    use harw_session_client::ApprovalSummary;
    use harw_types::TurnId;

    type TestResult = std::result::Result<(), Box<dyn std::error::Error>>;

    #[test]
    fn the_host_description_becomes_the_sdk_request() -> TestResult {
        let session = SessionId::new("s1")?;
        let asked = to_sdk_request(
            RemoteSessionRef::new(session.clone(), RemoteSource::local()),
            ApprovalSummary {
                request_id: "a1".to_owned(),
                call_id: "w1".to_owned(),
                tool: "shell".to_owned(),
                arguments: serde_json::json!({"cmd": "ls"}),
                summary: "tool 'shell' requires approval; first line\nsecond line".to_owned(),
            },
        );
        assert_eq!(asked.session_id, session);
        assert_eq!(
            (asked.request_id.as_str(), asked.call_id.as_str()),
            ("a1", "w1")
        );
        assert_eq!(asked.tool, "shell");
        assert_eq!(asked.arguments, serde_json::json!({"cmd": "ls"}));
        assert_eq!(
            asked.reason.as_deref(),
            Some("tool 'shell' requires approval; first line\nsecond line")
        );

        let blank = to_sdk_request(
            RemoteSessionRef::new(session, RemoteSource::local()),
            ApprovalSummary {
                request_id: "a2".to_owned(),
                call_id: "w2".to_owned(),
                tool: "shell".to_owned(),
                arguments: serde_json::Value::Null,
                summary: " \n".to_owned(),
            },
        );
        assert_eq!(blank.reason, None);
        Ok(())
    }

    #[test]
    fn the_ways_a_turn_ends_become_sdk_statuses() {
        assert_eq!(status_of(TurnEnd::Completed), TurnStatus::Completed);
        assert_eq!(
            status_of(TurnEnd::Aborted),
            TurnStatus::Cancelled {
                reason: "user".to_owned()
            }
        );
        assert_eq!(
            status_of(TurnEnd::Failed("boom".to_owned())),
            TurnStatus::Failed {
                reason: "boom".to_owned()
            }
        );
    }

    // --- Wiedergabe gegen einen scriptbaren Port ------------------------------

    use std::sync::Mutex;

    use harw_protocol::PortFuture;
    use harw_protocol::TurnEvent;
    use harw_protocol::items::{AssistantMessageItem, ContentPart};
    use harw_protocol::session_wire::{
        AttachAck, ClientCaps, FileBeginParams, FileChunkParams, FileFinishParams, FileReadParams,
        FileReadResult, FileUploadState, HelloAck, HelloParams, HistoryParams, HostedState,
        MediaGetParams, MediaGetResult, SessionFileRef, SetEffortParams, SetModeParams,
        SetModelParams,
    };

    type Queue = Arc<Mutex<VecDeque<FrameEnvelope>>>;

    /// Liefert Frames aus einer Warteschlange, sonst nie etwas.
    struct QueueSource(Queue);

    impl FrameSource for QueueSource {
        fn next(&mut self) -> PortFuture<'_, Option<FrameEnvelope>> {
            let next = self.0.lock().ok().and_then(|mut q| q.pop_front());
            Box::pin(async move {
                match next {
                    Some(frame) => Ok(Some(frame)),
                    None => std::future::pending().await,
                }
            })
        }
    }

    /// Ein Port, dessen `submit` die vorbereiteten Frames in den Strom legt:
    /// zuerst späte Wiedergabe, dann die Frames des eigenen Turns.
    #[derive(Default)]
    struct ScriptPort {
        queue: Queue,
        after_submit: Mutex<Vec<FrameEnvelope>>,
        position: u32,
        detached: Arc<std::sync::atomic::AtomicBool>,
        /// Host-Epoche, mit der `attach` antwortet; ohne sie ist es nicht
        /// vorbereitet.
        attach_epoch: Option<u64>,
        files: Arc<HostFiles>,
        creates: Arc<Mutex<Vec<CreateParams>>>,
        creates_in: Arc<Mutex<Vec<CreateInParams>>>,
        /// What `create_in` answers instead of the new session.
        create_in_error: Option<PortError>,
        /// Ends the connection once `create_in` has recorded its request, so
        /// the reply is lost.
        hang_up: Option<tokio::sync::watch::Sender<bool>>,
    }

    /// Was der Host an Dateien hält und gesendet bekam; es überdauert eine
    /// Verbindung.
    #[derive(Default)]
    struct HostFiles {
        uploads: Mutex<Vec<HostUpload>>,
        submits: Mutex<Vec<SubmitParams>>,
        reads: std::sync::atomic::AtomicUsize,
        /// Läuft nach dem Speichern des nächsten Teils, dessen Antwort dann
        /// verloren geht.
        lose_chunk: Mutex<Option<Box<dyn FnOnce() + Send>>>,
    }

    struct HostUpload {
        params: FileBeginParams,
        offset: u64,
        chunks: Vec<u64>,
    }

    impl HostFiles {
        fn upload<T>(
            &self,
            file_id: &str,
            change: impl FnOnce(&mut HostUpload) -> T,
        ) -> std::result::Result<T, PortError> {
            let index = file_id
                .strip_prefix("f-")
                .and_then(|index| index.parse::<usize>().ok())
                .ok_or(PortError::NotFound)?;
            let mut uploads = self.uploads.lock().map_err(|_| PortError::NotFound)?;
            uploads
                .get_mut(index)
                .map(change)
                .ok_or(PortError::NotFound)
        }

        fn begin(
            &self,
            params: FileBeginParams,
        ) -> std::result::Result<FileUploadState, PortError> {
            let mut uploads = self.uploads.lock().map_err(|_| PortError::NotFound)?;
            let known = uploads.iter().position(|upload| upload.params == params);
            let index = known.unwrap_or(uploads.len());
            if known.is_none() {
                uploads.push(HostUpload {
                    params,
                    offset: 0,
                    chunks: Vec::new(),
                });
            }
            Ok(FileUploadState {
                file_id: format!("f-{index}"),
                offset: uploads[index].offset,
            })
        }

        fn chunk(
            &self,
            params: &FileChunkParams,
        ) -> std::result::Result<FileUploadState, PortError> {
            let offset = self.upload(&params.file_id, |upload| {
                upload.chunks.push(params.offset);
                upload.offset += params.data_b64.trim_end_matches('=').len() as u64 * 3 / 4;
                upload.offset
            })?;
            let lose = self.lose_chunk.lock().ok().and_then(|mut lose| lose.take());
            if let Some(lose) = lose {
                lose();
                return Err(PortError::Transport("closed".to_owned()));
            }
            Ok(FileUploadState {
                file_id: params.file_id.clone(),
                offset,
            })
        }

        fn finish(
            &self,
            params: FileFinishParams,
        ) -> std::result::Result<SessionFileRef, PortError> {
            let begun = self.upload(&params.file_id, |upload| upload.params.clone())?;
            Ok(SessionFileRef {
                file_id: params.file_id,
                name: begun.name,
                mime: begun.mime,
                size_bytes: begun.size_bytes,
                sha256: begun.sha256,
            })
        }

        /// Der Inhalt jeder lesbaren Datei ist `hello`.
        fn read(&self) -> String {
            self.reads.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            "aGVsbG8=".to_owned()
        }
    }

    fn unsupported<T: Send + 'static>() -> PortFuture<'static, T> {
        Box::pin(async { Err(PortError::Protocol("not scripted".to_owned())) })
    }

    fn hello_ack() -> HelloAck {
        HelloAck {
            wire_minor: harw_protocol::session_wire::SESSION_WIRE_MINOR,
            features: Vec::new(),
            host_epoch: 0,
            granted: ClientCaps::ALL,
        }
    }

    fn created_summary() -> SessionSummary {
        SessionSummary {
            session_id: harw_types::SessionId::from_str("created"),
            title: None,
            tenant: None,
            state: HostedState::Idle,
            attached: 0,
            updated_at: jiff::Timestamp::UNIX_EPOCH,
            model: None,
        }
    }

    impl SessionPort for ScriptPort {
        fn plan_status(
            &self,
            query: harw_protocol::plan_status::PlanStatusRequest,
        ) -> PortFuture<'_, harw_protocol::plan_status::PlanStatusReply> {
            use harw_protocol::plan_status::{KanbanStatusV1, PlanStatusReply};
            Box::pin(async move {
                let checked_at = jiff::Timestamp::now();
                let reply = PlanStatusReply {
                    session_id: harw_types::SessionId::from_str("s1"),
                    head: Cursor::start(5),
                    binding: "a".repeat(64),
                    checked_at,
                    expires_at: jiff::Timestamp::from_second(checked_at.as_second() + 30)
                        .map_err(|_| PortError::Revoked)?,
                    goal: None,
                    plan: None,
                    kanban: query.expected_binding.is_some().then(|| KanbanStatusV1 {
                        id: "c".repeat(16),
                        revision: "d".repeat(64),
                        total: 3,
                        completed: None,
                        blocked: None,
                    }),
                };
                reply.validate_for(&query)?;
                Ok(reply)
            })
        }

        fn hello(&self, _: HelloParams) -> PortFuture<'_, HelloAck> {
            Box::pin(async { Ok(hello_ack()) })
        }
        fn list(&self) -> PortFuture<'_, Vec<SessionSummary>> {
            unsupported()
        }
        fn create(&self, params: CreateParams) -> PortFuture<'_, SessionSummary> {
            Box::pin(async move {
                self.creates
                    .lock()
                    .map_err(|_| PortError::NotFound)?
                    .push(params);
                Ok(created_summary())
            })
        }
        fn create_in(&self, params: CreateInParams) -> PortFuture<'_, SessionSummary> {
            Box::pin(async move {
                self.creates_in
                    .lock()
                    .map_err(|_| PortError::NotFound)?
                    .push(params);
                if let Some(hang_up) = &self.hang_up {
                    hang_up.send_replace(true);
                    return std::future::pending().await;
                }
                match &self.create_in_error {
                    Some(error) => Err(error.clone()),
                    None => Ok(created_summary()),
                }
            })
        }
        fn attach(
            &self,
            params: AttachParams,
        ) -> PortFuture<'_, (AttachAck, Box<dyn FrameSource>)> {
            let Some(host_epoch) = self.attach_epoch else {
                return unsupported();
            };
            let queue = Arc::clone(&self.queue);
            Box::pin(async move {
                let head = params.from.unwrap_or_default();
                let ack = AttachAck {
                    session: SessionSummary {
                        session_id: params.session_id,
                        title: None,
                        tenant: None,
                        state: HostedState::Idle,
                        attached: 1,
                        updated_at: jiff::Timestamp::UNIX_EPOCH,
                        model: None,
                    },
                    granted: ClientCaps {
                        approve: false,
                        ..ClientCaps::ALL
                    },
                    head,
                    replay_from: head,
                    host_epoch,
                };
                let source = Box::new(QueueSource(queue)) as Box<dyn FrameSource>;
                Ok((ack, source))
            })
        }
        fn detach(&self, _: harw_types::SessionId) -> PortFuture<'_, ()> {
            self.detached
                .store(true, std::sync::atomic::Ordering::SeqCst);
            Box::pin(async { Ok(()) })
        }
        fn history(&self, _: HistoryParams) -> PortFuture<'_, Vec<FrameEnvelope>> {
            unsupported()
        }
        fn file_begin(&self, params: FileBeginParams) -> PortFuture<'_, FileUploadState> {
            Box::pin(async move { self.files.begin(params) })
        }
        fn file_chunk(&self, params: FileChunkParams) -> PortFuture<'_, FileUploadState> {
            Box::pin(async move { self.files.chunk(&params) })
        }
        fn file_finish(&self, params: FileFinishParams) -> PortFuture<'_, SessionFileRef> {
            Box::pin(async move { self.files.finish(params) })
        }
        fn file_read(&self, params: FileReadParams) -> PortFuture<'_, FileReadResult> {
            Box::pin(async move {
                Ok(FileReadResult {
                    file: SessionFileRef {
                        file_id: "f-0".to_owned(),
                        name: "notes.txt".to_owned(),
                        mime: "text/plain".to_owned(),
                        size_bytes: 5,
                        sha256: "2cf24dba5fb0a30e26e83b2ac5b9e29e1b161e5c1fa7425e73043362938b9824"
                            .to_owned(),
                    },
                    offset: params.offset,
                    data_b64: self.files.read(),
                })
            })
        }
        fn media_get(&self, params: MediaGetParams) -> PortFuture<'_, MediaGetResult> {
            Box::pin(async move {
                Ok(MediaGetResult {
                    mime: params.media.mime().to_owned(),
                    data_b64: self.files.read(),
                })
            })
        }
        fn submit(&self, params: SubmitParams) -> PortFuture<'_, SubmitResult> {
            if let Ok(mut submits) = self.files.submits.lock() {
                submits.push(params);
            }
            if let (Ok(mut queue), Ok(mut script)) = (self.queue.lock(), self.after_submit.lock()) {
                queue.extend(script.drain(..));
            }
            let position = self.position;
            Box::pin(async move { Ok(SubmitResult::Accepted { position }) })
        }
        fn interrupt(&self, _: InterruptParams) -> PortFuture<'_, ()> {
            unsupported()
        }
        fn resume(&self, _: harw_types::SessionId) -> PortFuture<'_, ()> {
            unsupported()
        }
        fn close(&self, _: harw_types::SessionId) -> PortFuture<'_, ()> {
            unsupported()
        }
        fn respond(&self, _: ApprovalRespondParams) -> PortFuture<'_, RespondResult> {
            unsupported()
        }
        fn set_model(&self, _: SetModelParams) -> PortFuture<'_, ()> {
            unsupported()
        }
        fn set_mode(&self, _: SetModeParams) -> PortFuture<'_, ()> {
            unsupported()
        }
        fn set_effort(&self, _: SetEffortParams) -> PortFuture<'_, ()> {
            unsupported()
        }
    }

    fn at(generation: u32, durable: u64, live: u32, event: TurnEvent) -> FrameEnvelope {
        FrameEnvelope {
            session_id: harw_types::SessionId::from_str("s1"),
            cursor: Cursor {
                generation,
                durable,
                live,
            },
            frame: SessionFrame::Turn(event),
        }
    }

    fn answer(text: &str) -> TurnEvent {
        TurnEvent::ItemAdded {
            turn_id: TurnId::from_str("t"),
            item: TurnItem::AssistantMessage(AssistantMessageItem {
                id: harw_types::ItemId::from_str(format!("m-{text}")),
                content: vec![ContentPart::Text {
                    text: text.to_owned(),
                }],
                phase: Some(harw_types::MessagePhase::FinalAnswer),
            }),
        }
    }

    fn done() -> TurnEvent {
        TurnEvent::TurnCompleted {
            turn_id: TurnId::from_str("t"),
            usage: None,
        }
    }

    use harw_protocol::items::TurnItem;

    fn scripted(
        before: Vec<FrameEnvelope>,
        after: Vec<FrameEnvelope>,
        head: Cursor,
    ) -> RemoteSession {
        scripted_at(before, after, head, 0).0
    }

    fn scripted_at(
        before: Vec<FrameEnvelope>,
        after: Vec<FrameEnvelope>,
        head: Cursor,
        position: u32,
    ) -> (RemoteSession, Arc<std::sync::atomic::AtomicBool>) {
        let detached = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let queue: Queue = Arc::new(Mutex::new(before.into()));
        let port: Arc<dyn SessionPort> = Arc::new(ScriptPort {
            queue: Arc::clone(&queue),
            after_submit: Mutex::new(after),
            position,
            detached: Arc::clone(&detached),
            attach_epoch: None,
            files: Arc::default(),
            creates: Arc::default(),
            creates_in: Arc::default(),
            create_in_error: None,
            hang_up: None,
        });
        let session = RemoteSession {
            id: SessionId::from_core(&harw_types::SessionId::from_str("s1")),
            origin: RemoteSource::local(),
            wire_id: harw_types::SessionId::from_str("s1"),
            link: renewal::fixed(Arc::clone(&port)),
            port,
            host_epoch: 0,
            observed: head,
            live_seen: None,
            seen_items: HashSet::new(),
            seen_attachments: attachments::SeenAttachments::default(),
            approvals: default_handler(),
            compact: false,
            turn_timeout: None,
            source: Some(Box::new(QueueSource(queue))),
            stream_end: None,
            tracker: StreamTracker::new(head),
            resume: None,
            may_approve: true,
            may_control: false,
            attachment_rights: attachments::AttachmentRights::default(),
            answered: AnsweredSet::new(),
            keys: IdempotencyKeys::with_epoch("test", "e"),
            stash: VecDeque::new(),
        };
        (session, detached)
    }

    fn frame(cursor: Cursor, frame: SessionFrame) -> FrameEnvelope {
        FrameEnvelope {
            session_id: harw_types::SessionId::from_str("s1"),
            cursor,
            frame,
        }
    }

    #[tokio::test]
    async fn plan_status_requires_an_exact_ready_head_and_preserves_unknowns() -> TestResult {
        struct Ready;
        impl FrameSource for Ready {
            fn plan_status_head(&self) -> Option<Cursor> {
                Some(Cursor::start(5))
            }
            fn next(&mut self) -> PortFuture<'_, Option<FrameEnvelope>> {
                unsupported()
            }
        }
        let mut session = scripted(Vec::new(), Vec::new(), Cursor::start(5));
        assert!(session.plan_status_v1().await.is_err());
        session.source = Some(Box::new(Ready));
        let view = session.plan_status_v1().await?;
        assert_eq!(view.session, session.session_ref());
        assert!(view.goal.is_none() && view.plan.is_none());
        let board = view.kanban.ok_or("missing selected board")?;
        assert_eq!(board.total, 3);
        assert!(board.completed.is_none() && board.blocked.is_none());
        session.end_stream(RemoteCallErrorKind::AuthorityRevoked);
        assert!(session.plan_status_v1().await.is_err());
        Ok(())
    }

    #[tokio::test]
    async fn scoped_plan_updates_preserve_cursor_and_ignore_replay() -> TestResult {
        let head = Cursor {
            generation: 1,
            durable: 9,
            live: 0,
        };
        let plan = || TurnEvent::PlanUpdated {
            plan_id: "plan-a".into(),
            revision: 3,
            summary: "step".into(),
        };
        let child = frame(
            Cursor { live: 1, ..head },
            SessionFrame::Child {
                agent: harw_types::SessionId::from_str("leaf"),
                parent: Some(harw_types::SessionId::from_str("parent")),
                role: "worker".into(),
                event: plan(),
            },
        );
        let mut session = scripted(
            Vec::new(),
            vec![
                at(1, 8, 0, plan()),
                at(1, 9, 0, plan()),
                child.clone(),
                child,
                at(1, 9, 2, done()),
            ],
            head,
        );
        let mut updates = Vec::new();
        tokio::time::timeout(
            Duration::from_secs(5),
            session.send_with("go", |event| {
                if let SdkEvent::PlanUpdated { source, update } = event {
                    updates.push((source.clone(), update.clone()));
                }
            }),
        )
        .await??;
        assert_eq!(updates.len(), 2);
        for (live, (source, update)) in [0, 1].into_iter().zip(updates) {
            assert_eq!(source.remote_source(), Some(&session.origin));
            assert_eq!(
                source.session_id.as_str(),
                if live == 0 { "s1" } else { "leaf" }
            );
            assert_eq!(update.root_session.as_ref(), Some(session.id()));
            assert_eq!(
                update.cursor,
                Some(crate::SessionCursorV1 {
                    generation: 1,
                    durable: 9,
                    live
                })
            );
            assert_eq!(update.revision, 3);
        }
        Ok(())
    }

    #[tokio::test]
    async fn revoked_unix_attachment_stops_before_observing_the_next_turn() {
        let mut session = scripted(
            vec![frame(Cursor::default(), SessionFrame::Revoked)],
            Vec::new(),
            Cursor::default(),
        );
        assert!(matches!(
            session.drain().await,
            Err(SdkError::RemoteCall(RemoteCallErrorKind::AuthorityRevoked))
        ));
        assert!(session.source.is_none());
    }

    #[tokio::test]
    async fn foreign_stream_frame_cannot_be_relabelled_as_an_observation() {
        let mut session = scripted(Vec::new(), Vec::new(), Cursor::default());
        let mut other = at(
            0,
            0,
            1,
            TurnEvent::PlanUpdated {
                plan_id: "x".into(),
                revision: 1,
                summary: "inspect".into(),
            },
        );
        other.session_id = harw_types::SessionId::from_str("other");
        let mut delivered = false;
        let result = session
            .on_frame(other, &mut Run::default(), &mut |_| delivered = true)
            .await;
        assert!(matches!(
            result,
            Err(SdkError::RemoteCall(RemoteCallErrorKind::Protocol))
        ));
        assert!(!delivered);
    }

    #[tokio::test]
    async fn replay_before_and_after_the_submit_is_not_the_new_turn() -> TestResult {
        let head = Cursor {
            generation: 0,
            durable: 5,
            live: 0,
        };
        // Wiedergabe des alten Turns liegt vor dem Stand des Anhängens.
        let before = vec![at(0, 3, 0, answer("old")), at(0, 4, 0, done())];
        // Nach dem Absenden kommt erst noch späte Wiedergabe, dann der neue
        // Turn; sein erster Frame liegt genau auf dem Stand des Anhängens.
        let after = vec![
            at(0, 4, 0, done()),
            at(
                0,
                5,
                0,
                TurnEvent::TurnStarted {
                    turn_id: TurnId::from_str("t"),
                    thread_id: harw_types::ThreadId::from_str("th"),
                },
            ),
            at(0, 5, 1, answer("new")),
            at(0, 5, 2, done()),
        ];
        let mut session = scripted(before, after, head);
        let mut events = 0_usize;
        let report = tokio::time::timeout(
            Duration::from_secs(5),
            session.send_with("go", |_| events += 1),
        )
        .await??;
        assert_eq!(
            report.text.as_deref(),
            Some("new"),
            "not the replayed answer"
        );
        assert_eq!(report.status, TurnStatus::Completed);
        assert_eq!(events, 3, "started, message, finished; no replayed event");
        Ok(())
    }

    #[tokio::test]
    async fn a_prompt_queued_behind_a_running_turn_waits_for_its_own_end() -> TestResult {
        // Ein zweites Ende wird nur mitgezählt, wenn der Host `position > 0` meldete;
        // hier meldet der Port 0: das erste Ende beendet den Turn.
        let head = Cursor::default();
        let after = vec![
            at(0, 0, 0, answer("only")),
            at(0, 0, 1, done()),
            at(0, 0, 2, answer("never read")),
        ];
        let mut session = scripted(Vec::new(), after, head);
        let report = tokio::time::timeout(Duration::from_secs(5), session.send("go")).await??;
        assert_eq!(report.text.as_deref(), Some("only"));
        Ok(())
    }

    #[tokio::test]
    async fn the_turns_ahead_of_ours_are_neither_reported_nor_counted() -> TestResult {
        let head = Cursor::default();
        let after = vec![
            at(0, 0, 0, answer("ahead")),
            at(0, 0, 1, done()),
            at(0, 0, 2, answer("mine")),
            at(0, 0, 3, done()),
        ];
        let (mut session, _) = scripted_at(Vec::new(), after, head, 1);
        let mut events = 0_usize;
        let report = tokio::time::timeout(
            Duration::from_secs(5),
            session.send_with("go", |_| events += 1),
        )
        .await??;
        assert_eq!(report.text.as_deref(), Some("mine"));
        assert_eq!(events, 2, "only the own message and the own end");
        Ok(())
    }

    #[tokio::test]
    async fn a_snapshot_supplies_the_text_a_lost_position_missed() -> TestResult {
        let head = Cursor::default();
        let after = vec![
            frame(
                Cursor::default(),
                SessionFrame::Snapshot {
                    turn_id: TurnId::from_str("t"),
                    assistant_text: "partial".to_owned(),
                    reasoning_collapsed: false,
                    reasoning_text: None,
                },
            ),
            at(0, 0, 1, done()),
        ];
        let mut session = scripted(Vec::new(), after, head);
        let report = tokio::time::timeout(Duration::from_secs(5), session.send("go")).await??;
        assert_eq!(report.text.as_deref(), Some("partial"));
        Ok(())
    }

    #[tokio::test]
    async fn an_approval_that_arrived_before_the_submit_is_kept() -> TestResult {
        let head = Cursor::default();
        let waiting = frame(
            Cursor::default(),
            SessionFrame::Lagged {
                resume_from: Cursor::default(),
            },
        );
        let mut session = scripted(vec![waiting], vec![at(0, 0, 1, done())], head);
        session.drain().await?;
        assert_eq!(session.stash.len(), 1, "the frame is stashed, not dropped");
        let next = session.next_frame().await?;
        assert!(matches!(next.frame, SessionFrame::Lagged { .. }));
        assert!(session.stash.is_empty());
        Ok(())
    }

    fn successor(epoch: u64, frames: Vec<FrameEnvelope>) -> Arc<dyn SessionPort> {
        Arc::new(ScriptPort {
            queue: Arc::new(Mutex::new(frames.into())),
            after_submit: Mutex::new(Vec::new()),
            position: 0,
            detached: Arc::default(),
            attach_epoch: Some(epoch),
            files: Arc::default(),
            creates: Arc::default(),
            creates_in: Arc::default(),
            create_in_error: None,
            hang_up: None,
        })
    }

    /// Fährt einen Turn, veröffentlicht `next` beim ersten Ereignis und
    /// liefert Sitzung, Bericht und Zahl der Ereignisse.
    async fn run_across_a_move(
        first: TurnEvent,
        next: &Arc<dyn SessionPort>,
    ) -> std::result::Result<(RemoteSession, TurnReport, usize), Box<dyn std::error::Error>> {
        let head = Cursor::default();
        let mut session = scripted(Vec::new(), vec![at(0, 0, 1, first)], head);
        let (publish, link) = tokio::sync::watch::channel(Arc::clone(&session.port));
        session.link = link;
        let mut events = 0_usize;
        let report = tokio::time::timeout(
            Duration::from_secs(5),
            session.send_with("go", |_| {
                events += 1;
                if events == 1 {
                    publish.send_replace(Arc::clone(next));
                }
            }),
        )
        .await??;
        Ok((session, report, events))
    }

    #[tokio::test]
    async fn a_running_turn_moves_to_the_successor_without_counting_the_boundary_again()
    -> TestResult {
        let mut replayed = answer("first");
        if let TurnEvent::ItemAdded { turn_id, .. } = &mut replayed {
            *turn_id = TurnId::from_str("replay-0");
        }
        // The message is durable by now: the successor replays the record,
        // then the last delivered event with the grown head, then finishes.
        let next = successor(
            0,
            vec![
                at(0, 1, 0, replayed),
                at(0, 1, 1, answer("first")),
                at(0, 1, 2, done()),
            ],
        );
        let (session, report, events) = run_across_a_move(answer("first"), &next).await?;
        assert_eq!(report.status, TurnStatus::Completed);
        assert_eq!(events, 2, "one message and one end");
        assert!(Arc::ptr_eq(&session.port, &next));
        assert!(!session.may_approve, "rights only narrow");
        assert!(!session.may_control, "rights never widen");
        Ok(())
    }

    #[tokio::test]
    async fn a_tool_call_on_the_boundary_is_counted_once() -> TestResult {
        let call = || TurnEvent::ToolCallRequested {
            turn_id: TurnId::from_str("t"),
            call_id: harw_types::ToolCallId::from_str("c"),
            tool_name: "shell".to_owned(),
            arguments: serde_json::json!({}),
        };
        let next = successor(0, vec![at(0, 1, 1, call()), at(0, 1, 2, done())]);
        let (_, report, events) = run_across_a_move(call(), &next).await?;
        assert_eq!(report.tool_calls, 1);
        assert_eq!(events, 2, "one tool call and one end");
        Ok(())
    }

    #[tokio::test]
    async fn a_successor_of_another_host_epoch_changes_nothing() {
        let mut session = scripted(Vec::new(), Vec::new(), Cursor::default());
        let old = Arc::clone(&session.port);
        session.link = renewal::fixed(successor(1, Vec::new()));
        assert!(!session.follow().await);
        assert!(Arc::ptr_eq(&session.port, &old));
        assert!(session.source.is_some());
        assert!(session.may_approve);
        assert!(session.stream_end.is_none());
    }

    #[tokio::test]
    async fn detach_tells_the_host() -> TestResult {
        let (session, detached) = scripted_at(Vec::new(), Vec::new(), Cursor::default(), 0);
        session.detach().await?;
        assert!(detached.load(std::sync::atomic::Ordering::SeqCst));
        Ok(())
    }

    /// A connected client over `port`.
    fn client_over(port: Arc<dyn SessionPort>) -> RemoteHarwness {
        let hello = hello_ack();
        RemoteHarwness {
            views: views::ViewGrants::negotiated(false, &hello),
            manage: control::ManageGrants::negotiated(false, &hello),
            project_memory: project_memory::ProjectMemoryGrant::default(),
            attachment_rights: attachments::AttachmentRights::default(),
            link: renewal::fixed(port),
            origin: RemoteSource::local(),
            approvals: default_handler(),
            label: "test".to_owned(),
            compact: false,
            turn_timeout: None,
        }
    }

    /// A connected client over a port that records what it creates.
    fn creating(attach_epoch: Option<u64>) -> (RemoteHarwness, Arc<Mutex<Vec<CreateParams>>>) {
        let creates = Arc::<Mutex<Vec<CreateParams>>>::default();
        let port: Arc<dyn SessionPort> = Arc::new(ScriptPort {
            attach_epoch,
            creates: Arc::clone(&creates),
            ..ScriptPort::default()
        });
        (client_over(port), creates)
    }

    fn sent<T: Clone>(creates: &Mutex<Vec<T>>) -> std::result::Result<Vec<T>, &'static str> {
        Ok(creates.lock().map_err(|_| "creates poisoned")?.clone())
    }

    #[tokio::test]
    async fn a_fork_names_the_source_and_its_exclusive_boundary_once() -> TestResult {
        let (client, creates) = creating(Some(0));
        let source = client.session_ref(&harw_types::SessionId::from_str("s1"));
        let fork = client.fork_session(&source, "m-2", Some("Fork")).await?;
        assert_eq!(fork.id().as_str(), "created");
        assert_eq!(
            sent(&creates)?,
            [CreateParams {
                workspace: None,
                title: Some("Fork".to_owned()),
                fork_from: Some(ForkFrom {
                    session_id: harw_types::SessionId::from_str("s1"),
                    before_item: "m-2".to_owned(),
                    displayed: None,
                }),
            }]
        );
        Ok(())
    }

    #[tokio::test]
    async fn a_foreign_source_or_an_invalid_boundary_sends_nothing() -> TestResult {
        let (client, creates) = creating(Some(0));
        let foreign = RemoteSessionRef::new(SessionId::new("s1")?, RemoteSource::local());
        assert!(matches!(
            client.fork_session(&foreign, "m-2", None).await,
            Err(SdkError::ForeignSessionSource)
        ));
        let source = client.session_ref(&harw_types::SessionId::from_str("s1"));
        let long = "m".repeat(129);
        for before_item in ["", "m 2", "m\n2", "\u{e4}", long.as_str()] {
            assert!(matches!(
                client.fork_session(&source, before_item, None).await,
                Err(SdkError::InvalidInput {
                    field: "before_item",
                    ..
                })
            ));
        }
        assert!(sent(&creates)?.is_empty());
        Ok(())
    }

    #[tokio::test]
    async fn a_failed_attach_after_a_fork_returns_the_new_reference() -> TestResult {
        let (client, creates) = creating(None);
        let source = client.session_ref(&harw_types::SessionId::from_str("s1"));
        match client.fork_session(&source, "m-2", None).await {
            Err(SdkError::RemoteAttachAfterCreate { session, .. }) => {
                assert_eq!(session.id().as_str(), "created");
            }
            _ => return Err("the attach failure must carry the reference".into()),
        }
        assert_eq!(sent(&creates)?.len(), 1);
        Ok(())
    }

    #[tokio::test]
    async fn an_ordinary_create_carries_no_fork() -> TestResult {
        let (client, creates) = creating(Some(0));
        client.create_session(Some("New")).await?;
        assert_eq!(
            sent(&creates)?,
            [CreateParams {
                workspace: None,
                title: Some("New".to_owned()),
                fork_from: None,
            }]
        );
        Ok(())
    }

    type HostResult = std::result::Result<(), Box<dyn std::error::Error + Send + Sync>>;

    /// Serves `port` like a real host: HTTP upgrade, then the session protocol.
    async fn serve(
        mut io: tokio::io::DuplexStream,
        port: Arc<dyn SessionPort>,
        shutdown: tokio::sync::watch::Receiver<bool>,
    ) -> HostResult {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let mut head = Vec::new();
        while !head.ends_with(b"\r\n\r\n") {
            head.push(io.read_u8().await?);
        }
        let head = String::from_utf8(head)?;
        let mut lines = head.lines();
        let path = lines
            .next()
            .and_then(|line| line.split(' ').nth(1))
            .ok_or("request line")?;
        let mut request = hyper::Request::builder().uri(path);
        for (name, value) in lines.filter_map(|line| line.split_once(": ")) {
            request = request.header(name, value);
        }
        let response = harw_session_ws::upgrade::accept_response(&request.body(())?)?;
        let mut reply = b"HTTP/1.1 101 Switching Protocols\r\n".to_vec();
        for (name, value) in response.headers() {
            reply.extend_from_slice(name.as_str().as_bytes());
            reply.extend_from_slice(b": ");
            reply.extend_from_slice(value.as_bytes());
            reply.extend_from_slice(b"\r\n");
        }
        reply.extend_from_slice(b"\r\n");
        io.write_all(&reply).await?;
        let limits = harw_session_ws::WsLimits::default();
        let ws = harw_session_ws::WebSocketStream::from_raw_socket(
            io,
            harw_session_ws::Role::Server,
            Some(limits.tungstenite_config()),
        )
        .await;
        harw_session_ws::serve_connection(ws, port, limits, shutdown).await;
        Ok(())
    }

    /// A client whose calls cross a real session WebSocket to `port`. The
    /// connection ends when the sender of `shutdown` signals or is dropped.
    async fn wired(
        port: ScriptPort,
        shutdown: tokio::sync::watch::Receiver<bool>,
    ) -> std::result::Result<RemoteHarwness, Box<dyn std::error::Error>> {
        let (client_io, host_io) = tokio::io::duplex(64 * 1024);
        tokio::spawn(serve(host_io, Arc::new(port), shutdown));
        let connection =
            harw_session_remote::connect_io(client_io, ConnectOptions::new("test")).await?;
        Ok(client_over(Arc::new(RemotePort::new(connection))))
    }

    #[tokio::test]
    async fn a_session_in_a_project_is_one_request_with_the_key() -> TestResult {
        let (_alive, shutdown) = tokio::sync::watch::channel(false);
        let port = ScriptPort {
            attach_epoch: Some(0),
            ..ScriptPort::default()
        };
        let (creates, creates_in) = (Arc::clone(&port.creates), Arc::clone(&port.creates_in));
        let client = wired(port, shutdown).await?;
        let session = tokio::time::timeout(
            Duration::from_secs(5),
            client.create_session_in("proj-a", Some("New")),
        )
        .await??;
        assert_eq!(session.id().as_str(), "created");
        assert_eq!(
            sent(&creates_in)?,
            [CreateInParams {
                project_key: "proj-a".to_owned(),
                title: Some("New".to_owned()),
            }]
        );
        assert!(sent(&creates)?.is_empty());
        Ok(())
    }

    #[tokio::test]
    async fn a_lost_create_in_reply_is_unclear_and_never_repeated() -> TestResult {
        let (hang_up, shutdown) = tokio::sync::watch::channel(false);
        let port = ScriptPort {
            attach_epoch: Some(0),
            hang_up: Some(hang_up.clone()),
            ..ScriptPort::default()
        };
        let (creates, creates_in) = (Arc::clone(&port.creates), Arc::clone(&port.creates_in));
        let client = wired(port, shutdown).await?;
        assert!(client.source().is_local());
        let outcome = tokio::time::timeout(
            Duration::from_secs(5),
            client.create_session_in("proj-a", None),
        )
        .await?;
        assert_eq!(
            outcome.err(),
            Some(SdkError::RemoteCall(RemoteCallErrorKind::Transport))
        );
        assert_eq!(sent(&creates_in)?.len(), 1);
        assert!(sent(&creates)?.is_empty());
        Ok(())
    }

    #[tokio::test]
    async fn an_unclear_create_in_answer_differs_from_a_refusal() -> TestResult {
        for (answer, unclear) in [
            (
                PortError::Transport("x".to_owned()),
                Some(RemoteCallErrorKind::Transport),
            ),
            (
                PortError::Protocol("x".to_owned()),
                Some(RemoteCallErrorKind::Protocol),
            ),
            (PortError::Denied("x".to_owned()), None),
        ] {
            let (_alive, shutdown) = tokio::sync::watch::channel(false);
            let port = ScriptPort {
                attach_epoch: Some(0),
                create_in_error: Some(answer),
                ..ScriptPort::default()
            };
            let (creates, creates_in) = (Arc::clone(&port.creates), Arc::clone(&port.creates_in));
            let client = wired(port, shutdown).await?;
            let error = tokio::time::timeout(
                Duration::from_secs(5),
                client.create_session_in("proj-a", None),
            )
            .await?
            .err()
            .ok_or("the host did not create a session")?;
            match unclear {
                Some(kind) => assert_eq!(error, SdkError::RemoteCall(kind)),
                None => assert!(matches!(error, SdkError::Session { .. })),
            }
            assert_eq!(sent(&creates_in)?.len(), 1);
            assert!(sent(&creates)?.is_empty());
        }
        Ok(())
    }

    #[tokio::test]
    async fn an_invalid_workspace_key_sends_nothing() -> TestResult {
        let port = ScriptPort {
            attach_epoch: Some(0),
            ..ScriptPort::default()
        };
        let (creates, creates_in) = (Arc::clone(&port.creates), Arc::clone(&port.creates_in));
        let client = client_over(Arc::new(port));
        let long = "k".repeat(129);
        for workspace_key in ["", "  ", long.as_str()] {
            assert!(matches!(
                client.create_session_in(workspace_key, None).await,
                Err(SdkError::InvalidInput {
                    field: "workspace_key",
                    ..
                })
            ));
        }
        assert!(sent(&creates_in)?.is_empty());
        assert!(sent(&creates)?.is_empty());
        Ok(())
    }

    #[tokio::test]
    async fn a_failed_attach_after_create_in_returns_the_new_reference() -> TestResult {
        let port = ScriptPort::default();
        let creates_in = Arc::clone(&port.creates_in);
        let client = client_over(Arc::new(port));
        match client.create_session_in("proj-a", None).await {
            Err(SdkError::RemoteAttachAfterCreate { session, .. }) => {
                assert_eq!(session.id().as_str(), "created");
            }
            _ => return Err("the attach failure must carry the reference".into()),
        }
        assert_eq!(sent(&creates_in)?.len(), 1);
        Ok(())
    }
}

/// Restricted paired transport. Re-enroll after a connection replacement.
pub struct PairedAppPort {
    port: Arc<dyn SessionPort>,
    link: renewal::Link,
    job: harw_types::WorkId,
    session: harw_types::SessionId,
}

impl PairedAppPort {
    /// Check the pinned transport before using local enrollment state.
    ///
    /// # Errors
    /// Rejects closed or replaced renewal channels.
    pub fn current(&self) -> std::result::Result<(), PortError> {
        if self.link.has_changed().is_ok() && Arc::ptr_eq(&self.port, &renewal::current(&self.link)) {
            Ok(())
        } else {
            Err(PortError::Revoked)
        }
    }

    /// Read one bounded history page for the enrolled session.
    /// The caller still needs a verified turn mapping before projecting text.
    ///
    /// # Errors
    /// Rejects changed sessions, generations, oversized pages and renewal.
    pub async fn history(&self, params: harw_protocol::session_wire::HistoryParams)
        -> std::result::Result<Vec<FrameEnvelope>, PortError>
    {
        if params.session_id != self.session || !(1..=64).contains(&params.limit) {
            return Err(PortError::Revoked);
        }
        let limit = params.limit as usize;
        let generation = params.before.generation;
        self.current()?;
        let frames = self.port.history(params).await?;
        self.current()?;
        if frames.len() > limit || frames.iter().any(|f|
            f.session_id != self.session || f.cursor.generation != generation)
        {
            return Err(PortError::Revoked);
        }
        Ok(frames)
    }

    /// Forward only operations for the pinned work ID.
    ///
    /// # Errors
    /// Returns the transport error or revocation. Never retry mutations blindly.
    pub async fn app_adapter_job(&self, request: harw_protocol::app_adapter::Request)
        -> std::result::Result<harw_protocol::app_adapter::Reply, PortError>
    {
        if request.job() != &self.job { return Err(PortError::Revoked); }
        self.current()?;
        let reply = self.port.app_adapter_job(request).await;
        self.current()?;
        reply
    }

    /// Submit a plain message to the pinned session using the existing session RPC.
    ///
    /// # Errors
    /// Rejects attachments, forced sends, rewinds and replaced connections.
    pub async fn submit(&self, params: SubmitParams)
        -> std::result::Result<harw_protocol::session_wire::SubmitResult, PortError>
    {
        if params.session_id != self.session || params.force || params.rewind_before.is_some()
            || !params.files.is_empty() || !params.images.is_empty()
        {
            return Err(PortError::Revoked);
        }
        self.current()?;
        let reply = self.port.submit(params).await;
        self.current()?;
        reply
    }
}
