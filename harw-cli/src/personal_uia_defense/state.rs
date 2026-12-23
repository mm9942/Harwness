//! Policy lives with the verified profile. One primary per owner and rule,
//! independent of instance, prevents two assistants from silently co-owning it.
//! The roster/epoch/catalog lock is held for every read and compare-and-swap.
//! An assignment with terms covers several rules under the same principle.

mod change;
pub(super) mod files;
#[cfg(test)]
pub(super) mod fixture;
mod index;
pub(super) mod roster;
mod terms;
mod usage;

use std::{
    fs::File,
    num::{NonZeroU32, NonZeroU64},
    os::{fd::AsFd as _, unix::fs::MetadataExt as _},
    path::Path,
};

use harw_fsutil::same_file_at;
use harw_ops::dod_assignment::DodFinding;
use harw_plan_bridge::team_contribution::{MAX_WORK_TOKENS, MAX_WORK_WALL_SECS};
use harw_protocol::{
    dod::incident::{FactRevisions, ReviewField},
    uia::{
        AssistantDefenseDuty, AssistantDefenseProcessor, AssistantInstanceId, AssistantInstanceKey,
        AssistantInstanceRef, AssistantScope, CoordinatorRef,
    },
};
use harw_session_host::{
    HostError, membership::VerifiedUserMembership, uia_catalog::PersonalUiaRecord,
    uia_grants::UNTIL_REVOKED,
};
use harw_types::{ContentDigest, DeviceId, HostId};
use serde::{Deserialize, Serialize};
use time::OffsetDateTime;

use super::{Action, Result, analysis::Execution, assessment::Decision, denied, digest};
use crate::personal_uia_grant::{Target, active_device};
use crate::personal_uia_provision::open_private;
pub(super) use terms::Terms;
pub(super) use usage::Charge;

pub(super) type Duty = AssistantDefenseDuty;

/// Duties which exist only together with stored terms.
const ADDED_DUTIES: [Duty; 5] = [
    Duty::Notify,
    Duty::Correlate,
    Duty::Diagnose,
    Duty::ChatEvidence,
    Duty::Custody,
];

const MAX_BYTES: usize = 64 * 1024;
pub(super) const MAX_DECISIONS: usize = 32;
pub(super) const MAX_REVIEWERS: usize = 8;

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Principal {
    pub assistant: AssistantInstanceRef,
    pub catalog: ContentDigest,
    pub device: DeviceId,
    pub membership: ContentDigest,
    /// The leading rule. An assignment with terms can cover more.
    pub rule: String,
    /// Keeps the id stable while the leading rule changes. None anchors the
    /// assignment at the slot of its rule.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scope_key: Option<ContentDigest>,
}

impl Principal {
    pub(super) fn identity(member: &VerifiedUserMembership) -> Result<ContentDigest> {
        digest(&(
            &member.user_id,
            &member.tenant,
            &member.device,
            &member.node,
            member.key_fingerprint,
            member.issued_revision,
        ))
    }

    pub(super) fn assigned(
        directory: &File,
        member: &VerifiedUserMembership,
    ) -> Result<Vec<Assignment>> {
        index::candidates(directory, member)
    }

    pub(super) fn bind(
        record: &PersonalUiaRecord,
        member: &VerifiedUserMembership,
        epoch: NonZeroU64,
        rule: &str,
    ) -> Result<Self> {
        record.require_active()?;
        Self::named(record, member, epoch, rule)
    }

    /// Only names the assistant for a withdrawal, in any lifecycle state. It
    /// never makes a duty effective, because the catalog digest covers the
    /// lifecycle and the revision of the record.
    fn named(
        record: &PersonalUiaRecord,
        member: &VerifiedUserMembership,
        epoch: NonZeroU64,
        rule: &str,
    ) -> Result<Self> {
        if member.user_id != record.instance.scope.user_id
            || member.tenant != record.instance.scope.tenant
            || !harw_ops::dod_assignment::valid_rule(rule)
        {
            return Err(HostError::Revoked);
        }
        let principal = Self {
            assistant: AssistantInstanceRef {
                key: record.instance.clone(),
                coordinator: CoordinatorRef {
                    node: record.coordinator_node.clone(),
                    key_fingerprint: record.coordinator_key,
                    epoch,
                },
            },
            catalog: digest(record)?,
            membership: Self::identity(member)?,
            device: member.device.clone(),
            rule: rule.to_owned(),
            scope_key: None,
        };
        principal
            .assistant
            .validate()
            .map_err(|_| HostError::Revoked)?;
        Ok(principal)
    }

