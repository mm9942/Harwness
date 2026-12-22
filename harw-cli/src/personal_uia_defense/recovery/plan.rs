//! The rules of a recovery plan, without any file or clock. A step holds only
//! what the owner approved and reported. States, blockers and the result are
//! derived on every read, so no stored field can claim a recovery.

use harw_protocol::dod::incident::{FindingOccurrence, IncidentRecord};
use harw_session_host::HostError;
use harw_types::ContentDigest;
use serde::{Deserialize, Serialize};

use super::{Result, denied, digest};
use crate::cli::{DodRecoveryExecutor, DodRecoveryOmission, DodRecoveryOutcome as Outcome};

pub(super) const MAX_STEPS: usize = 16;
pub(super) const MAX_ENTRIES: usize = 8;
pub(super) const MAX_FORMER: usize = 32;
const MAX_NAME: usize = 128;
const MAX_VERSION: usize = 64;
const MAX_SCOPE: usize = 200;
const MAX_TARGET: usize = 512;

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct RecoveryPlan {
    pub version: u8,
    pub incident: ContentDigest,
    /// Counts the plan command only. An approval belongs to one revision.
    pub revision: u64,
    /// The complete plan before this revision.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub previous: Option<ContentDigest>,
    pub created_at: i64,
    /// The enrolled membership of the owner device, not a name.
    pub author: ContentDigest,
    pub not_needed: Vec<DodRecoveryOmission>,
    pub steps: Vec<RecoveryStep>,
    /// Target identities which never count as a fresh start, oldest first.
    pub former: Vec<ContentDigest>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub verification: Option<Verification>,
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct RecoveryStep {
    /// Commits to the kind, not to the incident. It outlives a joined incident.
    pub id: ContentDigest,
    pub kind: StepKind,
    pub log: Vec<StepEntry>,
    /// Entries which no longer fit, oldest first.
    pub omitted: u32,
}

/// In the order of the steps in a plan.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub(super) enum StepKind {
    Package {
        name: String,
        version: String,
        digest: String,
    },
    Image {
        name: String,
        version: String,
        digest: String,
    },
    Configuration {
        name: String,
        version: String,
        digest: String,
    },
    RestoreData {
        backup: String,
        scope: String,
        taken_unix: i64,
        digest: String,
    },
    /// Only the name of the access, never its value.
    RenewCredential { name: String },
    FreshStart { target: String },
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct StepEntry {
    pub event: StepEvent,
    pub at: i64,
    pub actor: ContentDigest,
    pub revision: u64,
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "event", rename_all = "snake_case", deny_unknown_fields)]
pub(super) enum StepEvent {
    Approved {
        /// The target before a fresh start, only for that step.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        before: Option<Baseline>,
    },
    /// What the owner reported. It never verifies anything.
    Recorded {
        outcome: Outcome,
        executor: DodRecoveryExecutor,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        evidence: Option<ContentDigest>,
        /// Read by Harw itself, only for a finished fresh start.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        target: Option<ContentDigest>,
    },
}

#[derive(Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case", deny_unknown_fields)]
pub(super) enum Baseline {
    Absent,
    Present { target: ContentDigest },
}

/// A passed and confirmed check of the new target. It holds for that moment.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Verification {
    pub at: i64,
    pub actor: ContentDigest,
    pub revision: u64,
    pub target: ContentDigest,
    pub snapshot_unix: i64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum StepState {
    Open,
    Approved,
    Running,
    Done,
    Failed,
    Uncertain,
}

impl From<Outcome> for StepState {
    fn from(outcome: Outcome) -> Self {
        match outcome {
            Outcome::Running => Self::Running,
            Outcome::Done => Self::Done,
            Outcome::Failed => Self::Failed,
            Outcome::Uncertain => Self::Uncertain,
        }
    }
}

fn state_after(last: Option<&StepEntry>, revision: u64) -> StepState {
    match last.map(|entry| (&entry.event, entry.revision)) {
        None => StepState::Open,
        Some((StepEvent::Approved { .. }, given)) if given != revision => StepState::Open,
        Some((StepEvent::Approved { .. }, _)) => StepState::Approved,
        Some((StepEvent::Recorded { outcome, .. }, _)) => (*outcome).into(),
    }
}

