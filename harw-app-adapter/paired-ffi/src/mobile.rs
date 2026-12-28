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
        if !registry.permits_mobile(&installation, local)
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

    /// Native-only pre-job source transfer on this exact live enrolled
    /// MobileVisit, independent of the job registry/approval. The protected
    /// owner supplies a current one-use disclosure service, not a generic
    /// signer. No reconnect, retry, plaintext RPC, or provider execution.
    #[cfg(feature = "companion")]
    pub async fn send_browser_offer(
        &self,visit:[u8;32],
        source:harw_protocol::app_adapter::page::offer::BrowserSourceOffer,
        service:Arc<dyn crate::offer::BrowserOfferService>,
    )->Result<[u8;32],PortError>{
        use harw_protocol::app_adapter::page::offer_transport::{OfferCall,OfferReply};
        let port=self.live()?;
        let association=self.registry.offer_association().ok_or(PortError::Revoked)?;
        let claimed=crate::offer::OfferPermit::pin(association,visit,&source,service)?.claim()?;
        let live=||{
            claimed.current() && self.live().is_ok_and(|active|Arc::ptr_eq(&active,&port))
        };
        let mut pending=std::pin::pin!(async{
            tokio::select!{
                biased;
                _=self.stop.cancelled()=>Err(PortError::Revoked),
                _=tokio::time::sleep_until(claimed.deadline().into())=>Err(PortError::Revoked),
                result=async{
                    if !live(){return Err(PortError::Revoked);}
                    let OfferReply::Challenge{challenge}=port.app_browser_offer(OfferCall::Challenge{visit}).await?
                        else{return Err(PortError::Revoked);};
                    if !live(){return Err(PortError::Revoked);}
                    let signed=claimed.seal_signed(challenge,&source).await?;
                    let wire=signed.encode().ok_or(PortError::Revoked)?;
                    let expected=blake3::derive_key("harwness.browser-offer.queued.v1",&wire);
                    if !live(){return Err(PortError::Revoked);}
                    let OfferReply::Accepted{receipt}=port.app_browser_offer(OfferCall::Submit{visit,wire}).await?
                        else{return Err(PortError::Revoked);};
                    if receipt!=expected||!live(){return Err(PortError::Revoked);}
                    Ok(receipt)
                }=>result,
            }
        });
        let result=poll_fn(|cx|{
            let _entered=self.runtime.enter();
            if !live(){return std::task::Poll::Ready(Err(PortError::Revoked));}
            pending.as_mut().poll(cx)
        }).await;
        if !live(){return Err(PortError::Revoked);}
        result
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
}

pub(super) enum PairedAppPort {
    Sdk(Arc<harwness_sdk::PairedAppPort>, BoundDecision, Handle, CancellationToken),
    Mobile(Arc<MobileVisit>, WorkId, SessionId, BoundDecision),
}

impl PairedAppPort {
    // Enter the existing owner reactor per foreign poll. No detached work
    // or reconnect on cancellation, timeout, changed grant or carrier.
    async fn bounded<T>(&self, lease: &node::Lease, page: Option<&PageApproval>,
        call: impl Future<Output = Result<T, PortError>>) -> Result<T, PortError> {
        // The carrier can remain healthy after local revocation. Check the
        // exact lease on every wake, including before the first send. Scope
        // the observation fence to submit/resolve, never to cancellation.
        let live = || {
            if !lease.for_port(self) || page.is_some_and(|p| !p.current()) {
                return Err(PortError::Revoked);
            }
            Ok(())
        };
        let (runtime, stop) = match self {
            Self::Sdk(_, _, runtime, stop) => (runtime, stop),
            Self::Mobile(v, ..) => (&v.runtime, &v.stop),
        };
        let mut pending = std::pin::pin!(async {
            tokio::select! {
                biased;
                _ = stop.cancelled() => Err(PortError::Revoked),
                _ = lease.cancel.cancelled() => Err(PortError::Revoked),
                _ = tokio::time::sleep_until(lease.deadline.into()) => Err(PortError::Revoked),
                result = tokio::time::timeout(Duration::from_secs(30), call) =>
                    result.map_err(|_| PortError::Protocol("paired outcome unknown".into()))?,
            }
        });
        let reply = poll_fn(|cx| {
            let _entered = runtime.enter();
            match live() {
                Ok(()) => pending.as_mut().poll(cx),
                Err(e) => std::task::Poll::Ready(Err(e)),
            }
        }).await;
        live()?;
        reply
    }

