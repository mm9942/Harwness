//! Owner-selected blind mailboxes on the independent internal publisher.

use std::collections::HashSet;
use std::io::Read as _;
use std::num::NonZeroU64;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use harw_node_listener::internal_probe::child_info_broker::{
    ChildInfoBrokerPeer, ChildInfoBrokerQueue, ChildInfoBrokerRoute, ChildInfoBrokerScope,
    MAX_CHILD_INFO_BROKER_ROUTES,
};
use harw_protocol::e2ee::credential::MESSAGE_PUBLIC_KEY_BYTES;
use harw_types::{ContentDigest, NodeId};
use serde::Deserialize;
use zeroize::Zeroizing;

use super::{ConfigPin, Prepared, owned_directory};
const MAX_CONFIG_BYTES: usize = 32 * 1024;
const STORAGE_KEY_BYTES: usize = 32;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Settings {
    directory: PathBuf,
    mailboxes: Vec<Mailbox>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Mailbox {
    mailbox: ContentDigest,
    context: ContentDigest,
    valid_until_ms: NonZeroU64,
    sender: Endpoint,
    recipient: Endpoint,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Endpoint {
    node: NodeId,
    transport_key: ContentDigest,
    credential: ContentDigest,
    signing_key: ContentDigest,
}

impl Endpoint {
    fn peer(&self) -> ChildInfoBrokerPeer {
        ChildInfoBrokerPeer {
            node: self.node.clone(),
            key_fingerprint: *self.transport_key.as_bytes(),
        }
    }

    fn public_signer(
        &self,
        path: &Path,
    ) -> Result<(ConfigPin, [u8; MESSAGE_PUBLIC_KEY_BYTES]), String> {
        let pin = ConfigPin::open(path)?;
        let key = read_exact(&pin, "internal broker signing key unavailable")?;
        if ContentDigest::of(&key) != self.signing_key {
            return Err("internal broker signing key does not match its enrolled endpoint".into());
        }
        Ok((pin, key))
    }
}

impl Mailbox {
    fn open(self, root: &Path, config: Arc<ConfigPin>) -> Result<ChildInfoBrokerRoute, String> {
        let directory = root.join(self.mailbox.to_string());
        owned_directory(&directory)?;
        let key_pin = ConfigPin::open(&directory.join("storage.key"))?;
        let key = Zeroizing::new(read_exact::<STORAGE_KEY_BYTES>(
            &key_pin,
            "internal broker storage key unavailable",
        )?);
        let (sender_pin, sender_signing_key) = self
            .sender
            .public_signer(&directory.join("sender-signing.pub"))?;
        let (recipient_pin, recipient_signing_key) = self
            .recipient
            .public_signer(&directory.join("recipient-signing.pub"))?;
        let route = ChildInfoBrokerScope {
            route: *self.mailbox.as_bytes(),
            context: *self.context.as_bytes(),
            sender: *self.sender.credential.as_bytes(),
            recipient: *self.recipient.credential.as_bytes(),
            sender_signing_key,
            recipient_signing_key,
            valid_until_ms: self.valid_until_ms.get(),
        };
        let pins = [key_pin, sender_pin, recipient_pin];
        let current = Arc::new(move || config.current() && pins.iter().all(ConfigPin::current));
        if !current() {
            return Err("internal broker mailbox changed during admission".into());
        }
        let queue = ChildInfoBrokerQueue::open_or_provision(&directory, route, &key)
            .map_err(|error| error.to_string())?;
        if !current() {
            return Err("internal broker mailbox changed during activation".into());
        }
        Ok(ChildInfoBrokerRoute {
            queue,
            sender: self.sender.peer(),
            recipient: self.recipient.peer(),
            current,
        })
    }
}

pub(super) fn mount(mut prepared: Prepared, path: &Path) -> Result<Prepared, String> {
    let pin = Arc::new(ConfigPin::open(path)?);
    let mut wire = Vec::new();
    (&pin.file)
        .take(MAX_CONFIG_BYTES as u64 + 1)
        .read_to_end(&mut wire)
        .map_err(|_| "internal broker configuration unavailable")?;
    if wire.len() > MAX_CONFIG_BYTES || !pin.current() {
        return Err("internal broker configuration changed or exceeded its limit".into());
    }
    let settings: Settings = toml::from_str(
        std::str::from_utf8(&wire).map_err(|_| "invalid internal broker configuration")?,
    )
    .map_err(|_| "invalid internal broker configuration")?;
    if settings.mailboxes.is_empty() || settings.mailboxes.len() > MAX_CHILD_INFO_BROKER_ROUTES {
        return Err("invalid internal broker mailbox count".into());
    }
    owned_directory(&settings.directory)?;
    let mut routes = HashSet::new();
    let mut contexts = HashSet::new();
    for mailbox in &settings.mailboxes {
        if !routes.insert(mailbox.mailbox)
            || !contexts.insert(mailbox.context)
            || !prepared.intake.admits_peer_pin(
                &mailbox.sender.node,
                *mailbox.sender.transport_key.as_bytes(),
            )
            || !prepared.intake.admits_peer_pin(
                &mailbox.recipient.node,
                *mailbox.recipient.transport_key.as_bytes(),
            )
            || mailbox.sender.node == mailbox.recipient.node
            || mailbox.sender.credential == mailbox.recipient.credential
            || mailbox.sender.signing_key == mailbox.recipient.signing_key
        {
            return Err("internal broker mailbox does not match the endpoint pins".into());
        }
    }
    let mailboxes = settings
        .mailboxes
        .into_iter()
        .map(|mailbox| mailbox.open(&settings.directory, Arc::clone(&pin)))
        .collect::<Result<Vec<_>, _>>()?;
    prepared.intake = prepared
        .intake
        .with_child_info_broker(mailboxes)
        .map_err(|error| error.to_string())?;
    Ok(prepared)
}

fn read_exact<const N: usize>(pin: &ConfigPin, error: &str) -> Result<[u8; N], String> {
    let mut bytes = Zeroizing::new(Vec::new());
    (&pin.file)
        .take(N as u64 + 1)
        .read_to_end(&mut bytes)
        .map_err(|_| error)?;
    if !pin.current() {
        return Err("internal broker pin changed during admission".into());
    }
    bytes.as_slice().try_into().map_err(|_| error.into())
}