/// The one rule for every change of a step. An unclear outcome is settled
/// first and never approved again directly.
fn allows(state: StepState, event: &StepEvent) -> bool {
    match event {
        StepEvent::Approved { .. } => matches!(state, StepState::Open | StepState::Failed),
        StepEvent::Recorded { outcome, .. } => match state {
            StepState::Approved => true,
            StepState::Running => *outcome != Outcome::Running,
            StepState::Uncertain => matches!(outcome, Outcome::Done | Outcome::Failed),
            StepState::Open | StepState::Done | StepState::Failed => false,
        },
    }
}

fn text(value: &str, limit: usize) -> bool {
    (1..=limit).contains(&value.len())
        && value.trim() == value
        && !value
            .chars()
            .any(|sign| sign.is_control() || matches!(sign, '"' | '\\'))
}

fn content_digest(value: &str) -> bool {
    [("sha256:", 64), ("sha512:", 128)]
        .iter()
        .any(|(prefix, length)| {
            value.strip_prefix(*prefix).is_some_and(|hex| {
                hex.len() == *length
                    && hex
                        .bytes()
                        .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
            })
        })
}

/// A full cgroup path. Unit names may contain an escape with a backslash.
fn cgroup(value: &str) -> bool {
    value.len() <= MAX_TARGET
        && value.trim() == value
        && !value.chars().any(|sign| sign.is_control() || sign == '"')
        && value.strip_prefix("/sys/fs/cgroup/").is_some_and(|rest| {
            rest.split('/')
                .all(|part| !matches!(part, "" | "." | ".."))
        })
}

fn distinct<T: PartialEq>(rows: &[T]) -> bool {
    rows.iter()
        .enumerate()
        .all(|(index, row)| !rows[..index].contains(row))
}

impl StepKind {
    fn rank(&self) -> u8 {
        match self {
            Self::Package { .. } => 0,
            Self::Image { .. } => 1,
            Self::Configuration { .. } => 2,
            Self::RestoreData { .. } => 3,
            Self::RenewCredential { .. } => 4,
            Self::FreshStart { .. } => 5,
        }
    }

    pub fn fresh_start(&self) -> bool {
        matches!(self, Self::FreshStart { .. })
    }

    /// The subject which the owner can also declare as not needed.
    fn subject(&self) -> Option<DodRecoveryOmission> {
        match self {
            Self::Configuration { .. } => Some(DodRecoveryOmission::Configuration),
            Self::RestoreData { .. } => Some(DodRecoveryOmission::Data),
            Self::RenewCredential { .. } => Some(DodRecoveryOmission::Credentials),
            Self::Package { .. } | Self::Image { .. } | Self::FreshStart { .. } => None,
        }
    }

    pub fn valid(&self) -> bool {
        match self {
            Self::Package {
                name,
                version,
                digest,
            }
            | Self::Image {
                name,
                version,
                digest,
            }
            | Self::Configuration {
                name,
                version,
                digest,
            } => text(name, MAX_NAME) && text(version, MAX_VERSION) && content_digest(digest),
            Self::RestoreData {
                backup,
                scope,
                taken_unix,
                digest,
            } => {
                text(backup, MAX_NAME)
                    && text(scope, MAX_SCOPE)
                    && *taken_unix > 0
                    && content_digest(digest)
            }
            Self::RenewCredential { name } => text(name, MAX_NAME),
            Self::FreshStart { target } => cgroup(target),
        }
    }

    pub fn id(&self) -> Result<ContentDigest> {
        digest(&("harw.dod.recovery.step.v1", self))
    }

