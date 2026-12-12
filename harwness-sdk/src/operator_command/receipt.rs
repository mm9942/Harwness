//! Saved receipts bind to logical identities and pins across connector lifetimes.

use std::sync::Arc;

use harw_types::NodeId;

use super::{OperatorCommandError, remote};

const VERSION: &str = "command1";
const MAX_TARGET_NODE_BYTES: usize = 128;
const MAX_CALLER_NODE_BYTES: usize = 64;
const MAX_TOKEN_BYTES: usize =
    VERSION.len() + 6 + MAX_TARGET_NODE_BYTES + MAX_CALLER_NODE_BYTES + 3 * 64 + 32;

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct ReceiptSource {
    target_node: NodeId,
    target_key: [u8; 32],
    caller_node: NodeId,
    caller_key: [u8; 32],
}

impl ReceiptSource {
    pub(crate) fn new(
        target_node: &str,
        target_key: [u8; 32],
        caller_node: &str,
        caller_key: [u8; 32],
    ) -> Result<Self, OperatorCommandError> {
        if target_key == [0; 32] || caller_key == [0; 32] || caller_node.starts_with('.') {
            return Err(OperatorCommandError::Invalid);
        }
        Ok(Self {
            target_node: parse_node(target_node, MAX_TARGET_NODE_BYTES)?,
            target_key,
            caller_node: parse_node(caller_node, MAX_CALLER_NODE_BYTES)?,
            caller_key,
        })
    }
}

/// Opaque reference for reconciling one command with the original authenticated source.
/// The reference carries no authorization to retrieve results or cancel execution.
#[derive(Clone, Debug)]
pub struct OperatorCommandReceipt {
    wire: remote::Receipt,
    source: Arc<ReceiptSource>,
}

impl OperatorCommandReceipt {
    pub(super) fn new(wire: remote::Receipt, source: Arc<ReceiptSource>) -> Self {
        Self { wire, source }
    }

    /// Serialize the receipt together with its original node, server pin, and caller credential.
    /// Keep this value when a submission or cancellation reply is lost.
    #[must_use]
    pub fn token(&self) -> String {
        format!(
            "{VERSION}:{}:{}:{}:{}:{}",
            self.source.target_node,
            hex::encode(self.source.target_key),
            self.source.caller_node,
            hex::encode(self.source.caller_key),
            self.wire.token(),
        )
    }

    /// Restore a source-bound receipt saved by `OperatorCommandReceipt::token`.
    /// A later operation requires the same logical node and both original keys.
    pub fn parse(token: &str) -> Result<Self, OperatorCommandError> {
        use OperatorCommandError::Invalid;

        if token.len() > MAX_TOKEN_BYTES {
            return Err(Invalid);
        }
        let mut fields = token.splitn(6, ':');
        if fields.next() != Some(VERSION) {
            return Err(Invalid);
        }
        let target = fields.next().ok_or(Invalid)?;
        let target_key = fingerprint(fields.next().ok_or(Invalid)?)?;
        let caller = fields.next().ok_or(Invalid)?;
        let caller_key = fingerprint(fields.next().ok_or(Invalid)?)?;
        let wire = remote::Receipt::parse(fields.next().ok_or(Invalid)?).map_err(|_| Invalid)?;
        let source = ReceiptSource::new(target, target_key, caller, caller_key)?;
        Ok(Self::new(wire, Arc::new(source)))
    }

    pub(super) fn require_source(
        &self,
        source: &ReceiptSource,
    ) -> Result<(), OperatorCommandError> {
        (self.source.as_ref() == source)
            .then_some(())
            .ok_or(OperatorCommandError::ForeignSource)
    }

    pub(super) fn wire(&self) -> &remote::Receipt {
        &self.wire
    }

    /// Internal platform composition for a known C1 carrier. The caller must
    /// supply the independently verified connection source, not wire claims.
    #[cfg(feature = "operator-command-shared-carrier")]
    #[doc(hidden)]
    pub fn bind_wire_token(
        token: &str,
        target_node: &str,
        target_key: [u8; 32],
        caller_node: &str,
        caller_key: [u8; 32],
    ) -> Result<Self, OperatorCommandError> {
        let wire = remote::Receipt::parse(token).map_err(|_| OperatorCommandError::Invalid)?;
        let source = ReceiptSource::new(target_node, target_key, caller_node, caller_key)?;
        Ok(Self::new(wire, Arc::new(source)))
    }

    /// Recover the existing C1 token only on its original confirmed source.
    #[cfg(feature = "operator-command-shared-carrier")]
    #[doc(hidden)]
    pub fn wire_token_for_source(
        &self,
        target_node: &str,
        target_key: [u8; 32],
        caller_node: &str,
        caller_key: [u8; 32],
    ) -> Result<String, OperatorCommandError> {
        self.require_source(&ReceiptSource::new(
            target_node,
            target_key,
            caller_node,
            caller_key,
        )?)?;
        Ok(self.wire.token())
    }
}

fn parse_node(value: &str, max_bytes: usize) -> Result<NodeId, OperatorCommandError> {
    if value.len() > max_bytes
        || !value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
    {
        return Err(OperatorCommandError::Invalid);
    }
    NodeId::try_from_str(value).map_err(|_| OperatorCommandError::Invalid)
}

fn fingerprint(text: &str) -> Result<[u8; 32], OperatorCommandError> {
    let mut fingerprint = [0; 32];
    hex::decode_to_slice(text, &mut fingerprint).map_err(|_| OperatorCommandError::Invalid)?;
    Ok(fingerprint)
}

#[cfg(test)]
mod tests;
