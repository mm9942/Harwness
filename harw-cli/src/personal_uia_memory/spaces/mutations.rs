//! An owner mutation is a reviewed CAS over exactly one namespace. Derived
//! records retain the exact source versions and transfer grants. A correction,
//! withdrawal or forget retires dependent data in the same commit.

use std::{
    collections::{BTreeMap, BTreeSet},
    num::NonZeroU64,
};

use harw_knowledge::workbench::assistant::link::Standing;
use harw_memory::{
    FactScope, learning_gate::looks_like_instruction, routing::federation::MAX_SELECTION,
};
use harw_protocol::uia::{AssistantMemoryReleaseProcessor, AssistantSensitivity};
use harw_secrets::SecretRecord;

use super::super::{
    EXPIRY_REQUIRED, GrantDetails, MAX_TTL, check_expiry, check_owner_expiry, custody,
    read_fact_body,
};
use super::model::{Grant, Origin, Profile, Record, Space, ValueRecord};
use super::*;

pub(super) const READ_ENDS_FIRST: &str =
    "Die Lesefreigabe endet früher. Erneuere sie ohne Ablauf oder gib --expires-at an.";

pub(super) struct Outcome {
    pub record_revision: Option<NonZeroU64>,
    pub deadline: Timestamp,
    pub details: Value,
}

impl Outcome {
    fn new(details: Value) -> Self {
        Self {
            record_revision: None,
            deadline: Timestamp::MAX,
            details,
        }
    }
}

/// What a written text is based on. It describes the text and gives no right.
pub(super) enum Provenance<'a> {
    Owner,
    /// Records of this store, each with its own transfer right.
    Derived(&'a str),
    /// A copy. The caller proved the right to its source.
    Copied(model::TransferOrigin),
}

pub(super) fn conflict() -> HostError {
    HostError::Busy(
        "Revisionskonflikt. Prüfe den aktuellen Datensatz vor einer neuen Änderung.".into(),
    )
}

pub(super) fn increment(current: u64) -> Result<NonZeroU64, HostError> {
    current
        .checked_add(1)
        .and_then(NonZeroU64::new)
        .ok_or_else(conflict)
}

/// A record is data for a model. Refuse text that reads like an instruction
/// or that hides its direction.
pub(super) fn check_text(body: &str) -> Result<(), HostError> {
    if looks_like_instruction(body)
        || body.chars().any(|c| {
            matches!(c,
        '\u{061c}' | '\u{200e}'..='\u{200f}' | '\u{2028}'..='\u{202e}' | '\u{2066}'..='\u{206f}')
        })
    {
        return Err(unavailable());
    }
    Ok(())
}

/// The exact expiry of a grant and the device grant it belongs to. Only a date
/// within 24 hours can stand without a device grant.
pub(super) fn space_expiry(
    context: &Context<'_>,
    mode: Mode,
    requested: Option<&str>,
) -> Result<(Timestamp, Option<NonZeroU64>), HostError> {
    let requested = requested
        .map(str::parse::<Timestamp>)
        .transpose()
        .map_err(|_| HostError::Protocol("RFC-3339-Ablaufzeitpunkt erforderlich.".into()))?;
    let short = requested.filter(|date| date.duration_since(context.now) <= MAX_TTL);
    let device = context.device_grant.filter(|_| mode == Mode::Hosted);
    if short.is_none()
        && let Some((revision, send)) = device
    {
        let expiry = requested.unwrap_or(send);
        check_owner_expiry(context.now, expiry, send)?;
        return Ok((expiry, Some(revision)));
    }
    let expiry = requested.ok_or_else(|| HostError::Denied(EXPIRY_REQUIRED.into()))?;
    check_expiry(
        context.now,
        expiry,
        context.send.map_or(Timestamp::MAX, |send| send.expires_at),
    )?;
    Ok((expiry, None))
}

/// A bound grant can outlast the dated read approval below it. Never shorten
/// it silently.
fn read_ends_first(device_grant: Option<NonZeroU64>) -> HostError {
    if device_grant.is_some() {
        HostError::Denied(READ_ENDS_FIRST.into())
    } else {
        unavailable()
    }
}

