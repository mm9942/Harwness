//! Native visit pin. No foreign constructor and no port getter.
use super::*;
use harw_protocol::{SessionPort, session_wire::{FrameEnvelope, HistoryParams}};
use harw_node_transport::{LocalNode, node_key_fingerprint};
use registry::{BoundDecision, CallerRegistry};
use harw_session_remote::RemotePort;
use harwness_sdk::ConnectionProfile;
use std::{future::{Future, poll_fn}, sync::Weak, time::Duration};
use tokio::runtime::Handle;
use tokio_util::sync::CancellationToken;

pub struct MobileVisit {
    pub(super) registry: Arc<CallerRegistry>,
    port: Weak<RemotePort>,
    stop: CancellationToken,
    runtime: Handle,
    installation: node::Installation,
    current_link: Box<dyn Fn(&node::Installation) -> Option<Arc<RemotePort>> + Send + Sync>,
}

impl MobileVisit {
    /// Borrow the same enrolled signer and authenticated profile used to
    /// create this link. The registry pins the current owner membership.
    /// No private key or signer is retained by the adapter.
    /// Resolver must upgrade a weak Link, check exact active Link pointer,
    /// profile epoch and live installation under owner state, or return None.
    pub fn capture(port: &Arc<RemotePort>, stop: CancellationToken, runtime: Handle,
                   installation: node::Installation, local: &LocalNode,
                   registry: Arc<CallerRegistry>, profile: &ConnectionProfile,
                   current_link: impl Fn(&node::Installation) -> Option<Arc<RemotePort>>
                       + Send + Sync + 'static) -> Option<Arc<Self>> {
        if !registry.dedicated(&installation, local)
            || profile.node_id() != installation.gateway.as_str()
            || node_key_fingerprint(profile.public_key())? != installation.gateway_key
            || installation.gateway_key == installation.installation_key
        {
            return None;
        }
        let visit = Arc::new(Self { registry, port: Arc::downgrade(port), stop, runtime,
            installation, current_link: Box::new(current_link) });
        visit.live().ok()?;
        Some(visit)
    }

    pub(super) fn matches(&self, i: &node::Installation) -> bool {
        i == &self.installation && self.live().is_ok()
    }

    fn live(&self) -> Result<Arc<RemotePort>, PortError> {
        let p = self.port.upgrade().ok_or(PortError::Revoked)?;
        let c = p.connection();
        if self.stop.is_cancelled() || !self.registry.current() || c.peer_revoked() || c.route_retired() || c.superseded()
            || c.authenticated_node().map(|n| n.as_str()) != Some(self.installation.gateway.as_str())
            || c.hello_ack().host_epoch != self.installation.host_epoch
            || !(self.current_link)(&self.installation).is_some_and(|active| Arc::ptr_eq(&active, &p))
        { return Err(PortError::Revoked); }
        c.check_session_link(Duration::from_secs(90))?;
        Ok(p)
    }

    // Enter the owner's reactor for each foreign poll. Dropping this future
    // drops the call too. Never leave a detached task or retry a write.
    async fn bounded<T>(&self, grant: &BoundDecision, call: impl Future<Output = Result<T, PortError>>) -> Result<T, PortError> {
        let mut pending = std::pin::pin!(async {
            tokio::select! {
                biased;
                _ = self.stop.cancelled() => Err(PortError::Revoked),
                result = tokio::time::timeout(Duration::from_secs(30), call) =>
                    result.map_err(|_| PortError::Protocol("paired outcome unknown".into()))?,
            }
        });
        let reply = poll_fn(|cx| {
            let _entered = self.runtime.enter();
            if !grant.current() { return std::task::Poll::Ready(Err(PortError::Revoked)); }
            match self.live() {
                Ok(_) => pending.as_mut().poll(cx),
                Err(e) => std::task::Poll::Ready(Err(e)),
            }
        }).await;
        self.live()?;
        if !grant.current() { return Err(PortError::Revoked); }
        reply
    }
}

pub(super) enum PairedAppPort {
    Sdk(harwness_sdk::PairedAppPort),
    Mobile(Arc<MobileVisit>, WorkId, SessionId, BoundDecision),
}

impl PairedAppPort {
    pub(super) fn current(&self) -> Result<(), PortError> {
        match self {
            Self::Sdk(p) => p.current(),
            Self::Mobile(v, _, _, g) if g.current() => v.live().map(drop),
            Self::Mobile(..) => Err(PortError::Revoked),
        }
    }

    pub(super) async fn app_adapter_job(&self, r: Request) -> Result<Reply, PortError> {
        match self {
            Self::Sdk(p) => p.app_adapter_job(r).await,
            Self::Mobile(v, j, _, g) if r.job() == j => {
                let p = v.live()?;
                v.bounded(g, p.app_adapter_job(r)).await
            }
            _ => Err(PortError::Revoked),
        }
    }

    pub(super) async fn submit(&self, r: SubmitParams) -> Result<SubmitResult, PortError> {
        match self {
            Self::Sdk(p) => p.submit(r).await,
            Self::Mobile(v, _, s, g) if &r.session_id == s && !r.force && r.rewind_before.is_none()
                && r.files.is_empty() && r.images.is_empty() => {
                let p = v.live()?;
                if !p.connection().hello_ack().granted.steer { return Err(PortError::Revoked); }
                v.bounded(g, p.submit(r)).await
            }
            _ => Err(PortError::Revoked),
        }
    }

    pub(super) async fn history(&self, r: HistoryParams) -> Result<Vec<FrameEnvelope>, PortError> {
        match self {
            Self::Sdk(p) => p.history(r).await,
            Self::Mobile(v, _, s, g) if &r.session_id == s && (1..=32).contains(&r.limit) => {
                let p = v.live()?;
                if !p.connection().hello_ack().granted.observe { return Err(PortError::Revoked); }
                let limit = r.limit as usize;
                let generation = r.before.generation;
                let frames = v.bounded(g, p.history(r)).await?;
                if frames.len() > limit || frames.iter().any(|f|
                    &f.session_id != s || f.cursor.generation != generation)
                { return Err(PortError::Revoked); }
                Ok(frames)
            }
            _ => Err(PortError::Revoked),
        }
    }
}
