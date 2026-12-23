//! Serves the owner's decisions on verified results of the mounted instances.
//! The host admits a review with the conversation right, so this provider
//! additionally proves the right to observe activity before it reads any
//! source. Results from other servers and every comparison also need the
//! owner's approving device. A decision is a receipt only. It starts, merges,
//! publishes and grants nothing, and a pause of new work does not prevent it.

use std::{
    cmp::Reverse,
    collections::HashMap,
    num::NonZeroU64,
    os::fd::AsFd as _,
    path::Path,
    sync::{Arc, OnceLock},
    time::Instant,
};

use harw_fsutil::open_dir_at;
use harw_protocol::{
    PortError,
    channel::MAX_ASSISTANT_REVIEW_MESSAGE_BYTES,
    uia::{
        ASSISTANT_DECISION_PAGE, ASSISTANT_REVIEW_SECS, AssistantCapability,
        AssistantDecidableResult, AssistantInstanceRef, AssistantResultContent,
        AssistantResultDecisionAction as Action, AssistantResultDecisionChange as Change,
        AssistantResultDecisionReply as Reply, AssistantResultDecisionRequest as Request,
        AssistantResultDecisionResult as Outcome, AssistantResultTarget,
        AssistantWorkState as WorkState,
    },
};
use harw_session_host::{
    AssistantAdmission, AssistantGrantAuthority, AssistantNotebookWitness,
    AssistantResultDecisionProvider, HostError,
    membership::VerifiedUserMembership,
    uia_catalog::{PersonalUiaCatalog, PersonalUiaRecord},
    uia_grants::PersonalUiaGrantStore,
};
use harw_session_store::JobStore;
use jiff::{SignedDuration, Timestamp};
use serde_json::json;

use super::{Mount, MountedInstance};
use crate::{
    admin::audit,
    personal_uia_capabilities::activity::list::{self, WorkSources, WorkTarget},
    personal_uia_grant::require_delegate_owner,
    personal_uia_result::{
        Decidable, Decided, Decisions, Received, decidable, decide, peer_result, received,
        received_peers, shown,
    },
    personal_uia_team::compare,
    personal_uia_workbench::setup::{Source, identity},
};

type Projection = (Reply, Box<dyn AssistantNotebookWitness>);

/// Results examined for one list. Verifying each one reads its checkpoint.
const MAX_CANDIDATES: usize = 64;
/// Leaves room for the envelope around one answer.
const MAX_REPLY_BYTES: usize = MAX_ASSISTANT_REVIEW_MESSAGE_BYTES - 4096;

struct Mounted {
    instance: MountedInstance,
    source: Source,
    grants: PersonalUiaGrantStore,
}

struct Fleet {
    instances: HashMap<AssistantInstanceRef, Mounted>,
    jobs: JobStore,
    catalog: Arc<PersonalUiaCatalog>,
}

pub(super) fn install(mount: &Mount<'_>) -> Result<(), HostError> {
    let identity = identity(mount.remote)?;
    let mut instances = HashMap::new();
    for mounted in mount.instances {
        let source = Source {
            home: mount.home.to_owned(),
            remote: mount.remote_dir.to_owned(),
            profile: mount.profile_name.to_owned(),
            identity,
            instance: mounted.instance.clone(),
            directory: Arc::clone(&mounted.instance_state),
        };
        let grants = PersonalUiaGrantStore::from_directory(
            open_dir_at(mounted.instance_state.as_fd(), Path::new("grants"))?,
            mounted.instance.clone(),
            mount.membership.clone(),
        )?
        .with_floor(crate::personal_uia_provision::open_private(
            &mount
                .remote_dir
                .join(crate::personal_uia_provision::STORE)
                .join("catalog"),
        )?)?;
        let entry = Mounted {
            instance: mounted.clone(),
            source,
            grants,
        };
        if instances.insert(mounted.instance.clone(), entry).is_some() {
            return Err(HostError::Revoked);
        }
    }
    mount
        .host
        .install_persistent_uia_result_decision(Arc::new(Fleet {
            instances,
            jobs: JobStore::new(mount.profile),
            catalog: Arc::clone(mount.catalog),
        }))
}