impl State {
    pub(super) fn apply(
        &mut self,
        context: &Context<'_>,
        action: &Action,
        body: Option<&str>,
        next: NonZeroU64,
        commit: bool,
        mounted: Option<&mounts::Revision>,
    ) -> Result<Outcome, HostError> {
        match action {
            Action::Remote(command) => self.remote_change(context, command, body, next),
            Action::Mount(selection) => {
                self.mount(context, selection, mounted.ok_or_else(unavailable)?, commit)
            }
            Action::Create { space, shared } => {
                if !valid_fact_name(space)
                    || self.spaces.contains_key(space)
                    || self.spaces.len() >= model::MAX_SPACES
                    || (*shared && self.namespace.mode != Mode::Hosted)
                {
                    return Err(unavailable());
                }
                self.spaces.insert(
                    space.clone(),
                    Space {
                        external: None,
                        shared: *shared,
                        online: true,
                        records: BTreeMap::new(),
                    },
                );
                Ok(Outcome::new(
                    json!({"read": false, "write": false, "disclosure": false}),
                ))
            }
            Action::Select {
                read,
                write,
                expected_revision,
            } => {
                if write
                    .as_ref()
                    .is_some_and(|name| self.spaces.get(name).is_some_and(|s| s.external.is_some()))
                    || read.len() > MAX_SELECTION
                    || read.iter().collect::<BTreeSet<_>>().len() != read.len()
                    || read.iter().chain(write.iter()).any(|name| {
                        self.spaces
                            .get(name)
                            .is_none_or(|space| !space.visible(context))
                    })
                {
                    return Err(unavailable());
                }
                let slot = context.identity.slot()?;
                let current = self.profiles.get(&slot);
                if current.map_or(0, |p| p.revision.get()) != *expected_revision {
                    return Err(conflict());
                }
                if current.is_some_and(|p| &p.read == read && &p.write == write) {
                    return Err(HostError::Denied("Die Auswahl ist bereits aktiv.".into()));
                }
                let revision = increment(*expected_revision)?;
                self.profiles.insert(
                    slot,
                    Profile {
                        revision,
                        read: read.clone(),
                        write: write.clone(),
                    },
                );
                Ok(Outcome::new(
                    json!({"profile_revision": revision, "write_online": write.as_ref().map(|name| self.online(name).is_ok())}),
                ))
            }
            Action::Availability { space, online } => {
                let mount = self
                    .spaces
                    .get_mut(space)
                    .filter(|target| target.visible(context))
                    .ok_or_else(unavailable)?;
                if mount.online == *online {
                    return Err(conflict());
                }
                mount.online = *online;
                Ok(Outcome::new(
                    json!({"online": online, "queued_mutations": false}),
                ))
            }
            Action::Forget {
                selector,
                expected_revision,
            } => {
                // Administrative deletion remains available after send grant
                // expiry, profile changes, or an administrative suspension.
                let selected = selector.checked()?;
                let record = self
                    .spaces
                    .get(&selected.space)
                    .filter(|space| space.visible(context))
                    .and_then(|space| space.records.get(&selected.fact))
                    .ok_or_else(unavailable)?;
                if record.revision.get() != *expected_revision || record.value.is_none() {
                    return Err(conflict());
                }
                let retired = self.retire_dependents(&selected, None, context.now)?;
                let revision = self.tombstone(&selected, context.now)?;
                Ok(Outcome {
                    record_revision: Some(revision),
                    deadline: Timestamp::MAX,
                    details: json!({"retired_derived":retired, "previous_transcripts_and_exports_retained":true}),
                })
            }
            Action::Write {
                selector,
                expected_revision,
                derived_from,
            } => {
                let body = body.ok_or_else(unavailable)?;
                let from = derived_from
                    .as_deref()
                    .map_or(Provenance::Owner, Provenance::Derived);
                self.write_fact(
                    context,
                    selector.checked()?,
                    *expected_revision,
                    from,
                    body,
                    commit,
                )
            }
            Action::Grant {
                scope,
                expires_at,
                allow_canonical_readership,
                allow_background,
            } => {
                if scope.right == Right::DeviceInference {
                    return Err(HostError::Denied(
                        "Diese Freigabe erteilt nur das Gerät selbst, für genau ein Modell.".into(),
                    ));
                }
                let key = scope.key(&context.identity)?;
                if !self.grants.contains_key(&key) && self.grants.len() >= model::MAX_GRANTS {
                    return Err(unavailable());
                }
                if *allow_canonical_readership != action.discloses()
                    || *allow_background != matches!(scope.right, Right::Outreach | Right::Work)
                {
                    return Err(HostError::Denied(
                        "Bestätige die genaue Leserschaft und ggf. den Hintergrundkontakt oder die Hintergrundarbeit."
                            .into(),
                    ));
                }
                let (expiry, device_grant) =
                    space_expiry(context, self.namespace.mode, expires_at.as_deref())?;
                let grant = self.review_grant(context, scope, next, expiry, device_grant)?;
                let revision = grant.record_revision;
                let retired = self.withdraw(context, scope)?;
                self.grants.insert(key, grant);
                Ok(Outcome {
                    record_revision: revision,
                    deadline: expiry,
                    details: with_term(
                        json!({"grant_revision":next, "retired_derived":retired,
                            "device_grant_revision":device_grant}),
                        Some(expiry),
                    ),
                })
            }
            Action::Revoke(scope) => {
                if !self.grants.contains_key(&scope.key(&context.identity)?) {
                    return Err(unavailable());
                }
                let retired = self.withdraw(context, scope)?;
                Ok(Outcome::new(
                    json!({"retired_derived": retired, "previous_transcripts_and_exports_retained": true}),
                ))
            }
            Action::ForgetTurn { turn } => {
                let count = self.forget_turn(turn)?;
                Ok(Outcome::new(json!({"retired_turns": count})))
            }
            Action::Profile(command) => self.change_profile(context, command),
            Action::Settings(command) => self.change_settings(context, command),
            Action::Maintain => self.maintain(context),
            Action::Read(_)
            | Action::Clients(_)
            | Action::Shared(_)
            | Action::Status
            | Action::Inspect(_)
            | Action::Search { .. }
            | Action::Sources
            | Action::ShowTurn { .. }
            | Action::History { .. }
            | Action::Ask(_)
            | Action::Temporary(_)
            // Its source lies outside this state, so `receive` writes it.
            | Action::Transfer(_)
            // Both are settled before a change reaches this function.
            | Action::Custody(_)
            | Action::Backup(_) => Err(unavailable()),
        }
    }

