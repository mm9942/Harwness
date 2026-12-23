//! Owner-selected blind mailboxes on the independent internal publisher.

use std::collections::HashSet;
use std::io::Read as _;
use std::num::NonZeroU64;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use harw_node_listener::internal_probe::child_info_broker::{
    ChildInfoBrokerPeer, ChildInfoBrokerQueue, ChildInfoBrokerRoute, ChildInfoBrokerScope,
    ChildInfoBrokerStatus, MAX_CHILD_INFO_BROKER_ROUTES,
};
use harw_protocol::e2ee::credential::MESSAGE_PUBLIC_KEY_BYTES;
use harw_types::{ContentDigest, NodeId};
use serde::Deserialize;
use serde_json::{Value, json};
use zeroize::Zeroizing;

use super::{ConfigPin, Prepared, owned_directory};
use crate::admin::child_info_journal::Operation;
const MAX_CONFIG_BYTES: usize = 32 * 1024;
const STORAGE_KEY_BYTES: usize = 32;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Settings {
    directory: PathBuf,
    mailboxes: Vec<Mailbox>,
}

impl Settings {
    fn parse(raw: &[u8]) -> Result<Self, String> {
        let settings: Self = toml::from_str(
            std::str::from_utf8(raw).map_err(|_| "invalid internal broker configuration")?,
        )
        .map_err(|_| "invalid internal broker configuration")?;
        if settings.mailboxes.is_empty() || settings.mailboxes.len() > MAX_CHILD_INFO_BROKER_ROUTES
        {
            return Err("invalid internal broker mailbox count".into());
        }
        if settings.mailboxes.iter().any(|mailbox| {
            mailbox
                .tenant
                .is_some_and(|tenant| tenant.as_bytes() == &[0; 32])
        }) {
            return Err("invalid internal broker tenant commitment".into());
        }
        Ok(settings)
    }
}