impl AssistantResultDecisionProvider for Fleet {
    fn execute(
        &self,
        admission: &AssistantAdmission,
        record: &PersonalUiaRecord,
        request: &Request,
        attached: &dyn Fn() -> bool,
    ) -> Result<Projection, HostError> {
        let mounted = self
            .instances
            .get(admission.instance())
            .ok_or(HostError::NotFound)?;
        request.validate().map_err(|_| HostError::Revoked)?;
        // There is no separate local release for results. The right to read
        // them is the device grant itself, so its revision is the sharing
        // revision as well.
        if !attached()
            || request.instance != mounted.source.instance
            || request.grant_revision != admission.grant_revision()
            || request.definition != record.definition
            || request.config_revision != record.config_revision
            || request
                .sharing_revision
                .is_some_and(|revision| revision != admission.grant_revision())
        {
            return Err(HostError::Revoked);
        }
        let visit = Visit {
            fleet: self,
            mounted,
            record,
            member: admission.member(),
            revision: admission.grant_revision(),
            expires_at: admission.expires_at(),
        };
        observed(
            &mounted.grants,
            &mounted.source.instance,
            visit.member,
            visit.revision,
            visit.expires_at,
            || visit.answer(request, attached),
        )
    }
}

/// Run `read` only for a device that may observe activity right now. Every
/// refusal looks the same to the device.
fn observed<T>(
    grants: &dyn AssistantGrantAuthority,
    instance: &AssistantInstanceRef,
    member: &VerifiedUserMembership,
    revision: NonZeroU64,
    expires_at: Timestamp,
    read: impl FnOnce() -> Result<T, HostError>,
) -> Result<T, HostError> {
    grants
        .with_current_delivery(
            instance,
            member,
            revision,
            expires_at,
            AssistantCapability::ObserveActivity,
            &mut || Ok(()),
        )
        .map_err(|error| match error {
            HostError::Busy(_) => error,
            _ => hidden(),
        })?;
    read()
}

fn hidden() -> HostError {
    HostError::Denied("Personal UIA results are unavailable".into())
}

/// Whether the answer would hold text from another server, or could. Only the
/// owner's approving device may read it. A decision is checked by itself, and
/// a list leaves these results out.
fn needs_decider(action: &Action) -> bool {
    match action {
        Action::Compare { .. } => true,
        Action::Inspect { target } => matches!(target, AssistantResultTarget::Peer { .. }),
        Action::List {} | Action::ListAll {} | Action::Preview { .. } | Action::Apply { .. } => {
            false
        }
    }
}

struct Visit<'a> {
    fleet: &'a Fleet,
    mounted: &'a Mounted,
    record: &'a PersonalUiaRecord,
    member: &'a VerifiedUserMembership,
    revision: NonZeroU64,
    expires_at: Timestamp,
}

