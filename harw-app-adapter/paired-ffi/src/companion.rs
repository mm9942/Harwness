//! Companion attribution over the already authenticated mobile visit.
//! Only the protected installation service signs. No FFI constructor,
//! transport-key access, generic signing endpoint or fallback.
use super::*;
use aws_lc_rs::signature::{ML_DSA_65, UnparsedPublicKey};
use harw_node_transport::{ML_DSA_65_SIGNATURE_LEN, SignFuture, node_key_fingerprint};
use harw_protocol::{SessionPort, app_adapter::companion::{self as wire, Call, Response}};
use harw_session_remote::RemotePort;
use registry::{ApprovedAction, Association, BoundDecision, Decision};
use std::{collections::BTreeSet, time::{Duration, Instant}};

/// Authenticated owner-issued attachment read independently of local caller
/// inspection. This is never obtained by decoding a client request.
pub struct Attachment {
    pub association: [u8; 32],
    pub decision: Decision,
    pub public_key: Vec<u8>,
}

/// The installation service must validate the live Binder transaction,
/// installation, foreground decision and cancellation before signing.
/// Its protected key must only sign a validated installation challenge.
/// No signer, nonce or transcript is exported to Kotlin or a model.
pub trait InstallationService: Send + Sync {
    fn current(&self, binding: &[u8; 32]) -> Option<Attachment>;
    fn sign<'a>(&'a self, proof: &'a InstallationChallenge<'a>) -> SignFuture<'a>;
}

/// No public constructor. Verify the action at the installation boundary
/// before the independently enrolled signing role uses these exact bytes.
pub struct InstallationChallenge<'a> {
    decision: &'a Decision,
    request: &'a Request,
    nonce: [u8; 32],
    association: [u8; 32],
    transcript: Vec<u8>,
}

impl InstallationChallenge<'_> {
    pub fn decision(&self) -> &Decision { self.decision }
    pub fn request(&self) -> &Request { self.request }
    pub fn nonce(&self) -> [u8; 32] { self.nonce }
    pub fn association(&self) -> [u8; 32] { self.association }
    pub fn transcript(&self) -> &[u8] { &self.transcript }
}

impl Association {
    pub fn companion_commitment(&self) -> Option<[u8; 32]> {
        let i = &self.installation;
        let c = &self.caller;
        wire::Association {
            gateway: i.gateway.clone(), gateway_key: i.gateway_key, profile: i.profile.clone(),
            host_epoch: i.host_epoch, tenant: i.tenant.clone(), user: self.user.clone(),
            member_node: self.member_node.as_str().to_owned(), member_key: self.member_key,
            device: i.device.clone(), membership_revision: i.membership_revision,
            package: c.package.clone(), uid: c.uid, android_user: c.android_user,
            instance: c.instance, current_certificate: c.current_certificate, signer: i.signer,
            installation_key: i.installation_key, partition: i.partition, revision: self.revision,
            intent_pin: self.intent_pin, recipient_pin: self.recipient_pin,
        }.commitment()
    }
}

// Request deliberately has no Clone implementation. Keep this match
// exhaustive so every new action requires an explicit capability decision.
fn approved_copy(action: &ApprovedAction, request: &Request) -> Option<Request> {
    let ApprovedAction::Job { first_issue, rights, .. } = action else { return None; };
    let job = request.job().clone();
    match request {
        Request::Submit { .. } => first_issue.then_some(Request::Submit { job }),
        Request::Status { .. } => Some(Request::Status { job }),
        Request::Result { .. } => rights.result.then_some(Request::Result { job }),
        Request::Cancel { revision, .. } => (rights.cancel && *revision != 0)
            .then_some(Request::Cancel { job, revision: *revision }),
        Request::Pause { revision, .. } => (rights.pause && *revision != 0)
            .then_some(Request::Pause { job, revision: *revision }),
        Request::Resume { revision, .. } => (rights.resume && *revision != 0)
            .then_some(Request::Resume { job, revision: *revision }),
        Request::Resolve { epoch, digest, .. } =>
            (rights.result && rights.resolve && *epoch != 0 && *digest != [0; 32])
            .then_some(Request::Resolve { job, epoch: *epoch, digest: *digest }),
    }
}

pub(super) struct Attribution {
    service: Arc<dyn InstallationService>,
    active: Mutex<BTreeSet<String>>,
}