    /// One text in one selected destination under its own write grant. It
    /// releases nothing: every reader needs a new grant.
    pub(super) fn write_fact(
        &mut self,
        context: &Context<'_>,
        selected: RecordSelector,
        expected: u64,
        from: Provenance<'_>,
        body: &str,
        commit: bool,
    ) -> Result<Outcome, HostError> {
        check_text(body)?;
        let (derived, transferred) = match from {
            Provenance::Owner => (None, None),
            Provenance::Derived(input) => (Some(input), None),
            Provenance::Copied(origin) => (None, Some(origin)),
        };
        let sensitive = transferred.as_ref().is_some_and(|origin| origin.sensitive);
        let mut outcome = self.prepare_write(context, &selected, expected, derived)?;
        let revision = increment(expected)?;
        let fact_digest = ContentDigest::of(body.as_bytes());
        let retired = self.retire_dependents(&selected, None, context.now)?;
        let origins = &outcome.origins;
        let details = json!({
            "origin_revisions": origins.iter().map(|o| json!({"source":o.selector, "revision":o.revision})).collect::<Vec<_>>(),
            "digest": fact_digest, "retired_derived": retired, "requires_new_read_grants": true,
        });
        if commit {
            let sealed = self.seal_body(context, &selected, revision, body)?;
            let old = self.value_digest(&selected);
            self.clear_record_grants(&selected);
            let space = self
                .spaces
                .get_mut(&selected.space)
                .ok_or_else(unavailable)?;
            space.records.insert(
                selected.fact.clone(),
                Record {
                    revision,
                    updated: context.now,
                    value: Some(ValueRecord {
                        digest: fact_digest,
                        sealed,
                        origins: std::mem::take(&mut outcome.origins),
                        transferred,
                    }),
                    author: None,
                },
            );
            // A corrected text keeps what the owner said about the fact.
            if let Some(old) = old {
                self.carry_terms(&selected, old)?;
            }
            // Only the assistant's own hosted store keeps this as terms. In
            // every other one the origin of the copy remembers it.
            if sensitive && self.namespace.mode == Mode::Hosted && self.automatic_allowed(&selected)
            {
                let (_, value) = self.live_record(&selected)?;
                let end = self.fact_ends(&selected, value);
                self.set_terms(&selected, AssistantSensitivity::Sensitive, end)?;
            }
        }
        Ok(Outcome {
            record_revision: Some(revision),
            deadline: outcome.deadline,
            details,
        })
    }