    /// Who does it outside of Harw.
    pub fn human_path(&self) -> &'static str {
        match self {
            Self::Package { .. } => {
                "Du oder der Operator installiert genau dieses Paket und prüft vorher seinen Digest."
            }
            Self::Image { .. } => {
                "Du oder der Operator stellt genau dieses Image bereit und prüft vorher seinen Digest."
            }
            Self::Configuration { .. } => {
                "Du oder der Operator spielt genau diese Konfiguration ein, auch über eine gesondert bestätigte Einrichtung."
            }
            Self::RestoreData { .. } => {
                "Du oder der Operator stellt nur diesen Umfang aus der genannten Sicherung wieder her."
            }
            Self::RenewCredential { .. } => {
                "Du oder der zuständige Betreiber erneuert diesen Zugang. Den neuen Wert hier nie eingeben."
            }
            Self::FreshStart { .. } => {
                "Du oder der Operator startet den Dienst in einer neuen Umgebung. Über bestehende Sperren entscheidet nur der Operator."
            }
        }
    }
}

impl StepEvent {
    /// The fields which only a fresh start has.
    fn fits(&self, kind: &StepKind) -> bool {
        let fresh = kind.fresh_start();
        match self {
            Self::Approved { before } => before.is_some() == fresh,
            Self::Recorded {
                outcome, target, ..
            } => target.is_some() == (fresh && *outcome == Outcome::Done),
        }
    }

    fn target(&self) -> Option<ContentDigest> {
        match self {
            Self::Approved {
                before: Some(Baseline::Present { target }),
            } => Some(*target),
            Self::Approved { .. } => None,
            Self::Recorded { target, .. } => *target,
        }
    }
}

impl RecoveryStep {
    fn new(kind: StepKind) -> Result<Self> {
        Ok(Self {
            id: kind.id()?,
            kind,
            log: Vec::new(),
            omitted: 0,
        })
    }

    pub fn state(&self, revision: u64) -> StepState {
        state_after(self.log.last(), revision)
    }

    /// Replays the whole history through the same rule as a new entry.
    fn valid(&self, revision: u64) -> bool {
        self.kind.valid()
            && self.kind.id().is_ok_and(|id| id == self.id)
            && self.log.len() <= MAX_ENTRIES
            && (self.omitted == 0 || !self.log.is_empty())
            && self.log.iter().enumerate().all(|(index, entry)| {
                let last = index.checked_sub(1).and_then(|before| self.log.get(before));
                let lost = last.is_none() && self.omitted > 0;
                entry.event.fits(&self.kind)
                    && (1..=revision).contains(&entry.revision)
                    && last.is_none_or(|last| last.revision <= entry.revision)
                    && (lost || allows(state_after(last, entry.revision), &entry.event))
            })
    }
}

impl RecoveryPlan {
    /// The next revision. It keeps what happened to an unchanged step, but
    /// never an approval, and starts over where the incident moved on.
    pub fn revise(
        old: Option<&Self>,
        incident: ContentDigest,
        mut kinds: Vec<StepKind>,
        not_needed: Vec<DodRecoveryOmission>,
        newest_observed_unix: i64,
        at: i64,
        author: ContentDigest,
    ) -> Result<Self> {
        kinds.sort_by_key(StepKind::rank);
        let mut steps = kinds
            .into_iter()
            .map(RecoveryStep::new)
            .collect::<Result<Vec<_>>>()?;
        let revision = old
            .map_or(Some(1), |plan| plan.revision.checked_add(1))
            .ok_or(HostError::Revoked)?;
        let mut next = Self {
            version: 1,
            incident,
            revision,
            previous: old.map(digest).transpose()?,
            created_at: at,
            author,
            not_needed,
            steps: Vec::new(),
            former: old.map(|plan| plan.former.clone()).unwrap_or_default(),
            verification: None,
        };
        for before in old.iter().flat_map(|plan| &plan.steps) {
            let state = before.state(next.revision);
            let kept = steps.iter_mut().find(|step| step.id == before.id);
            if kept.is_none() && matches!(state, StepState::Running | StepState::Uncertain) {
                return Err(denied("Zuerst den Ausgang dieses Schritts klären."));
            }
            for entry in &before.log {
                if let Some(target) = entry.event.target() {
                    next.keep_former(target);
                }
            }
            let settled = state == StepState::Done
                && (before.kind.fresh_start()
                    || old.is_some_and(|plan| plan.verification.is_some())
                    || before
                        .log
                        .last()
                        .is_none_or(|last| last.at <= newest_observed_unix));
            if let Some(step) = kept.filter(|_| !settled) {
                step.log.clone_from(&before.log);
                step.omitted = before.omitted;
            }
        }
        next.steps = steps;
        Ok(next)
    }