    /// The same assignment for a current record, membership and epoch.
    pub(super) fn rebind(
        &self,
        record: &PersonalUiaRecord,
        member: &VerifiedUserMembership,
        epoch: NonZeroU64,
    ) -> Result<Self> {
        let mut principal = Self::bind(record, member, epoch, &self.rule)?;
        principal.scope_key = self.scope_key;
        Ok(principal)
    }

    pub(super) fn id(&self) -> Result<ContentDigest> {
        let scope = &self.assistant.key.scope;
        match &self.scope_key {
            None => Self::rule_id(scope, &self.rule),
            Some(key) => digest(&("harw.dod.assignment.v2", scope, key)),
        }
    }

    fn rule_id(scope: &AssistantScope, rule: &str) -> Result<ContentDigest> {
        digest(&("harw.dod.primary.v1", scope, rule))
    }

    pub(super) fn slot(&self) -> Result<String> {
        self.id().map(slot_name)
    }

    pub(super) fn slot_for(scope: &AssistantScope, rule: &str) -> Result<String> {
        Self::rule_id(scope, rule).map(slot_name)
    }

    /// The refusal which names this assistant as the current one.
    pub(super) fn occupied(&self) -> HostError {
        denied(&format!(
            "Diese Regel begleitet bereits die Assistenz {}. Zuerst deren Zuweisung beenden.",
            self.assistant.key.instance_id.as_str()
        ))
    }
}