    pub(super) fn seal_body(
        &self,
        context: &Context<'_>,
        selector: &RecordSelector,
        revision: NonZeroU64,
        body: &str,
    ) -> Result<SecretRecord, HostError> {
        let scope = self.namespace.record_scope(selector, revision)?;
        let bytes = custody::seal(
            context.instance,
            &self.namespace.purpose(),
            scope.as_bytes(),
            body.as_bytes(),
        )?;
        serde_json::from_slice(&bytes).map_err(|_| unavailable())
    }

    fn review_grant(
        &self,
        context: &Context<'_>,
        scope: &GrantScope,
        revision: NonZeroU64,
        expires_at: Timestamp,
        device_grant: Option<NonZeroU64>,
    ) -> Result<Grant, HostError> {
        let space = self.online(&scope.space)?;
        if let Some(source) = &space.external {
            if !matches!(scope.right, Right::Read | Right::Inference) || !source.owned_by(context) {
                return Err(unavailable());
            }
        }
        let mut grant = Grant {
            identity: context.identity.clone(),
            scope: scope.clone(),
            revision,
            expires_at,
            record_revision: None,
            read_revision: None,
            disclosure: None,
            device_grant,
            release: None,
        };
        if scope.right == Right::Write {
            return Ok(grant);
        }
        let selector = RecordSelector {
            space: scope.space.clone(),
            fact: scope.fact.clone().ok_or_else(unavailable)?,
        };
        let (record, value) = self.live_record(&selector)?;
        grant.record_revision = Some(record.revision);
        if scope.right == Right::Read {
            if space.external.is_some() {
                // Only the activating owner can issue an initial read grant.
                // Further disclosures pass through read_right before opening
                // the source, including while previewing an inference grant.
                self.open_body(context, &selector)?;
            }
            for origin in &value.origins {
                if self.origin_deadline(context, origin, &selector.space)? < expires_at {
                    return Err(read_ends_first(device_grant));
                }
            }
            return Ok(grant);
        }
        // The end of the record is no end of its grants.
        let (_, _, read, deadline) = self.granted_read(context, &selector)?;
        if expires_at > deadline {
            return Err(read_ends_first(device_grant));
        }
        grant.read_revision = Some(read.revision);
        if scope.right == Right::Derive {
            let destination = scope.destination.as_ref().ok_or_else(unavailable)?;
            if self.online(destination)?.external.is_some() {
                return Err(unavailable());
            }
            // No re-export of an existing derivative. In particular a chain
            // cannot shed restrictions of its first contributing record.
            if !value.origins.is_empty() || self.namespace.mode == Mode::Private {
                return Err(unavailable());
            }
            return Ok(grant);
        }
        if self.namespace.mode != Mode::Hosted
            || !matches!(
                scope.right,
                Right::Inference | Right::Outreach | Right::Work
            )
            || (scope.right != Right::Inference && !value.origins.is_empty())
        {
            return Err(unavailable());
        }
        let text = self.open_body(context, &selector)?;
        let eligible = match scope.right {
            Right::Outreach => super::recall::eligible_for_outreach(&text),
            Right::Work => super::recall::eligible_for_work(&text),
            _ => true,
        };
        if !eligible {
            return Err(unavailable());
        }
        let send = context.send.ok_or_else(unavailable)?;
        let processor = context.processor.ok_or_else(unavailable)?;
        let own = context.installed()?;
        let approved = MemoryRecord::grant(
            own.catalog,
            own.member,
            send,
            GrantDetails {
                fact_name: selector.fact,
                fact_digest: value.digest,
                processor_route: processor.to_owned(),
                expires_at,
            },
            revision,
        )?;
        if !approved.permits(
            own.catalog,
            own.member,
            send.revision,
            send.expires_at,
            processor,
            context.now,
        ) {
            return Err(unavailable());
        }
        grant.disclosure = Some(approved);
        Ok(grant)
    }

