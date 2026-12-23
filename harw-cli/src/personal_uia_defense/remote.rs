//! An owner device may see and, if separately allowed, change the
//! assignments of one assistant. The local owner command opens this path for
//! each device. A review can assign rules and duties, it can never answer a
//! ticket, enforce a measure, sign, or reach the text of a finding. Mandatory
//! alerts do not depend on anything here.
//!
//! Such a device can also order granted work on one finding. A visit only
//! stores the order, the gateway carries it out after it.
//!
//! It can choose the sources of automatic checks inside the diagnostic
//! permission which the local owner gave, and manage what was learned from its
//! own answers. Every such change is a proposal with a separate confirmation,
//! and answering a question never makes one.

use std::{fs::File, num::NonZeroU64, path::Path, sync::Arc, time::Instant};

use harw_ops::dod_assignment::{FINDING_CLASSES, covered_rules, valid_rule};
use harw_protocol::{
    PortError,
    dod::Snapshot,
    uia::{
        ASSISTANT_DEFENSE_ASSIGNMENTS, ASSISTANT_DOMAIN_REVIEW_SECS, AssistantCapability,
        AssistantDefenseAction, AssistantDefenseAssignment, AssistantDefenseChange as Change,
        AssistantDefenseChoices, AssistantDefenseControl, AssistantDefenseControlKind as Kind,
        AssistantDefenseGrant, AssistantDefenseMissing as Missing, AssistantDefensePolicy,
        AssistantDefenseProcessor, AssistantDefenseReply, AssistantDefenseRequest,
        AssistantDefenseResult as Outcome, AssistantDefenseScope, AssistantDefenseView,
        AssistantDefenseWork, AssistantDefenseWorkState, AssistantHumanAction,
        AssistantInstanceKey, AssistantInstanceRef, CoordinatorRef, is_safe_display_name,
    },
};
use harw_runtime::dod_watch::DodSystemSource;
use harw_session_host::{
    AssistantNotebookWitness, HostError, membership::VerifiedUserMembership,
    uia_catalog::PersonalUiaRecord, uia_grants::UNTIL_REVOKED,
};
use harw_types::{ContentDigest, DeviceId, PermissionTier};
use jiff::{SignedDuration, Timestamp};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use zeroize::{Zeroize as _, Zeroizing};

use super::{
    Frame, Result, Session,
    assessment::Decision,
    controls, delegation, denied, digest, preferences, processor,
    state::{
        self, Applied, Assignment, Grant, Installation, Locked, Pinned, Principal, State, Terms,
        files, roster,
    },
    work,
};
use crate::{
    cli::{DodReview, DodSharingAccess},
    personal_uia_grant::{active_device, require_delegate_owner},
    personal_uia_provision::open_private,
    personal_uia_workbench::{
        covers_checks, permitted_checks,
        setup::{Source, identity},
    },
};

const DEVICES: usize = 32;
// Bounds of the choices in one reply.
const CHOICE_RULES: usize = 64;
const CHOICE_SOURCES: usize = 32;

/// The local permission of one device. It gives the assistant no duty.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Share {
    device: DeviceId,
    binding: ContentDigest,
    expires_at: Timestamp,
    revision: NonZeroU64,
    writable: bool,
    key: [u8; 32],
    /// Start of the host at which a sharing until revoked was confirmed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    epoch: Option<NonZeroU64>,
}

impl Drop for Share {
    fn drop(&mut self) {
        self.key.zeroize();
    }
}

impl Share {
    /// A sharing until revoked outlives a new start of the same host. Every
    /// other one stays bound to its exact epoch, and an epoch before that of
    /// the sharing never matches.
    fn bound_epoch(&self, live: NonZeroU64) -> NonZeroU64 {
        self.epoch
            .filter(|own| self.expires_at == UNTIL_REVOKED && *own <= live)
            .unwrap_or(live)
    }

    /// Binds the exact change and its deadline to this sharing and to the
    /// current start of the host. `expected` in the change stands for the
    /// previous state of the assignment.
    fn review(
        &self,
        epoch: NonZeroU64,
        change: &Change,
        until: Timestamp,
        source: Option<&Installation>,
    ) -> Result<blake3::Hash> {
        let bytes = serde_json::to_vec(&(
            "harw.dod.assignment.review.v2",
            epoch,
            self.binding,
            self.revision,
            change,
            until,
            source,
        ))
        .map_err(|_| HostError::Revoked)?;
        Ok(blake3::keyed_hash(&self.key, &bytes))
    }

    /// The same for work on one finding, which can never confirm a change.
    fn work_review(
        &self,
        epoch: NonZeroU64,
        work: &AssistantDefenseWork,
        until: Timestamp,
        source: &Installation,
    ) -> Result<blake3::Hash> {
        let bytes = serde_json::to_vec(&(
            "harw.dod.work.review.v1",
            epoch,
            self.binding,
            self.revision,
            work,
            until,
            source,
        ))
        .map_err(|_| HostError::Revoked)?;
        Ok(blake3::keyed_hash(&self.key, &bytes))
    }

    /// The same for the checks and for what was learned. `replaced` is the
    /// present permission of the checks, which the revision of the assignment
    /// does not cover. `source` is None for a change which only takes back.
    fn control_review(
        &self,
        epoch: NonZeroU64,
        control: &AssistantDefenseControl,
        until: Timestamp,
        source: Option<&Installation>,
        replaced: Option<ContentDigest>,
    ) -> Result<blake3::Hash> {
        let bytes = serde_json::to_vec(&(
            "harw.dod.control.review.v1",
            epoch,
            self.binding,
            self.revision,
            control,
            until,
            source,
            replaced,
        ))
        .map_err(|_| HostError::Revoked)?;
        Ok(blake3::keyed_hash(&self.key, &bytes))
    }
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Sharing {
    version: u8,
    revision: u64,
    rows: Vec<Share>,
}

impl Sharing {
    fn name(key: &AssistantInstanceKey) -> Result<String> {
        let id = digest(&("harw.dod.sharing.v1", key))?;
        Ok(format!("dod-sharing-{id}.json"))
    }

    fn load(remote: &File, name: &str) -> Result<Self> {
        let Some(data) = files::load::<Self>(remote, name)? else {
            return Ok(Self {
                version: 1,
                revision: 0,
                rows: Vec::new(),
            });
        };
        let valid = data.version == 1
            && data.rows.len() <= DEVICES
            && data.rows.iter().enumerate().all(|(index, row)| {
                row.revision.get() <= data.revision
                    && row.key != [0; 32]
                    && !data.rows[..index]
                        .iter()
                        .any(|other| other.device == row.device || other.revision == row.revision)
            });
        valid.then_some(data).ok_or_else(unavailable)
    }

