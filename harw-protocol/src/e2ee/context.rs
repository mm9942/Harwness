//! Canonical context commitment for a sealed control frame. Its fields come
//! from independent admission policy and stay out of the public header.

use core::num::{NonZeroU32, NonZeroU64};

use harw_types::ContentDigest;

use super::SealedControlPlane;

const DOMAIN: &[u8] = b"harw:sealed-control:context:v1\0";
const MAX_LABEL_BYTES: usize = 128;

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum ControlFence<'a> {
    Unfenced,
    Owner(NonZeroU64),
    Work {
        work_id: &'a str,
        attempt: NonZeroU32,
        owner_epoch: NonZeroU64,
    },
}

/// One operation context known to both endpoints. Mint `context_id` using
/// the operating system CSPRNG and admit it outside the sealed frame.
pub struct SealedControlContext<'a> {
    pub context_id: [u8; 32],
    pub plane: SealedControlPlane,
    pub deployment: &'a str,
    pub tenant: &'a str,
    pub workspace: &'a str,
    pub channel: &'a str,
    pub operation: &'a str,
    pub sender_credential: ContentDigest,
    pub recipient_credential: ContentDigest,
    pub sender_signing_version: NonZeroU32,
    pub recipient_kem_version: NonZeroU32,
    pub grant_revision: NonZeroU64,
    pub policy_revision: NonZeroU64,
    pub fence: ControlFence<'a>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SealedContextShapeError {
    InvalidIdentity,
    InvalidSelector,
}

impl SealedControlContext<'_> {
    /// Hash the canonical scoped operation. No fallback or network lookup.
    pub fn commitment(&self) -> Result<ContentDigest, SealedContextShapeError> {
        if self.context_id == [0; 32]
            || self.sender_credential.as_bytes() == &[0; 32]
            || self.recipient_credential.as_bytes() == &[0; 32]
            || self.sender_credential == self.recipient_credential
        {
            return Err(SealedContextShapeError::InvalidSelector);
        }
        let mut bytes = Vec::from(DOMAIN);
        bytes.extend_from_slice(&self.context_id);
        bytes.push(self.plane.code());
        for label in [
            self.deployment,
            self.tenant,
            self.workspace,
            self.channel,
            self.operation,
        ] {
            append_label(&mut bytes, label)?;
        }
        bytes.extend_from_slice(self.sender_credential.as_bytes());
        bytes.extend_from_slice(self.recipient_credential.as_bytes());
        bytes.extend_from_slice(&self.sender_signing_version.get().to_be_bytes());
        bytes.extend_from_slice(&self.recipient_kem_version.get().to_be_bytes());
        bytes.extend_from_slice(&self.grant_revision.get().to_be_bytes());
        bytes.extend_from_slice(&self.policy_revision.get().to_be_bytes());
        append_fence(&mut bytes, self.fence)?;
        Ok(ContentDigest::of(&bytes))
    }
}

pub(super) fn append_fence(
    bytes: &mut Vec<u8>,
    fence: ControlFence<'_>,
) -> Result<(), SealedContextShapeError> {
    match fence {
        ControlFence::Unfenced => bytes.push(0),
        ControlFence::Owner(epoch) => {
            bytes.push(1);
            bytes.extend_from_slice(&epoch.get().to_be_bytes());
        }
        ControlFence::Work {
            work_id,
            attempt,
            owner_epoch,
        } => {
            bytes.push(2);
            append_label(bytes, work_id)?;
            bytes.extend_from_slice(&attempt.get().to_be_bytes());
            bytes.extend_from_slice(&owner_epoch.get().to_be_bytes());
        }
    }
    Ok(())
}

pub(super) fn append_label(
    bytes: &mut Vec<u8>,
    label: &str,
) -> Result<(), SealedContextShapeError> {
    if label.is_empty()
        || label.len() > MAX_LABEL_BYTES
        || label.trim() != label
        || label.chars().any(char::is_control)
    {
        return Err(SealedContextShapeError::InvalidIdentity);
    }
    let len = u8::try_from(label.len()).map_err(|_| SealedContextShapeError::InvalidIdentity)?;
    bytes.push(len);
    bytes.extend_from_slice(label.as_bytes());
    Ok(())
}