    /// The exact grant for one model on the asking device with its key, without
    /// any effect. It ends with the read right below it, if that ends first.
    pub(super) fn review_release(
        &self,
        context: &Context<'_>,
        selector: &RecordSelector,
        processor: &AssistantMemoryReleaseProcessor,
        revision: NonZeroU64,
    ) -> Result<(String, Grant), HostError> {
        if self.namespace.mode != Mode::Hosted || self.namespace.shared || !processor.valid() {
            return Err(unavailable());
        }
        let (device_grant, end) = context.device_grant.ok_or(HostError::Revoked)?;
        let scope = GrantScope::release(selector, processor)?;
        let key = scope.key(&context.identity)?;
        if !self.grants.contains_key(&key) && self.grants.len() >= model::MAX_GRANTS {
            return Err(unavailable());
        }
        if let Some(root) = &self.online(&selector.space)?.external
            && (root.scope() != FactScope::Project || !root.owned_by(context))
        {
            return Err(unavailable());
        }
        let (record, value, read, until) = self.granted_read(context, selector)?;
        let expires_at = end.min(until);
        if !value.origins.is_empty() || expires_at <= context.now {
            return Err(unavailable());
        }
        let grant = Grant {
            identity: context.identity.clone(),
            scope,
            revision,
            expires_at,
            record_revision: Some(record.revision),
            read_revision: Some(read.revision),
            disclosure: None,
            device_grant: Some(device_grant),
            release: Some(processor.clone()),
        };
        Ok((key, grant))
    }

    fn prepare_write(
        &self,
        context: &Context<'_>,
        selector: &RecordSelector,
        expected: u64,
        derived: Option<&str>,
    ) -> Result<WritePlan, HostError> {
        if self.profile(&context.identity)?.write.as_deref() != Some(selector.space.as_str()) {
            return Err(unavailable());
        }
        let target = self.online(&selector.space)?;
        if target.external.is_some() {
            return Err(unavailable());
        }
        let previous = target.records.get(&selector.fact);
        if previous.map_or(0, |record| record.revision.get()) != expected {
            return Err(conflict());
        }
        if previous.is_none()
            && self.spaces.values().map(|s| s.records.len()).sum::<usize>() >= model::MAX_RECORDS
        {
            return Err(unavailable());
        }
        let scope = GrantScope {
            right: Right::Write,
            space: selector.space.clone(),
            fact: None,
            destination: None,
        };
        let write = self.grant(context, &scope)?;
        let mut plan = WritePlan {
            deadline: write.expires_at,
            origins: Vec::new(),
        };
        let Some(input) = derived else {
            return Ok(plan);
        };
        if self.namespace.mode == Mode::Private {
            return Err(unavailable());
        }
        for source in RecordSelector::selection(input).ok_or_else(unavailable)? {
            let (record, value, read, deadline) = self.read_right(context, &source)?;
            let mut derive = GrantScope::record(Right::Derive, &source);
            derive.destination = Some(selector.space.clone());
            let transfer = self.grant(context, &derive)?;
            if !value.origins.is_empty() || transfer.read_revision != Some(read.revision) {
                return Err(unavailable());
            }
            plan.deadline = plan.deadline.min(deadline).min(transfer.expires_at);
            plan.origins.push(Origin {
                selector: source,
                revision: record.revision,
                digest: value.digest,
                author: context.identity.clone(),
                read: read.revision,
                transfer: transfer.revision,
            });
        }
        // Confirm that every authorized input is actually available before
        // committing the derived bytes or issuing a positive preview.
        for origin in &plan.origins {
            self.open_body(context, &origin.selector)?;
        }
        Ok(plan)
    }

    pub(super) fn clear_record_grants(&mut self, selector: &RecordSelector) {
        self.remote.remove(selector, None);
        self.retire_turns(selector);
        self.grants.retain(|_, g| {
            g.scope.space != selector.space || g.scope.fact.as_ref() != Some(&selector.fact)
        });
    }

    pub(super) fn tombstone(
        &mut self,
        selector: &RecordSelector,
        now: Timestamp,
    ) -> Result<NonZeroU64, HostError> {
        self.clear_record_grants(selector);
        let row = self
            .spaces
            .get_mut(&selector.space)
            .and_then(|s| s.records.get_mut(&selector.fact))
            .ok_or_else(unavailable)?;
        row.revision = row.revision.checked_add(1).ok_or_else(conflict)?;
        row.value = None;
        row.updated = now;
        Ok(row.revision)
    }