    fn next(&self) -> Result<NonZeroU64> {
        self.revision
            .checked_add(1)
            .and_then(NonZeroU64::new)
            .ok_or(HostError::Revoked)
    }
}

fn unavailable() -> HostError {
    HostError::Storage("Die Gerätefreigabe der DoD-Zuweisung ist nicht lesbar.".into())
}

/// Device, revision and end of every sharing. Key and binding stay inside.
pub(super) fn sharings(
    remote: &File,
    key: &AssistantInstanceKey,
) -> Result<Vec<(DeviceId, NonZeroU64, Timestamp)>> {
    Ok(Sharing::load(remote, &Sharing::name(key)?)?
        .rows
        .iter()
        .map(|row| (row.device.clone(), row.revision, row.expires_at))
        .collect())
}

/// Ends the access of every device. Without one no file is created.
pub(super) fn end_sharing(remote: &File, key: &AssistantInstanceKey) -> Result<()> {
    let name = Sharing::name(key)?;
    if Sharing::load(remote, &name)?.rows.is_empty() {
        return Ok(());
    }
    let _writer = files::exclusive(remote, &name)?;
    let mut data = Sharing::load(remote, &name)?;
    data.rows.clear();
    data.revision = data.next()?.get();
    files::save(remote, &name, &data)
}

pub(super) fn opened(remote: &Path, expected: (u64, u64)) -> Result<File> {
    let directory = open_private(remote)?;
    if identity(&directory)? != expected {
        return Err(HostError::Revoked);
    }
    Ok(directory)
}

fn current(
    source: &Source,
    record: &PersonalUiaRecord,
    member: &VerifiedUserMembership,
    expires_at: Timestamp,
) -> Result<()> {
    let instance = &source.instance;
    if !record.is_active()
        || !record.lifecycle.visible_at(instance.coordinator.epoch)
        || record.instance != instance.key
        || record.coordinator_node != instance.coordinator.node
        || record.coordinator_key != instance.coordinator.key_fingerprint
        || record.instance.scope.user_id != member.user_id
        || record.instance.scope.tenant != member.tenant
        || !crate::personal_uia_lifecycle::hosted_here(&source.home, record)
        || Timestamp::now() >= expires_at
    {
        return Err(HostError::Revoked);
    }
    source.current()?;
    require_delegate_owner(&source.remote, member)
}

/// `epoch` is the live one, or the earlier one of a sharing until revoked.
fn binding(
    source: &Source,
    epoch: NonZeroU64,
    record: &PersonalUiaRecord,
    member: &VerifiedUserMembership,
    revision: NonZeroU64,
    expires_at: Timestamp,
) -> Result<ContentDigest> {
    let mut instance = source.instance.clone();
    instance.coordinator.epoch = epoch;
    digest(&(
        "harw.dod.sharing.binding.v1",
        &source.profile,
        source.identity,
        identity(&source.directory)?,
        &instance,
        Principal::identity(member)?,
        record,
        revision,
        expires_at,
    ))
}

/// The sharing which admits this device under its exact current grant.
fn admitted(
    data: Sharing,
    source: &Source,
    record: &PersonalUiaRecord,
    member: &VerifiedUserMembership,
    revision: NonZeroU64,
    expires_at: Timestamp,
    sharing: Option<NonZeroU64>,
) -> Result<Share> {
    let row = data
        .rows
        .into_iter()
        .find(|row| {
            row.device == member.device
                && row.expires_at == expires_at
                && sharing.is_none_or(|sharing| row.revision == sharing)
        })
        .ok_or(HostError::Revoked)?;
    let epoch = row.bound_epoch(source.instance.coordinator.epoch);
    if row.binding != binding(source, epoch, record, member, revision, expires_at)? {
        return Err(HostError::Revoked);
    }
    Ok(row)
}

/// None for a preview, which must not even create a lock file.
fn writer(remote: &File, name: &str, review: &DodReview) -> Result<Option<File>> {
    review
        .confirm
        .is_some()
        .then(|| files::exclusive(remote, name))
        .transpose()
}

fn confirmed(review: &DodReview, expected: ContentDigest) -> Result<bool> {
    match &review.confirm {
        None => Ok(false),
        Some(value) if value == &expected.to_string() => Ok(true),
        Some(_) => Err(denied("Die DoD-Vorschau ist nicht mehr aktuell.")),
    }
}

/// Only the local owner command opens or ends the path of a device.
pub(super) fn manage(
    session: &Session<'_>,
    access: DodSharingAccess,
    review: &DodReview,
) -> Result<Value> {
    let withdrawal = access == DodSharingAccess::Off;
    session.hosted(withdrawal)?;
    let target = &session.target;
    if withdrawal {
        // Ending the access remains possible without DoD and send grant.
        return target.with_current_work_directory(|_, record| {
            let member = target.member();
            let remote = opened(target.remote_dir(), target.directory_identity()?)?;
            if active_device(target.remote_dir(), member)?.tier != PermissionTier::Owner {
                return Err(HostError::Revoked);
            }
            let name = Sharing::name(&record.instance)?;
            let _writer = writer(&remote, &name, review)?;
            let mut data = Sharing::load(&remote, &name)?;
            let token = digest(&(
                "harw.dod.sharing.revoke.v1",
                Principal::identity(member)?,
                target.directory_identity()?,
                record,
                data.revision,
            ))?;
            let applied = confirmed(review, token)?;
            if applied {
                data.revision = data.next()?.get();
                data.rows.retain(|row| row.device != member.device);
                files::save(&remote, &name, &data)?;
            }
            Ok(json!({
                "action":"share", "state": if applied {"committed"} else {"preview"},
                "access":access, "device":member.device, "instance":record.instance.instance_id,
                "defense_authority":false, "confirm":(!applied).then_some(token),
            }))
        });
    }
    target.with_current_work_directory_at_live_epoch(|directory, _, record, epoch| {
        let member = target.member();
        let grant = target.current_send_grant()?;
        if !grant.capabilities.contains(&AssistantCapability::Discover) {
            return Err(HostError::Revoked);
        }
        require_delegate_owner(target.remote_dir(), member)?;
        let source = Source {
            home: session.home.clone(),
            remote: target.remote_dir().to_owned(),
            identity: target.directory_identity()?,
            profile: target.profile_name().to_owned(),
            instance: AssistantInstanceRef {
                key: record.instance.clone(),
                coordinator: CoordinatorRef {
                    node: record.coordinator_node.clone(),
                    key_fingerprint: record.coordinator_key,
                    epoch,
                },
            },
            directory: Arc::new(directory.try_clone()?),
        };
        target.with_current_work_grant(epoch, grant.revision, grant.expires_at, || {
            current(&source, record, member, grant.expires_at)?;
            let remote = opened(&source.remote, source.identity)?;
            let name = Sharing::name(&record.instance)?;
            let _writer = writer(&remote, &name, review)?;
            let mut data = Sharing::load(&remote, &name)?;
            let revision = data.next()?;
            let permanent = grant.expires_at == UNTIL_REVOKED;
            let binding = binding(
                &source,
                epoch,
                record,
                member,
                grant.revision,
                grant.expires_at,
            )?;
            let token = digest(&("harw.dod.sharing.grant.v1", binding, revision, access))?;
            let applied = confirmed(review, token)?;
            if applied {
                let at = Timestamp::now();
                data.rows
                    .retain(|row| row.device != member.device && row.expires_at > at);
                if data.rows.len() >= DEVICES {
                    return Err(HostError::Busy("Zu viele aktive Gerätefreigaben.".into()));
                }
                let mut key = Zeroizing::new([0_u8; 32]);
                getrandom::fill(&mut key[..]).map_err(|_| unavailable())?;
                data.rows.push(Share {
                    device: member.device.clone(),
                    binding,
                    expires_at: grant.expires_at,
                    revision,
                    writable: access == DodSharingAccess::Manage,
                    key: *key,
                    epoch: permanent.then_some(epoch),
                });
                data.revision = revision.get();
                files::save_checked(&remote, &name, &data, || {
                    current(&source, record, member, grant.expires_at).is_ok()
                })?;
            }
            Ok(json!({
                "action":"share", "state": if applied {"committed"} else {"preview"},
                "access":access, "device":member.device, "instance":record.instance.instance_id,
                "sharing_revision":revision, "grant_revision":grant.revision,
                "coordinator_epoch":epoch, "until_revoked":permanent,
                "expires_at":(!permanent).then_some(grant.expires_at),
                "disclosure":[
                    "rules", "classes", "sensor_names", "limits", "effective_duties", "expiry",
                    "assessment_models", "check_sources", "check_limits", "learned_preferences",
                    "lessons",
                ],
                "changes":access == DodSharingAccess::Manage,
                "human_only":AssistantHumanAction::ALL,
                "defense_authority":false, "confirm":(!applied).then_some(token),
            }))
        })
    })
}

/// One admitted device request. The caller holds the enrollment, epoch,
/// catalog and device grant guards of the session host.
pub(crate) struct Visit<'a> {
    pub source: &'a Source,
    pub record: &'a PersonalUiaRecord,
    pub member: &'a VerifiedUserMembership,
    /// Revision and end of the device grant.
    pub revision: NonZeroU64,
    pub expires_at: Timestamp,
    /// Display name of another assistant of the same owner.
    pub name: &'a dyn Fn(&AssistantInstanceRef) -> Option<String>,
    /// A fresh DoD snapshot with its inbox.
    pub snapshot: &'a dyn Fn() -> std::result::Result<Snapshot, HostError>,
    /// The same with this device's own answers, and the exact receipt if one is
    /// named. None without the right to answer.
    pub answered: &'a dyn Fn(Option<&str>) -> std::result::Result<Option<Snapshot>, HostError>,
}

type Projection = (AssistantDefenseReply, Box<dyn AssistantNotebookWitness>);

enum Next {
    State(Box<State>),
    /// Leaves the assignment as it is.
    Order(Box<work::Order>),
    /// Leaves it as well, the permission of the checks has its own file.
    Checks(Box<delegation::Change>),
}

struct Write<'a> {
    locked: Locked<'a>,
    next: Next,
    evidence: Option<(Frame, Installation)>,
}

struct Evaluated<'a> {
    outcome: Outcome,
    until: Timestamp,
    /// Exact files behind the reply. The witness holds them again.
    shown: Vec<(String, State)>,
    write: Option<Write<'a>>,
}

impl Evaluated<'_> {
    fn answer(outcome: Outcome, until: Timestamp) -> Self {
        Self {
            outcome,
            until,
            shown: Vec::new(),
            write: None,
        }
    }
}