impl Visit<'_> {
    fn current(&self) -> Result<(), HostError> {
        let source = &self.mounted.source;
        let instance = &source.instance;
        if !self.record.is_active()
            || !self.record.lifecycle.visible_at(instance.coordinator.epoch)
            || self.record.instance != instance.key
            || self.record.coordinator_node != instance.coordinator.node
            || self.record.coordinator_key != instance.coordinator.key_fingerprint
            || self.record.canonical_session != self.mounted.instance.record.canonical_session
            || !crate::personal_uia_lifecycle::hosted_here(&source.home, self.record)
            || Timestamp::now() >= self.expires_at
        {
            return Err(HostError::Revoked);
        }
        self.mounted.instance.require_pinned_directory()?;
        source.current()
    }

    fn binding(&self) -> ReviewBinding<'_> {
        ReviewBinding {
            instance: &self.mounted.source.instance,
            member: self.member,
            grant_revision: self.revision,
            config_revision: self.record.config_revision,
        }
    }

    fn answer(
        &self,
        request: &Request,
        attached: &dyn Fn() -> bool,
    ) -> Result<Projection, HostError> {
        self.current()?;
        let started = Instant::now();
        let opened = Timestamp::now();
        let remote = &self.mounted.source.remote;
        let writable = require_delegate_owner(remote, self.member).is_ok();
        let denied =
            || HostError::Denied("This device cannot decide on Personal UIA results".into());
        if !writable && needs_decider(&request.action) {
            return Err(hidden());
        }
        // None is a preview without a conflict. Its token needs the deadline.
        let mut found = match &request.action {
            Action::List {} => Some(self.list(opened, false, attached)?),
            Action::ListAll {} => {
                let mut found = self.list(opened, writable, attached)?;
                if let Outcome::List { partial, .. } = &mut found {
                    // Nothing was read of other servers for this device.
                    *partial |= !writable;
                }
                Some(found)
            }
            Action::Inspect { target } => Some(self.inspect(target)?),
            Action::Compare { target } => {
                Some(compare::compared(&self.mounted.source, target, opened)?)
            }
            Action::Preview { change } => {
                if !writable {
                    return Err(denied());
                }
                self.conflict(change)?
            }
            Action::Apply {
                change,
                review,
                review_until,
            } => {
                let outcome = if writable {
                    self.apply(change, review, *review_until, attached)
                } else {
                    Err(denied())
                };
                self.audit(&outcome);
                Some(outcome?)
            }
        };
        let checked = Timestamp::now();
        let until = checked
            .checked_add(SignedDuration::from_secs(ASSISTANT_REVIEW_SECS))
            .map_err(|_| HostError::Revoked)?
            .min(self.expires_at);
        if let Some(Outcome::List { rows, partial }) = &mut found {
            // One time after the check would invalidate the whole answer.
            let read = rows.len();
            rows.retain(|row| row.updated_at <= checked);
            *partial |= rows.len() != read;
        }
        let result = match (found, &request.action) {
            (Some(result), _) => result,
            (None, Action::Preview { change }) => Outcome::Review {
                review: review(&self.binding(), change, until)?.to_hex().to_string(),
                review_until: until,
            },
            (None, _) => return Err(HostError::Revoked),
        };
        let reply = bounded(Reply {
            instance: request.instance.clone(),
            definition: request.definition.clone(),
            config_revision: request.config_revision,
            grant_revision: self.revision,
            sharing_revision: self.revision,
            checked_at: checked,
            expires_at: until,
            writable,
            result,
        })?;
        reply
            .validate_for(request)
            .map_err(|_| HostError::Revoked)?;
        // The clock may not have moved back while the sources were read.
        if opened > checked
            || !attached()
            || self.current().is_err()
            || !fresh(started, checked, until)
        {
            return Err(HostError::Revoked);
        }
        let witness = Witness {
            source: self.mounted.source.clone(),
            record: self.record.clone(),
            decider: writable.then(|| self.member.clone()),
            started,
            checked,
            until,
        };
        Ok((reply, Box::new(witness)))
    }

    fn decidable(&self, target: &AssistantResultTarget) -> Result<Option<Decidable>, HostError> {
        decidable(
            &self.mounted.source.remote,
            &self.mounted.instance.directory,
            &self.fleet.jobs,
            self.record,
            target,
        )
    }

    fn decisions(&self, target: &AssistantResultTarget) -> Result<Decisions, HostError> {
        Decisions::read(&self.fleet.jobs, self.record, target)
    }

    /// With `peers` also the results from other servers. The caller has
    /// proven the owner's approving device for them.
    fn list(
        &self,
        opened: Timestamp,
        peers: bool,
        attached: &dyn Fn() -> bool,
    ) -> Result<Outcome, HostError> {
        let input = WorkSources {
            source: &self.mounted.source,
            record: self.record,
            member: self.member,
            grant_revision: self.revision,
            grant_expires_at: self.expires_at,
            instance_dir: &self.mounted.instance.directory,
            jobs: &self.fleet.jobs,
            new_work_paused: self
                .fleet
                .catalog
                .work_intake(self.record)
                .ok()
                .map(|intake| intake.paused),
        };
        let work = list::collect(&input, opened, attached)?;
        let mut partial = !work.gaps.is_empty();
        let mut candidates: Vec<_> = work
            .items
            .into_iter()
            .filter(|item| item.row.state == WorkState::Completed)
            .filter_map(|item| match item.target {
                WorkTarget::Cycle { trigger, job } => Some((
                    Some(item.row.updated_at),
                    Candidate::Cycle(AssistantResultTarget::Cycle { trigger, work: job }),
                )),
                _ => None,
            })
            .collect();
        let mut add = |found: Result<Received, HostError>| match found {
            Ok(received) => {
                partial |= received.partial;
                candidates.extend(
                    received
                        .results
                        .into_iter()
                        .map(|result| (result.updated_at, Candidate::Read(Box::new(result)))),
                );
            }
            Err(_) => partial = true,
        };
        let remote = &self.mounted.source.remote;
        add(received(remote, self.record));
        if peers {
            add(received_peers(remote, self.record));
        }
        candidates.sort_by_key(|(updated_at, _)| Reverse(*updated_at));
        if candidates.len() > MAX_CANDIDATES {
            candidates.truncate(MAX_CANDIDATES);
            partial = true;
        }
        let mut rows = Vec::new();
        for (_, candidate) in candidates {
            if !attached() {
                return Err(HostError::Revoked);
            }
            match self.row(candidate) {
                Ok(Some(row)) => rows.push(row),
                Ok(None) => {}
                Err(_) => partial = true,
            }
        }
        rows.sort_by_key(|row| (!row.requires_owner_acceptance, Reverse(row.updated_at)));
        if rows.len() > ASSISTANT_DECISION_PAGE {
            rows.truncate(ASSISTANT_DECISION_PAGE);
            partial = true;
        }
        Ok(Outcome::List { rows, partial })
    }

    /// `Ok(None)` is work without a verified result.
    fn row(&self, candidate: Candidate) -> Result<Option<AssistantDecidableResult>, HostError> {
        let result = match candidate {
            Candidate::Cycle(target) => match self.decidable(&target)? {
                Some(result) => result,
                None => return Ok(None),
            },
            Candidate::Read(result) => *result,
        };
        let (current, _) = self.decisions(&result.target)?.view(&result.reference)?;
        listed(result, current.is_none()).map(Some)
    }

    fn inspect(&self, target: &AssistantResultTarget) -> Result<Outcome, HostError> {
        let found = match target {
            AssistantResultTarget::Peer { work } => {
                peer_result(&self.mounted.source.remote, self.record, work)?.map_err(Some)
            }
            _ => self.decidable(target)?.ok_or(None),
        };
        let found = match found {
            Ok(found) => found,
            Err(reason) => {
                return Ok(Outcome::Unavailable {
                    target: target.clone(),
                    reason,
                });
            }
        };
        let (current, history) = self.decisions(target)?.view(&found.reference)?;
        Ok(Outcome::View {
            target: found.target,
            result: found.reference,
            requires_owner_acceptance: current.is_none(),
            current,
            history,
            content: found.content,
        })
    }

    /// None while the change still names the current result and decision.
    fn conflict(&self, change: &Change) -> Result<Option<Outcome>, HostError> {
        let result = self.decidable(&change.target)?.map(|found| found.reference);
        let decision_revision = self.decisions(&change.target)?.revision();
        if result.as_ref() == Some(&change.result) && decision_revision == change.expected {
            return Ok(None);
        }
        Ok(Some(Outcome::Conflict {
            result,
            decision_revision,
        }))
    }

    fn apply(
        &self,
        change: &Change,
        given: &str,
        review_until: Timestamp,
        attached: &dyn Fn() -> bool,
    ) -> Result<Outcome, HostError> {
        let reviewed = reviewed(&self.binding(), change, review_until, given)?;
        // A repeated request returns its receipt even after the review ended.
        if !reviewed
            || !(self.decisions(&change.target)?.replay(change).is_some()
                || timely(Timestamp::now(), review_until))
        {
            return Ok(Outcome::Protected {});
        }
        let remote = &self.mounted.source.remote;
        let live = || {
            attached()
                && Timestamp::now() < review_until
                && require_delegate_owner(remote, self.member).is_ok()
                && self.current().is_ok()
        };
        let decided = decide(
            remote,
            &self.mounted.instance.directory,
            &self.fleet.jobs,
            self.record,
            change,
            &live,
        )?;
        Ok(match decided {
            Decided::Applied {
                record,
                current_revision,
                replay,
            } => Outcome::Applied {
                record,
                current_revision,
                replay,
            },
            Decided::Conflict {
                result,
                decision_revision,
            } => Outcome::Conflict {
                result,
                decision_revision,
            },
        })
    }

    /// One entry for each attempt, without a note, result, device or digest.
    fn audit(&self, outcome: &Result<Outcome, HostError>) {
        let (outcome, revision) = match outcome {
            Ok(Outcome::Applied { record, replay, .. }) => (
                if *replay { "replay" } else { "saved" },
                Some(record.revision.get()),
            ),
            Ok(Outcome::Conflict { .. }) => ("conflict", None),
            Ok(Outcome::Protected {}) => ("protected", None),
            Ok(_) | Err(_) => ("failed", None),
        };
        audit::record(
            &self.mounted.source.home,
            "assistant_result_decision",
            "remote",
            json!({"outcome": outcome, "revision": revision}),
        );
    }
}