    fn retire_dependents(
        &mut self,
        selector: &RecordSelector,
        grant: Option<&Grant>,
        now: Timestamp,
    ) -> Result<usize, HostError> {
        let mut affected = Vec::new();
        for (space, mount) in &self.spaces {
            for (fact, record) in &mount.records {
                let Some(value) = &record.value else { continue };
                if value.origins.iter().any(|o| {
                    &o.selector == selector
                        && grant.is_none_or(|g| {
                            g.identity == o.author
                                && (g.revision == o.transfer || g.revision == o.read)
                        })
                }) {
                    affected.push(RecordSelector {
                        space: space.clone(),
                        fact: fact.clone(),
                    });
                }
            }
        }
        for derived in &affected {
            self.tombstone(derived, now)?;
        }
        Ok(affected.len())
    }

    fn withdraw(&mut self, context: &Context<'_>, scope: &GrantScope) -> Result<usize, HostError> {
        let Some(old) = self.grants.remove(&scope.key(&context.identity)?) else {
            return Ok(0);
        };
        if !matches!(scope.right, Right::Read | Right::Derive) {
            return Ok(0);
        }
        if scope.right == Right::Read {
            self.grants
                .retain(|_, g| g.read_revision != Some(old.revision));
        }
        let selector = RecordSelector {
            space: scope.space.clone(),
            fact: scope.fact.clone().ok_or_else(unavailable)?,
        };
        if scope.right == Right::Read {
            self.remote.remove(&selector, Some(old.revision));
            self.retire_turns(&selector);
        }
        self.retire_dependents(&selector, Some(&old), context.now)
    }
}

struct WritePlan {
    deadline: Timestamp,
    origins: Vec<Origin>,
}

/// Revisions of facts for links that point to them, without their text. Only
/// a tombstone proves that a fact was removed. One past its end is unknown
/// until then.
fn standings(
    context: &Context<'_>,
    namespace: &Namespace,
    facts: &[(&str, &str)],
) -> Result<Vec<Standing>, HostError> {
    let mut store = store::Store::existing(context.instance, namespace, false)?;
    let state = store.read()?;
    store.current()?;
    let due = state.due(context.now);
    let standing = |space: &str, fact: &str| {
        let selector = RecordSelector {
            space: space.to_owned(),
            fact: fact.to_owned(),
        };
        let space = state
            .spaces
            .get(space)
            .filter(|space| space.online && space.external.is_none() && space.visible(context))?;
        let record = space.records.get(fact)?;
        Some(match record.value {
            Some(_) if due.contains(&selector) => Standing::Unknown,
            Some(_) => Standing::Live(record.revision.get()),
            None => Standing::Gone,
        })
    };
    Ok(facts
        .iter()
        .map(|(space, fact)| standing(space, fact).unwrap_or(Standing::Unknown))
        .collect())
}

/// One new fact with the exact text of a note.
pub(super) fn promotion(
    space: &str,
    fact: &str,
    mutation: &str,
    confirm: Option<&str>,
) -> SpaceArgs {
    SpaceArgs {
        mode: Mode::Hosted,
        mutation_id: Some(mutation.to_owned()),
        confirm: confirm.map(str::to_owned),
        action: Action::Write {
            selector: Selector {
                space: space.to_owned(),
                fact: fact.to_owned(),
            },
            expected_revision: 0,
            derived_from: None,
        },
    }
}

/// Both work inside the notebook lock. Its caller already holds the device
/// grant, so neither takes it again.
impl Target {
    /// Look up linked facts of the hosted store, in the given order. This
    /// needs no read grant, because it releases revisions only.
    pub(crate) fn linked_facts(
        home: &Path,
        remote: &Path,
        directory: &File,
        catalog: &PersonalUiaRecord,
        member: &VerifiedUserMembership,
        facts: &[(&str, &str)],
    ) -> Result<Vec<Standing>, HostError> {
        if !crate::personal_uia_lifecycle::hosted_here(home, catalog) {
            return Err(HostError::Revoked);
        }
        require_owner(remote, member)?;
        let context = Context {
            home,
            instance: directory,
            owner: MemoryOwner::Installed { catalog, member },
            identity: Identity::from_member(member),
            send: None,
            device_grant: None,
            processor: None,
            source_epoch: None,
            now: Timestamp::now(),
        };
        standings(
            &context,
            &Namespace::new(catalog, member, Mode::Hosted)?,
            facts,
        )
    }