impl Visit<'_> {
    fn current(&self) -> Result<()> {
        current(self.source, self.record, self.member, self.expires_at)
    }

    /// Reads, prepares or confirms an assignment. A lost reply is answered
    /// again by the same confirmed request without a second write.
    pub(crate) fn execute(
        &self,
        request: &AssistantDefenseRequest,
        attached: &dyn Fn() -> bool,
    ) -> std::result::Result<Projection, HostError> {
        request.validate().map_err(|_| HostError::Revoked)?;
        if !attached()
            || request.instance != self.source.instance
            || request.grant_revision != self.revision
            || request.definition != self.record.definition
            || request.config_revision != self.record.config_revision
        {
            return Err(HostError::Revoked);
        }
        self.current()?;
        let started = Instant::now();
        let checked = Timestamp::now();
        let remote = opened(&self.source.remote, self.source.identity)?;
        let name = Sharing::name(&self.record.instance)?;
        // A device without a sharing creates neither a policy nor a lock.
        let _sharing = files::shared(&remote, &name).map_err(|_| HostError::Revoked)?;
        let share = self.share(Sharing::load(&remote, &name)?, request.sharing_revision)?;
        if !share.writable && !matches!(request.action, AssistantDefenseAction::Inspect {}) {
            return Err(HostError::Revoked);
        }
        let until = checked
            .checked_add(SignedDuration::from_secs(ASSISTANT_DOMAIN_REVIEW_SECS))
            .map_err(|_| HostError::Revoked)?
            .min(self.expires_at);
        let Evaluated {
            outcome,
            until,
            shown,
            write,
        } = self.evaluate(&remote, &share, &request.action, checked, until)?;
        let reply = AssistantDefenseReply {
            instance: request.instance.clone(),
            definition: request.definition.clone(),
            config_revision: request.config_revision,
            grant_revision: self.revision,
            sharing_revision: share.revision,
            checked_at: checked,
            expires_at: until,
            writable: share.writable,
            result: outcome,
        };
        reply
            .validate_for(request)
            .map_err(|_| HostError::Revoked)?;
        let live = || attached() && self.current().is_ok() && fresh(started, checked, until);
        if let Some(Write {
            locked,
            next,
            evidence,
        }) = &write
        {
            let authorized = || {
                live()
                    && evidence
                        .as_ref()
                        .is_none_or(|(frame, source)| frame.revalidate(source).is_ok())
            };
            match next {
                Next::State(next) => locked.store_guarded(next, authorized)?,
                Next::Order(order) => work::store(locked, order, authorized)?,
                // The permission it narrows is asked once more at the end.
                Next::Checks(change) => delegation::store(locked, change, || {
                    authorized()
                        && change.limits().is_none_or(|limits| {
                            covers_checks(
                                &self.source.directory,
                                self.record,
                                Timestamp::now(),
                                &limits,
                            )
                        })
                })?,
            }
        }
        let witness = Witness {
            source: self.source.clone(),
            member: self.member.clone(),
            record: self.record.clone(),
            share,
            shown,
            started,
            checked,
            until,
        };
        if !live() {
            return Err(HostError::Revoked);
        }
        Ok((reply, Box::new(witness)))
    }

    fn share(&self, data: Sharing, revision: Option<NonZeroU64>) -> Result<Share> {
        admitted(
            data,
            self.source,
            self.record,
            self.member,
            self.revision,
            self.expires_at,
            revision,
        )
    }

    fn evaluate<'r>(
        &self,
        remote: &'r File,
        share: &Share,
        action: &AssistantDefenseAction,
        checked: Timestamp,
        until: Timestamp,
    ) -> Result<Evaluated<'r>> {
        match action {
            AssistantDefenseAction::Inspect {} => {
                self.inspect(remote, share.writable, checked, until)
            }
            AssistantDefenseAction::Preview { change } => {
                self.change(remote, share, change, None, checked, until)
            }
            AssistantDefenseAction::Apply {
                change,
                review,
                review_until,
            } => {
                let review: ContentDigest = review.parse().map_err(|_| HostError::Revoked)?;
                match self.replayed(remote, change, review, checked, until)? {
                    Some(done) => Ok(done),
                    None => {
                        let confirm = Some((review, *review_until));
                        self.change(remote, share, change, confirm, checked, until)
                    }
                }
            }
            AssistantDefenseAction::Ask { work } => {
                self.ask(remote, share, work, None, checked, until)
            }
            AssistantDefenseAction::Start {
                work,
                review,
                review_until,
            } => {
                let review: ContentDigest = review.parse().map_err(|_| HostError::Revoked)?;
                let confirm = Some((review, *review_until));
                self.ask(remote, share, work, confirm, checked, until)
            }
            AssistantDefenseAction::Checks { id, expected } => {
                self.checks(remote, id, *expected, checked, until)
            }
            AssistantDefenseAction::Learning { id, expected } => {
                self.learning(remote, id, *expected, checked, until)
            }
            AssistantDefenseAction::Propose { control } => {
                self.control(remote, share, control, None, checked, until)
            }
            AssistantDefenseAction::Settle {
                control,
                review,
                review_until,
            } => {
                let review: ContentDigest = review.parse().map_err(|_| HostError::Revoked)?;
                let confirm = Some((review, *review_until));
                self.control(remote, share, control, confirm, checked, until)
            }
        }
    }

    /// The installed source together with one verified current snapshot.
    fn frame(&self) -> Result<(Frame, Installation)> {
        self.framed(|| (self.snapshot)())
    }

    fn framed(&self, snapshot: impl FnOnce() -> Result<Snapshot>) -> Result<(Frame, Installation)> {
        let source = DodSystemSource::open()
            .map_err(|_| denied("Der installierte DoD-Export ist nicht verifiziert."))?;
        let frame = Frame {
            source,
            snapshot: snapshot()?,
        };
        let installation = frame.installation()?;
        frame.revalidate(&installation)?;
        Ok((frame, installation))
    }

    fn seen<'s>(
        &'s self,
        installation: Option<&'s Installation>,
        checked: Timestamp,
    ) -> Result<Seen<'s>> {
        Ok(Seen {
            instance: &self.source.instance,
            catalog: digest(self.record)?,
            device: &self.member.device,
            membership: Principal::identity(self.member)?,
            installation,
            at: checked.as_second(),
        })
    }

    fn owns(&self, assignment: &Assignment) -> bool {
        assignment.principal.assistant.key == self.record.instance
    }

    fn inspect<'r>(
        &self,
        remote: &File,
        writable: bool,
        checked: Timestamp,
        until: Timestamp,
    ) -> Result<Evaluated<'r>> {
        // Without a verified source only the choices shrink. The owner must
        // still be able to see and end an assignment.
        let evidence = self.frame().ok();
        let seen = self.seen(
            evidence.as_ref().map(|(_, installation)| installation),
            checked,
        )?;
        let scope = &self.record.instance.scope;
        let mut shown = roster::states(remote, scope)?;
        // Assignments from before the roster are found by their exact rule.
        for rule in FINDING_CLASSES.iter().flat_map(|(_, rules)| rules.iter()) {
            let name = Principal::slot_for(scope, rule)?;
            if shown.iter().all(|(known, _)| *known != name) {
                let state = state::read(remote, &name)?;
                shown.push((name, state));
            }
        }
        shown.retain(|(_, state)| {
            state
                .assignment
                .as_ref()
                .is_some_and(|a| self.owns(a) && a.live(seen.at))
        });
        shown.truncate(ASSISTANT_DEFENSE_ASSIGNMENTS);
        let assignments = shown
            .iter()
            .map(|(_, state)| row(state, Some(&seen)))
            .collect::<Result<Vec<_>>>()?;
        let until = assignments
            .iter()
            .fold(until, |until, row| shown_until(row, checked, until));
        let mut choices = choices(evidence.as_ref().map(|(frame, _)| &frame.snapshot));
        // Only a device which can change terms learns the available models.
        if writable {
            let stored: Vec<_> = shown
                .iter()
                .filter_map(|(_, state)| state.assignment.as_ref()?.processor().cloned())
                .collect();
            choices.processors =
                processor::offered(&self.source.home, &self.source.profile, &stored);
        }
        Ok(Evaluated {
            outcome: Outcome::View {
                view: Box::new(AssistantDefenseView {
                    assignments,
                    choices,
                    human_only: AssistantHumanAction::ALL.to_vec(),
                }),
            },
            until,
            shown,
            write: None,
        })
    }

    /// The stored result of exactly this confirmation, while it is still the
    /// latest change of its assignment.
    fn replayed<'r>(
        &self,
        remote: &File,
        change: &Change,
        review: ContentDigest,
        checked: Timestamp,
        until: Timestamp,
    ) -> Result<Option<Evaluated<'r>>> {
        let mut found = roster::states(remote, &self.record.instance.scope)?;
        if let Some(name) = target(change)?
            && found.iter().all(|(known, _)| *known != name)
        {
            let state = state::read(remote, &name)?;
            found.push((name, state));
        }
        let Some((name, state)) = found.into_iter().find(|(_, state)| {
            state
                .applied
                .as_ref()
                .is_some_and(|row| row.review == review && row.revision == state.revision)
                && state.assignment.as_ref().is_none_or(|a| self.owns(a))
        }) else {
            return Ok(None);
        };
        let assignment = match &state.assignment {
            Some(_) => Some(Box::new(row(&state, None)?)),
            None => None,
        };
        let until = assignment
            .as_ref()
            .map_or(until, |row| shown_until(row, checked, until));
        Ok(Some(Evaluated {
            outcome: Outcome::Applied {
                assignment,
                replay: true,
            },
            until,
            shown: vec![(name, state)],
            write: None,
        }))
    }

    fn change<'r>(
        &self,
        remote: &'r File,
        share: &Share,
        change: &Change,
        confirm: Option<(ContentDigest, Timestamp)>,
        checked: Timestamp,
        mut until: Timestamp,
    ) -> Result<Evaluated<'r>> {
        let at = checked.as_second();
        let epoch = self.source.instance.coordinator.epoch;
        let (name, before, principal) = match change {
            Change::Assign {
                id: None, scope, ..
            } => {
                let Some(rule) = covered_rules(&scope.rules, &scope.classes)
                    .and_then(|rules| rules.into_iter().next())
                else {
                    return Ok(Evaluated::answer(Outcome::Protected {}, until));
                };
                let mut principal = Principal::bind(self.record, self.member, epoch, &rule)?;
                let review = confirm.map(|(review, _)| review);
                let Some((name, state)) = vacant(remote, &mut principal, review)? else {
                    return Ok(Evaluated::answer(Outcome::Conflict {}, until));
                };
                (name, state, principal)
            }
            Change::Assign {
                id: Some(id),
                expected,
                ..
            }
            | Change::Grant { id, expected, .. }
            | Change::Revoke { id, expected }
            | Change::Unassign { id, expected } => {
                let name = stored_name(id)?;
                let state = state::read(remote, &name)?;
                let principal = match &state.assignment {
                    Some(a) if self.owns(a) && a.live(at) && state.revision == *expected => {
                        if matches!(change, Change::Assign { .. }) {
                            // A new assignment starts at the live epoch.
                            a.principal.rebind(self.record, self.member, epoch)?
                        } else {
                            a.rebind(self.record, self.member, epoch)?
                        }
                    }
                    _ => return Ok(Evaluated::answer(Outcome::Conflict {}, until)),
                };
                (name, state, principal)
            }
        };

        let evidence = match change {
            Change::Assign { expires_at, .. } | Change::Grant { expires_at, .. } => {
                let end = *expires_at;
                if end <= checked || stored_end(end).is_none() {
                    return Ok(Evaluated::answer(Outcome::Protected {}, until));
                }
                until = until.min(end);
                let Ok(evidence) = self.frame() else {
                    return Ok(Evaluated::answer(Outcome::Protected {}, until));
                };
                Some(evidence)
            }
            Change::Revoke { .. } | Change::Unassign { .. } => None,
        };
        if !routed(self.source, change) {
            return Ok(Evaluated::answer(Outcome::Protected {}, until));
        }
        let Ok(mut next) = proposed(&before, &principal, change, evidence.as_ref(), at) else {
            return Ok(Evaluated::answer(Outcome::Protected {}, until));
        };
        let rule = principal.rule.clone();
        let locked = Locked::at(remote, principal, before, name.clone(), rule);
        if matches!(change, Change::Assign { .. })
            && let Some(other) = locked.conflict(&next)?
        {
            return Ok(Evaluated::answer(self.overlap(&other), until));
        }

        let source = evidence.as_ref().map(|(_, installation)| installation);
        let Some((review, review_until)) = confirm else {
            let review = share.review(epoch, change, until, source)?;
            let outcome = Outcome::Review {
                review: review.to_hex().to_string(),
                review_until: until,
            };
            return Ok(Evaluated::answer(outcome, until));
        };
        // Comparing two blake3 hashes takes constant time.
        if checked >= review_until
            || review_until > until
            || share.review(epoch, change, review_until, source)?
                != blake3::Hash::from_bytes(*review.as_bytes())
        {
            return Ok(Evaluated::answer(Outcome::Protected {}, until));
        }
        until = review_until;
        next.applied = Some(Applied {
            review,
            revision: next.revision,
        });
        let assignment = match &next.assignment {
            Some(_) => {
                let row = row(&next, Some(&self.seen(source, checked)?))?;
                until = shown_until(&row, checked, until);
                Some(Box::new(row))
            }
            None => None,
        };
        Ok(Evaluated {
            outcome: Outcome::Applied {
                assignment,
                replay: false,
            },
            until,
            shown: vec![(name, next.clone())],
            write: Some(Write {
                locked,
                next: Next::State(Box::new(next)),
                evidence,
            }),
        })
    }

    /// Prepares or stores an order for work. It never begins that work, and an
    /// order which is already known only tells its state.
    fn ask<'r>(
        &self,
        remote: &'r File,
        share: &Share,
        work: &AssistantDefenseWork,
        confirm: Option<(ContentDigest, Timestamp)>,
        checked: Timestamp,
        until: Timestamp,
    ) -> Result<Evaluated<'r>> {
        let at = checked.as_second();
        let epoch = self.source.instance.coordinator.epoch;
        let name = stored_name(&work.id)?;
        let state = state::read(remote, &name)?;
        let principal = match &state.assignment {
            Some(a) if self.owns(a) && a.live(at) => a.rebind(self.record, self.member, epoch)?,
            _ => return Ok(Evaluated::answer(Outcome::Conflict {}, until)),
        };
        let Ok(source) = state.current(&principal).map(|a| a.source.clone()) else {
            return Ok(Evaluated::answer(Outcome::Protected {}, until));
        };
        let assignment = row(&state, Some(&self.seen(None, checked)?))?;
        let until = shown_until(&assignment, checked, until);
        let shown = vec![(name.clone(), state.clone())];
        let current = state.revision == work.expected.get();
        let rule = principal.rule.clone();
        let mut locked = Locked::at(remote, principal, state, name, rule);
        locked.live = epoch;
        // Work can change the assignment itself, so this comes before its
        // revision. A lost reply is answered again in the same way.
        let review = confirm.map(|(review, _)| review);
        if let Some(state) = work::known(&locked, work, review, at)? {
            return Ok(Evaluated {
                outcome: Outcome::Work { state },
                until,
                shown,
                write: None,
            });
        }
        if !current {
            return Ok(Evaluated::answer(Outcome::Conflict {}, until));
        }
        let Some((frame, installation)) = self
            .frame()
            .ok()
            .filter(|(frame, _)| frame.revalidate(&source).is_ok())
        else {
            return Ok(Evaluated::answer(Outcome::Protected {}, until));
        };
        let review_until = confirm.map_or(until, |(_, end)| end);
        let token = share.work_review(epoch, work, review_until, &installation)?;
        // Comparing two blake3 hashes takes constant time.
        if let Some((review, _)) = confirm
            && (checked >= review_until
                || review_until > until
                || token != blake3::Hash::from_bytes(*review.as_bytes()))
        {
            return Ok(Evaluated::answer(Outcome::Protected {}, until));
        }
        let id = token
            .to_hex()
            .as_str()
            .parse::<ContentDigest>()
            .map_err(|_| HostError::Revoked)?;
        let Some(order) = work::order(&locked, &frame.snapshot, work, id, at)? else {
            return Ok(Evaluated::answer(Outcome::Protected {}, until));
        };
        if confirm.is_none() {
            let outcome = Outcome::Review {
                review: token.to_hex().to_string(),
                review_until,
            };
            return Ok(Evaluated::answer(outcome, until));
        }
        Ok(Evaluated {
            outcome: Outcome::Work {
                state: AssistantDefenseWorkState::Queued,
            },
            until: review_until,
            shown,
            write: Some(Write {
                locked,
                next: Next::Order(Box::new(order)),
                evidence: Some((frame, installation)),
            }),
        })
    }

    /// The assignment of this assistant as shown before, under the rights of
    /// this device. None is a conflict. An ended one is only for `withdrawal`.
    fn chosen<'r>(
        &self,
        remote: &'r File,
        id: &str,
        withdrawal: bool,
        checked: Timestamp,
        until: Timestamp,
    ) -> Result<Option<(Locked<'r>, String, Timestamp)>> {
        let epoch = self.source.instance.coordinator.epoch;
        let name = stored_name(id)?;
        let state = state::read(remote, &name)?;
        let principal = match &state.assignment {
            Some(a) if self.owns(a) && (withdrawal || a.live(checked.as_second())) => {
                a.rebind(self.record, self.member, epoch)?
            }
            _ => return Ok(None),
        };
        let assignment = row(&state, Some(&self.seen(None, checked)?))?;
        let until = shown_until(&assignment, checked, until);
        let rule = principal.rule.clone();
        let mut locked = Locked::at(remote, principal, state, name.clone(), rule);
        locked.live = epoch;
        Ok(Some((locked, name, until)))
    }

    fn permission(&self) -> controls::Permission {
        permitted_checks(&self.source.directory, self.record)
    }

    fn checks<'r>(
        &self,
        remote: &'r File,
        id: &str,
        expected: NonZeroU64,
        checked: Timestamp,
        until: Timestamp,
    ) -> Result<Evaluated<'r>> {
        let Some((locked, name, until)) = self.chosen(remote, id, false, checked, until)? else {
            return Ok(Evaluated::answer(Outcome::Conflict {}, until));
        };
        if locked.current.revision != expected.get() {
            return Ok(Evaluated::answer(Outcome::Conflict {}, until));
        }
        let checks = controls::checks(&locked, &self.permission(), checked.as_second())?;
        Ok(Evaluated {
            outcome: Outcome::Checks {
                checks: Box::new(checks),
            },
            until,
            shown: vec![(name, locked.current)],
            write: None,
        })
    }

    /// Own answers and decisions need the right to answer, because only its
    /// receipts prove who decided. Everything else is shown without them.
    fn learning<'r>(
        &self,
        remote: &'r File,
        id: &str,
        expected: NonZeroU64,
        checked: Timestamp,
        until: Timestamp,
    ) -> Result<Evaluated<'r>> {
        let at = checked.as_second();
        let Some((locked, name, until)) = self.chosen(remote, id, false, checked, until)? else {
            return Ok(Evaluated::answer(Outcome::Conflict {}, until));
        };
        if locked.current.revision != expected.get() {
            return Ok(Evaluated::answer(Outcome::Conflict {}, until));
        }
        let a = locked
            .current
            .assignment
            .as_ref()
            .ok_or(HostError::Revoked)?;
        let verified = |frame: Result<(Frame, Installation)>| {
            frame
                .ok()
                .map(|(frame, _)| frame)
                .filter(|frame| frame.revalidate(&a.source).is_ok())
        };
        let mut missing = Vec::new();
        let answered = match (self.answered)(None) {
            Ok(Some(snapshot)) => verified(self.framed(|| Ok(snapshot))),
            Ok(None) => {
                missing.push(Missing::AnswerRight);
                None
            }
            Err(_) => None,
        };
        let proved = answered
            .as_ref()
            .and_then(|frame| self.own_decisions(a, frame, at, &verified));
        let source = answered.is_some() || verified(self.frame()).is_some();
        // With a source, only a read of the own receipt can have failed.
        if !source || (proved.is_none() && missing.is_empty()) {
            missing.push(Missing::ProtectionSource);
        }
        let own = controls::Own {
            decisions: proved.or_else(|| a.decisions.is_empty().then(Vec::new)),
            answers: answered
                .as_ref()
                .and_then(|frame| frame.inbox().ok())
                .map(|inbox| inbox.recent_answers.as_slice()),
        };
        let learning = controls::learning(&locked, &own, source, missing, at)?;
        Ok(Evaluated {
            outcome: Outcome::Learning {
                learning: Box::new(learning),
            },
            until,
            shown: vec![(name, locked.current.clone())],
            write: None,
        })
    }

    /// The stored decisions of the person behind this device, proved by one of
    /// its receipts. None if that proof fails. Those of others are left out.
    fn own_decisions<'s>(
        &self,
        a: &'s Assignment,
        frame: &Frame,
        at: i64,
        verified: &dyn Fn(Result<(Frame, Installation)>) -> Option<Frame>,
    ) -> Option<Vec<&'s Decision>> {
        let person = preferences::person(frame.inbox().ok()?).ok()??;
        let newest = a
            .decisions
            .iter()
            .rev()
            .find(|d| d.actor == Some(person) && at < d.expires_unix);
        let Some(newest) = newest else {
            return Some(Vec::new());
        };
        let receipt = newest.receipt.request.request_id.as_str();
        let snapshot = (self.answered)(Some(receipt)).ok()??;
        let frame = verified(self.framed(|| Ok(snapshot)))?;
        preferences::retained(a, &frame, at).ok()
    }

    /// Prepares or confirms one change of the checks or of what was learned.
    /// It never begins a check and never answers a question.
    fn control<'r>(
        &self,
        remote: &'r File,
        share: &Share,
        control: &AssistantDefenseControl,
        confirm: Option<(ContentDigest, Timestamp)>,
        checked: Timestamp,
        until: Timestamp,
    ) -> Result<Evaluated<'r>> {
        let at = checked.as_second();
        let kind = &control.kind;
        let shrinks = kind.shrinks();
        let missing = |reasons, until| {
            let outcome = Outcome::Missing { reasons };
            Ok(Evaluated::answer(outcome, until))
        };
        let opened = self.chosen(remote, &control.id, shrinks, checked, until)?;
        let Some((locked, name, until)) = opened else {
            return Ok(Evaluated::answer(Outcome::Conflict {}, until));
        };
        let current = locked.current.revision == control.expected.get();
        // A lost reply is answered again before the revision counts, but only
        // while this is still the latest change of the same file.
        if let Some((review, _)) = confirm
            && settled(&locked, kind, current, review)
        {
            return Ok(Evaluated {
                outcome: Outcome::Settled { replay: true },
                until,
                shown: vec![(name, locked.current)],
                write: None,
            });
        }
        if !current {
            return Ok(Evaluated::answer(Outcome::Conflict {}, until));
        }
        let reasons = controls::obstacles(&locked, kind, || self.permission(), at);
        if !reasons.is_empty() {
            return missing(reasons, until);
        }
        // Taking something back needs no source of findings.
        let evidence = if shrinks {
            None
        } else {
            let framed = match controls::attested(kind) {
                None => self.frame(),
                Some(receipt) => match (self.answered)(Some(receipt)) {
                    Ok(Some(snapshot)) => self.framed(|| Ok(snapshot)),
                    Ok(None) => return missing(vec![Missing::AnswerRight], until),
                    Err(error) => Err(error),
                },
            };
            let source = &locked.current.current(&locked.principal)?.source;
            match framed {
                Ok((frame, installation)) if frame.revalidate(source).is_ok() => {
                    Some((frame, installation))
                }
                _ => return missing(vec![Missing::ProtectionSource], until),
            }
        };
        let frame = evidence.as_ref().map(|(frame, _)| frame);
        let proposal = match controls::prepare(&locked, kind, frame, at) {
            Ok(controls::Prepared::Ready(proposal)) => proposal,
            Ok(controls::Prepared::Missing(reasons)) => return missing(reasons, until),
            Err(_) => return Ok(Evaluated::answer(Outcome::Protected {}, until)),
        };
        let controls::Proposal {
            next,
            until: end,
            replaces,
            removed,
        } = *proposal;
        let replaced = match &next {
            controls::Next::Checks(change) => change.replaced()?,
            controls::Next::State(_) => None,
        };

        let epoch = self.source.instance.coordinator.epoch;
        let source = evidence.as_ref().map(|(_, installation)| installation);
        let review_until = confirm.map_or(until, |(_, end)| end);
        let token = share.control_review(epoch, control, review_until, source, replaced)?;
        let Some((review, _)) = confirm else {
            let outcome = Outcome::Proposed {
                review: token.to_hex().to_string(),
                review_until,
                until: end,
                replaces,
                removed,
            };
            return Ok(Evaluated::answer(outcome, until));
        };
        // Comparing two blake3 hashes takes constant time.
        if checked >= review_until
            || review_until > until
            || token != blake3::Hash::from_bytes(*review.as_bytes())
        {
            return Ok(Evaluated::answer(Outcome::Protected {}, until));
        }
        let (next, state) = match next {
            controls::Next::State(mut next) => {
                next.applied = Some(Applied {
                    review,
                    revision: next.revision,
                });
                let state = (*next).clone();
                (Next::State(next), state)
            }
            controls::Next::Checks(change) => (
                Next::Checks(Box::new(change.confirmed(review))),
                locked.current.clone(),
            ),
        };
        Ok(Evaluated {
            outcome: Outcome::Settled { replay: false },
            until: review_until,
            shown: vec![(name, state)],
            write: Some(Write {
                locked,
                next,
                evidence,
            }),
        })
    }

    fn overlap(&self, other: &Principal) -> Outcome {
        let instance = &other.assistant.key.instance_id;
        if *instance == self.record.instance.instance_id {
            return Outcome::Conflict {};
        }
        let display_name = (self.name)(&other.assistant)
            .filter(|name| is_safe_display_name(name))
            .unwrap_or_else(|| instance.as_str().chars().take(80).collect());
        Outcome::Overlap {
            instance: instance.clone(),
            display_name,
        }
    }
}