enum Candidate {
    /// Verified only when its row is built.
    Cycle(AssistantResultTarget),
    Read(Box<Decidable>),
}

/// A result without a known time cannot be listed. The list says so.
fn listed(result: Decidable, undecided: bool) -> Result<AssistantDecidableResult, HostError> {
    let updated_at = result
        .updated_at
        .ok_or_else(|| HostError::Storage("The time of a result is unknown".into()))?;
    let (title, from, server) = match result.content {
        Some(AssistantResultContent::Cycle { objective, .. }) => (
            objective
                .lines()
                .find(|line| !line.trim().is_empty())
                .and_then(|line| shown(line.trim(), 256, false)),
            None,
            None,
        ),
        Some(AssistantResultContent::Contribution { from, .. }) => (None, Some(from), None),
        Some(AssistantResultContent::Peer { from, server, .. }) => (None, Some(from), Some(server)),
        None => (None, None, None),
    };
    // Assistants on two servers can have the same ID.
    if server.is_none() && !result.target.in_first_view() {
        return Err(HostError::Storage(
            "The server of a result is unknown".into(),
        ));
    }
    Ok(AssistantDecidableResult {
        target: result.target,
        title,
        from,
        server,
        updated_at,
        requires_owner_acceptance: undecided,
    })
}

