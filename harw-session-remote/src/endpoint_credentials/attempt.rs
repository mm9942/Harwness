//! Per-stream, role-specific endpoint proofs for scoped Internal operations.
//! Neither endpoint trusts a node key as proof of the runtime signing key.
use aws_lc_rs::signature::UnparsedPublicKey;
use harw_node_transport::OwnerProcessChannelBinding;
use harw_protocol::{
    e2ee::{SEALED_CONTROL_SIGNATURE_BYTES, SealedControlPlane},
    internal_probe::runtime::{Reply, Request, Signed},
};

use super::{
    EndpointRole, EndpointUse, ML_DSA_65, SealedMessageSigner, VerifiedEndpointCredential,
};

/// Both enrollments come from the same current locally installed policy.
/// They are verified for Direct separately from sealed control rights.
pub struct AttemptEndpoints<'a> {
    pub runtime: &'a VerifiedEndpointCredential<'a>,
    pub owner: &'a VerifiedEndpointCredential<'a>,
    pub signer: &'a SealedMessageSigner,
}

impl AttemptEndpoints<'_> {
    fn transcript(
        &self,
        binding: &OwnerProcessChannelBinding,
        now: u64,
        dialer: bool,
        response: bool,
        request: &Request,
        payload: &[u8],
    ) -> Option<Vec<u8>> {
        let runtime = self.runtime.credential();
        let owner = self.owner.credential();
        let (peer, local) = if dialer {
            (self.owner, self.runtime)
        } else {
            (self.runtime, self.owner)
        };
        if !binding.is_live()
            || binding.is_dialer() != dialer
            || self.runtime.purpose != EndpointUse::Direct
            || self.owner.purpose != EndpointUse::Direct
            || runtime.plane != SealedControlPlane::AgentInternal
            || owner.plane != runtime.plane
            || runtime.deployment != owner.deployment
            || runtime.tenant != owner.tenant
            || !matches!((&runtime.role, &owner.role),
                (EndpointRole::Runtime { owner_epoch, .. }, EndpointRole::Owner { epoch }) if owner_epoch == epoch)
            || runtime.node_id == owner.node_id
            || runtime.transport_fingerprint == owner.transport_fingerprint
            || runtime.signing_public_key == owner.signing_public_key
            || !self.signer.matches_direct(local)
            || now < local.credential().not_before_ms
            || now >= local.valid_until_ms()
            || now >= request.valid_until_ms.get()
        {
            return None;
        }
        peer.check_live_direct(binding, now).ok()?;
        let exporter = binding.export_for_peer(&binding.peer().node_id)?;
        let mut bytes = b"harw.agent-internal.endpoint-proof/v1\0".to_vec();
        bytes.push(u8::from(response));
        bytes.extend_from_slice(self.runtime.digest.as_bytes());
        bytes.extend_from_slice(self.owner.digest.as_bytes());
        bytes.extend_from_slice(&exporter);
        bytes.extend_from_slice(payload);
        Some(bytes)
    }

    pub fn sign_request(
        &self,
        binding: &OwnerProcessChannelBinding,
        now: u64,
        request: Request,
    ) -> Option<Signed<Request>> {
        let body = serde_json::to_vec(&request).ok()?;
        let transcript = self.transcript(binding, now, true, false, &request, &body)?;
        let signature = Box::new(self.signer.sign(&transcript).ok()?);
        Some(Signed {
            payload: request,
            signature,
        })
    }

    #[must_use]
    pub fn verifies_request(
        &self,
        binding: &OwnerProcessChannelBinding,
        now: u64,
        request: &Signed<Request>,
    ) -> bool {
        let Ok(body) = serde_json::to_vec(&request.payload) else {
            return false;
        };
        let Some(transcript) = self.transcript(binding, now, false, false, &request.payload, &body)
        else {
            return false;
        };
        verifies(self.runtime, &transcript, &request.signature) && binding.is_live()
    }

    pub fn sign_reply(
        &self,
        binding: &OwnerProcessChannelBinding,
        now: u64,
        reply: Reply,
    ) -> Option<Signed<Reply>> {
        if !reply.matches(&reply.request) {
            return None;
        }
        let body = serde_json::to_vec(&reply).ok()?;
        let transcript = self.transcript(binding, now, false, true, &reply.request, &body)?;
        let signature = Box::new(self.signer.sign(&transcript).ok()?);
        Some(Signed {
            payload: reply,
            signature,
        })
    }

    #[must_use]
    pub fn verifies_reply(
        &self,
        binding: &OwnerProcessChannelBinding,
        now: u64,
        request: &Request,
        reply: &Signed<Reply>,
    ) -> bool {
        if !reply.payload.matches(request) {
            return false;
        }
        let Ok(body) = serde_json::to_vec(&reply.payload) else {
            return false;
        };
        let Some(transcript) = self.transcript(binding, now, true, true, request, &body) else {
            return false;
        };
        verifies(self.owner, &transcript, &reply.signature) && binding.is_live()
    }
}

fn verifies(
    credential: &VerifiedEndpointCredential<'_>,
    transcript: &[u8],
    signature: &[u8; SEALED_CONTROL_SIGNATURE_BYTES],
) -> bool {
    UnparsedPublicKey::new(&ML_DSA_65, &credential.credential().signing_public_key)
        .verify(transcript, signature)
        .is_ok()
}