/// Whether exactly this confirmation is stored already and nothing changed
/// after it. The checks do not move the revision of the assignment.
fn settled(locked: &Locked<'_>, kind: &Kind, current: bool, review: ContentDigest) -> bool {
    match kind {
        Kind::AllowChecks { .. } | Kind::WithdrawChecks {} => {
            current && delegation::replayed(locked, review).unwrap_or(false)
        }
        _ => locked
            .current
            .applied
            .as_ref()
            .is_some_and(|row| row.review == review && row.revision == locked.current.revision),
    }
}

/// Whether the chosen model is exactly the current route of this profile. The
/// owner chooses a changed one anew. Checked for a preview and again to apply.
fn routed(source: &Source, change: &Change) -> bool {
    match change {
        Change::Assign {
            processor: Some(chosen),
            ..
        } => processor::approved(&source.home, &source.profile, chosen).is_some(),
        Change::Assign { .. }
        | Change::Grant { .. }
        | Change::Revoke { .. }
        | Change::Unassign { .. } => true,
    }
}

/// None is local handling without any model.
fn limited(
    scope: &AssistantDefenseScope,
    policy: &AssistantDefensePolicy,
    chosen: Option<&AssistantDefenseProcessor>,
) -> Result<Terms> {
    let mut terms = Terms::new(scope.clone(), policy.clone())?;
    terms.processor = chosen.cloned();
    if !terms.valid() {
        return Err(HostError::Revoked);
    }
    Ok(terms)
}