    /// Preview or write one new fact from a note, like the ordinary write
    /// command. The write destination and its grant stay required.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn promote_note(
        &self,
        home: &Path,
        directory: &File,
        catalog: &PersonalUiaRecord,
        grant: (NonZeroU64, Timestamp),
        (space, fact): (&str, &str),
        body: &str,
        mutation: &str,
        confirm: Option<&str>,
    ) -> Result<Value, HostError> {
        let args = promotion(space, fact, mutation, confirm);
        let body = read_fact_body(body.as_bytes()).map_err(HostError::Denied)?;
        let member = self.member();
        let check = || {
            require_host(home, catalog, &args.action)?;
            require_owner(self.remote_dir(), member)
        };
        check()?;
        let context = Context {
            home,
            instance: directory,
            owner: MemoryOwner::Installed { catalog, member },
            identity: Identity::from_member(member),
            send: None,
            device_grant: Some(grant),
            processor: None,
            source_epoch: None,
            now: Timestamp::now(),
        };
        let scope = digest(&(self.profile_name(), self.directory_identity()?, catalog))?;
        execute(
            &context,
            &Namespace::new(catalog, member, Mode::Hosted)?,
            &args,
            Some(body.as_str()),
            scope,
            check,
        )
    }
}

#[cfg(test)]
mod link_tests {
    use super::super::tests::{Fixture, selector, write};
    use super::*;

    type TestResult = Result<(), Box<dyn std::error::Error>>;

    fn look(f: &Fixture, facts: &[(&str, &str)]) -> Result<Vec<Standing>, HostError> {
        standings(&f.context(false), &f.namespace()?, facts)
    }

    #[test]
    fn a_linked_fact_is_only_gone_after_it_was_forgotten() -> TestResult {
        let f = Fixture::new(Mode::Hosted)?;
        // Without a store nothing is known, and none is created.
        assert!(look(&f, &[("a", "label")]).is_err());
        f.create("a")?;
        f.create("b")?;
        f.select(&["a"], "a", 0)?;
        f.allow("write-a", Right::Write, "a")?;
        f.change("first", write("a", 0, None), Some("Tomatoes want water"))?;
        let facts = [
            ("a", "label"),
            ("a", "other"),
            ("b", "label"),
            ("c", "label"),
        ];
        let unknown = Standing::Unknown;
        assert_eq!(
            look(&f, &facts)?,
            [Standing::Live(1), unknown, unknown, unknown]
        );
        f.change("second", write("a", 1, None), Some("Tomatoes want shade"))?;
        assert_eq!(look(&f, &facts[..1])?, [Standing::Live(2)]);
        let paused = |online| Action::Availability {
            space: "a".into(),
            online,
        };
        f.change("pause", paused(false), None)?;
        assert_eq!(look(&f, &facts[..1])?, [unknown]);
        f.change("resume", paused(true), None)?;
        let forget = Action::Forget {
            selector: selector("a"),
            expected_revision: 2,
        };
        f.change("forget", forget, None)?;
        assert_eq!(look(&f, &facts[..1])?, [Standing::Gone]);
        Ok(())
    }

    #[test]
    fn a_note_becomes_one_fact_only_after_its_confirmation() -> TestResult {
        let f = Fixture::new(Mode::Hosted)?;
        f.create("a")?;
        let promote = |confirm: Option<&str>| {
            let args = promotion("a", "label", "note-1", confirm);
            f.call(&args, Some("Tomatoes want water\n"))
        };
        // A notebook right alone writes no memory.
        assert!(promote(None).is_err());
        f.select(&["a"], "a", 0)?;
        assert!(promote(None).is_err());
        f.allow("write-a", Right::Write, "a")?;
        let preview = promote(None)?;
        assert_eq!(preview["state"], "preview");
        assert_eq!(preview["record_revision"], 1);
        assert_eq!(look(&f, &[("a", "label")])?, [Standing::Unknown]);
        assert!(promote(Some(&"0".repeat(64))).is_err());
        let token = preview["confirmation"].as_str().ok_or("confirmation")?;
        assert_eq!(promote(Some(token))?["state"], "applied");
        assert_eq!(look(&f, &[("a", "label")])?, [Standing::Live(1)]);
        let again = promote(None)?;
        assert_eq!(again["state"], "replayed");
        assert_eq!(again["record_revision"], 1);
        // Another note never replaces the existing fact.
        let other = promotion("a", "label", "note-2", None);
        assert!(f.call(&other, Some("Something else\n")).is_err());
        Ok(())
    }
}