struct Pending<'a>(&'a Attribution, String);
impl Drop for Pending<'_> {
    fn drop(&mut self) {
        if let Ok(mut active) = self.0.active.lock() { active.remove(&self.1); }
    }
}

impl Attribution {
    pub(super) fn new(service: Arc<dyn InstallationService>) -> Self {
        Self { service, active: Mutex::new(BTreeSet::new()) }
    }

    pub(super) fn matches(&self, d: &Decision) -> bool {
        self.attachment(d).is_some()
    }

    pub(super) fn attachment(&self, d: &Decision) -> Option<Attachment> {
        let ApprovedAction::Job { .. } = &d.action else { return None; };
        let a = self.service.current(&d.issued.binding)?;
        (d.association.companion_commitment()? == a.association && &a.decision == d
            && node_key_fingerprint(&a.public_key)? == d.issued.installation.installation_key)
            .then_some(a)
    }

    pub(super) async fn call(&self, port: &RemotePort, lease: &node::Lease,
        grant: &BoundDecision, page: Option<&PageApproval>, request: Request)
        -> Result<Reply, PortError> {
        let decision = grant.expected();
        if &decision.issued.job != request.job() { return Err(PortError::Revoked); }
        let copy = approved_copy(&decision.action, &request).ok_or(PortError::Revoked)?;
        let binding = decision.issued.binding;
        let association = decision.association.companion_commitment().ok_or(PortError::Revoked)?;
        let deadline = Instant::now() + Duration::from_secs(30);
        let current = || {
            if !lease.current() || !grant.current() || page.is_some_and(|p| !p.current())
                || Instant::now() >= deadline { return Err(PortError::Revoked); }
            let a = self.service.current(&binding).ok_or(PortError::Revoked)?;
            if a.association != association || &a.decision != decision
                || node_key_fingerprint(&a.public_key) != Some(decision.issued.installation.installation_key)
                || !lease.current() || Instant::now() >= deadline { return Err(PortError::Revoked); }
            Ok(a.public_key)
        };
        let public = current()?;
        let job = request.job().as_str().to_owned();
        if !self.active.lock().map_err(|_| PortError::Revoked)?.insert(job.clone()) {
            return Err(PortError::Protocol("pending companion action".into()));
        }
        let _pending = Pending(self, job);
        let Response::Challenge { nonce } = port.app_adapter_companion(Call::Challenge {
            association, binding, request: copy,
        }).await? else { return Err(PortError::Revoked); };
        let transcript = wire::transcript(association, binding, &request, nonce)
            .ok_or(PortError::Revoked)?;
        let proof = InstallationChallenge {
            decision, request: &request, nonce, association, transcript,
        };
        if current()? != public { return Err(PortError::Revoked); }
        let signature = self.service.sign(&proof).await.map_err(|_| PortError::Revoked)?;
        if signature.len() != ML_DSA_65_SIGNATURE_LEN { return Err(PortError::Revoked); }
        UnparsedPublicKey::new(&ML_DSA_65, public.as_slice())
            .verify(proof.transcript(), &signature).map_err(|_| PortError::Revoked)?;
        if current()? != public { return Err(PortError::Revoked); }
        let Response::Completed { reply } = port.app_adapter_companion(Call::Prove {
            association, binding, request, nonce, signature,
        }).await? else { return Err(PortError::Revoked); };
        if current()? != public { return Err(PortError::Revoked); }
        Ok(reply)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use node::JobPermissions;

    #[test]
    fn effective_rights_and_exact_parameters_are_preserved() {
        let job = WorkId::new();
        let action = ApprovedAction::Job {
            first_issue: false, page: None,
            rights: JobPermissions { result: true, resolve: true, cancel: true, ..Default::default() },
        };
        assert!(approved_copy(&action, &Request::Submit { job: job.clone() }).is_none());
        assert!(approved_copy(&action, &Request::Pause { job: job.clone(), revision: 1 }).is_none());
        assert!(approved_copy(&action, &Request::Cancel { job: job.clone(), revision: 0 }).is_none());
        let request = Request::Resolve { job, epoch: 42, digest: [8; 32] };
        let copy = approved_copy(&action, &request).unwrap();
        assert_eq!(wire::transcript([1; 32], [2; 32], &request, [3; 32]),
                   wire::transcript([1; 32], [2; 32], &copy, [3; 32]));
    }
}
