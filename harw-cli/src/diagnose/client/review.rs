//! Owner-mediated, single-use, read-only workbench handoff. No subscription,
//! capture, invitation, control surface or reconnect is exposed here.

use std::{
    path::Path,
    time::{Duration, Instant},
};

use harw_protocol::endpoint::{DiagnosticDomain, EndpointKind, EndpointRef};
use harw_types::ContentDigest;
use serde::Serialize;

use super::{CHANGED, Client, DiagnosticViewer, Endpoint, Op, Reply, SessionId};

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub(crate) enum OwnerRead {
    Status,
    Progress,
    Session { session: SessionId },
}

impl OwnerRead {
    fn request(&self) -> Op {
        match self {
            Self::Status => Op::Status,
            Self::Progress => Op::Snapshot { after: 0 },
            Self::Session { session } => Op::Inspect {
                session: session.clone(),
            },
        }
    }
}

#[derive(Clone, PartialEq, Eq, Serialize)]
pub(crate) struct AuthorizedEndpoint {
    enrollment: ContentDigest,
    pub(crate) viewer: DiagnosticViewer,
    pub(crate) target: EndpointRef,
    pub(crate) kind: EndpointKind,
    pub(crate) domain: DiagnosticDomain,
    capture_capability: bool,
    pub(crate) read: OwnerRead,
}

pub(crate) struct ReviewVisit {
    client: Client,
    handle: String,
    endpoint: Endpoint,
    pub(crate) scope: AuthorizedEndpoint,
    pub(crate) until: Instant,
}

fn deadline(start: Instant, secs: u16) -> Result<Instant, String> {
    // Descriptors expose whole seconds only. Allow for rounding and the
    // duration of the entire directory request, including the return path.
    start
        .checked_add(Duration::from_secs(u64::from(secs.saturating_sub(1))))
        .filter(|value| *value > Instant::now())
        .ok_or_else(|| CHANGED.into())
}

impl ReviewVisit {
    pub(crate) async fn open(
        home: &Path,
        alias: &str,
        handle: &str,
        read: OwnerRead,
    ) -> Result<Self, String> {
        let client = Client::connect(home, alias).await?;
        let start = Instant::now();
        let mut entries = client
            .directory()
            .await?
            .into_iter()
            .filter(|(id, _)| id == handle);
        let (handle, endpoint) = entries.next().ok_or(CHANGED)?;
        let viewer = client
            .visit
            .viewer()
            .filter(|v| v.valid())
            .cloned()
            .ok_or(CHANGED)?;
        if entries.next().is_some() || !endpoint.allows(&read.request()) {
            return Err(CHANGED.into());
        }
        let scope = AuthorizedEndpoint {
            enrollment: ContentDigest::of(client.binding.as_bytes()),
            viewer,
            target: endpoint.target.clone(),
            kind: endpoint.kind,
            domain: endpoint.domain,
            capture_capability: endpoint.allow_capture,
            read,
        };
        let until = deadline(start, endpoint.remaining_secs)?;
        Ok(Self {
            client,
            handle,
            endpoint,
            scope,
            until,
        })
    }

    pub(crate) async fn refresh(&mut self) -> Result<(), String> {
        if Instant::now() >= self.until {
            return Err(CHANGED.into());
        }
        let start = Instant::now();
        let mut entries = self
            .client
            .directory()
            .await?
            .into_iter()
            .filter(|(id, _)| id == &self.handle);
        let (_, live) = entries.next().ok_or(CHANGED)?;
        if entries.next().is_some()
            || self.client.visit.viewer() != Some(&self.scope.viewer)
            || live.target != self.scope.target
            || live.kind != self.scope.kind
            || live.domain != self.scope.domain
            || live.allow_capture != self.scope.capture_capability
            || !live.allows(&self.scope.read.request())
        {
            return Err(CHANGED.into());
        }
        self.until = self.until.min(deadline(start, live.remaining_secs)?);
        if Instant::now() >= self.until {
            return Err(CHANGED.into());
        }
        self.endpoint = live;
        Ok(())
    }

    /// The caller has consumed a single owner approval under the selected
    /// notebook lock. Never allow more than one query for this visit.
    pub(crate) async fn read_once(
        mut self,
    ) -> Result<(AuthorizedEndpoint, Instant, Reply), String> {
        if Instant::now() >= self.until {
            return Err(CHANGED.into());
        }
        let request = self.scope.read.request();
        let reply = self.client.query(&self.endpoint, request.clone()).await?;
        if !reply.valid_for(&request) {
            return Err(CHANGED.into());
        }
        self.refresh().await?;
        Ok((self.scope, self.until, reply))
    }
}