pub(super) fn slot_name(id: ContentDigest) -> String {
    format!("dod-assignment-{id}.json")
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Installation {
    pub host: HostId,
    pub identity: (u64, u64),
    pub dispatcher: String,
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Grant {
    pub revision: NonZeroU64,
    pub expires_unix: i64,
    pub orient: bool,
    pub recommend: bool,
    pub analyze: bool,
    pub recover: bool,
    pub learn: bool,
    /// Only the duties which did not exist in the first version.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub duties: Vec<Duty>,
}

impl Grant {
    pub fn of(revision: NonZeroU64, expires_unix: i64, duties: &[Duty]) -> Self {
        let has = |duty| duties.contains(&duty);
        Self {
            revision,
            expires_unix,
            orient: has(Duty::Orient),
            recommend: has(Duty::Recommend),
            analyze: has(Duty::Analyze),
            recover: has(Duty::Recover),
            learn: has(Duty::Learn),
            duties: ADDED_DUTIES.into_iter().filter(|duty| has(*duty)).collect(),
        }
    }

    pub fn has(&self, duty: Duty) -> bool {
        match duty {
            Duty::Orient => self.orient,
            Duty::Recommend => self.recommend,
            Duty::Analyze => self.analyze,
            Duty::Recover => self.recover,
            Duty::Learn => self.learn,
            Duty::Notify
            | Duty::Correlate
            | Duty::Diagnose
            | Duty::ChatEvidence
            | Duty::Custody => self.duties.contains(&duty),
        }
    }

    pub fn all(&self) -> Vec<Duty> {
        [
            Duty::Orient,
            Duty::Recommend,
            Duty::Analyze,
            Duty::Recover,
            Duty::Learn,
        ]
        .into_iter()
        .chain(ADDED_DUTIES)
        .filter(|duty| self.has(*duty))
        .collect()
    }

    /// None is pure observation.
    fn permits(&self, duty: Option<Duty>) -> bool {
        duty.is_none_or(|duty| self.has(duty))
    }

    fn added_valid(&self, with_terms: bool) -> bool {
        (with_terms || self.duties.is_empty())
            && self.duties.iter().enumerate().all(|(index, duty)| {
                ADDED_DUTIES.contains(duty) && !self.duties[..index].contains(duty)
            })
    }
}

/// The duty an owner command needs. Every other command stays refused.
pub(super) fn required(action: &Action) -> Result<Option<Duty>> {
    match action {
        Action::Observe(_) | Action::Review { .. } => Ok(None),
        Action::Orient(_) => Ok(Some(Duty::Orient)),
        Action::Recommend(_) => Ok(Some(Duty::Recommend)),
        Action::Recover(_) | Action::Recovery { .. } => Ok(Some(Duty::Recover)),
        Action::Analyze { .. } => Ok(Some(Duty::Analyze)),
        Action::Learn { .. } | Action::Preferences { .. } => Ok(Some(Duty::Learn)),
        Action::Evidence {
            action:
                crate::cli::DodEvidenceAction::Collect { .. }
                | crate::cli::DodEvidenceAction::Examine { .. }
                | crate::cli::DodEvidenceAction::Export { .. },
        } => Ok(Some(Duty::Custody)),
        _ => Err(HostError::Revoked),
    }
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Assignment {
    pub principal: Principal,
    pub source: Installation,
    pub revision: NonZeroU64,
    pub expires_unix: i64,
    pub grant: Option<Grant>,
    pub decisions: Vec<Decision>,
    pub execution: Option<Execution>,
    /// None is exactly the one rule of the principal without further limits.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub terms: Option<Terms>,
}

impl Assignment {
    pub fn permanent(&self) -> bool {
        self.expires_unix == unlimited()
    }

    /// An assignment until revoked outlives a new start of the same host. One
    /// with an end stays bound to its exact epoch, and an epoch before that of
    /// the assignment never matches.
    fn bound_epoch(&self, live: NonZeroU64) -> NonZeroU64 {
        let own = self.principal.assistant.coordinator.epoch;
        if self.permanent() && own <= live {
            own
        } else {
            live
        }
    }

    /// The principal of this assignment for a current record and membership.
    pub fn rebind(
        &self,
        record: &PersonalUiaRecord,
        member: &VerifiedUserMembership,
        live: NonZeroU64,
    ) -> Result<Principal> {
        self.principal
            .rebind(record, member, self.bound_epoch(live))
    }

    /// The same for a withdrawal, also if the assistant is not active.
    fn named_for(
        &self,
        record: &PersonalUiaRecord,
        member: &VerifiedUserMembership,
        live: NonZeroU64,
    ) -> Result<Principal> {
        let own = &self.principal;
        let mut principal = Principal::named(record, member, self.bound_epoch(live), &own.rule)?;
        principal.scope_key = own.scope_key;
        Ok(principal)
    }

    /// Whether `instance`, named with its live epoch, is this assistant.
    pub fn serves(&self, instance: &AssistantInstanceRef) -> bool {
        let own = &self.principal.assistant;
        own.key == instance.key
            && own.coordinator.node == instance.coordinator.node
            && own.coordinator.key_fingerprint == instance.coordinator.key_fingerprint
            && own.coordinator.epoch == self.bound_epoch(instance.coordinator.epoch)
    }

    pub fn live(&self, at: i64) -> bool {
        at < self.expires_unix
    }

    pub fn covers_rule(&self, rule: &str) -> bool {
        self.terms
            .as_ref()
            .map_or(self.principal.rule == rule, |terms| terms.covers_rule(rule))
    }

    pub fn covers(&self, finding: &DodFinding<'_>) -> bool {
        self.terms
            .as_ref()
            .map_or(self.principal.rule == finding.rule, |terms| {
                terms.covers(finding)
            })
    }

    /// Every rule reserved for this assistant, also one that a newer class
    /// table no longer admits.
    pub fn covered(&self) -> Vec<String> {
        self.terms.as_ref().map_or_else(
            || vec![self.principal.rule.clone()],
            |terms| terms.covered.clone(),
        )
    }

    /// The model chosen by the owner for security assessments. None is local
    /// handling without any model.
    pub fn processor(&self) -> Option<&AssistantDefenseProcessor> {
        self.terms.as_ref()?.processor.as_ref()
    }

    /// For owner commands before a finding is known.
    pub fn authorize(&self, principal: &Principal, action: &Action, now: i64) -> Result<&Grant> {
        self.permitted(principal, required(action)?, now)
    }

    /// The check for every use of one verified finding. Holding a duty never
    /// includes answering a ticket, enforcement or signing.
    pub fn authorize_duty(
        &self,
        principal: &Principal,
        duty: Option<Duty>,
        finding: &DodFinding<'_>,
        now: i64,
    ) -> Result<&Grant> {
        let grant = self.permitted(principal, duty, now)?;
        if !self.covers(finding) {
            return Err(HostError::Revoked);
        }
        Ok(grant)
    }

    fn permitted(&self, principal: &Principal, duty: Option<Duty>, now: i64) -> Result<&Grant> {
        let grant = self.grant.as_ref().ok_or(HostError::Revoked)?;
        if self.principal != *principal
            || !grant.permits(duty)
            || now >= grant.expires_unix
            || grant.expires_unix > self.expires_unix
        {
            return Err(HostError::Revoked);
        }
        Ok(grant)
    }
}

/// A confirmed remote change. It answers a lost reply only while no later
/// change exists.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Applied {
    pub review: ContentDigest,
    pub revision: u64,
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct ReviewBudget {
    pub max_tokens: NonZeroU64,
    pub wall_secs: NonZeroU32,
}

/// The owner's approval for one second opinion of another assistant. It is no
/// assignment: the reviewer gets no rule, duty or notice from it.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct ReviewerGrant {
    pub incident: ContentDigest,
    /// The incident revision which the evidence was taken from.
    pub revision: u64,
    pub bound: FactRevisions,
    pub instance: AssistantInstanceId,
    pub fields: Vec<ReviewField>,
    /// Commits to the exact bytes which the reviewer may see.
    pub evidence: ContentDigest,
    pub budget: ReviewBudget,
    pub expires_unix: i64,
    pub occurrence: NonZeroU64,
    /// Grant revision of the assignment it was given under.
    pub under: NonZeroU64,
}

impl ReviewerGrant {
    pub fn live(&self, at: i64) -> bool {
        at < self.expires_unix
    }

    fn valid(&self) -> bool {
        self.revision > 0
            && !self.fields.is_empty()
            && self
                .fields
                .iter()
                .enumerate()
                .all(|(index, field)| !self.fields[..index].contains(field))
            && (1..unlimited()).contains(&self.expires_unix)
            && self.budget.max_tokens.get() <= MAX_WORK_TOKENS
            && self.budget.wall_secs.get() <= MAX_WORK_WALL_SECS
    }
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct State {
    version: u8,
    pub revision: u64,
    pub assignment: Option<Assignment>,
    #[serde(
        default,
        skip_serializing_if = "super::preferences::Preferences::is_empty"
    )]
    pub preferences: super::preferences::Preferences,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub applied: Option<Applied>,
    /// Open approvals for a second opinion. An entry without effect may stay
    /// until the next change, see [`State::reviewing`].
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub reviewers: Vec<ReviewerGrant>,
}

impl State {
    pub fn empty() -> Self {
        Self {
            version: 1,
            revision: 0,
            assignment: None,
            preferences: Default::default(),
            applied: None,
            reviewers: Vec::new(),
        }
    }

    pub fn next_revision(&self) -> Result<NonZeroU64> {
        self.revision
            .checked_add(1)
            .and_then(NonZeroU64::new)
            .ok_or(HostError::Revoked)
    }

    /// The same state one revision later. The new revision uses up the
    /// confirmation of a command which changes nothing else here.
    pub fn revised(&self) -> Result<Self> {
        let mut next = self.clone();
        next.revision = self.next_revision()?.get();
        Ok(next)
    }

    /// The approval of this occurrence, while the assignment still has the
    /// exact grant it was given under. A new grant, a withdrawal and the end of
    /// the assignment therefore end it. Its own end is checked by
    /// [`ReviewerGrant::live`].
    pub fn reviewing(&self, occurrence: NonZeroU64) -> Option<&ReviewerGrant> {
        let assignment = self.assignment.as_ref()?;
        let grant = assignment.grant.as_ref()?;
        self.reviewers.iter().find(|entry| {
            entry.occurrence == occurrence
                && entry.under == grant.revision
                && entry.instance != assignment.principal.assistant.key.instance_id
        })
    }

    pub fn current(&self, principal: &Principal) -> Result<&Assignment> {
        self.assignment
            .as_ref()
            .filter(|a| a.principal == *principal)
            .ok_or(HostError::Revoked)
    }

    pub fn edit(&mut self, principal: &Principal) -> Result<&mut Assignment> {
        self.assignment
            .as_mut()
            .filter(|a| a.principal.assistant.key == principal.assistant.key)
            .ok_or(HostError::Revoked)
    }

    fn validate(&self, name: &str) -> Result<()> {
        if self.version != 1
            || self.revision == 0
            || self
                .applied
                .as_ref()
                .is_some_and(|row| row.revision > self.revision)
            // An entry which names the assistant itself is only ineffective. A
            // former reviewer can still become the assigned assistant.
            || self.reviewers.len() > MAX_REVIEWERS
            || self.reviewers.iter().enumerate().any(|(index, entry)| {
                !entry.valid()
                    || entry.under.get() > self.revision
                    || self.reviewers[..index]
                        .iter()
                        .any(|other| other.occurrence == entry.occurrence)
            })
        {
            return Err(storage());
        }
        self.preferences.validate(self).map_err(|_| storage())?;
        let Some(a) = &self.assignment else {
            return Ok(());
        };
        if a.principal.slot()? != name
            || a.principal.assistant.validate().is_err()
            || !harw_ops::dod_assignment::valid_rule(&a.principal.rule)
            || !harw_dod_client::is_uuid_v4(&a.source.dispatcher)
            || a.terms
                .as_ref()
                .map_or(a.principal.scope_key.is_some(), |terms| {
                    !terms.valid() || !terms.covered.contains(&a.principal.rule)
                })
            || a.revision.get() > self.revision
            || a.decisions.len() > MAX_DECISIONS
            || a.grant.as_ref().is_some_and(|g| {
                g.revision <= a.revision
                    || g.revision.get() > self.revision
                    || g.expires_unix > a.expires_unix
                    || !g.added_valid(a.terms.is_some())
            })
            || (!a.decisions.is_empty() && !a.grant.as_ref().is_some_and(|grant| grant.learn))
            || a.decisions.iter().any(|d| !d.valid(a))
        {
            return Err(storage());
        }
        Ok(())
    }
}

/// The stored form of [`UNTIL_REVOKED`]. Files keep whole seconds.
pub(super) fn unlimited() -> i64 {
    UNTIL_REVOKED.as_second()
}

/// The end as shown to the owner. A right until revoked has no date.
pub(super) fn shown_end(expires_unix: i64) -> Option<i64> {
    (expires_unix != unlimited()).then_some(expires_unix)
}

/// A chosen end. It never reaches the value reserved for no end at all.
pub(super) fn expiry(value: &str, now: i64) -> Result<i64> {
    let end = value
        .parse::<jiff::Timestamp>()
        .map_err(|_| denied("Das Ablaufdatum muss ein RFC-3339-Zeitstempel sein."))?
        .as_second();
    if end <= now || end >= unlimited() {
        return Err(denied(
            "Das Ablaufdatum muss in der Zukunft liegen. Zuweisung und Freigabe gelten ohne Datum bis zum Widerruf.",
        ));
    }
    Ok(end)
}

pub(super) fn now() -> i64 {
    OffsetDateTime::now_utc().unix_timestamp()
}

pub(super) struct Locked<'a> {
    pub principal: Principal,
    pub current: State,
    pub remote: &'a File,
    /// The requested rule. The principal carries the leading one.
    pub rule: String,
    /// Host epoch now. The principal can name an earlier one.
    pub live: NonZeroU64,
    name: String,
}

