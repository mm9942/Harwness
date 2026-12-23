//! Durable, versioned authority for one owner, instance and privacy mode.
//! The shared store of an owner has the same form with its own namespace.
//! The catalog and memberships are verified by the caller on every operation.
//! Names are never used as filesystem components or bearer capabilities.

use std::collections::BTreeMap;

use harw_memory::routing::federation::MAX_SELECTION;
use harw_protocol::uia::{
    AssistantInstanceId, AssistantMemoryReleaseProcessor, AssistantSharedMemoryPurpose,
    AssistantSharedMemoryRight,
};
use harw_secrets::SecretRecord;
use harw_types::NodeId;

use super::*;

pub(super) const MAX_RECEIPTS: usize = 2048;
// The newest receipts always remain, so a lost acknowledgement can still be
// reconciled under the same mutation ID.
const MIN_RECEIPTS: usize = 256;
pub(super) const MAX_SPACES: usize = 32;
pub(super) const MAX_RECORDS: usize = 256;
pub(super) const MAX_GRANTS: usize = 1024;

pub(super) fn unavailable() -> HostError {
    HostError::Denied("Speicher, Berechtigung oder Revision nicht verfügbar.".into())
}

pub(super) fn digest(value: &impl Serialize) -> Result<ContentDigest, HostError> {
    let encoded = Zeroizing::new(
        serde_json::to_vec(value).map_err(|_| HostError::Storage(STORAGE_ERROR.into()))?,
    );
    Ok(ContentDigest::of(&encoded))
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Identity {
    device: DeviceId,
    node: NodeId,
    key: [u8; 32],
    membership: u64,
}

impl Identity {
    pub(super) fn from_member(member: &VerifiedUserMembership) -> Self {
        Self {
            device: member.device.clone(),
            node: member.node.clone(),
            key: member.key_fingerprint,
            membership: member.issued_revision,
        }
    }

    /// This device itself, without a membership. A real one never has
    /// revision 0.
    pub(super) fn of_device(device: DeviceId, node: NodeId, key: [u8; 32]) -> Self {
        Self {
            device,
            node,
            key,
            membership: 0,
        }
    }

    pub(super) fn slot(&self) -> Result<String, HostError> {
        Ok(digest(&("uia-space-profile/v1", self))?.to_string())
    }

    pub(super) fn same_device(&self, other: &Self) -> bool {
        self.device == other.device
    }

    pub(super) fn device(&self) -> &DeviceId {
        &self.device
    }
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Namespace {
    pub mode: Mode,
    pub id: ContentDigest,
    /// One store for all assistants of the owner on this coordinator. This
    /// value is part of every seal, so the ordinary form keeps its bytes.
    #[serde(default, skip_serializing_if = "is_false")]
    pub shared: bool,
}

impl Namespace {
    pub(super) fn new(
        catalog: &PersonalUiaRecord,
        member: &VerifiedUserMembership,
        mode: Mode,
    ) -> Result<Self, HostError> {
        let scope = &catalog.instance.scope;
        if scope.user_id != member.user_id || scope.tenant != member.tenant {
            return Err(unavailable());
        }
        match mode {
            Mode::Hosted => Self::hosted(catalog),
            Mode::Local | Mode::Private => {
                Self::of(catalog, mode, Some(Identity::from_member(member)))
            }
        }
    }

    /// The assistant's own hosted store. It depends on no device, so a run
    /// without a member finds the same one. The caller verifies the record.
    pub(super) fn hosted(catalog: &PersonalUiaRecord) -> Result<Self, HostError> {
        Self::of(catalog, Mode::Hosted, None)
    }

    /// Every stored file name depends on exactly these fields in this order.
    fn of(
        catalog: &PersonalUiaRecord,
        mode: Mode,
        device: Option<Identity>,
    ) -> Result<Self, HostError> {
        let id = digest(&(
            "uia-space-namespace/v1",
            &catalog.instance,
            &catalog.coordinator_node,
            catalog.coordinator_key,
            &catalog.canonical_session,
            mode,
            device,
        ))?;
        Ok(Self {
            mode,
            id,
            shared: false,
        })
    }

    /// Names neither an instance nor a conversation, so every assistant of
    /// this owner on this coordinator resolves the same store.
    pub(super) fn shared(
        catalog: &PersonalUiaRecord,
        member: &VerifiedUserMembership,
    ) -> Result<Self, HostError> {
        let scope = &catalog.instance.scope;
        if scope.user_id != member.user_id || scope.tenant != member.tenant {
            return Err(unavailable());
        }
        let id = digest(&(
            "uia-shared-namespace/v1",
            scope,
            &catalog.coordinator_node,
            catalog.coordinator_key,
        ))?;
        Ok(Self {
            mode: Mode::Hosted,
            id,
            shared: true,
        })
    }

    pub(super) fn purpose(&self) -> String {
        if self.shared {
            return format!("memory-shared-{}", self.id);
        }
        match self.mode {
            Mode::Hosted => "memory-hosted".into(),
            Mode::Local => format!("memory-local-{}", self.id),
            Mode::Private => format!("memory-private-{}", self.id),
        }
    }

    pub(super) fn record_scope(
        &self,
        selector: &RecordSelector,
        revision: NonZeroU64,
    ) -> Result<ContentDigest, HostError> {
        digest(&("uia-space-record/v1", self, selector, revision))
    }
}

// Serde passes the field by reference.
fn is_zero(value: &u64) -> bool {
    *value == 0
}

pub(super) fn is_false(value: &bool) -> bool {
    !*value
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct State {
    version: u8,
    pub namespace: Namespace,
    pub revision: u64,
    pub previous: Option<ContentDigest>,
    pub spaces: BTreeMap<String, Space>,
    pub grants: BTreeMap<String, Grant>,
    pub profiles: BTreeMap<String, Profile>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub clients: BTreeMap<String, clients::Enrollment>,
    /// Rights of the owner's assistants. Only the shared store has any.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub instance_grants: BTreeMap<String, InstanceGrant>,
    pub receipts: BTreeMap<String, Receipt>,
    /// Number of oldest receipts already dropped. They are always the
    /// contiguous prefix of revisions up to and including this one.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub retired: u64,
    /// Set only by a restore: revision of the state it replaced. The store
    /// clears it on reading, so the next change is an ordinary successor.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub follows: Option<u64>,
    #[serde(default)]
    pub remote: remote::Federation,
    #[serde(default)]
    pub turns: BTreeMap<String, inference::Turn>,
    /// Preset that a device gives its new conversations, by identity slot.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub presets: BTreeMap<String, profile::StoredDefault>,
    /// Profile of one conversation of one device, by conversation digest.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub pins: BTreeMap<String, profile::Pin>,
    /// Learning, retention and review by space. No row is the default.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub settings: BTreeMap<String, settings::SpaceSettings>,
    /// Texts that wait for the owner, by candidate digest. They give nothing.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub candidates: BTreeMap<String, learning::Candidate>,
    /// Facts saved from there, without their text, by the same digest.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub saved: BTreeMap<String, learning::Saved>,
    /// Sensitivity and end that the owner gave one exact text of a record.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub terms: BTreeMap<String, learning::Terms>,
    /// How long local and private turns stay.
    #[serde(
        default,
        skip_serializing_if = "settings::TranscriptPolicy::is_default"
    )]
    pub transcript: settings::TranscriptPolicy,
}

/// What ended together with the rights of a state.
#[derive(Default)]
pub(super) struct Withdrawn {
    pub derived: usize,
    pub turns: usize,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Receipt {
    pub request: ContentDigest,
    pub confirmation: String,
    pub revision: NonZeroU64,
    pub record_revision: Option<NonZeroU64>,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Space {
    #[serde(default)]
    pub external: Option<mounts::Root>,
    pub shared: bool,
    pub online: bool,
    pub records: BTreeMap<String, Record>,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Profile {
    pub revision: NonZeroU64,
    pub read: Vec<String>,
    pub write: Option<String>,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Record {
    pub revision: NonZeroU64,
    pub updated: Timestamp,
    pub value: Option<ValueRecord>,
    /// Attribution of a live record in the shared store, otherwise absent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub author: Option<Author>,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct ValueRecord {
    pub digest: ContentDigest,
    pub sealed: SecretRecord,
    pub origins: Vec<Origin>,
    /// Set only for a reviewed copy from another place. A store without one
    /// keeps its exact bytes. An older binary refuses a store or a backup that
    /// has one, so it never drops the origin.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub transferred: Option<TransferOrigin>,
}

/// Kind of place a copied text came from. A private store is never one.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum Residence {
    Hosted,
    Local,
    Project,
    Profile,
}

/// Where a separate copy came from. Names neither the store nor its space,
/// and gives no right.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct TransferOrigin {
    pub residence: Residence,
    pub revision: NonZeroU64,
    pub digest: ContentDigest,
    pub at: Timestamp,
    /// The source was left out of automatic recall.
    #[serde(default, skip_serializing_if = "is_false")]
    pub sensitive: bool,
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Origin {
    pub selector: RecordSelector,
    pub revision: NonZeroU64,
    pub digest: ContentDigest,
    pub author: Identity,
    pub read: NonZeroU64,
    pub transfer: NonZeroU64,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Grant {
    pub identity: Identity,
    pub scope: GrantScope,
    pub revision: NonZeroU64,
    pub expires_at: Timestamp,
    pub record_revision: Option<NonZeroU64>,
    pub read_revision: Option<NonZeroU64>,
    pub disclosure: Option<MemoryRecord>,
    /// Set for a grant without its own 24 hour limit. It works only with this
    /// exact device grant.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub device_grant: Option<NonZeroU64>,
    /// Set exactly for `DeviceInference`: the one model that may use the text.
    /// An older binary refuses a store that has one, so it never ignores it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub release: Option<AssistantMemoryReleaseProcessor>,
}

impl Grant {
    /// A release belongs to one record and read right of one device grant, and
    /// its scope names exactly the stored processor.
    fn valid_release(&self, namespace: &Namespace) -> bool {
        match (&self.release, self.scope.right) {
            (Some(processor), Right::DeviceInference) => {
                namespace.mode == Mode::Hosted
                    && !namespace.shared
                    && processor.valid()
                    && self.record_revision.is_some()
                    && self.read_revision.is_some_and(|read| read < self.revision)
                    && self.device_grant.is_some()
                    && GrantScope::release_destination(processor)
                        .is_ok_and(|name| self.scope.destination.as_ref() == Some(&name))
            }
            (Some(_), _) | (None, Right::DeviceInference) => false,
            (None, _) => true,
        }
    }

    pub(super) fn has_device_grant(&self, context: &Context<'_>) -> bool {
        self.device_grant.is_none_or(|revision| {
            context
                .device_grant
                .is_some_and(|(live, _)| live == revision)
        })
    }
}

/// Right of an assistant on a shared space. Neither one implies the other.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Serialize, Deserialize, ValueEnum)]
#[serde(rename_all = "snake_case")]
pub(super) enum InstanceRight {
    /// Alle Einträge des Speichers beim Erinnern verwenden.
    Read,
    /// Neue Einträge anlegen und eigene berichtigen.
    Write,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug, Serialize, Deserialize, ValueEnum)]
#[serde(rename_all = "snake_case")]
pub(super) enum InstancePurpose {
    /// Vom Eigentümer geprüfte Einträge für Gespräche.
    Conversation,
    /// Geprüfte Lehren aus abgeschlossener Arbeit. Nur mit Schreibrecht.
    Lessons,
}

impl From<AssistantSharedMemoryRight> for InstanceRight {
    fn from(right: AssistantSharedMemoryRight) -> Self {
        match right {
            AssistantSharedMemoryRight::Read => Self::Read,
            AssistantSharedMemoryRight::Write => Self::Write,
        }
    }
}

impl From<InstanceRight> for AssistantSharedMemoryRight {
    fn from(right: InstanceRight) -> Self {
        match right {
            InstanceRight::Read => Self::Read,
            InstanceRight::Write => Self::Write,
        }
    }
}

impl From<AssistantSharedMemoryPurpose> for InstancePurpose {
    fn from(purpose: AssistantSharedMemoryPurpose) -> Self {
        match purpose {
            AssistantSharedMemoryPurpose::Conversation => Self::Conversation,
            AssistantSharedMemoryPurpose::Lessons => Self::Lessons,
        }
    }
}

impl From<InstancePurpose> for AssistantSharedMemoryPurpose {
    fn from(purpose: InstancePurpose) -> Self {
        match purpose {
            InstancePurpose::Conversation => Self::Conversation,
            InstancePurpose::Lessons => Self::Lessons,
        }
    }
}

/// Exact processor that a read grant discloses the space to.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct ProcessorPin {
    pub route: String,
    pub provider: String,
    pub model: String,
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct InstanceGrant {
    pub space: String,
    pub instance: AssistantInstanceId,
    pub right: InstanceRight,
    pub purpose: InstancePurpose,
    /// None lasts until the owner revokes it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expires_at: Option<Timestamp>,
    pub revision: NonZeroU64,
    /// Exact assistant behind the name. A later one inherits nothing.
    pub binding: ContentDigest,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub processor: Option<ProcessorPin>,
    /// Attribution only. This grant does not end with the one of that device.
    pub approved_by: Identity,
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Author {
    pub instance: AssistantInstanceId,
    pub device: DeviceId,
    pub purpose: InstancePurpose,
    /// Provenance of a lesson.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<ContentDigest>,
}

impl GrantScope {
    pub(super) fn record(right: Right, selector: &RecordSelector) -> Self {
        Self {
            right,
            space: selector.space.clone(),
            fact: Some(selector.fact.clone()),
            destination: None,
        }
    }

    /// Use of one record by exactly this model on the device.
    pub(super) fn release(
        selector: &RecordSelector,
        processor: &AssistantMemoryReleaseProcessor,
    ) -> Result<Self, HostError> {
        Ok(Self {
            destination: Some(Self::release_destination(processor)?),
            ..Self::record(Right::DeviceInference, selector)
        })
    }

    fn release_destination(
        processor: &AssistantMemoryReleaseProcessor,
    ) -> Result<String, HostError> {
        Ok(digest(&("uia-memory-release-processor/v1", processor))?.to_string())
    }

    pub(super) fn key(&self, identity: &Identity) -> Result<String, HostError> {
        let destination = match (self.right, self.destination.as_deref()) {
            (Right::Derive, Some(name)) => name != self.space && valid_fact_name(name),
            (Right::DeviceInference, Some(name)) => name
                .parse::<ContentDigest>()
                .is_ok_and(|parsed| parsed.to_string() == name),
            (Right::Derive | Right::DeviceInference, None) => false,
            (_, name) => name.is_none(),
        };
        if !valid_fact_name(&self.space)
            || (self.right == Right::Write) != self.fact.is_none()
            || self
                .fact
                .as_deref()
                .is_some_and(|fact| !valid_fact_name(fact))
            || !destination
        {
            return Err(unavailable());
        }
        Ok(digest(&("uia-space-grant/v1", identity, self))?.to_string())
    }
}

impl Space {
    pub(super) fn visible(&self, context: &Context<'_>) -> bool {
        self.external
            .as_ref()
            .is_none_or(|root| root.owned_by(context))
    }
}

impl State {
    pub(super) fn new(namespace: &Namespace) -> Self {
        Self {
            version: 1,
            namespace: namespace.clone(),
            revision: 0,
            previous: None,
            spaces: BTreeMap::new(),
            grants: BTreeMap::new(),
            profiles: BTreeMap::new(),
            clients: BTreeMap::new(),
            instance_grants: BTreeMap::new(),
            receipts: BTreeMap::new(),
            retired: 0,
            follows: None,
            remote: remote::Federation::default(),
            turns: BTreeMap::new(),
            presets: BTreeMap::new(),
            pins: BTreeMap::new(),
            settings: BTreeMap::new(),
            candidates: BTreeMap::new(),
            saved: BTreeMap::new(),
            terms: BTreeMap::new(),
            transcript: settings::TranscriptPolicy::default(),
        }
    }

    // Retain a receipt slot for each currently revocable grant and live
    // value. Filling the normal quota must never lock out cleanup.
    pub(super) fn cleanup_slots(&self) -> usize {
        self.turns.len()
            + self.presets.len()
            + self.pins.len()
            + self.candidates.len()
            + self
                .clients
                .values()
                .map(clients::Enrollment::cleanup_slots)
                .sum::<usize>()
            + self.remote.slots()
            + self.grants.len()
            + self.instance_grants.len()
            + self
                .spaces
                .values()
                .flat_map(|s| s.records.values())
                .filter(|row| row.value.is_some())
                .count()
    }

    fn reserve(&self, cleaning: bool) -> usize {
        if cleaning {
            0
        } else {
            self.cleanup_slots() + 1
        }
    }

    pub(super) fn has_room(&self, count: usize, cleaning: bool) -> bool {
        self.receipts.len() + count + self.reserve(cleaning) <= MAX_RECEIPTS
    }

    /// Drop only the oldest receipts, and only when this mutation would not
    /// fit. A retired receipt can never let its effect happen twice:
    /// a CLI or model confirmation commits to `state.revision` and
    /// `store.head()`, so an old --confirm cannot match after a later commit
    /// and a retired ID yields at most a fresh preview. A device request is
    /// also fenced by its sharing revision and the expected record, profile
    /// or grant revision. Record tombstones persist, so replaying it gives a
    /// conflict and never a second effect.
    pub(super) fn make_room(&mut self, count: usize, cleaning: bool) -> bool {
        if self.has_room(count, cleaning) {
            return true;
        }
        let excess =
            (self.receipts.len() + count + self.reserve(cleaning)).saturating_sub(MAX_RECEIPTS);
        if self.receipts.len().saturating_sub(excess) < MIN_RECEIPTS {
            return false;
        }
        let floor = self.retired + excess as u64;
        self.receipts.retain(|_, row| row.revision.get() > floor);
        self.retired = floor;
        true
    }

    /// End every right, enrollment, release, open request and receipt. Facts
    /// that were derived under such a right and turns that quote a record go
    /// with it, exactly as after a withdrawal. A later field that gives a
    /// right must be ended here as well. Automatic learning is such an
    /// approval and asks again. Waiting candidates and the offer to undo a save
    /// belong to one approved device and go too. Profiles, pins, retention,
    /// reminders, the transcript rule and the terms of a text only narrow and
    /// therefore stay.
    pub(super) fn withdraw_all(&mut self, now: Timestamp) -> Result<Withdrawn, HostError> {
        let turns = self.turns.len();
        let mut derived = Vec::new();
        let mut selectors = Vec::new();
        for (space, row) in &self.spaces {
            for (fact, record) in &row.records {
                let selector = RecordSelector {
                    space: space.clone(),
                    fact: fact.clone(),
                };
                if record
                    .value
                    .as_ref()
                    .is_some_and(|value| !value.origins.is_empty())
                {
                    derived.push(selector.clone());
                }
                selectors.push(selector);
            }
        }
        for selector in &selectors {
            self.clear_record_grants(selector);
        }
        for selector in &derived {
            self.tombstone(selector, now)?;
        }
        self.grants.clear();
        self.clients.clear();
        self.instance_grants.clear();
        self.receipts.clear();
        self.candidates.clear();
        self.saved.clear();
        self.prune_terms();
        self.remote = remote::Federation::default();
        self.retire_detached_turns()?;
        self.end_automatic_learning()?;
        self.retired = self.revision;
        self.previous = None;
        self.follows = None;
        Ok(Withdrawn {
            derived: derived.len(),
            turns: turns - self.turns.len(),
        })
    }

    pub(super) fn valid(&self, namespace: &Namespace) -> bool {
        self.version == 1
            && self.namespace == *namespace
            && self.revision > 0
            && self.follows.is_none_or(|old| old < self.revision)
            && self.retired.checked_add(self.receipts.len() as u64) == Some(self.revision)
            && self
                .receipts
                .values()
                .all(|row| row.revision.get() > self.retired && row.revision.get() <= self.revision)
            && self.receipts.len() <= MAX_RECEIPTS
            && self.clients.len() <= clients::MAX_CLIENTS
            && (namespace.mode == Mode::Hosted || self.clients.is_empty())
            && self
                .clients
                .iter()
                .all(|(key, client)| client.valid(self, key))
            && self.remote.valid(namespace.mode, self.revision)
            && self.turns.len() <= inference::MAX_TURNS
            && (namespace.mode != Mode::Hosted || self.turns.is_empty())
            && self
                .turns
                .iter()
                .all(|(key, turn)| turn.valid(key, self.revision))
            && self.valid_profiles()
            && self.valid_settings()
            && self.valid_candidates(namespace)
            && self.grants.len() <= MAX_GRANTS
            && self.spaces.len() <= MAX_SPACES
            && self
                .spaces
                .values()
                .map(|space| space.records.len())
                .sum::<usize>()
                <= MAX_RECORDS
            && self.spaces.iter().all(|(name, space)| {
                valid_fact_name(name)
                    && (!space.shared || namespace.mode == Mode::Hosted)
                    && (space.external.is_none()
                        || (!space.shared && namespace.mode != Mode::Private))
                    && space.records.iter().all(|(name, record)| {
                        valid_fact_name(name)
                            && record.value.as_ref().is_none_or(|value| {
                                value.origins.len() <= MAX_SELECTION
                                    && value.origins.iter().all(|p| p.selector.valid())
                                    && value.transferred.as_ref().is_none_or(|from| {
                                        from.digest == value.digest
                                            && value.origins.is_empty()
                                            && space.external.is_none()
                                            && !namespace.shared
                                    })
                            })
                    })
            })
            && self.profiles.values().all(|p| {
                p.read.len() <= MAX_SELECTION
                    && p.read.iter().all(|s| self.spaces.contains_key(s))
                    && p.write.as_ref().is_none_or(|s| self.spaces.contains_key(s))
            })
            && self.grants.iter().all(|(key, grant)| {
                grant
                    .scope
                    .key(&grant.identity)
                    .is_ok_and(|expected| key == &expected)
                    && grant.revision.get() <= self.revision
                    && (grant.device_grant.is_none() || namespace.mode == Mode::Hosted)
                    && grant.valid_release(namespace)
            })
            && if namespace.shared {
                self.valid_shared()
            } else {
                self.instance_grants.is_empty()
                    && self
                        .spaces
                        .values()
                        .flat_map(|space| space.records.values())
                        .all(|record| record.author.is_none())
            }
    }

    pub(super) fn profile(&self, identity: &Identity) -> Result<&Profile, HostError> {
        self.profiles.get(&identity.slot()?).ok_or_else(unavailable)
    }

    pub(super) fn online(&self, name: &str) -> Result<&Space, HostError> {
        self.spaces
            .get(name)
            .filter(|s| s.online)
            .ok_or_else(unavailable)
    }

    /// A record past the end that its space sets or that the owner gave its
    /// text is gone for every reader, also before the next commit removes it.
    pub(super) fn live_record(
        &self,
        selector: &RecordSelector,
    ) -> Result<(&Record, &ValueRecord), HostError> {
        let record = self
            .online(&selector.space)?
            .records
            .get(&selector.fact)
            .ok_or_else(unavailable)?;
        let value = record.value.as_ref().ok_or_else(unavailable)?;
        let now = Timestamp::now();
        if self.record_end(selector).is_some_and(|end| end <= now)
            || self.fact_ended(selector, value, now)
        {
            return Err(unavailable());
        }
        Ok((record, value))
    }

    pub(super) fn grant(
        &self,
        context: &Context<'_>,
        scope: &GrantScope,
    ) -> Result<&Grant, HostError> {
        let space = self.online(&scope.space)?;
        let grant = self
            .grants
            .get(&scope.key(&context.identity)?)
            .filter(|grant| {
                grant.identity == context.identity
                    && &grant.scope == scope
                    && context.now < grant.expires_at
                    && grant.has_device_grant(context)
            })
            .ok_or_else(unavailable)?;
        if let Some(name) = &scope.fact {
            let record = space
                .records
                .get(name)
                .filter(|r| r.value.is_some())
                .ok_or_else(unavailable)?;
            if grant.record_revision != Some(record.revision) {
                return Err(unavailable());
            }
        }
        Ok(grant)
    }

    /// Check every prerequisite without opening any record body. A grant on
    /// a derived record cannot widen access to its source devices or stores.
    /// The deadline is the end of the grants or of a record, if that is first.
    pub(super) fn read_right(
        &self,
        context: &Context<'_>,
        selector: &RecordSelector,
    ) -> Result<(&Record, &ValueRecord, &Grant, Timestamp), HostError> {
        let (record, value, read, granted) = self.granted_read(context, selector)?;
        let deadline = self
            .ends_with_origins(selector, value)
            .into_iter()
            .chain(self.fact_ends(selector, value))
            .fold(granted, Timestamp::min);
        Ok((record, value, read, deadline))
    }

    /// The same checks with the end of the grants alone. Only a new grant
    /// needs it: one without an end stays possible on a record with a limit.
    pub(super) fn granted_read(
        &self,
        context: &Context<'_>,
        selector: &RecordSelector,
    ) -> Result<(&Record, &ValueRecord, &Grant, Timestamp), HostError> {
        let profile = self.profile(&context.identity)?;
        if !profile.read.contains(&selector.space) {
            return Err(unavailable());
        }
        let read = self.grant(context, &GrantScope::record(Right::Read, selector))?;
        let (record, value) = self.live_record(selector)?;
        let mut deadline = read.expires_at;
        for origin in &value.origins {
            if origin.author != context.identity || !profile.read.contains(&origin.selector.space) {
                return Err(unavailable());
            }
            deadline = deadline.min(self.origin_deadline(context, origin, &selector.space)?);
        }
        Ok((record, value, read, deadline))
    }

    pub(super) fn origin_deadline(
        &self,
        context: &Context<'_>,
        origin: &Origin,
        destination: &str,
    ) -> Result<Timestamp, HostError> {
        if origin.author != context.identity {
            return Err(unavailable());
        }
        let (source, value) = self.live_record(&origin.selector)?;
        let read = self.grant(context, &GrantScope::record(Right::Read, &origin.selector))?;
        let mut derive = GrantScope::record(Right::Derive, &origin.selector);
        derive.destination = Some(destination.to_owned());
        let transfer = self.grant(context, &derive)?;
        if source.revision != origin.revision
            || value.digest != origin.digest
            || !value.origins.is_empty()
            || read.revision != origin.read
            || transfer.revision != origin.transfer
            || transfer.read_revision != Some(read.revision)
        {
            return Err(unavailable());
        }
        Ok(read.expires_at.min(transfer.expires_at))
    }

    /// Invoked only after admission. The envelope is independently bound to
    /// the namespace, record selector and version before returning any bytes.
    pub(super) fn open_body(
        &self,
        context: &Context<'_>,
        selector: &RecordSelector,
    ) -> Result<Zeroizing<String>, HostError> {
        let (record, value) = self.live_record(selector)?;
        let scope = self.namespace.record_scope(selector, record.revision)?;
        let encrypted = serde_json::to_vec(&value.sealed).map_err(|_| unavailable())?;
        let bytes = super::super::custody::open(
            context.instance,
            &self.namespace.purpose(),
            scope.as_bytes(),
            &encrypted,
        )?;
        if let Some(root) = &self.online(&selector.space)?.external {
            return root.current_body(context, &selector.fact, &bytes, value.digest);
        }
        let text = std::str::from_utf8(&bytes).map_err(|_| unavailable())?;
        if ContentDigest::of(&bytes) != value.digest
            || text.len() > super::super::MAX_STDIN_BYTES + 1
            || !super::super::valid_fact_body(text)
        {
            return Err(unavailable());
        }
        Ok(Zeroizing::new(text.to_owned()))
    }

    pub(super) fn read_command(
        &self,
        context: &Context<'_>,
        action: &Action,
    ) -> Result<Value, HostError> {
        match action {
            Action::Status => {
                let profile = self.profiles.get(&context.identity.slot()?);
                let spaces: Vec<Value> = self
                    .spaces
                    .iter()
                    .filter(|(_, space)| space.visible(context))
                    .map(|(name, space)| {
                        let own = space.external.is_none();
                        json!({
                            "space": name, "shared": space.shared, "online": space.online,
                            "source":space.external.as_ref().map(mounts::Root::label),
                            "read_only":space.external.is_some(),
                            "settings": own.then(|| self.rules(name)),
                            "settings_revision": own.then(|| self.settings_revision(name)),
                        })
                    })
                    .collect();
                let mut status = json!({
                    "mode": self.namespace.mode, "spaces": spaces, "profile": profile,
                    "profile_revision": profile.map_or(0, |p| p.revision.get()),
                    "revision": self.revision, "offline_cache": false, "automatic_sync": false,
                    "gateway_recall": self.namespace.mode == Mode::Hosted,
                    "remote": self.remote.status(context),
                    "custody": "local_hpke_v3", "device": context.identity.device().as_str(),
                });
                if self.namespace.mode != Mode::Hosted {
                    status["transcript"] = json!(self.transcript);
                }
                Ok(status)
            }
            Action::Inspect(selector) => {
                let selected = selector.checked()?;
                let space = self
                    .spaces
                    .get(&selected.space)
                    .filter(|space| space.visible(context))
                    .ok_or_else(unavailable)?;
                let record = space.records.get(&selected.fact).ok_or_else(unavailable)?;
                let grants: Vec<Value> = self
                    .grants
                    .values()
                    .filter(|g| {
                        g.identity == context.identity
                            && g.scope.space == selected.space
                            && g.scope
                                .fact
                                .as_ref()
                                .is_none_or(|fact| fact == &selected.fact)
                    })
                    .map(|g| {
                        let mut row = with_term(
                            json!({"right":g.scope.right, "revision":g.revision,
                        "destination":g.scope.destination, "expired":context.now >= g.expires_at,
                        "device_grant_revision":g.device_grant}),
                            Some(g.expires_at),
                        );
                        if let Some(processor) = &g.release {
                            row["processor"] = json!(processor);
                        }
                        row
                    })
                    .collect();
                let origins = record.value.as_ref().map(|v| {
                    v.origins
                        .iter()
                        .map(|p| {
                            json!({
                                "source": p.selector, "revision": p.revision,
                            })
                        })
                        .collect::<Vec<_>>()
                });
                let own = space.external.is_none();
                let due = self.due(context.now);
                let expired = own.then(|| due.contains(&selected));
                let review = own.then(|| {
                    self.reviews(&selected.space, &due, context.now)
                        .contains(&selected)
                });
                let removes_at = record.value.as_ref().and_then(|value| {
                    self.ends_with_origins(&selected, value)
                        .into_iter()
                        .chain(self.fact_ends(&selected, value))
                        .min()
                });
                Ok(json!({
                    "mode": self.namespace.mode, "selector": selected, "online": space.online,
                    "revision": record.revision, "updated": record.updated, "forgotten": record.value.is_none(),
                    "origins": origins, "grants": grants,
                    "transferred": record.value.as_ref().and_then(|value| value.transferred.as_ref()),
                    "source":space.external.as_ref().map(mounts::Root::label),
                    "removes_at": removes_at, "expired": expired, "review_due": review,
                }))
            }
            Action::History { thread } => self.history(thread),
            Action::ShowTurn { turn } => self.show_turn(context, turn),
            Action::Read(selector) => {
                let selected = selector.checked()?;
                let (record, _, _, deadline) = self.read_right(context, &selected)?;
                let text = self.open_body(context, &selected)?;
                if Timestamp::now() >= deadline {
                    return Err(unavailable());
                }
                Ok(
                    json!({"selector": selected, "revision": record.revision, "updated": record.updated,
                    "mode": self.namespace.mode, "text": text.as_str()}),
                )
            }
            _ => Err(unavailable()),
        }
    }
}