/// Content that would exceed one message is reported as not shown. The
/// result itself stays decidable.
fn bounded(mut reply: Reply) -> Result<Reply, HostError> {
    let size = serde_json::to_vec(&reply)
        .map_err(|_| HostError::Revoked)?
        .len();
    if size > MAX_REPLY_BYTES
        && let Outcome::View { content, .. } = &mut reply.result
    {
        *content = None;
    }
    Ok(reply)
}

/// The device, rights and configuration that one review belongs to.
struct ReviewBinding<'a> {
    instance: &'a AssistantInstanceRef,
    member: &'a VerifiedUserMembership,
    grant_revision: NonZeroU64,
    config_revision: NonZeroU64,
}

/// Lives only in this process. A restart advances the epoch, which voids every
/// earlier review anyway.
fn review_key() -> Result<&'static [u8; 32], HostError> {
    static KEY: OnceLock<[u8; 32]> = OnceLock::new();
    if let Some(key) = KEY.get() {
        return Ok(key);
    }
    let mut key = [0; 32];
    getrandom::fill(&mut key).map_err(|_| HostError::Revoked)?;
    Ok(KEY.get_or_init(|| key))
}

fn review(
    binding: &ReviewBinding<'_>,
    change: &Change,
    until: Timestamp,
) -> Result<blake3::Hash, HostError> {
    let bytes = serde_json::to_vec(&(
        "harw.personal-uia.result-decision-review/v1",
        binding.instance,
        &binding.member.device,
        binding.member.key_fingerprint,
        binding.grant_revision,
        binding.config_revision,
        change,
        until,
    ))
    .map_err(|_| HostError::Revoked)?;
    Ok(blake3::keyed_hash(review_key()?, &bytes))
}