impl<'a> Locked<'a> {
    pub fn at(
        remote: &'a File,
        principal: Principal,
        current: State,
        name: String,
        rule: String,
    ) -> Self {
        let live = principal.assistant.coordinator.epoch;
        Self {
            principal,
            current,
            remote,
            rule,
            live,
            name,
        }
    }

    /// The principal for a new assignment, which starts at the live epoch.
    pub fn renewed(&self) -> Principal {
        let mut principal = self.principal.clone();
        principal.assistant.coordinator.epoch = self.live;
        principal
    }

    /// The live assignment which already holds a rule of `next`. A single
    /// rule can still replace another single rule in the same slot.
    pub fn conflict(&self, next: &State) -> Result<Option<Principal>> {
        let Some(new) = &next.assignment else {
            return Ok(None);
        };
        let at = now();
        if let Some(old) = &self.current.assignment
            && old.live(at)
            && old.principal.assistant.key != new.principal.assistant.key
            && (old.terms.is_some() || new.terms.is_some())
        {
            return Ok(Some(old.principal.clone()));
        }
        roster::conflict(self.remote, new, &self.name, at)
    }

    /// Whether other readers find this assignment by its owner. One from
    /// before the roster is listed again once the owner renews it.
    pub fn listed(&self) -> Result<bool> {
        let scope = &self.principal.assistant.key.scope;
        Ok(roster::states(self.remote, scope)?
            .iter()
            .any(|(name, _)| *name == self.name))
    }