/// The next state, or a refusal which the device sees as protected.
fn proposed(
    before: &State,
    principal: &Principal,
    change: &Change,
    evidence: Option<&(Frame, Installation)>,
    at: i64,
) -> Result<State> {
    match (change, evidence) {
        (
            Change::Assign {
                scope,
                policy,
                processor: chosen,
                expires_at,
                ..
            },
            Some((frame, installation)),
        ) => {
            let old = before.assignment.as_ref().map(scope_of);
            if !offered(scope, old.as_ref(), &choices(Some(&frame.snapshot))) {
                return Err(HostError::Revoked);
            }
            let terms = limited(scope, policy, chosen.as_ref())?;
            let end = stored_end(*expires_at).ok_or(HostError::Revoked)?;
            before.assigned(principal, installation.clone(), Some(terms), end)
        }
        (
            Change::Grant {
                duties, expires_at, ..
            },
            Some((frame, _)),
        ) => {
            frame.revalidate(&before.current(principal)?.source)?;
            let end = stored_end(*expires_at).ok_or(HostError::Revoked)?;
            before.granted(principal, duties, end, at)
        }
        (Change::Revoke { .. }, _) => before.revoked(principal),
        (Change::Unassign { .. }, _) => before.unassigned(principal),
        _ => Err(HostError::Revoked),
    }
}

fn random() -> Result<ContentDigest> {
    let mut bytes = [0_u8; 32];
    getrandom::fill(&mut bytes).map_err(|_| HostError::Revoked)?;
    Ok(ContentDigest::of(&bytes))
}

/// The unused place of a new assignment. A confirmed one takes its id from the
/// confirmation, because its file outlasts the assignment: the same request
/// can then never create an ended assignment again. None if already used.
fn vacant(
    remote: &File,
    principal: &mut Principal,
    review: Option<ContentDigest>,
) -> Result<Option<(String, State)>> {
    principal.scope_key = Some(match review {
        Some(review) => digest(&("harw.dod.assignment.key.v1", review))?,
        // A preview stores nothing.
        None => random()?,
    });
    let name = principal.slot()?;
    let state = state::read(remote, &name)?;
    Ok((state.revision == 0).then_some((name, state)))
}

/// Never use the text of a request as a file name.
fn stored_name(id: &str) -> Result<String> {
    id.parse::<ContentDigest>()
        .map(state::slot_name)
        .map_err(|_| HostError::Revoked)
}

fn target(change: &Change) -> Result<Option<String>> {
    match change {
        Change::Assign { id, .. } => id.as_deref().map(stored_name).transpose(),
        Change::Grant { id, .. } | Change::Revoke { id, .. } | Change::Unassign { id, .. } => {
            stored_name(id).map(Some)
        }
    }
}

fn offer(rows: &mut Vec<String>, value: &str, max: usize) {
    if rows.len() < max && valid_rule(value) && rows.iter().all(|row| row != value) {
        rows.push(value.to_owned());
    }
}

/// Only names leave the snapshot, never the text of a finding.
fn choices(snapshot: Option<&Snapshot>) -> AssistantDefenseChoices {
    let mut rules = Vec::new();
    let mut sources = Vec::new();
    for rule in FINDING_CLASSES.iter().flat_map(|(_, rules)| rules.iter()) {
        offer(&mut rules, rule, CHOICE_RULES);
    }
    if let Some(snapshot) = snapshot {
        for row in &snapshot.findings {
            offer(&mut rules, &row.rule, CHOICE_RULES);
        }
        for row in &snapshot.sensors {
            offer(&mut sources, &row.id, CHOICE_SOURCES);
        }
    }
    AssistantDefenseChoices {
        rules,
        classes: FINDING_CLASSES
            .iter()
            .map(|(name, _)| (*name).to_owned())
            .collect(),
        sources,
        processors: Vec::new(),
    }
}

/// A name is acceptable if the host offers it now or already assigned it.
fn offered(
    scope: &AssistantDefenseScope,
    old: Option<&AssistantDefenseScope>,
    choices: &AssistantDefenseChoices,
) -> bool {
    scope
        .rules
        .iter()
        .all(|rule| choices.rules.contains(rule) || old.is_some_and(|old| old.rules.contains(rule)))
        && scope.sources.iter().all(|source| {
            choices.sources.contains(source) || old.is_some_and(|old| old.sources.contains(source))
        })
}

fn scope_of(assignment: &Assignment) -> AssistantDefenseScope {
    assignment.terms.as_ref().map_or_else(
        || AssistantDefenseScope {
            rules: vec![assignment.principal.rule.clone()],
            classes: Vec::new(),
            sources: Vec::new(),
        },
        |terms| terms.scope.clone(),
    )
}

/// The authority of the asking device, against which a grant is shown.
struct Seen<'a> {
    instance: &'a AssistantInstanceRef,
    catalog: ContentDigest,
    device: &'a DeviceId,
    membership: ContentDigest,
    /// None while the installed source is unknown.
    installation: Option<&'a Installation>,
    at: i64,
}

impl Seen<'_> {
    fn effective(&self, assignment: &Assignment, grant: &Grant) -> bool {
        let principal = &assignment.principal;
        self.at < grant.expires_unix
            && assignment.live(self.at)
            && assignment.serves(self.instance)
            && principal.catalog == self.catalog
            && (principal.device != *self.device || principal.membership == self.membership)
            && self
                .installation
                .is_none_or(|source| *source == assignment.source)
    }
}

/// Whole seconds as stored. None for an end a file cannot keep exactly.
fn stored_end(end: Timestamp) -> Option<i64> {
    if end == UNTIL_REVOKED {
        return Some(state::unlimited());
    }
    let second = end.as_second();
    (end.subsec_nanosecond() == 0 && second < state::unlimited()).then_some(second)
}