/// The hashes are compared in constant time.
fn reviewed(
    binding: &ReviewBinding<'_>,
    change: &Change,
    until: Timestamp,
    given: &str,
) -> Result<bool, HostError> {
    let expected = review(binding, change, until)?;
    Ok(blake3::Hash::from_hex(given).is_ok_and(|given| given == expected))
}

fn timely(now: Timestamp, review_until: Timestamp) -> bool {
    now < review_until
        && review_until.duration_since(now) <= SignedDuration::from_secs(ASSISTANT_REVIEW_SECS)
}

/// `started` precedes the reads, so a slow read shortens the visible time.
fn fresh(started: Instant, checked: Timestamp, until: Timestamp) -> bool {
    let now = Timestamp::now();
    checked <= now
        && now < until
        && SignedDuration::try_from(started.elapsed())
            .is_ok_and(|age| age < until.duration_since(checked))
}

struct Witness {
    source: Source,
    record: PersonalUiaRecord,
    /// Present if the answer offers decisions to this device.
    decider: Option<VerifiedUserMembership>,
    started: Instant,
    checked: Timestamp,
    until: Timestamp,
}

impl AssistantNotebookWitness for Witness {
    fn while_current(
        &self,
        transmit: &mut dyn FnMut() -> Result<(), PortError>,
    ) -> Result<(), PortError> {
        // The enclosing host guard rechecks membership, epoch, catalogue and
        // the device grant.
        if self.source.current().is_err()
            || !crate::personal_uia_lifecycle::hosted_here(&self.source.home, &self.record)
            || self
                .decider
                .as_ref()
                .is_some_and(|member| require_delegate_owner(&self.source.remote, member).is_err())
            || !fresh(self.started, self.checked, self.until)
        {
            return Err(PortError::Revoked);
        }
        transmit()
    }
}

#[cfg(test)]
mod tests {
    use harw_protocol::uia::{
        AssistantContributionKind, AssistantInstanceId, AssistantInstanceKey,
        AssistantResultDecision, AssistantResultReference, AssistantScope, CoordinatorRef,
        DefinitionRef,
    };
    use harw_session_host::AssistantDeviceGrant;
    use harw_types::{ContentDigest, DeviceId, NodeId, TenantId, WorkId};

    use super::*;

    type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

    /// Grants exactly the listed capabilities.
    struct Grants(Vec<AssistantCapability>);

    impl AssistantGrantAuthority for Grants {
        fn current_grant(
            &self,
            _instance: &AssistantInstanceRef,
            _member: &VerifiedUserMembership,
        ) -> Result<Option<AssistantDeviceGrant>, HostError> {
            Ok(None)
        }

        fn with_current_delivery(
            &self,
            _instance: &AssistantInstanceRef,
            _member: &VerifiedUserMembership,
            _revision: NonZeroU64,
            _expires_at: Timestamp,
            capability: AssistantCapability,
            deliver: &mut dyn FnMut() -> Result<(), HostError>,
        ) -> Result<(), HostError> {
            if !self.0.contains(&capability) {
                return Err(HostError::Revoked);
            }
            deliver()
        }
    }

    fn instance() -> TestResult<AssistantInstanceRef> {
        let node = NodeId::try_from_str("coordinator")?;
        Ok(AssistantInstanceRef {
            key: AssistantInstanceKey {
                instance_id: AssistantInstanceId::parse("personal")?,
                scope: AssistantScope {
                    issuer: node.clone(),
                    issuer_key_fingerprint: [1; 32],
                    tenant: TenantId::try_from_str("fixture-tenant")?,
                    user_id: "owner".into(),
                },
            },
            coordinator: CoordinatorRef {
                node,
                key_fingerprint: [1; 32],
                epoch: NonZeroU64::MIN,
            },
        })
    }