    fn keep_former(&mut self, target: ContentDigest) {
        self.former.retain(|known| *known != target);
        self.former.push(target);
        if self.former.len() > MAX_FORMER {
            self.former.remove(0);
        }
    }

    pub fn step(&self, id: ContentDigest) -> Result<&RecoveryStep> {
        self.steps
            .iter()
            .find(|step| step.id == id)
            .ok_or(HostError::NotFound)
    }

    /// The same plan with one more statement of the owner for `incident`,
    /// which can be the incident that absorbed the one of this plan.
    pub fn with(
        &self,
        incident: ContentDigest,
        id: ContentDigest,
        event: StepEvent,
        at: i64,
        actor: ContentDigest,
    ) -> Result<Self> {
        let mut next = self.clone();
        next.incident = incident;
        let revision = next.revision;
        let step = next
            .steps
            .iter_mut()
            .find(|step| step.id == id)
            .ok_or(HostError::NotFound)?;
        if !event.fits(&step.kind) || !allows(step.state(revision), &event) {
            return Err(denied(
                "Der Schritt lässt das in seinem jetzigen Zustand nicht zu. Vor dem Ausgang steht die Genehmigung, ein unklarer Ausgang wird zuerst geklärt.",
            ));
        }
        step.log.push(StepEntry {
            event,
            at,
            actor,
            revision,
        });
        if step.log.len() > MAX_ENTRIES {
            let lost = step.log.remove(0);
            step.omitted = step.omitted.saturating_add(1);
            if let Some(target) = lost.event.target() {
                next.keep_former(target);
            }
        }
        Ok(next)
    }

    /// The new target and when its start was recorded.
    pub fn started(&self) -> Option<(ContentDigest, i64)> {
        let step = self.steps.iter().find(|step| step.kind.fresh_start())?;
        match step.log.last() {
            Some(StepEntry {
                event:
                    StepEvent::Recorded {
                        outcome: Outcome::Done,
                        target: Some(target),
                        ..
                    },
                at,
                ..
            }) => Some((*target, *at)),
            _ => None,
        }
    }

    /// Whether this target was seen before a fresh start of this plan.
    pub fn knows(&self, target: ContentDigest) -> bool {
        self.former.contains(&target)
            || self
                .steps
                .iter()
                .flat_map(|step| &step.log)
                .any(|entry| entry.event.target() == Some(target))
    }

    pub fn done(&self) -> bool {
        !self.steps.is_empty()
            && self
                .steps
                .iter()
                .all(|step| step.state(self.revision) == StepState::Done)
    }

    /// Whether everything before the fresh start is complete.
    pub fn prepared(&self, record: &IncidentRecord) -> bool {
        blockers(Some(self), record).is_empty()
            && self.steps.iter().all(|step| {
                step.kind.fresh_start() || step.state(self.revision) == StepState::Done
            })
    }

    /// Steps which can be approved now. Only a proposal, never a choice.
    pub fn proposed(&self, record: &IncidentRecord) -> Vec<ContentDigest> {
        let prepared = self.prepared(record);
        self.steps
            .iter()
            .filter(|step| {
                matches!(
                    step.state(self.revision),
                    StepState::Open | StepState::Failed
                ) && (prepared || !step.kind.fresh_start())
            })
            .map(|step| step.id)
            .collect()
    }