/// The exact end behind a stored second, as [`stored_end`] accepted it.
pub(super) fn instant(second: i64) -> Result<Timestamp> {
    if second == state::unlimited() {
        return Ok(UNTIL_REVOKED);
    }
    Timestamp::from_second(second).map_err(|_| HostError::Revoked)
}

/// Shows a grant only while it is effective. Without `seen` it reports what
/// was stored, for the repeated answer to a confirmed change.
fn row(state: &State, seen: Option<&Seen<'_>>) -> Result<AssistantDefenseAssignment> {
    let assignment = state.assignment.as_ref().ok_or(HostError::Revoked)?;
    let grant = assignment
        .grant
        .as_ref()
        .filter(|grant| seen.is_none_or(|seen| seen.effective(assignment, grant)))
        .map(|grant| {
            Ok::<_, HostError>(AssistantDefenseGrant {
                revision: grant.revision,
                duties: grant.all(),
                expires_at: instant(grant.expires_unix)?,
            })
        })
        .transpose()?;
    let terms = assignment.terms.as_ref();
    Ok(AssistantDefenseAssignment {
        id: assignment.principal.id()?.to_string(),
        // Every change counts, also one which leaves the terms alone.
        revision: NonZeroU64::new(state.revision).ok_or(HostError::Revoked)?,
        scope: scope_of(assignment),
        policy: terms.map(|terms| terms.policy.clone()),
        processor: terms.and_then(|terms| terms.processor.clone()),
        expires_at: instant(assignment.expires_unix)?,
        grant,
    })
}

/// A reply ends no later than the first end it shows.
fn shown_until(
    row: &AssistantDefenseAssignment,
    checked: Timestamp,
    until: Timestamp,
) -> Timestamp {
    let grant = row.grant.as_ref().map(|grant| grant.expires_at);
    [Some(row.expires_at), grant]
        .into_iter()
        .flatten()
        .filter(|end| *end > checked)
        .fold(until, Timestamp::min)
}

fn fresh(started: Instant, checked: Timestamp, until: Timestamp) -> bool {
    let now = Timestamp::now();
    checked <= now
        && now < until
        && SignedDuration::try_from(started.elapsed())
            .is_ok_and(|age| age < until.duration_since(checked))
}

struct Witness {
    source: Source,
    member: VerifiedUserMembership,
    record: PersonalUiaRecord,
    share: Share,
    shown: Vec<(String, State)>,
    started: Instant,
    checked: Timestamp,
    until: Timestamp,
}

impl Witness {
    /// Excludes writers of the sharing and of every shown assignment.
    fn hold(&self) -> Result<(File, Vec<Pinned>)> {
        self.source.current()?;
        let remote = opened(&self.source.remote, self.source.identity)?;
        let name = Sharing::name(&self.source.instance.key)?;
        let sharing = files::shared(&remote, &name)?;
        if !Sharing::load(&remote, &name)?.rows.contains(&self.share) {
            return Err(HostError::Revoked);
        }
        let pins = self
            .shown
            .iter()
            .map(|(name, state)| Pinned::hold(&remote, name.clone(), state.clone()))
            .collect::<Result<Vec<_>>>()?;
        if !crate::personal_uia_lifecycle::hosted_here(&self.source.home, &self.record) {
            return Err(HostError::Revoked);
        }
        require_delegate_owner(&self.source.remote, &self.member)?;
        self.source.current()?;
        if !fresh(self.started, self.checked, self.until) {
            return Err(HostError::Revoked);
        }
        Ok((sharing, pins))
    }
}

impl AssistantNotebookWitness for Witness {
    fn while_current(
        &self,
        transmit: &mut dyn FnMut() -> std::result::Result<(), PortError>,
    ) -> std::result::Result<(), PortError> {
        // The enclosing host guard rechecks membership, epoch, catalogue and
        // device rights. Keep the exact files unchanged through transmission.
        let _held = self.hold().map_err(|_| PortError::Revoked)?;
        transmit()
    }
}

#[cfg(test)]
pub(super) mod tests {
    use harw_protocol::uia::AssistantDefenseWorkKind;

    use super::*;
    use crate::personal_uia_defense::{Duty, state::fixture};

    type TestResult<T = ()> = std::result::Result<T, Box<dyn std::error::Error>>;

    /// The sharing of one device until revoked, for the tests of its end.
    pub(in crate::personal_uia_defense) fn store_sharing(
        remote: &File,
        key: &AssistantInstanceKey,
    ) -> TestResult {
        let row = share()?;
        let data = Sharing {
            version: 1,
            revision: row.revision.get(),
            rows: vec![row],
        };
        files::save(remote, &Sharing::name(key)?, &data)?;
        Ok(())
    }

    fn share() -> TestResult<Share> {
        Ok(Share {
            device: DeviceId::try_from_str("phone")?,
            binding: ContentDigest::of(b"binding"),
            expires_at: Timestamp::MAX,
            revision: fixture::revision(3)?,
            writable: true,
            key: [7; 32],
            epoch: None,
        })
    }

    #[test]
    fn a_review_is_bound_to_change_deadline_source_and_sharing() -> TestResult {
        let revoke = |expected| Change::Revoke {
            id: "ab".repeat(32),
            expected,
        };
        let until = Timestamp::from_second(90)?;
        let start = fixture::revision(5)?;
        let mut share = share()?;
        let review = share.review(start, &revoke(4), until, None)?;
        assert_eq!(review, share.review(start, &revoke(4), until, None)?);
        assert_ne!(review, share.review(start, &revoke(5), until, None)?);
        assert_ne!(
            review,
            share.review(start, &revoke(4), Timestamp::from_second(91)?, None)?
        );
        // A preview from before a restart is never confirmed after it.
        let restarted = fixture::revision(6)?;
        assert_ne!(review, share.review(restarted, &revoke(4), until, None)?);
        let source = fixture::source()?;
        assert_ne!(
            review,
            share.review(start, &revoke(4), until, Some(&source))?
        );
        share.revision = fixture::revision(4)?;
        assert_ne!(review, share.review(start, &revoke(4), until, None)?);
        share.revision = fixture::revision(3)?;
        share.key = [8; 32];
        assert_ne!(review, share.review(start, &revoke(4), until, None)?);
        share.key = [7; 32];
        share.binding = ContentDigest::of(b"other device");
        assert_ne!(review, share.review(start, &revoke(4), until, None)?);
        Ok(())
    }

    #[test]
    fn a_work_review_is_bound_to_work_deadline_source_and_sharing() -> TestResult {
        let asked = |sequence, kind| -> TestResult<AssistantDefenseWork> {
            Ok(AssistantDefenseWork {
                id: "ab".repeat(32),
                expected: fixture::revision(4)?,
                finding_id: "919e0f2a-e61c-4330-b937-2ff06d707dce".into(),
                sentinel: "0b4dac99-8300-42da-bb65-c44740a638d4".into(),
                sequence,
                record_digest: "cd".repeat(32),
                kind,
            })
        };
        let work = asked(7, AssistantDefenseWorkKind::Assess {})?;
        let until = Timestamp::from_second(90)?;
        let (start, source) = (fixture::revision(5)?, fixture::source()?);
        let mut share = share()?;
        let review = share.work_review(start, &work, until, &source)?;
        assert_eq!(review, share.work_review(start, &work, until, &source)?);
        for other in [
            asked(8, AssistantDefenseWorkKind::Assess {})?,
            asked(7, AssistantDefenseWorkKind::Recommend {})?,
        ] {
            assert_ne!(review, share.work_review(start, &other, until, &source)?);
        }
        let later = Timestamp::from_second(91)?;
        assert_ne!(review, share.work_review(start, &work, later, &source)?);
        let restarted = fixture::revision(6)?;
        assert_ne!(review, share.work_review(restarted, &work, until, &source)?);
        let mut other = fixture::source()?;
        other.identity = (3, 4);
        assert_ne!(review, share.work_review(start, &work, until, &other)?);
        share.revision = fixture::revision(4)?;
        assert_ne!(review, share.work_review(start, &work, until, &source)?);
        share.revision = fixture::revision(3)?;
        share.key = [8; 32];
        assert_ne!(review, share.work_review(start, &work, until, &source)?);
        Ok(())
    }

    #[test]
    fn a_control_review_is_bound_to_everything_it_can_change() -> TestResult {
        let control = |expected, kind| -> TestResult<AssistantDefenseControl> {
            Ok(AssistantDefenseControl {
                id: "ab".repeat(32),
                expected: fixture::revision(expected)?,
                kind,
            })
        };
        let withdraw = control(4, Kind::WithdrawChecks {})?;
        let until = Timestamp::from_second(90)?;
        let (start, source) = (fixture::revision(5)?, fixture::source()?);
        let held = Some(ContentDigest::of(b"permission"));
        let mut share = share()?;
        let review = share.control_review(start, &withdraw, until, None, held)?;
        assert_eq!(
            review,
            share.control_review(start, &withdraw, until, None, held)?
        );
        let field = harw_protocol::uia::AssistantDefenseField::Limitation;
        for other in [
            control(5, Kind::WithdrawChecks {})?,
            control(4, Kind::ClearField { field })?,
        ] {
            assert_ne!(
                review,
                share.control_review(start, &other, until, None, held)?
            );
        }
        let later = Timestamp::from_second(91)?;
        let restarted = fixture::revision(6)?;
        let replaced = Some(ContentDigest::of(b"another permission"));
        for other in [
            share.control_review(start, &withdraw, later, None, held)?,
            share.control_review(restarted, &withdraw, until, None, held)?,
            share.control_review(start, &withdraw, until, Some(&source), held)?,
            share.control_review(start, &withdraw, until, None, None)?,
            share.control_review(start, &withdraw, until, None, replaced)?,
        ] {
            assert_ne!(review, other);
        }
        share.revision = fixture::revision(4)?;
        assert_ne!(
            review,
            share.control_review(start, &withdraw, until, None, held)?
        );
        share.revision = fixture::revision(3)?;
        share.binding = ContentDigest::of(b"other device");
        assert_ne!(
            review,
            share.control_review(start, &withdraw, until, None, held)?
        );
        Ok(())
    }

