//! Saved receipts bind to logical identities and pins across connector lifetimes.

use std::sync::Arc;

use harw_types::{ContentDigest, NodeId};

use super::{OperatorCommandError, remote};

const VERSION: &str = "command1";
const MANAGED_VERSION: &str = "command2";
/// In front of a complete token whose command belongs to the sealed route. A
/// program that does not know this route refuses the token.
const SEALED_PREFIX: &str = "sealed1:";
const MAX_TARGET_NODE_BYTES: usize = 128;
const MAX_CALLER_NODE_BYTES: usize = 64;
/// Limit without the route prefix.
const MAX_TOKEN_BYTES: usize =
    MANAGED_VERSION.len() + 7 + MAX_TARGET_NODE_BYTES + MAX_CALLER_NODE_BYTES + 4 * 64 + 32;

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct ReceiptSource {
    target_node: NodeId,
    target_key: [u8; 32],
    caller_node: NodeId,
    caller_key: [u8; 32],
    enrollment: Option<ContentDigest>,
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
            enrollment: None,
        })
    }

    /// Commits to the authority, policy, identity and genesis route, never
    /// the moving locator generation or ephemeral command socket.
    pub(super) fn with_enrollment(mut self, enrollment: ContentDigest) -> Self {
        self.enrollment = Some(enrollment);
        self
    }
}

/// Opaque reference for reconciling one command with the original authenticated source.
/// The reference carries no authorization to retrieve results or cancel execution.
#[derive(Clone, Debug)]
pub struct OperatorCommandReceipt {
    wire: remote::Receipt,
    source: Arc<ReceiptSource>,
    sealed: bool,
}

impl OperatorCommandReceipt {
    /// A receipt of the direct route.
    pub(super) fn new(wire: remote::Receipt, source: Arc<ReceiptSource>) -> Self {
        Self {
            wire,
            source,
            sealed: false,
        }
    }

    /// The route is part of the token, so it is fixed before the receipt is saved.
    pub(super) fn with_route(mut self, sealed: bool) -> Self {
        self.sealed = sealed;
        self
    }

    /// Whether this command belongs to the sealed route. Its status and
    /// cancellation use only that route. This does not prove that anything was sent.
    #[must_use]
    pub fn is_sealed(&self) -> bool {
        self.sealed
    }

    /// Serialize the receipt with its route, original node, pins and managed enrollment, if any.
    /// Keep this value when a submission or cancellation reply is lost.
    #[must_use]
    pub fn token(&self) -> String {
        let version = self.source.enrollment.map_or_else(
            || VERSION.to_owned(),
            |digest| format!("{MANAGED_VERSION}:{digest}"),
        );
        let route = if self.sealed { SEALED_PREFIX } else { "" };
        format!(
            "{route}{version}:{}:{}:{}:{}:{}",
            self.source.target_node,
            hex::encode(self.source.target_key),
            self.source.caller_node,
            hex::encode(self.source.caller_key),
            self.wire.token(),
        )
    }

    /// Restore a source-bound receipt saved by `OperatorCommandReceipt::token`.
    /// Managed references require the original signed enrollment. A legacy
    /// unscoped reference cannot be elevated to a managed reference. A token
    /// that names no route belongs to the direct one.
    pub fn parse(token: &str) -> Result<Self, OperatorCommandError> {
        use OperatorCommandError::Invalid;

        let (sealed, token) = token
            .strip_prefix(SEALED_PREFIX)
            .map_or((false, token), |token| (true, token));
        if token.len() > MAX_TOKEN_BYTES {
            return Err(Invalid);
        }
        let (version, rest) = token.split_once(':').ok_or(Invalid)?;
        let (enrollment, rest) = match version {
            VERSION => (None, rest),
            MANAGED_VERSION => {
                let (encoded, rest) = rest.split_once(':').ok_or(Invalid)?;
                let digest: ContentDigest = encoded.parse().map_err(|_| Invalid)?;
                if encoded != digest.to_string() || encoded.bytes().all(|b| b == b'0') {
                    return Err(Invalid);
                }
                (Some(digest), rest)
            }
            _ => return Err(Invalid),
        };
        let mut fields = rest.splitn(5, ':');
        let target = fields.next().ok_or(Invalid)?;
        let target_key = fingerprint(fields.next().ok_or(Invalid)?)?;
        let caller = fields.next().ok_or(Invalid)?;
        let caller_key = fingerprint(fields.next().ok_or(Invalid)?)?;
        let wire = remote::Receipt::parse(fields.next().ok_or(Invalid)?).map_err(|_| Invalid)?;
        let mut source = ReceiptSource::new(target, target_key, caller, caller_key)?;
        source.enrollment = enrollment;
        Ok(Self::new(wire, Arc::new(source)).with_route(sealed))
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
    /// The C1 token names no route, so a sealed receipt has none.
    #[cfg(feature = "operator-command-shared-carrier")]
    #[doc(hidden)]
    pub fn wire_token_for_source(
        &self,
        target_node: &str,
        target_key: [u8; 32],
        caller_node: &str,
        caller_key: [u8; 32],
    ) -> Result<String, OperatorCommandError> {
        if self.sealed {
            return Err(OperatorCommandError::Invalid);
        }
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