    pub fn store(&self, next: &State) -> Result<()> {
        self.store_guarded(next, || true)
    }

    /// Checks `authorized` once more directly before the file is replaced.
    pub fn store_guarded(&self, next: &State, authorized: impl FnOnce() -> bool) -> Result<()> {
        // Keep other new assignments of this owner out until this one is
        // written. The claim precedes the assignment's own lock.
        let assigned = next
            .assignment
            .as_ref()
            .filter(|a| a.revision.get() == next.revision);
        let claim = assigned
            .map(|a| roster::Claim::hold(self.remote, &a.principal.assistant.key.scope))
            .transpose()?;
        // The catalogue holds a shared read guard. Serialize edits to this
        // assignment independently before checking its exact predecessor.
        let _write_lock = files::exclusive(self.remote, &self.name)?;
        if next.revision != self.current.next_revision()?.get()
            || read(self.remote, &self.name)? != self.current
        {
            return Err(HostError::Revoked);
        }
        next.validate(&self.name)?;
        if let Some((claim, assignment)) = claim.as_ref().zip(assigned) {
            if self.conflict(next)?.is_some() {
                return Err(HostError::Revoked);
            }
            claim.add(assignment.principal.id()?)?;
        }
        // Write the lookup hint first. An interrupted write can leave a
        // stale hint, never a grant without a confirmed assignment record.
        if let Some(assignment) = &next.assignment {
            index::register(self.remote, assignment)?;
        }
        files::save_checked(self.remote, &self.name, next, authorized)
    }
}

