//! Browser credentials for the registered personal assistant operation only.
//! The Unix principal is checked first. It cannot grant an Assistant session.
//! Pairing and the pinned SDK client live at the trusted composition root.

mod manage;
pub use manage::{
    GoalPriority, GrantRight, ManagedChange, ManagementCommand, MemoryLearning, MemoryRight,
    SharedPurpose, SharedRight,
};

use std::sync::{Arc, OnceLock};

use harw_operations::{OpContext, OpError, operation::OpFuture};
use hyper::{
    HeaderMap,
    header::{CONTENT_TYPE, COOKIE, HeaderValue, ORIGIN, SET_COOKIE},
};
use serde::{Deserialize, Serialize};

use crate::PeerCredentials;

pub const OPERATION: &str = "assistant.client";
pub const SESSION_SECONDS: u64 = 900;
const COOKIE_NAME: &str = "__Host-harw-assistant";

/// No tenant, sender, pin, hostname, carrier, arbitrary RPC or file path is
/// supplied by the browser. Selection handles come from this login's SDK.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AssistantRequest {
    pub selection: Option<String>,
    pub command: AssistantCommand,
}

#[derive(Deserialize)]
#[serde(tag = "action", rename_all = "snake_case", deny_unknown_fields)]
pub enum AssistantCommand {
    Login {},
    Resume {},
    /// Read-only name and unread count for the navigation. It needs the same
    /// proof as `Resume` and changes no session state.
    Summary {},
    Logout {},
    SessionContext {},
    Discover {},
    Endpoints {},
    InviteEndpoint {},
    CloseEndpoints {},
    Endpoint {
        target: String,
        operation: EndpointCommand,
    },
    Select {
        choice: String,
    },
    Refresh {},
    History {
        before: Option<String>,
    },
    HistoryPart {
        cursor: String,
    },
    MarkRead {
        head: String,
    },
    Send {
        text: String,
        head: String,
        #[serde(default)]
        recover: bool,
        /// Handles of remembered facts for this message. An older page omits them.
        #[serde(default)]
        facts: Vec<String>,
        /// Wire words of the chosen purpose and restriction. The bridge refuses
        /// every unknown one. An older page omits both.
        #[serde(default)]
        purpose: Option<String>,
        #[serde(default)]
        restriction: Option<String>,
        /// Handles of uploaded files for this message. An older page omits them.
        #[serde(default)]
        files: Vec<String>,
    },
    Receipt {
        restart: bool,
    },
    Reconnect {},
    Lifecycle {},
    ApplyLifecycle {
        review: String,
    },
    Settings {},
    ApplySettings {
        review: String,
        choice: u8,
    },
    Persona {},
    /// `recheck` names one shown setup step. The bridge refuses every other
    /// value. An older page omits it.
    Setup {
        #[serde(default)]
        recheck: Option<String>,
    },
    AssignedIncidents {},
    Notebook {
        operation: NotebookCommand,
    },
    Manage {
        operation: ManagementCommand,
    },
    OriginalQuestion {
        review: String,
    },
    Watch {
        kind: ActivityKind,
        document: String,
    },
    Activity {},
    ExportSource {},
    PreviewCycle {},
    StartCycle {
        review: String,
    },
    /// One separately mounted function. The bridge refuses a domain the host
    /// does not offer, and only that slot parses the operation. It never
    /// names an RPC method, identity or grant.
    Domain {
        domain: AssistantDomain,
        operation: serde_json::Value,
    },
}

/// Closed list of the separately mounted functions.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum AssistantDomain {
    Live,
    Notices,
    Approvals,
    WorkList,
    WorkControl,
    Sessions,
    Policy,
    ChatSettings,
    PersonaEditor,
    LearningControl,
    Proposals,
    Threads,
    Transcript,
    Attachments,
    Topics,
    Watches,
    Contact,
    Devices,
    MemoryProfile,
    Remember,
    ResultDecision,
    Provisioning,
    Teams,
    Defense,
    Projects,
    Capabilities,
}

impl AssistantDomain {
    pub const ALL: [Self; 26] = [
        Self::Live,
        Self::Notices,
        Self::Approvals,
        Self::WorkList,
        Self::WorkControl,
        Self::Sessions,
        Self::Policy,
        Self::ChatSettings,
        Self::PersonaEditor,
        Self::LearningControl,
        Self::Proposals,
        Self::Threads,
        Self::Transcript,
        Self::Attachments,
        Self::Topics,
        Self::Watches,
        Self::Contact,
        Self::Devices,
        Self::MemoryProfile,
        Self::Remember,
        Self::ResultDecision,
        Self::Provisioning,
        Self::Teams,
        Self::Defense,
        Self::Projects,
        Self::Capabilities,
    ];
}