fn read_settings(path: &Path) -> Result<(Arc<ConfigPin>, Settings), String> {
    let pin = Arc::new(ConfigPin::open(path)?);
    let mut wire = Vec::new();
    (&pin.file)
        .take(MAX_CONFIG_BYTES as u64 + 1)
        .read_to_end(&mut wire)
        .map_err(|_| "internal broker configuration unavailable")?;
    if wire.len() > MAX_CONFIG_BYTES || !pin.current() {
        return Err("internal broker configuration changed or exceeded its limit".into());
    }
    let settings = Settings::parse(&wire)?;
    Ok((pin, settings))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Mailbox {
    mailbox: ContentDigest,
    context: ContentDigest,
    valid_until_ms: NonZeroU64,
    /// Opaque commitment chosen by the owner. Mailboxes with the same value
    /// share one intake budget, as do all mailboxes without one.
    #[serde(default)]
    tenant: Option<ContentDigest>,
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

/// Pinned material of one mailbox before its storage is opened.
struct AdmittedMailbox {
    directory: PathBuf,
    key: Zeroizing<[u8; STORAGE_KEY_BYTES]>,
    scope: ChildInfoBrokerScope,
    current: Arc<dyn Fn() -> bool + Send + Sync>,
}

impl Mailbox {
    fn admit(&self, root: &Path, config: Arc<ConfigPin>) -> Result<AdmittedMailbox, String> {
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
        let scope = ChildInfoBrokerScope {
            route: *self.mailbox.as_bytes(),
            context: *self.context.as_bytes(),
            sender: *self.sender.credential.as_bytes(),
            recipient: *self.recipient.credential.as_bytes(),
            sender_signing_key,
            recipient_signing_key,
            valid_until_ms: self.valid_until_ms.get(),
        };
        let pins = [key_pin, sender_pin, recipient_pin];
        let current: Arc<dyn Fn() -> bool + Send + Sync> =
            Arc::new(move || config.current() && pins.iter().all(ConfigPin::current));
        if !current() {
            return Err("internal broker mailbox changed during admission".into());
        }
        Ok(AdmittedMailbox {
            directory,
            key,
            scope,
            current,
        })
    }

    fn open(self, root: &Path, config: Arc<ConfigPin>) -> Result<ChildInfoBrokerRoute, String> {
        let AdmittedMailbox {
            directory,
            key,
            scope,
            current,
        } = self.admit(root, config)?;
        let queue = ChildInfoBrokerQueue::open_or_provision(&directory, scope, &key)
            .map_err(|error| error.to_string())?;
        if !current() {
            return Err("internal broker mailbox changed during activation".into());
        }
        Ok(ChildInfoBrokerRoute {
            queue,
            sender: self.sender.peer(),
            recipient: self.recipient.peer(),
            tenant: self.tenant,
            current,
        })
    }

    /// Read the retained numbers beside a running gateway. Never provisions.
    fn inspect(
        &self,
        root: &Path,
        config: Arc<ConfigPin>,
        now_ms: u64,
    ) -> Result<ChildInfoBrokerStatus, String> {
        let mailbox = self.admit(root, config)?;
        let status =
            ChildInfoBrokerQueue::inspect(&mailbox.directory, mailbox.scope, &mailbox.key, now_ms)
                .map_err(|error| error.to_string())?;
        if !(mailbox.current)() {
            return Err("internal broker mailbox changed during inspection".into());
        }
        Ok(status)
    }
}

impl Operation {
    /// Report the queue numbers of all configured mailboxes. Mailboxes are
    /// named by their position in the configuration only, so the output holds
    /// no route, endpoint, key or path.
    pub(crate) fn inspect_broker(&self, path: &Path) -> Result<Value, String> {
        if !matches!(self, Self::Verify) {
            return Err("internal broker mailboxes can only be verified".into());
        }
        let (pin, settings) = read_settings(path)?;
        owned_directory(&settings.directory)?;
        let now_ms = u64::try_from(jiff::Timestamp::now().as_millisecond())
            .map_err(|_| "internal broker clock unavailable")?;
        let mut storage = "opened";
        let mut mailboxes = Vec::with_capacity(settings.mailboxes.len());
        for (index, mailbox) in settings.mailboxes.iter().enumerate() {
            let position = index + 1;
            let status = mailbox.inspect(&settings.directory, Arc::clone(&pin), now_ms);
            mailboxes.push(if let Ok(queue) = status {
                json!({"position": position, "storage": "opened", "queue": queue})
            } else {
                storage = "incomplete";
                json!({"position": position, "storage": "unavailable"})
            });
        }
        if !pin.current() {
            return Err("internal broker configuration changed during inspection".into());
        }
        Ok(json!({
            "role": "broker", "delivery_authorized": false,
            "storage": storage, "mailboxes": mailboxes,
        }))
    }
}

pub(super) fn mount(mut prepared: Prepared, path: &Path) -> Result<Prepared, String> {
    let (pin, settings) = read_settings(path)?;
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

#[cfg(test)]
mod tests {
    use std::num::NonZeroU32;
    use std::os::unix::fs::PermissionsExt as _;

    use harw_session_remote::endpoint_credentials::SealedMessageSigner;

    use super::*;

    type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

    fn mailbox_text(name: &[u8], keys: &[Vec<u8>; 2], tenant: &str) -> String {
        let digest = |label: &[u8]| ContentDigest::of(&[name, label].concat());
        format!(
            r#"
[[mailboxes]]
mailbox = "{}"
context = "{}"
valid_until_ms = 4000000000000
{tenant}
[mailboxes.sender]
node = "source"
transport_key = "{}"
credential = "{}"
signing_key = "{}"
[mailboxes.recipient]
node = "target"
transport_key = "{}"
credential = "{}"
signing_key = "{}"
"#,
            digest(b"mailbox"),
            digest(b"context"),
            digest(b"sender transport"),
            digest(b"sender credential"),
            ContentDigest::of(&keys[0]),
            digest(b"recipient transport"),
            digest(b"recipient credential"),
            ContentDigest::of(&keys[1]),
        )
    }

    fn signing_keys() -> TestResult<[Vec<u8>; 2]> {
        let public = |seed: u8| -> TestResult<Vec<u8>> {
            let signer = SealedMessageSigner::from_seed(NonZeroU32::MIN, &[seed; 32])?;
            Ok(signer.public_key().to_vec())
        };
        Ok([public(1)?, public(2)?])
    }

    fn private(path: &Path, mode: u32) -> TestResult {
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode))?;
        Ok(())
    }

    #[test]
    fn a_tenant_commitment_is_optional_and_never_all_zero() -> TestResult {
        let keys = [vec![1], vec![2]];
        let parse = |tenant: &str| {
            let text = format!(
                "directory = \"/unused\"\n{}",
                mailbox_text(b"one", &keys, tenant)
            );
            Settings::parse(text.as_bytes())
        };
        let earlier = parse("")?;
        assert_eq!(earlier.mailboxes[0].tenant, None);
        let tenant = ContentDigest::of(b"tenant");
        let grouped = parse(&format!("tenant = \"{tenant}\""))?;
        assert_eq!(grouped.mailboxes[0].tenant, Some(tenant));
        assert!(parse(&format!("tenant = \"{}\"", "0".repeat(64))).is_err());
        assert!(parse("tenant = \"customer\"").is_err());
        Ok(())
    }

    #[test]
    fn verification_reports_numbers_by_position_beside_the_mounted_mailbox() -> TestResult {
        let temporary = tempfile::tempdir()?;
        let root = temporary.path().canonicalize()?;
        let keys = signing_keys()?;
        let directory = root.join("mailboxes");
        let text = format!(
            "directory = \"{}\"\n{}{}",
            directory.display(),
            mailbox_text(b"one", &keys, ""),
            mailbox_text(b"two", &keys, ""),
        );
        let config = root.join("broker.toml");
        std::fs::write(&config, &text)?;
        private(&config, 0o600)?;
        std::fs::create_dir(&directory)?;
        private(&directory, 0o700)?;
        let settings = Settings::parse(text.as_bytes())?;
        let first = directory.join(settings.mailboxes[0].mailbox.to_string());
        std::fs::create_dir(&first)?;
        private(&first, 0o700)?;
        for (name, bytes) in [
            ("storage.key", vec![7; STORAGE_KEY_BYTES]),
            ("sender-signing.pub", keys[0].clone()),
            ("recipient-signing.pub", keys[1].clone()),
        ] {
            std::fs::write(first.join(name), bytes)?;
            private(&first.join(name), 0o600)?;
        }
        let pin = Arc::new(ConfigPin::open(&config)?);
        let before = std::fs::read_dir(&first)?.count();
        assert!(
            settings.mailboxes[0]
                .inspect(&directory, Arc::clone(&pin), 1)
                .is_err()
        );
        assert_eq!(std::fs::read_dir(&first)?.count(), before);

        let mounted = settings.mailboxes[0].admit(&directory, pin)?;
        let _queue =
            ChildInfoBrokerQueue::provision(&mounted.directory, mounted.scope, &mounted.key)?;
        let output = Operation::Verify.inspect_broker(&config)?;
        assert_eq!(output["role"], "broker");
        assert_eq!(output["delivery_authorized"], false);
        assert_eq!(output["storage"], "incomplete");
        let opened = &output["mailboxes"][0];
        assert_eq!(opened["position"], 1);
        assert_eq!(opened["storage"], "opened");
        assert_eq!(opened["queue"]["queued_messages"], 0);
        assert!(opened["queue"]["refusals"].is_null());
        assert_eq!(
            output["mailboxes"][1],
            json!({"position": 2, "storage": "unavailable"})
        );
        let printed = output.to_string();
        for mailbox in &settings.mailboxes {
            assert!(!printed.contains(&mailbox.mailbox.to_string()));
            assert!(!printed.contains(&mailbox.context.to_string()));
        }
        assert!(!printed.contains("source"));
        assert!(!printed.contains(&root.display().to_string()));
        assert!(
            Operation::Migrate { confirm: None }
                .inspect_broker(&config)
                .is_err()
        );
        Ok(())
    }
}