/// The live assignment for `rule`, by its own slot or through the roster.
/// The caller still checks its principal, grant and exact coverage.
pub(super) fn covering(
    directory: &File,
    scope: &AssistantScope,
    rule: &str,
    at: i64,
) -> Result<Option<(String, State)>> {
    let name = Principal::slot_for(scope, rule)?;
    let state = read(directory, &name)?;
    if state.assignment.as_ref().is_some_and(|a| a.live(at)) {
        return Ok(Some((name, state)));
    }
    Ok(roster::states(directory, scope)?
        .into_iter()
        .find(|(_, state)| {
            state
                .assignment
                .as_ref()
                .is_some_and(|a| a.live(at) && a.covers_rule(rule))
        }))
}

/// What a command can find and for which assistant.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Reach {
    /// The effective assignment of an active assistant.
    Current,
    /// Also an ended assignment of the same active assistant, to show it.
    Stale,
    /// Also for an assistant which is no longer active. Only for commands
    /// which take something back.
    Withdrawal,
}

pub(super) fn with_locked<T>(
    target: &Target,
    rule: &str,
    operation: impl FnOnce(Locked<'_>) -> Result<T>,
) -> Result<T> {
    with_locked_at(target, rule, Reach::Current, operation)
}

/// A wider reach finds more, it never makes an assignment effective.
pub(super) fn with_locked_at<T>(
    target: &Target,
    rule: &str,
    reach: Reach,
    operation: impl FnOnce(Locked<'_>) -> Result<T>,
) -> Result<T> {
    target.with_current_work_directory_at_live_epoch(|_, _, record, epoch| {
        let remote = open_private(target.remote_dir())?;
        let meta = remote.metadata()?;
        if (meta.dev(), meta.ino()) != target.directory_identity()? {
            return Err(HostError::Revoked);
        }
        let member = target.member();
        if active_device(target.remote_dir(), member)?.tier != harw_types::PermissionTier::Owner {
            return Err(HostError::Revoked);
        }
        let stale = reach != Reach::Current;
        let (name, current) = resolve(&remote, &record.instance, rule, stale, now())?;
        let principal = match (&current.assignment, reach) {
            (Some(assignment), Reach::Withdrawal) => assignment.named_for(record, member, epoch)?,
            (None, Reach::Withdrawal) => Principal::named(record, member, epoch, rule)?,
            (Some(assignment), _) => assignment.rebind(record, member, epoch)?,
            (None, _) => Principal::bind(record, member, epoch, rule)?,
        };
        let mut locked = Locked::at(&remote, principal, current, name, rule.to_owned());
        locked.live = epoch;
        operation(locked)
    })
}

fn resolve(
    directory: &File,
    instance: &AssistantInstanceKey,
    rule: &str,
    stale: bool,
    at: i64,
) -> Result<(String, State)> {
    let scope = &instance.scope;
    if let Some(found) = covering(directory, scope, rule, at)? {
        return Ok(found);
    }
    let name = Principal::slot_for(scope, rule)?;
    let exact = read(directory, &name)?;
    if stale
        && exact.assignment.is_none()
        && let Some(found) = roster::states(directory, scope)?
            .into_iter()
            .find(|(_, state)| {
                state.assignment.as_ref().is_some_and(|a| {
                    a.principal.assistant.key == *instance
                        && a.covered().iter().any(|row| row == rule)
                })
            })
    {
        return Ok(found);
    }
    Ok((name, exact))
}

fn storage() -> HostError {
    HostError::Storage("Ungültiger oder nicht sicher lesbarer DoD-Zuweisungsspeicher.".into())
}

/// Readers never create a policy or a lock file. A grant was written
/// using the same lock, so its absence on a nonempty slot is a refusal.
pub(super) struct Pinned {
    lock: File,
    name: String,
    pub state: State,
}

impl Pinned {
    pub fn hold(directory: &File, name: String, state: State) -> Result<Self> {
        let lock = files::shared(directory, &name)?;
        let pinned = Self { lock, name, state };
        pinned.confirm(directory)?;
        Ok(pinned)
    }

    pub fn confirm(&self, directory: &File) -> Result<()> {
        let path = format!("{}.lock", self.name);
        if self.lock.metadata()?.nlink() != 1
            || !same_file_at(directory.as_fd(), Path::new(&path), &self.lock)?
            || read(directory, &self.name)? != self.state
        {
            return Err(HostError::Revoked);
        }
        Ok(())
    }
}

pub(super) fn read(directory: &File, name: &str) -> Result<State> {
    let Some(state) = files::load::<State>(directory, name)? else {
        return Ok(State::empty());
    };
    state.validate(name)?;
    Ok(state)
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::PermissionsExt as _;

    use super::*;

    type TestResult<T = ()> = std::result::Result<T, Box<dyn std::error::Error>>;

    fn entry(occurrence: u64, under: NonZeroU64, expires_unix: i64) -> TestResult<ReviewerGrant> {
        Ok(ReviewerGrant {
            incident: ContentDigest::of(b"incident"),
            revision: 1,
            bound: FactRevisions::FIRST,
            instance: AssistantInstanceId::parse("assistant-b")?,
            fields: vec![ReviewField::Findings, ReviewField::Impact],
            evidence: ContentDigest::of(b"evidence"),
            budget: ReviewBudget {
                max_tokens: fixture::revision(16_000)?,
                wall_secs: NonZeroU32::MIN,
            },
            expires_unix,
            occurrence: fixture::revision(occurrence)?,
            under,
        })
    }

    /// A granted assignment with one open approval.
    fn reviewed(principal: &Principal, end: i64) -> TestResult<State> {
        let state = fixture::assigned(principal, None, end)?;
        let mut state = state.granted(principal, &[Duty::Orient], end, now())?;
        let under = state.current(principal)?.grant.as_ref().ok_or("grant")?;
        let entry = entry(1, under.revision, end)?;
        state.reviewers.push(entry);
        Ok(state)
    }

    #[test]
    fn a_state_without_reviewers_keeps_its_bytes() -> TestResult {
        let principal = fixture::principal("assistant-a", "exec")?;
        let mut state = fixture::assigned(&principal, None, now() + 600)?;
        let old = serde_json::to_string(&state)?;
        assert!(!old.contains("reviewers"));
        let read: State = serde_json::from_str(&old)?;
        assert!(read == state);
        assert_eq!(serde_json::to_string(&read)?, old);

        state.reviewers = vec![entry(1, NonZeroU64::MIN, now() + 60)?];
        let stored = serde_json::to_string(&state)?;
        assert!(serde_json::from_str::<State>(&stored)? == state);
        Ok(())
    }

    #[test]
    fn every_change_of_the_grant_ends_an_open_approval() -> TestResult {
        let principal = fixture::principal("assistant-a", "exec")?;
        let at = now();
        let end = at + 600;
        let state = reviewed(&principal, end)?;
        let one = NonZeroU64::MIN;
        state.validate(&principal.slot()?)?;
        let open = state.reviewing(one).ok_or("open")?;
        assert!(open.live(end - 1) && !open.live(end));
        assert!(state.reviewing(fixture::revision(2)?).is_none());
        // A command which changes no right keeps it.
        assert!(state.revised()?.reviewing(one).is_some());

        for ended in [
            state.revoked(&principal)?,
            state.granted(&principal, &[Duty::Orient], end, at)?,
            state.unassigned(&principal)?,
            state.assigned(&principal, fixture::source()?, None, end)?,
        ] {
            assert!(ended.reviewing(one).is_none());
            ended.validate(&principal.slot()?)?;
        }
        Ok(())
    }

    #[test]
    fn an_approval_is_bounded_and_unique() -> TestResult {
        let principal = fixture::principal("assistant-a", "exec")?;
        let slot = principal.slot()?;
        let state = reviewed(&principal, now() + 600)?;
        let changes: [fn(&mut ReviewerGrant); 8] = [
            |entry| entry.revision = 0,
            |entry| entry.fields.clear(),
            |entry| entry.fields = vec![ReviewField::Impact; 2],
            |entry| entry.expires_unix = 0,
            |entry| entry.expires_unix = unlimited(),
            |entry| entry.budget.max_tokens = NonZeroU64::MAX,
            |entry| entry.budget.wall_secs = NonZeroU32::MAX,
            |entry| entry.under = NonZeroU64::MAX,
        ];
        for (index, change) in changes.into_iter().enumerate() {
            let mut changed = state.clone();
            change(&mut changed.reviewers[0]);
            assert!(changed.validate(&slot).is_err(), "{index}");
            // Also without an assignment.
            changed.assignment = None;
            assert!(changed.validate(&slot).is_err(), "{index}");
        }
        let mut many = state;
        for occurrence in 2..=MAX_REVIEWERS as u64 {
            let mut next = many.reviewers[0].clone();
            next.occurrence = fixture::revision(occurrence)?;
            many.reviewers.push(next);
        }
        many.validate(&slot)?;
        let mut again = many.clone();
        again.reviewers[1].occurrence = NonZeroU64::MIN;
        assert!(again.validate(&slot).is_err());
        let mut next = many.reviewers[0].clone();
        next.occurrence = fixture::revision(MAX_REVIEWERS as u64 + 1)?;
        many.reviewers.push(next);
        assert!(many.validate(&slot).is_err());
        Ok(())
    }

    #[test]
    fn a_reviewer_holds_no_assignment_and_can_still_get_one() -> TestResult {
        let temp = tempfile::tempdir()?;
        std::fs::set_permissions(temp.path(), std::fs::Permissions::from_mode(0o700))?;
        let directory = open_private(temp.path())?;
        let primary = fixture::principal("assistant-a", "exec")?;
        let reviewer = fixture::principal("assistant-b", "exec")?;
        let at = now();
        let end = at + 600;
        let slot = primary.slot()?;
        let scope = &primary.assistant.key.scope;
        fixture::put(&directory, &primary, None, end)?;

        let locked = |current: State| {
            Locked::at(
                &directory,
                primary.clone(),
                current,
                slot.clone(),
                "exec".into(),
            )
        };
        let current = read(&directory, &slot)?;
        let granted = current.granted(&primary, &[Duty::Orient], end, at)?;
        locked(current).store(&granted)?;
        let mut open = granted.revised()?;
        let under = granted.current(&primary)?.grant.as_ref().ok_or("grant")?;
        open.reviewers = vec![entry(1, under.revision, end)?];
        let writer = locked(granted);
        assert!(writer.listed()?);
        writer.store(&open)?;

        let (name, found) = covering(&directory, scope, "exec", at)?.ok_or("covering")?;
        assert!(name == slot && found == open);
        let assignment = found.assignment.as_ref().ok_or("assignment")?;
        assert!(assignment.serves(&primary.assistant));
        assert!(!assignment.serves(&reviewer.assistant));
        let finding = DodFinding {
            rule: "exec",
            sensor: None,
        };
        assert!(
            assignment
                .authorize_duty(&reviewer, None, &finding, at)
                .is_err()
        );
        assert!(found.current(&reviewer).is_err());

        // A single rule can move to the former reviewer. The entry then names
        // the assistant itself and has no effect.
        let mut moved = open.assigned(&reviewer, fixture::source()?, None, end)?;
        moved = moved.granted(&reviewer, &[], end, at)?;
        let under = moved.current(&reviewer)?.grant.as_ref().ok_or("grant")?;
        moved.reviewers[0].under = under.revision;
        assert!(moved.reviewing(NonZeroU64::MIN).is_none());
        moved.validate(&slot)?;
        Ok(())
    }
}