    fn member() -> TestResult<VerifiedUserMembership> {
        Ok(VerifiedUserMembership {
            user_id: "owner".into(),
            tenant: TenantId::try_from_str("fixture-tenant")?,
            device: DeviceId::try_from_str("phone")?,
            node: NodeId::try_from_str("phone-node")?,
            key_fingerprint: [2; 32],
            issued_revision: 1,
        })
    }

    fn reference() -> AssistantResultReference {
        AssistantResultReference {
            digest: ContentDigest::of(b"result"),
            revision: NonZeroU64::MIN,
        }
    }

    fn target() -> TestResult<AssistantResultTarget> {
        Ok(AssistantResultTarget::Contribution {
            work: WorkId::try_from_str("work")?,
        })
    }

    fn change() -> TestResult<Change> {
        Ok(Change {
            target: target()?,
            result: reference(),
            expected: 0,
            decision: AssistantResultDecision::Accepted,
            note: None,
        })
    }

    #[test]
    fn a_device_without_the_observe_right_is_refused_before_any_source_is_read() -> TestResult {
        let (instance, member) = (instance()?, member()?);
        for (rights, allowed) in [
            (
                vec![
                    AssistantCapability::Discover,
                    AssistantCapability::ReadConversation,
                    AssistantCapability::SendMessage,
                ],
                false,
            ),
            (vec![AssistantCapability::ObserveActivity], true),
        ] {
            let mut read = false;
            let answer = observed(
                &Grants(rights),
                &instance,
                &member,
                NonZeroU64::MIN,
                Timestamp::MAX,
                || {
                    read = true;
                    Ok(())
                },
            );
            assert_eq!((answer.is_ok(), read), (allowed, allowed));
        }
        Ok(())
    }

    #[test]
    fn a_review_belongs_to_one_change_device_grant_and_deadline() -> TestResult {
        let (instance, member) = (instance()?, member()?);
        let binding = ReviewBinding {
            instance: &instance,
            member: &member,
            grant_revision: NonZeroU64::MIN,
            config_revision: NonZeroU64::MIN,
        };
        let until = Timestamp::from_second(90)?;
        let exact = change()?;
        let token = review(&binding, &exact, until)?.to_hex().to_string();
        assert!(reviewed(&binding, &exact, until, &token)?);
        assert!(!reviewed(&binding, &exact, until, "")?);
        assert!(!reviewed(
            &binding,
            &exact,
            Timestamp::from_second(91)?,
            &token
        )?);

        let mut other = change()?;
        other.decision = AssistantResultDecision::Rejected;
        assert!(!reviewed(&binding, &other, until, &token)?);
        let mut other = change()?;
        other.expected = 1;
        assert!(!reviewed(&binding, &other, until, &token)?);

        let mut second = member.clone();
        second.device = DeviceId::try_from_str("tablet")?;
        let mut replaced = member.clone();
        replaced.key_fingerprint = [3; 32];
        let next = NonZeroU64::new(2).ok_or("revision")?;
        for (member, grant_revision, config_revision) in [
            (&second, NonZeroU64::MIN, NonZeroU64::MIN),
            (&replaced, NonZeroU64::MIN, NonZeroU64::MIN),
            (&member, next, NonZeroU64::MIN),
            (&member, NonZeroU64::MIN, next),
        ] {
            let foreign = ReviewBinding {
                instance: &instance,
                member,
                grant_revision,
                config_revision,
            };
            assert!(!reviewed(&foreign, &exact, until, &token)?);
        }
        Ok(())
    }

    #[test]
    fn a_first_decision_needs_a_running_review() -> TestResult {
        let until = Timestamp::from_second(90)?;
        for (now, allowed) in [(0, true), (89, true), (90, false), (91, false), (-1, false)] {
            assert_eq!(timely(Timestamp::from_second(now)?, until), allowed);
        }
        Ok(())
    }