/// Notebook requests only carry observed references or a fresh note id.
/// The authority, sharing revision and conditional write version are
/// derived from the exact access grant retained by the SDK bridge.
#[derive(Deserialize)]
#[serde(tag = "op", rename_all = "snake_case", deny_unknown_fields)]
pub enum NotebookCommand {
    List {
        query: String,
        archived: bool,
    },
    Scheduled {},
    Suggest {
        head: String,
        turn: String,
    },
    ConfirmSuggestion {
        review: String,
    },
    More {
        cursor: String,
    },
    Get {
        note: String,
    },
    /// Notes and topics that point to an open note, and where it points.
    Related {
        note: String,
    },
    Renew {},
    PreviewCreate {
        id: String,
        text: String,
    },
    PreviewSave {
        note: String,
        text: String,
    },
    PreviewDelete {
        note: String,
    },
    Save {
        review: String,
        text: String,
    },
    Delete {
        review: String,
    },
    PreviewFullCreate {
        id: String,
        content: serde_json::Value,
    },
    PreviewFull {
        note: String,
        edit: serde_json::Value,
        #[serde(default)]
        schedules: Option<String>,
    },
    ApplyFull {
        review: String,
        edit: serde_json::Value,
    },
    /// What the open note or a topic can be linked to. Continues with More.
    Targets {
        note: String,
        from: String,
        #[serde(default)]
        query: Option<String>,
        #[serde(default)]
        schedule: Option<String>,
    },
    /// Confirms a reviewed fact. Needs the code of the owner device.
    Remember {
        review: String,
    },
    Runs {
        schedule: String,
    },
    SaveRun {
        run: String,
    },
}

/// The bridge issues and owns all subscription/capture ids and cursors.
/// A browser may refer only to this visit's selected opaque handle.
#[derive(Deserialize)]
#[serde(tag = "op", rename_all = "snake_case", deny_unknown_fields)]
pub enum EndpointCommand {
    Select {},
    Poll {},
    Status {},
    Snapshot {
        reset: bool,
    },
    Subscribe {
        seconds: u16,
    },
    Unsubscribe {},
    PreviewCapture {
        seconds: u16,
    },
    StartCapture {
        review: String,
    },
    StopCapture {},
    CaptureStatus {},
    /// A phone shares exactly one chat, so it takes no session.
    Inspect {
        #[serde(default)]
        session: Option<String>,
    },
    /// The target is the row of the phone, `server` the key of the other row.
    PreviewCompare {
        server: String,
        seconds: u16,
    },
    StartCompare {
        review: String,
    },
    StopCompare {},
    /// Freeze one bundle at the source and show it completely.
    PreviewBundle {
        seconds: u16,
    },
    /// `digest` names the bundle under review.
    ExportBundle {
        digest: String,
    },
    DiscardBundle {},
}

#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ActivityKind {
    Cycle,
    WorkDriver,
}

/// Implemented by the enrolled SDK bridge. No method is available without
/// the HTTP request context installed by the Unix server.
pub trait BrowserAssistant: Send + Sync {
    fn execute<'a>(&'a self, access: &'a BrowserAccess, request: AssistantRequest) -> OpFuture<'a>;
}

/// One request only. The cookie is never included in the operation output.
pub struct AssistantHttp {
    bridge: Arc<dyn BrowserAssistant>,
    access: OnceLock<BrowserAccess>,
}

impl AssistantHttp {
    #[must_use]
    pub fn new(bridge: Arc<dyn BrowserAssistant>) -> Self {
        Self {
            bridge,
            access: OnceLock::new(),
        }
    }

    pub(crate) fn bind(
        &self,
        headers: &HeaderMap,
        peer: PeerCredentials,
        principal: &str,
        tenant: Option<&harw_types::TenantId>,
    ) -> bool {
        let Some(access) = BrowserAccess::parse(headers, peer, principal, tenant) else {
            return false;
        };
        self.access.set(access).is_ok()
    }

    pub fn invoke<'a>(&'a self, ctx: &'a OpContext, request: AssistantRequest) -> OpFuture<'a> {
        match self.access.get() {
            Some(access)
                if ctx.service::<PeerCredentials>() == Some(&access.peer)
                    && ctx.tenant() == access.tenant.as_ref() =>
            {
                self.bridge.execute(access, request)
            }
            _ => Box::pin(async { Err(OpError::NotAvailable("assistant unavailable".into())) }),
        }
    }

    pub(crate) fn finish(&self, headers: &mut HeaderMap) {
        if let Some(value) = self
            .access
            .get()
            .and_then(|access| access.response_cookie.get())
        {
            headers.insert(SET_COOKIE, value.clone());
        }
    }
}

/// Transport material is deliberately neither Debug nor Serialize.
pub struct BrowserAccess {
    pub peer: PeerCredentials,
    pub principal: String,
    pub tenant: Option<harw_types::TenantId>,
    pub origin: String,
    pub session: Option<String>,
    pub csrf: String,
    pub code: Option<String>,
    response_cookie: OnceLock<HeaderValue>,
}

fn single<'a>(headers: &'a HeaderMap, name: &str) -> Option<&'a str> {
    let mut values = headers.get_all(name).iter();
    let value = values.next()?.to_str().ok()?;
    values.next().is_none().then_some(value)
}