    pub(super) fn current(&self) -> Result<(), PortError> {
        match self {
            Self::Sdk(p, g, _, stop) if !stop.is_cancelled() && g.current() => p.current(),
            Self::Sdk(..) => Err(PortError::Revoked),
            Self::Mobile(v, _, _, g) if g.current() => v.live().map(drop),
            Self::Mobile(..) => Err(PortError::Revoked),
        }
    }

    pub(super) async fn app_adapter_job(&self, lease: &node::Lease, page: Option<&PageApproval>, r: Request) -> Result<Reply, PortError> {
        match self {
            Self::Sdk(p, ..) => self.bounded(lease, page, p.app_adapter_job(r)).await,
            Self::Mobile(v, j, _, _decision) if r.job() == j => {
                let p = v.live()?;
                #[cfg(feature = "companion")]
                if let Some(service) = v.registry.companion.get() {
                    return self.bounded(lease, page,
                        service.call(p.as_ref(), lease, _decision, page, r)).await;
                }
                if !v.registry.dedicated_installation(&v.installation) {
                    return Err(PortError::Revoked);
                }
                self.bounded(lease, page, p.app_adapter_job(r)).await
            }
            _ => Err(PortError::Revoked),
        }
    }

    pub(super) fn permits_message(&self, session: &SessionId, head: &Cursor,
        key: &str, text: &str) -> bool {
        let decision = match self {
            Self::Sdk(_, decision, ..) | Self::Mobile(_, _, _, decision) => decision,
        };
        decision.permits_message(session, head, key, text)
    }

    pub(super) async fn submit(&self, lease: &node::Lease, r: SubmitParams) -> Result<SubmitResult, PortError> {
        if r.force || r.rewind_before.is_some() || !r.files.is_empty() || !r.images.is_empty()
            || !self.permits_message(&r.session_id, &r.expect_head, &r.client_msg_id, &r.text)
        { return Err(PortError::Revoked); }
        match self {
            Self::Sdk(p, ..) => self.bounded(lease, None, p.submit(r)).await,
            Self::Mobile(v, _, s, _) if &r.session_id == s && v.registry.dedicated_installation(&v.installation) => {
                let p = v.live()?;
                if !p.connection().hello_ack().granted.steer { return Err(PortError::Revoked); }
                self.bounded(lease, None, p.submit(r)).await
            }
            _ => Err(PortError::Revoked),
        }
    }

    pub(super) async fn history(&self, lease: &node::Lease, r: HistoryParams) -> Result<Vec<FrameEnvelope>, PortError> {
        match self {
            Self::Sdk(p, ..) => self.bounded(lease, None, p.history(r)).await,
            Self::Mobile(v, _, s, _) if &r.session_id == s && v.registry.dedicated_installation(&v.installation)
                && (1..=32).contains(&r.limit) => {
                let p = v.live()?;
                if !p.connection().hello_ack().granted.observe { return Err(PortError::Revoked); }
                let limit = r.limit as usize;
                let generation = r.before.generation;
                let frames = self.bounded(lease, None, p.history(r)).await?;
                if frames.len() > limit || frames.iter().any(|f|
                    &f.session_id != s || f.cursor.generation != generation)
                { return Err(PortError::Revoked); }
                Ok(frames)
            }
            _ => Err(PortError::Revoked),
        }
    }
}