    #[test]
    fn a_row_shows_one_plain_line_and_never_a_result_without_a_time() -> TestResult {
        let found = |objective: &str, updated_at| -> TestResult<Decidable> {
            Ok(Decidable {
                target: target()?,
                reference: reference(),
                content: Some(AssistantResultContent::Cycle {
                    objective: objective.into(),
                    criteria: vec!["a".into()],
                    attempt_epoch: NonZeroU64::MIN,
                    sequence: NonZeroU64::MIN,
                    verified_criteria: std::num::NonZeroU32::MIN,
                }),
                updated_at,
            })
        };
        let row = listed(
            found("\n  Read the file\nand more", Some(Timestamp::UNIX_EPOCH))?,
            true,
        )?;
        assert_eq!(row.title.as_deref(), Some("Read the file"));
        assert!(row.requires_owner_acceptance && row.from.is_none() && row.server.is_none());
        assert!(listed(found("Read", None)?, true).is_err());
        Ok(())
    }

    #[test]
    fn a_row_from_another_server_names_its_sender_and_server() -> TestResult {
        let found = |content| -> TestResult<Decidable> {
            Ok(Decidable {
                target: AssistantResultTarget::Peer {
                    work: WorkId::try_from_str("work")?,
                },
                reference: reference(),
                content,
                updated_at: Some(Timestamp::UNIX_EPOCH),
            })
        };
        let content = AssistantResultContent::Peer {
            from: AssistantInstanceId::parse("other")?,
            server: NodeId::try_from_str("second-server")?,
            work_kind: AssistantContributionKind::Analysis,
            state: WorkState::Completed,
            receipt: ContentDigest::of(b"receipt"),
            untrusted_output: None,
        };
        let row = listed(found(Some(content))?, true)?;
        assert_eq!(
            row.from.as_ref().map(AssistantInstanceId::as_str),
            Some("other")
        );
        assert_eq!(
            row.server.as_ref().map(NodeId::as_str),
            Some("second-server")
        );
        assert!(row.title.is_none());
        assert!(listed(found(None)?, true).is_err());
        Ok(())
    }

    #[test]
    fn text_from_other_servers_needs_the_approving_device() -> TestResult {
        let peer = AssistantResultTarget::Peer {
            work: WorkId::try_from_str("work")?,
        };
        for (action, needed) in [
            (Action::List {}, false),
            // It leaves these results out and says that it is partial.
            (Action::ListAll {}, false),
            (Action::Inspect { target: target()? }, false),
            (
                Action::Inspect {
                    target: peer.clone(),
                },
                true,
            ),
            (Action::Compare { target: target()? }, true),
            (Action::Compare { target: peer }, true),
            // Every decision has its own check.
            (Action::Preview { change: change()? }, false),
        ] {
            assert_eq!(needs_decider(&action), needed);
        }
        Ok(())
    }

    #[test]
    fn oversized_content_is_reported_as_not_shown() -> TestResult {
        let reply = |objective: String| -> TestResult<Reply> {
            Ok(Reply {
                instance: instance()?,
                definition: DefinitionRef {
                    id: "harwness.agent.fixture-uia@1".to_owned(),
                    revision: NonZeroU64::MIN,
                    digest: ContentDigest::of(b"definition"),
                },
                config_revision: NonZeroU64::MIN,
                grant_revision: NonZeroU64::MIN,
                sharing_revision: NonZeroU64::MIN,
                checked_at: Timestamp::UNIX_EPOCH,
                expires_at: Timestamp::from_second(90)?,
                writable: true,
                result: Outcome::View {
                    target: target()?,
                    result: reference(),
                    requires_owner_acceptance: true,
                    current: None,
                    history: Vec::new(),
                    content: Some(AssistantResultContent::Cycle {
                        objective,
                        criteria: Vec::new(),
                        attempt_epoch: NonZeroU64::MIN,
                        sequence: NonZeroU64::MIN,
                        verified_criteria: std::num::NonZeroU32::MIN,
                    }),
                },
            })
        };
        for (objective, shown) in [
            ("Read".to_owned(), true),
            ("a".repeat(MAX_REPLY_BYTES), false),
        ] {
            let Outcome::View { content, .. } = bounded(reply(objective)?)?.result else {
                return Err("view".into());
            };
            assert_eq!(content.is_some(), shown);
        }
        Ok(())
    }
}
