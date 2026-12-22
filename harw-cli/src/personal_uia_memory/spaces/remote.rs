//! Independent, revocable grants on the hosted source and the local reader.
//! An activation keeps a versioned reference only. The client never asks a
//! peer to enumerate records or to run a search over a remote index.

#[cfg(feature = "onion-internal-probe")]
mod client;
#[cfg(feature = "onion-internal-probe")]
mod source;
#[cfg(feature = "onion-internal-probe")]
pub(crate) use source::MemorySource;
#[cfg(feature = "onion-internal-probe")]
mod network;
#[cfg(all(test, feature = "onion-internal-probe"))]
mod tests;

use std::collections::BTreeMap;

use harw_protocol::{
    internal_probe::{InternalDestination, InternalEndpoint},
    uia::AssistantInstanceId,
};

use super::{inference::Destination, mutations::Outcome, *};

const MAX_REMOTE: usize = 64;

#[derive(Debug, Subcommand, Serialize)]
#[serde(tag = "operation", rename_all = "snake_case")]
pub(super) enum Command {
    /// Zielbindung dieser lokalen Installation zur Prüfung durch den Dateninhaber.
    #[cfg(feature = "onion-internal-probe")]
    Offer {
        #[arg(long)]
        peer: String,
        #[command(flatten)]
        processor: Processor,
    },
    /// Eine freigegebene, versionierte Quelle mit genau einem Leser teilen. Angebot aus stdin.
    #[cfg(feature = "onion-internal-probe")]
    Share {
        #[command(flatten)]
        selector: Selector,
        #[arg(long)]
        expires_at: String,
    },
    /// Freigabe am Quellknoten widerrufen.
    Unshare {
        #[arg(long)]
        ticket_id: String,
    },
    /// Eine schreibgeschützte Quelle aktivieren. Exakte Freigabe aus stdin.
    #[cfg(feature = "onion-internal-probe")]
    Attach {
        #[arg(long)]
        alias: String,
        #[arg(long)]
        expires_at: String,
    },
    /// Lokale Freigabe widerrufen und Referenz löschen.
    Detach {
        #[arg(long)]
        alias: String,
    },
    /// Eine namentlich gewählte Quelle sofort lesen.
    #[cfg(feature = "onion-internal-probe")]
    Read {
        #[arg(long)]
        alias: String,
    },
    /// Nur die benannten Quellen abrufen. Suchtext aus stdin bleibt lokal.
    #[cfg(feature = "onion-internal-probe")]
    Search {
        #[arg(long, value_delimiter = ',', required = true)]
        sources: Vec<String>,
        #[arg(long, default_value_t = 4, value_parser = clap::value_parser!(u8).range(1..=4))]
        limit: u8,
    },
    /// Einmalige lokale Modellanfrage mit freigegebenen Fernquellen. Kein Verlauf oder Cache.
    #[cfg(feature = "onion-internal-probe")]
    Ask {
        #[arg(long, value_delimiter = ',', required = true)]
        sources: Vec<String>,
        #[command(flatten)]
        processor: Processor,
        #[arg(long)]
        expires_at: String,
    },
}

#[cfg(feature = "onion-internal-probe")]
#[derive(Debug, Args, Serialize)]
pub(super) struct Processor {
    #[arg(long = "provider-id", requires = "model")]
    provider: Option<String>,
    #[arg(long = "model-id", requires = "provider")]
    model: Option<String>,
    #[arg(long, requires = "provider")]
    allow_api: bool,
}

impl Command {
    pub(super) fn cleanup(&self) -> bool {
        matches!(self, Self::Detach { .. } | Self::Unshare { .. })
    }

    pub(super) fn input(&self) -> bool {
        !self.cleanup() && !self.no_input()
    }

    fn no_input(&self) -> bool {
        #[cfg(feature = "onion-internal-probe")]
        if matches!(self, Self::Offer { .. } | Self::Read { .. }) {
            return true;
        }
        false
    }

    pub(super) fn readonly(&self) -> bool {
        #[cfg(feature = "onion-internal-probe")]
        if matches!(self, Self::Search { .. }) {
            return true;
        }
        self.no_input()
    }
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Offer {
    reader: InternalEndpoint,
    source: InternalDestination,
    // An opaque commitment also isolates identically named devices across
    // different owner namespaces. Never equality-match an unscoped user ID.
    owner: ContentDigest,
    device: DeviceId,
    reader_instance: AssistantInstanceId,
    // None allows display and local keyword matching only. Model approval
    // is a separate capability that cannot be used for a direct export.
    processor: Option<Destination>,
}

impl Offer {
    fn valid(&self) -> bool {
        self.reader.node != self.source.identity.node
            && self.reader.key_fingerprint != self.source.identity.key_fingerprint
            && !self.source.service.is_empty()
            && self.source.service.len() <= 128
            && self
                .processor
                .as_ref()
                .is_none_or(Destination::valid_remote_use)
    }

    #[cfg(feature = "onion-internal-probe")]
    fn for_reader(&self, context: &Context<'_>, namespace: &Namespace) -> Result<bool, HostError> {
        Ok(self.owner == owner(context, namespace)?
            && self.device == context.member.device
            && self.reader_instance == context.catalog.instance.instance_id)
    }