fn token(value: &str) -> bool {
    value.len() == 64
        && value
            .bytes()
            .all(|c| matches!(c, b'0'..=b'9' | b'a'..=b'f'))
}

/// Only the canonical HTTPS origin set during local pairing is accepted.
/// No fallback to a Host or Forwarded header, port or path prefix.
#[must_use]
pub fn valid_origin(origin: &str) -> bool {
    let Some(authority) = origin.strip_prefix("https://") else {
        return false;
    };
    if authority.len() > 260 || authority.contains('@') {
        return false;
    }
    let Ok(parsed) = authority.parse::<hyper::http::uri::Authority>() else {
        return false;
    };
    let host = parsed.host();
    let port = parsed.port_u16();
    let canonical = match port {
        Some(443 | 0) => return false,
        Some(value) => format!("{host}:{value}"),
        None => host.to_owned(),
    };
    authority == canonical
        && !host.is_empty()
        && host.is_ascii()
        && !host.bytes().any(|ch| ch.is_ascii_uppercase())
        && (host.parse::<std::net::Ipv4Addr>().is_ok()
            || host
                .strip_prefix('[')
                .and_then(|s| s.strip_suffix(']'))
                .is_some_and(|s| s.parse::<std::net::Ipv6Addr>().is_ok())
            || host.split('.').all(|label| {
                (1..=63).contains(&label.len())
                    && !label.starts_with('-')
                    && !label.ends_with('-')
                    && label
                        .bytes()
                        .all(|ch| ch.is_ascii_lowercase() || ch.is_ascii_digit() || ch == b'-')
            }))
}

impl BrowserAccess {
    fn parse(
        headers: &HeaderMap,
        peer: PeerCredentials,
        principal: &str,
        tenant: Option<&harw_types::TenantId>,
    ) -> Option<Self> {
        let origin = single(headers, ORIGIN.as_str())?;
        let csrf = single(headers, "x-harw-assistant-csrf")?;
        if !valid_origin(origin)
            || (!token(csrf) && csrf != "bootstrap")
            || single(headers, CONTENT_TYPE.as_str())? != "application/json"
            || single(headers, "sec-fetch-site")? != "same-origin"
        {
            return None;
        }
        let code = if headers.contains_key("x-harw-assistant-code") {
            let code = single(headers, "x-harw-assistant-code")?;
            if !token(code) {
                return None;
            }
            Some(code.to_owned())
        } else {
            None
        };
        let mut session = None;
        for cookie in headers.get_all(COOKIE).iter() {
            for pair in cookie.to_str().ok()?.split(';') {
                let Some((name, value)) = pair.trim().split_once('=') else {
                    continue;
                };
                if name == COOKIE_NAME
                    && (!token(value) || session.replace(value.to_owned()).is_some())
                {
                    return None;
                }
            }
        }
        Some(Self {
            peer,
            principal: principal.to_owned(),
            tenant: tenant.cloned(),
            origin: origin.to_owned(),
            csrf: csrf.to_owned(),
            session,
            code,
            response_cookie: OnceLock::new(),
        })
    }

    /// Enforce a host-only, HttpOnly cookie independent of the application.
    pub fn issue(&self, session: &str) -> Result<(), OpError> {
        if !token(session) {
            return Err(OpError::Execution("assistant unavailable".into()));
        }
        self.cookie(session, SESSION_SECONDS)
    }

    pub fn clear(&self) -> Result<(), OpError> {
        self.cookie("", 0)
    }

    fn cookie(&self, session: &str, seconds: u64) -> Result<(), OpError> {
        let invalid = || OpError::Execution("assistant unavailable".into());
        let mut value = HeaderValue::from_str(&format!(
            "{COOKIE_NAME}={session}; Path=/; Max-Age={seconds}; Secure; HttpOnly; SameSite=Strict"
        ))
        .map_err(|_| invalid())?;
        value.set_sensitive(true);
        self.response_cookie.set(value).map_err(|_| invalid())
    }
}

#[cfg(test)]
mod tests;

#[cfg(test)]
mod domain_tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn a_domain_command_names_one_known_function() -> serde_json::Result<()> {
        let mut names = std::collections::BTreeSet::new();
        for expected in AssistantDomain::ALL {
            let name = serde_json::to_value(expected)?;
            let request = json!({"action":"domain","domain":name,"operation":{"op":"open"}});
            let command: AssistantCommand = serde_json::from_value(request)?;
            assert!(
                matches!(command, AssistantCommand::Domain { domain, operation }
                if domain == expected && operation == json!({"op":"open"}))
            );
            assert!(names.insert(name.to_string()), "{name}");
        }
        for value in [
            json!({"action":"domain","domain":"rpc","operation":{"op":"open"}}),
            json!({"action":"domain","domain":"notices"}),
            json!({"action":"domain","operation":{"op":"open"}}),
            json!({"action":"domain","domain":"notices","operation":{},"method":"session.send"}),
        ] {
            assert!(serde_json::from_value::<AssistantCommand>(value).is_err());
        }
        Ok(())
    }
}
