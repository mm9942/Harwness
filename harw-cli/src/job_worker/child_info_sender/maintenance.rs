//! Local maintenance never reads a signing seed or starts a Worker.
use harw_session_remote::endpoint_credentials::{ChildInfoJournal, EndpointApproval};
use serde_json::Value;

use super::*;
use crate::admin::child_info_journal::{Operation, Scope};

const DENIED: &str = "Die versiegelte Worker-Freigabe ist nicht verfügbar.";

pub(crate) fn sender_journal(path: &Path, operation: &Operation) -> Result<Value, String> {
    let directory = path.parent().ok_or(DENIED)?;
    let owner = private_directory(directory).ok_or(DENIED)?;
    let (config, bytes) = Pin::read(path, MAX_CONFIG_BYTES).ok_or(DENIED)?;
    let grant: Grant =
        toml::from_str(std::str::from_utf8(&bytes).map_err(|_| DENIED)?).map_err(|_| DENIED)?;
    let work = WorkId::try_from_str(grant.local_work()).map_err(|_| DENIED)?;
    if grant.channels.is_some()
        || !grant.names_worker(&work)
        || grant.sender.session == grant.recipient.session
        || grant.sender.transport_key == grant.recipient.transport_key
    {
        return Err(DENIED.into());
    }
    let scope = Scope {
        role: ChildInfoJournal::Sender,
        context: grant.context().commitment().map_err(|_| DENIED)?,
        journal: &grant.outbox,
        floor: &grant.checkpoint_floor,
        config: ContentDigest::of(&bytes),
    };
    let current = || config.current() && private_directory(directory) == Some(owner);
    if !operation.enrolling() {
        return operation.apply(scope, current);
    }
    let load = |name: &str, limit| Pin::read(&directory.join(name), limit).ok_or(DENIED);
    let (transport_pin, transport) = load(
        "sender-transport.pub",
        harw_node_transport::ML_DSA_65_PUBLIC_KEY_LEN as u64,
    )?;
    let (issuer_pin, public) = load("issuer.pub", MESSAGE_PUBLIC_KEY_BYTES as u64)?;
    let (sender_pin, sender) = load("sender.credential", 8192)?;
    let (recipient_pin, recipient) = load("recipient.credential", 8192)?;
    if node_key_fingerprint(&transport) != Some(*grant.sender.transport_key.as_bytes()) {
        return Err(DENIED.into());
    }
    let issuer = EndpointIssuerPin::from_public_key(
        grant.scope(),
        &grant.issuer,
        grant.issuer_version,
        public.as_slice().try_into().map_err(|_| DENIED)?,
    )
    .map_err(|_| DENIED)?;
    let now = unix_ms().ok_or(DENIED)?;
    let source = grant
        .sender
        .verify_for(&grant, &issuer, &sender, now, EndpointUse::SealedControl)
        .ok_or(DENIED)?;
    let target = grant
        .recipient
        .verify_for(&grant, &issuer, &recipient, now, EndpointUse::SealedControl)
        .ok_or(DENIED)?;
    let pair = EndpointApproval::from_verified(
        &grant.context(),
        &source,
        &target,
        &grant.outbox,
        &grant.checkpoint_floor,
        now,
    )
    .map_err(|_| DENIED)?;
    operation.authorize(path, scope, &pair, || {
        let Some(now) = unix_ms() else { return false };
        current()
            && now < grant.valid_until_ms.get()
            && [&transport_pin, &issuer_pin, &sender_pin, &recipient_pin]
                .into_iter()
                .all(Pin::current)
            && grant
                .sender
                .verify_for(&grant, &issuer, &sender, now, EndpointUse::SealedControl)
                .is_some()
            && grant
                .recipient
                .verify_for(&grant, &issuer, &recipient, now, EndpointUse::SealedControl)
                .is_some()
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn regranting_the_same_completion_keeps_its_operation_but_uses_fresh_message_ids()
    -> Result<(), String> {
        let digest = ContentDigest::of(b"fixture");
        let text = format!(
            r#"
issuer = "fixture"
issuer_version = 1
deployment = "test"
tenant = "tenant"
workspace = "workspace"
execution_session = "local-executor"
context_id = "{digest}"
work_id = "work"
attempt = 1
owner_epoch = 1
grant_revision = 1
policy_revision = 1
lease_commitment = "{digest}"
valid_until_ms = 9
outbound_directory = "/unused"
[infrastructure]
[sender]
session = "child"
node = "source"
transport_key = "{digest}"
credential = "{digest}"
signing_version = 1
recipient_version = 1
revision = 1
role = {{ kind = "runtime", instance = "worker", work_id = "work", attempt = 1 }}
[recipient]
session = "parent"
node = "target"
transport_key = "{digest}"
credential = "{digest}"
signing_version = 1
recipient_version = 1
revision = 1
role = {{ kind = "owner" }}
[route]
mode = "direct"
service = "fixture"
locator = "unused"
generation = 1
node = "target"
fingerprint = "{digest}"
"#
        );
        let mut grant: Grant = toml::from_str(&text).map_err(|_| "fixture grant")?;
        let operation = completion_operation(&grant).ok_or("operation")?;
        grant.issuer_version = NonZeroU32::new(2).ok_or("new issuer revision")?;
        grant.owner_epoch = NonZeroU64::new(2).ok_or("new epoch")?;
        grant.sender.signing_version = grant.issuer_version;
        grant.recipient.recipient_version = grant.issuer_version;
        grant.context_id = ContentDigest::of(b"replacement");
        grant.grant_revision = grant.owner_epoch;
        grant.policy_revision = grant.owner_epoch;
        assert_eq!(completion_operation(&grant), Some(operation));
        let first = fresh_message_id(operation).ok_or("first message")?;
        let second = fresh_message_id(operation).ok_or("replacement message")?;
        assert_ne!(first, second);
        assert_ne!(first, operation);
        assert_ne!(second, operation);
        grant.attempt = NonZeroU32::new(2).ok_or("new attempt")?;
        assert_ne!(completion_operation(&grant), Some(operation));
        Ok(())
    }
}