    #[cfg(feature = "onion-internal-probe")]
    fn consumer(&self) -> Result<ContentDigest, HostError> {
        digest(&("uia-memory-consumer/v1", self))
    }
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Kind {
    Shared,
    Project,
    Profile,
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Ticket {
    offer: Offer,
    source_owner: ContentDigest,
    instance: AssistantInstanceId,
    kind: Kind,
    selector: RecordSelector,
    record_revision: NonZeroU64,
    record_digest: ContentDigest,
    updated: Timestamp,
    read_revision: NonZeroU64,
    grant_revision: NonZeroU64,
    expires_at: Timestamp,
}

impl Ticket {
    fn id(&self) -> Result<ContentDigest, HostError> {
        digest(&("uia-memory-ticket/v1", self))
    }

    fn valid(&self) -> bool {
        self.offer.valid() && self.selector.valid() && self.read_revision < self.grant_revision
    }
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Publish {
    identity: Identity,
    ticket: Ticket,
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Attachment {
    revision: NonZeroU64,
    ticket: Ticket,
    expires_at: Timestamp,
}

#[derive(Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Federation {
    issued: BTreeMap<String, Publish>,
    attached: BTreeMap<String, Attachment>,
}

impl Federation {
    pub(super) fn slots(&self) -> usize {
        self.issued.len() + self.attached.len()
    }

    pub(super) fn valid(&self, mode: Mode, revision: u64) -> bool {
        self.slots() <= MAX_REMOTE
            && (self.issued.is_empty() || mode == Mode::Hosted)
            && (self.attached.is_empty() || mode == Mode::Local)
            && self.issued.iter().all(|(id, row)| {
                row.ticket.valid()
                    && row.ticket.grant_revision.get() <= revision
                    && row.ticket.id().is_ok_and(|hash| hash.to_string() == *id)
            })
            && self.attached.iter().all(|(alias, row)| {
                valid_fact_name(alias)
                    && row.revision.get() <= revision
                    && row.expires_at <= row.ticket.expires_at
                    && row.ticket.valid()
            })
    }

    pub(super) fn remove(&mut self, selector: &RecordSelector, read: Option<NonZeroU64>) {
        self.issued.retain(|_, row| {
            &row.ticket.selector != selector
                || read.is_some_and(|id| id != row.ticket.read_revision)
        });
    }

    /// Releases of own records to other hosts.
    pub(super) fn releases(&self) -> impl Iterator<Item = (&String, NonZeroU64, Timestamp)> {
        self.issued
            .iter()
            .map(|(id, row)| (id, row.ticket.grant_revision, row.ticket.expires_at))
    }

    pub(super) fn end_releases(&mut self) {
        self.issued.clear();
    }

    pub(super) fn status(&self, context: &Context<'_>) -> Value {
        let issued = self
            .issued
            .iter()
            .filter(|(_, row)| row.identity == context.identity)
            .map(|(id, row)| {
                json!({"ticket_id":id, "ticket":row.ticket,
                "expired": context.now >= row.ticket.expires_at})
            })
            .collect::<Vec<_>>();
        let attached = self
            .attached
            .iter()
            .map(|(name, row)| {
                json!({"alias":name, "reference":row,
                "expired": context.now >= row.expires_at,"availability":"unchecked"})
            })
            .collect::<Vec<_>>();
        json!({"issued":issued, "attached":attached, "offline_cache":false,
            "network_enabled":cfg!(feature="onion-internal-probe")})
    }
}

impl State {
    pub(super) fn remote_change(
        &mut self,
        context: &Context<'_>,
        action: &Command,
        input: Option<&str>,
        next: NonZeroU64,
    ) -> Result<Outcome, HostError> {
        #[cfg(not(feature = "onion-internal-probe"))]
        let _ = (input, next);
        match action {
            Command::Unshare { ticket_id } => {
                if self.namespace.mode != Mode::Hosted
                    || self
                        .remote
                        .issued
                        .get(ticket_id)
                        .is_none_or(|row| row.identity != context.identity)
                {
                    return Err(unavailable());
                }
                self.remote.issued.remove(ticket_id);
            }
            Command::Detach { alias } => {
                if self.namespace.mode != Mode::Local
                    || self.remote.attached.remove(alias).is_none()
                {
                    return Err(unavailable());
                }
            }
            #[cfg(feature = "onion-internal-probe")]
            Command::Share {
                selector,
                expires_at,
            } => {
                return self.share(
                    context,
                    selector.checked()?,
                    parse(input)?,
                    expires_at,
                    next,
                );
            }
            #[cfg(feature = "onion-internal-probe")]
            Command::Attach { alias, expires_at } => {
                return self.attach(context, alias, parse(input)?, expires_at, next);
            }
            #[cfg(feature = "onion-internal-probe")]
            _ => return Err(unavailable()),
        }
        Ok(Outcome {
            record_revision: None,
            deadline: Timestamp::MAX,
            details: json!({
                "revoked":true, "previous_disclosures_retained":true,
            }),
        })
    }
}

#[cfg(feature = "onion-internal-probe")]
fn parse<T: serde::de::DeserializeOwned>(input: Option<&str>) -> Result<T, HostError> {
    serde_json::from_str(input.ok_or_else(unavailable)?).map_err(|_| unavailable())
}

#[cfg(feature = "onion-internal-probe")]
fn owner(context: &Context<'_>, namespace: &Namespace) -> Result<ContentDigest, HostError> {
    digest(&(
        "uia-memory-owner/v1",
        namespace,
        &context.identity,
        context.catalog,
        context.source_epoch,
    ))
}

#[cfg(feature = "onion-internal-probe")]
pub(super) use network::{Prepared, prepare};