    fn unnamed(_: &AssistantInstanceRef) -> Option<String> {
        None
    }

    fn no_page() -> std::result::Result<Snapshot, HostError> {
        Err(HostError::Revoked)
    }

    fn no_right(_: Option<&str>) -> std::result::Result<Option<Snapshot>, HostError> {
        Ok(None)
    }

    /// A device request without a readable source of findings.
    fn visit<'a>(
        source: &'a Source,
        record: &'a PersonalUiaRecord,
        member: &'a VerifiedUserMembership,
    ) -> Visit<'a> {
        Visit {
            source,
            record,
            member,
            revision: NonZeroU64::MIN,
            expires_at: Timestamp::MAX,
            name: &unnamed,
            snapshot: &no_page,
            answered: &no_right,
        }
    }

    fn private() -> TestResult<(tempfile::TempDir, File)> {
        use std::os::unix::fs::PermissionsExt as _;
        let root = tempfile::Builder::new()
            .permissions(std::fs::Permissions::from_mode(0o700))
            .tempdir()?;
        let directory = open_private(root.path())?;
        Ok((root, directory))
    }

    fn stored(
        remote: &File,
        principal: &Principal,
        change: impl FnOnce(&State) -> Result<State>,
    ) -> TestResult<State> {
        let name = principal.slot()?;
        let current = state::read(remote, &name)?;
        let next = change(&current)?;
        let rule = principal.rule.clone();
        Locked::at(remote, principal.clone(), current, name, rule).store(&next)?;
        Ok(next)
    }

    /// An assignment of this device that may learn, with one enabled field.
    fn learning_state(remote: &File, principal: &Principal) -> TestResult<State> {
        fixture::put(remote, principal, None, state::unlimited())?;
        stored(remote, principal, |state| {
            state.granted(principal, &[Duty::Learn], state::unlimited(), state::now())
        })?;
        stored(remote, principal, |state| {
            let a = state.current(principal)?;
            let field = crate::cli::DodPreferenceField::Limitation;
            Ok(preferences::enabled(state, a, field, None)?.0)
        })
    }

    #[test]
    fn a_lost_reply_is_repeated_only_until_the_next_change() -> TestResult {
        let (root, remote) = private()?;
        let source = place(root.path())?;
        let (record, member) = (fixture::record()?, fixture::member()?);
        let epoch = source.instance.coordinator.epoch;
        let principal = Principal::bind(&record, &member, epoch, "exec")?;
        let before = learning_state(&remote, &principal)?;
        let visit = visit(&source, &record, &member);
        let share = share()?;
        let checked = Timestamp::now();
        let until = checked.checked_add(SignedDuration::from_secs(60))?;
        let field = harw_protocol::uia::AssistantDefenseField::Limitation;
        let mut control = AssistantDefenseControl {
            id: principal.id()?.to_string(),
            expected: fixture::revision(before.revision + 1)?,
            kind: Kind::DisableField { field },
        };
        let ask = |control: &AssistantDefenseControl, confirm| {
            visit.control(&remote, &share, control, confirm, checked, until)
        };
        assert!(matches!(ask(&control, None)?.outcome, Outcome::Conflict {}));
        control.expected = fixture::revision(before.revision)?;
        let proposed = ask(&control, None)?;
        assert!(proposed.write.is_none());
        let Outcome::Proposed {
            review,
            review_until,
            ..
        } = proposed.outcome
        else {
            return Err("proposal".into());
        };
        let wrong = Some((ContentDigest::of(b"wrong"), review_until));
        assert!(matches!(
            ask(&control, wrong)?.outcome,
            Outcome::Protected {}
        ));

        let confirm = Some((review.parse::<ContentDigest>()?, review_until));
        let settled = ask(&control, confirm)?;
        assert!(matches!(
            settled.outcome,
            Outcome::Settled { replay: false }
        ));
        let Some(Write {
            locked,
            next: Next::State(next),
            evidence: None,
        }) = settled.write
        else {
            return Err("write".into());
        };
        locked.store(&next)?;
        let again = ask(&control, confirm)?;
        assert!(matches!(again.outcome, Outcome::Settled { replay: true }));
        assert!(again.write.is_none());

        stored(&remote, &principal, State::revised)?;
        assert!(matches!(
            ask(&control, confirm)?.outcome,
            Outcome::Conflict {}
        ));
        Ok(())
    }

    #[test]
    fn another_device_only_takes_back_and_no_source_adds_nothing() -> TestResult {
        let (root, remote) = private()?;
        let source = place(root.path())?;
        let (record, member) = (fixture::record()?, fixture::member()?);
        let epoch = source.instance.coordinator.epoch;
        let principal = Principal::bind(&record, &member, epoch, "exec")?;
        let before = learning_state(&remote, &principal)?;
        let share = share()?;
        let checked = Timestamp::now();
        let until = checked.checked_add(SignedDuration::from_secs(60))?;
        let mut other = member.clone();
        other.device = DeviceId::try_from_str("another")?;
        let field = harw_protocol::uia::AssistantDefenseField::Limitation;
        let outcome = |member: &VerifiedUserMembership, kind| -> TestResult<Outcome> {
            let control = AssistantDefenseControl {
                id: principal.id()?.to_string(),
                expected: fixture::revision(before.revision)?,
                kind,
            };
            let visit = visit(&source, &record, member);
            Ok(visit
                .control(&remote, &share, &control, None, checked, until)?
                .outcome)
        };
        let reasons = |outcome: Outcome| match outcome {
            Outcome::Missing { reasons } => reasons,
            _ => Vec::new(),
        };
        let pin = || Kind::PinField { field };
        assert_eq!(reasons(outcome(&other, pin())?), [Missing::OtherDevice]);
        assert_eq!(
            reasons(outcome(&member, pin())?),
            [Missing::ProtectionSource]
        );
        assert!(matches!(
            outcome(&other, Kind::DisableField { field })?,
            Outcome::Proposed { .. }
        ));
        let learn = Kind::LearnAnswer {
            receipt: "919e0f2a-e61c-4330-b937-2ff06d707dce".into(),
        };
        assert_eq!(reasons(outcome(&member, learn)?), [Missing::AnswerRight]);
        Ok(())
    }

    #[test]
    fn views_name_what_is_missing_without_a_source() -> TestResult {
        let (root, remote) = private()?;
        let source = place(root.path())?;
        let (record, member) = (fixture::record()?, fixture::member()?);
        let epoch = source.instance.coordinator.epoch;
        let principal = Principal::bind(&record, &member, epoch, "exec")?;
        let before = learning_state(&remote, &principal)?;
        let visit = visit(&source, &record, &member);
        let id = principal.id()?.to_string();
        let expected = fixture::revision(before.revision)?;
        let checked = Timestamp::now();
        let until = checked.checked_add(SignedDuration::from_secs(60))?;
        let Outcome::Checks { checks } = visit
            .checks(&remote, &id, expected, checked, until)?
            .outcome
        else {
            return Err("checks".into());
        };
        assert_eq!(
            checks.missing,
            [
                Missing::Limits,
                Missing::DiagnoseDuty,
                Missing::DiagnosticPermission
            ]
        );
        assert!(checks.current.is_none() && checks.permitted.is_none());

        let Outcome::Learning { learning } = visit
            .learning(&remote, &id, expected, checked, until)?
            .outcome
        else {
            return Err("learning".into());
        };
        assert_eq!(
            learning.missing,
            [Missing::AnswerRight, Missing::ProtectionSource]
        );
        assert_eq!(learning.fields.len(), 1);
        assert!(learning.fields[0].active && learning.fields[0].until.is_none());
        assert!(learning.answers.is_none() && learning.suggestions.is_none());
        let stale = fixture::revision(before.revision + 1)?;
        assert!(matches!(
            visit.learning(&remote, &id, stale, checked, until)?.outcome,
            Outcome::Conflict {}
        ));
        Ok(())
    }

    fn place(path: &Path) -> TestResult<Source> {
        let directory = File::open(path)?;
        Ok(Source {
            home: path.to_owned(),
            remote: path.to_owned(),
            profile: "default".to_owned(),
            identity: identity(&directory)?,
            instance: fixture::principal("assistant-a", "exec")?.assistant,
            directory: Arc::new(directory),
        })
    }

    #[test]
    fn only_a_sharing_until_revoked_outlives_a_new_start() -> TestResult {
        let temp = tempfile::tempdir()?;
        let mut confirmed = place(temp.path())?;
        let epoch = fixture::revision(5)?;
        confirmed.instance.coordinator.epoch = epoch;
        let at = |epoch| -> TestResult<Source> {
            let mut source = confirmed.clone();
            source.instance.coordinator.epoch = fixture::revision(epoch)?;
            Ok(source)
        };
        let record = fixture::record()?;
        let member = fixture::member()?;
        let grant = fixture::revision(2)?;
        let stored = |epoch: Option<NonZeroU64>, end| -> TestResult<Sharing> {
            let mut row = share()?;
            row.device = member.device.clone();
            row.expires_at = end;
            row.epoch = epoch;
            let start = confirmed.instance.coordinator.epoch;
            row.binding = binding(&confirmed, start, &record, &member, grant, end)?;
            Ok(Sharing {
                version: 1,
                revision: 3,
                rows: vec![row],
            })
        };
        let lasting = || stored(Some(epoch), UNTIL_REVOKED);
        let end = UNTIL_REVOKED;
        for live in [5, 9] {
            admitted(lasting()?, &at(live)?, &record, &member, grant, end, None)?;
        }
        assert!(admitted(lasting()?, &at(4)?, &record, &member, grant, end, None).is_err());

        let mut foreign = at(9)?;
        foreign.instance.coordinator.key_fingerprint = [9; 32];
        assert!(admitted(lasting()?, &foreign, &record, &member, grant, end, None).is_err());
        let mut foreign = at(9)?;
        foreign.instance.coordinator.node = harw_types::NodeId::try_from_str("other-node")?;
        assert!(admitted(lasting()?, &foreign, &record, &member, grant, end, None).is_err());

        let live = at(9)?;
        let mut enrolled = member.clone();
        enrolled.key_fingerprint = [18; 32];
        assert!(admitted(lasting()?, &live, &record, &enrolled, grant, end, None).is_err());
        let mut changed = record.clone();
        changed.config_revision = fixture::revision(2)?;
        assert!(admitted(lasting()?, &live, &changed, &member, grant, end, None).is_err());
        let later = fixture::revision(3)?;
        assert!(admitted(lasting()?, &live, &record, &member, later, end, None).is_err());
        let sooner = Timestamp::from_second(1_000_000)?;
        assert!(admitted(lasting()?, &live, &record, &member, grant, sooner, None).is_err());
        let other = Some(fixture::revision(4)?);
        assert!(admitted(lasting()?, &live, &record, &member, grant, end, other).is_err());

        // With an end, or from before the epoch was stored, only this start.
        for (epoch, end) in [(Some(epoch), sooner), (None, UNTIL_REVOKED)] {
            let row = || stored(epoch, end);
            admitted(row()?, &confirmed, &record, &member, grant, end, None)?;
            assert!(admitted(row()?, &live, &record, &member, grant, end, None).is_err());
        }
        Ok(())
    }

    #[test]
    fn an_earlier_sharing_keeps_its_bytes_and_its_binding() -> TestResult {
        let row = share()?;
        let old = serde_json::to_string(&row)?;
        assert!(!old.contains("epoch"));
        assert!(serde_json::from_str::<Share>(&old)? == row);

        let temp = tempfile::tempdir()?;
        let source = place(temp.path())?;
        let (record, member) = (fixture::record()?, fixture::member()?);
        let live = source.instance.coordinator.epoch;
        assert_eq!(
            binding(&source, live, &record, &member, live, UNTIL_REVOKED)?,
            digest(&(
                "harw.dod.sharing.binding.v1",
                &source.profile,
                source.identity,
                identity(&source.directory)?,
                &source.instance,
                Principal::identity(&member)?,
                &record,
                live,
                UNTIL_REVOKED,
            ))?
        );
        Ok(())
    }

    #[test]
    fn a_confirmation_creates_its_assignment_only_once() -> TestResult {
        let temp = tempfile::tempdir()?;
        let remote = File::open(temp.path())?;
        let mut principal = fixture::principal("assistant-a", "exec")?;
        let review = ContentDigest::of(b"review");
        let (name, state) = vacant(&remote, &mut principal, Some(review))?.ok_or("vacant")?;
        assert_eq!(state.revision, 0);

        let terms = fixture::terms(&["exec"], &[])?;
        let end = state::now() + 600;
        let assigned = fixture::put(&remote, &principal, Some(terms), end)?;
        let ended = assigned.unassigned(&principal)?;
        let rule = principal.rule.clone();
        Locked::at(&remote, principal.clone(), assigned, name.clone(), rule).store(&ended)?;

        // The ended assignment leaves the roster but keeps its file.
        assert!(roster::states(&remote, &principal.assistant.key.scope)?.is_empty());
        let mut again = fixture::principal("assistant-a", "exec")?;
        assert!(vacant(&remote, &mut again, Some(review))?.is_none());
        assert_eq!(again.slot()?, name);
        let other = ContentDigest::of(b"another review");
        assert!(vacant(&remote, &mut again, Some(other))?.is_some());
        assert!(vacant(&remote, &mut again, None)?.is_some());
        Ok(())
    }

    #[test]
    fn a_row_hides_an_ended_or_stale_grant() -> TestResult {
        let principal = fixture::principal("assistant-a", "exec")?;
        let at = 1_000_000;
        let terms = fixture::terms(&["exec"], &["egress"])?;
        let state = fixture::assigned(&principal, Some(terms.clone()), at + 600)?.granted(
            &principal,
            &[Duty::Notify],
            at + 300,
            at,
        )?;
        let source = fixture::source()?;
        let seen = || Seen {
            instance: &principal.assistant,
            catalog: principal.catalog,
            device: &principal.device,
            membership: principal.membership,
            installation: Some(&source),
            at,
        };
        let shown = row(&state, Some(&seen()))?;
        assert!(shown.scope == terms.scope && shown.policy == Some(terms.policy));
        assert_eq!(shown.revision.get(), state.revision);
        assert_eq!(
            state::slot_name(shown.id.parse::<ContentDigest>()?),
            principal.slot()?
        );
        let grant = shown.grant.as_ref().ok_or("grant")?;
        assert!(grant.duties == [Duty::Notify]);
        let checked = instant(at)?;
        assert_eq!(
            shown_until(&shown, checked, Timestamp::MAX),
            instant(at + 300)?
        );

        let hidden = |seen: Seen<'_>| row(&state, Some(&seen)).map(|shown| shown.grant.is_none());
        let mut moved = principal.assistant.clone();
        moved.coordinator.epoch = fixture::revision(2)?;
        let mut other = fixture::source()?;
        other.identity = (3, 4);
        assert!(!hidden(seen())?);
        assert!(hidden(Seen {
            at: at + 300,
            ..seen()
        })?);
        assert!(hidden(Seen {
            instance: &moved,
            ..seen()
        })?);
        assert!(hidden(Seen {
            catalog: ContentDigest::of(b"changed"),
            ..seen()
        })?);
        assert!(hidden(Seen {
            membership: ContentDigest::of(b"enrolled again"),
            ..seen()
        })?);
        assert!(hidden(Seen {
            installation: Some(&other),
            ..seen()
        })?);
        // An unknown source hides nothing, it only leaves the choices empty.
        assert!(!hidden(Seen {
            installation: None,
            ..seen()
        })?);
        assert!(row(&state, None)?.grant.is_some());

        let plain = row(&fixture::assigned(&principal, None, at + 600)?, None)?;
        assert!(plain.policy.is_none() && plain.scope.rules == ["exec"]);
        Ok(())
    }

    #[test]
    fn an_end_survives_its_stored_form_exactly() -> TestResult {
        for end in [UNTIL_REVOKED, Timestamp::from_second(1_000_000)?] {
            assert_eq!(instant(stored_end(end).ok_or("end")?)?, end);
        }
        assert!(stored_end(Timestamp::from_millisecond(1_500)?).is_none());
        // The reserved second without its fraction is not the reserved end.
        assert!(stored_end(Timestamp::from_second(state::unlimited())?).is_none());

        let principal = fixture::principal("assistant-a", "exec")?;
        let at = 1_000_000;
        let end = state::unlimited();
        let state = fixture::assigned(&principal, None, end)?.granted(
            &principal,
            &[Duty::Orient],
            end,
            at,
        )?;
        let source = fixture::source()?;
        let mut later = principal.assistant.clone();
        later.coordinator.epoch = fixture::revision(2)?;
        let shown = row(
            &state,
            Some(&Seen {
                instance: &later,
                catalog: principal.catalog,
                device: &principal.device,
                membership: principal.membership,
                installation: Some(&source),
                at,
            }),
        )?;
        assert_eq!(shown.expires_at, UNTIL_REVOKED);
        let grant = shown.grant.as_ref().ok_or("grant")?;
        assert_eq!(grant.expires_at, UNTIL_REVOKED);
        let until = instant(at + 90)?;
        assert_eq!(shown_until(&shown, instant(at)?, until), until);
        Ok(())
    }

    #[test]
    fn a_device_can_only_choose_the_exact_current_route() -> TestResult {
        let temp = tempfile::tempdir()?;
        let source = place(temp.path())?;
        let provider = |port: u16| -> TestResult {
            let directory = temp.path().join("providers");
            std::fs::create_dir_all(&directory)?;
            std::fs::write(
                directory.join("near.toml"),
                format!(
                    "name = \"near\"\napi = \"openai-chat\"\n\
                     base_url = \"http://127.0.0.1:{port}/v1\"\nmodels = [\"small\"]\n"
                ),
            )?;
            Ok(())
        };
        provider(39101)?;
        let rows = processor::offered(&source.home, &source.profile, &[]);
        let [chosen] = rows.as_slice() else {
            return Err("one route".into());
        };
        let assign = |processor: Option<AssistantDefenseProcessor>| -> TestResult<Change> {
            Ok(Change::Assign {
                id: None,
                expected: 0,
                scope: fixture::terms(&["exec"], &[])?.scope,
                policy: fixture::policy(),
                processor,
                expires_at: UNTIL_REVOKED,
            })
        };
        let exact = assign(Some(chosen.clone()))?;
        assert!(routed(&source, &exact) && routed(&source, &assign(None)?));
        let changes: [fn(&mut AssistantDefenseProcessor); 3] = [
            |row| row.model = "other".into(),
            |row| row.destination = "http://127.0.0.1".into(),
            |row| row.revision = NonZeroU64::MIN,
        ];
        for change in changes {
            let mut claimed = chosen.clone();
            change(&mut claimed);
            assert!(!routed(&source, &assign(Some(claimed))?));
        }
        // The confirmation of one route never counts for another or for none.
        let (share, start) = (share()?, fixture::revision(5)?);
        let until = Timestamp::from_second(90)?;
        assert_ne!(
            share.review(start, &exact, until, None)?,
            share.review(start, &assign(None)?, until, None)?
        );
        // Changed between the preview and its confirmation.
        provider(39102)?;
        assert!(!routed(&source, &exact));

        let scope = fixture::terms(&["exec"], &[])?.scope;
        let mut policy = fixture::policy();
        let terms = limited(&scope, &policy, Some(chosen))?;
        assert!(terms.processor.as_ref() == Some(chosen));
        policy.max_tokens = 0;
        assert!(limited(&scope, &policy, Some(chosen)).is_err());
        assert!(limited(&scope, &policy, None)?.processor.is_none());
        Ok(())
    }

    #[test]
    fn only_offered_or_already_assigned_names_are_accepted() -> TestResult {
        let choices = choices(None);
        assert!(choices.sources.is_empty() && choices.processors.is_empty());
        let mut scope = fixture::terms(&["egress-flow"], &["egress"])?.scope;
        assert!(offered(&scope, None, &choices));
        scope.rules.push("custom".into());
        assert!(!offered(&scope, None, &choices));
        assert!(offered(&scope, Some(&scope), &choices));
        scope.rules.pop();
        scope.sources.push("flows".into());
        assert!(!offered(&scope, None, &choices));
        assert!(stored_name("../../etc/passwd").is_err());
        Ok(())
    }
}