    pub fn valid(&self, incident: ContentDigest) -> bool {
        let ids: Vec<_> = self.steps.iter().map(|step| step.id).collect();
        self.version == 1
            && self.incident == incident
            && self.revision > 0
            && (self.revision == 1) == self.previous.is_none()
            && self.created_at > 0
            && self.steps.len() <= MAX_STEPS
            && self.former.len() <= MAX_FORMER
            && distinct(&ids)
            && distinct(&self.former)
            && distinct(&self.not_needed)
            && self.steps.iter().all(|step| {
                step.valid(self.revision)
                    && step
                        .kind
                        .subject()
                        .is_none_or(|subject| !self.not_needed.contains(&subject))
            })
            && self
                .steps
                .windows(2)
                .all(|pair| pair[0].kind.rank() <= pair[1].kind.rank())
            && self
                .steps
                .iter()
                .filter(|step| step.kind.fresh_start())
                .count()
                <= 1
            && self.verification.as_ref().is_none_or(|seen| {
                seen.revision == self.revision
                    && self.done()
                    && self
                        .started()
                        .is_some_and(|(target, since)| target == seen.target && since <= seen.at)
            })
    }
}

/// Something without which the plan cannot succeed. Never replaced by a guess.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum Blocker {
    KnownGoodMissing,
    ConfigurationMissing,
    BackupMissing,
    BackupNotBeforeIncident,
    CredentialsMissing,
    TargetMissing,
}

impl Blocker {
    pub fn text(self) -> &'static str {
        match self {
            Self::KnownGoodMissing => {
                "Kein vertrauenswürdiges Paket oder Image mit Version und Digest angegeben."
            }
            Self::ConfigurationMissing => {
                "Keine geprüfte Konfiguration angegeben und nicht als unnötig erklärt."
            }
            Self::BackupMissing => "Keine Sicherung angegeben und nicht als unnötig erklärt.",
            Self::BackupNotBeforeIncident => {
                "Eine Sicherung ist nicht älter als der Vorfall und kann bereits betroffen sein."
            }
            Self::CredentialsMissing => {
                "Keine zu erneuernden Zugänge angegeben und nicht als unnötig erklärt."
            }
            Self::TargetMissing => "Kein Ziel für den frischen Start angegeben.",
        }
    }
}

pub(super) fn blockers(plan: Option<&RecoveryPlan>, record: &IncidentRecord) -> Vec<Blocker> {
    let has = |wanted: fn(&StepKind) -> bool| {
        plan.is_some_and(|plan| plan.steps.iter().any(|step| wanted(&step.kind)))
    };
    let settled = |subject: DodRecoveryOmission| {
        plan.is_some_and(|plan| {
            plan.not_needed.contains(&subject)
                || plan
                    .steps
                    .iter()
                    .any(|step| step.kind.subject() == Some(subject))
        })
    };
    // The record can have dropped its earliest occurrences, but it was opened
    // after the first of them.
    let began = record
        .occurrences
        .iter()
        .map(|row| row.observed_unix)
        .fold(record.opened_unix, i64::min);
    let late = plan.is_some_and(|plan| {
        plan.steps.iter().any(|step| {
            matches!(&step.kind, StepKind::RestoreData { taken_unix, .. } if *taken_unix >= began)
        })
    });
    let known_good =
        has(|kind| matches!(kind, StepKind::Package { .. } | StepKind::Image { .. }));
    [
        (!known_good, Blocker::KnownGoodMissing),
        (
            !settled(DodRecoveryOmission::Configuration),
            Blocker::ConfigurationMissing,
        ),
        (!settled(DodRecoveryOmission::Data), Blocker::BackupMissing),
        (late, Blocker::BackupNotBeforeIncident),
        (
            !settled(DodRecoveryOmission::Credentials),
            Blocker::CredentialsMissing,
        ),
        (!has(StepKind::fresh_start), Blocker::TargetMissing),
    ]
    .into_iter()
    .filter_map(|(present, blocker)| present.then_some(blocker))
    .collect()
}

/// Whether the incident touches the new target or went on after its start.
pub(super) fn reopened(plan: &RecoveryPlan, record: &IncidentRecord) -> bool {
    plan.started().is_some_and(|(target, since)| {
        let again = |row: &FindingOccurrence| {
            row.target == Some(target) || row.observed_unix >= since
        };
        record.occurrences.iter().any(again)
    })
}

/// The only source of this statement. A reported step is never enough.
pub(super) fn recovered(plan: &RecoveryPlan, record: &IncidentRecord) -> bool {
    plan.verification.is_some()
        && blockers(Some(plan), record).is_empty()
        && !reopened(plan, record)
}
