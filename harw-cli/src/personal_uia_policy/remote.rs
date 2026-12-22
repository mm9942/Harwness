//! Serves the policy to devices with a local release. The host admits a
//! review with the conversation right, so this provider also proves the right
//! to configure and the exact release before it reads the policy.
//!
//! Every change needs a review which names the revision it saw. The revision
//! is compared again when the policy is written, so no review applies twice.
//! A change that allows more also needs a step-up over the exact text of what
//! it relaxes. Reviews and step-ups are keyed by the release and kept nowhere.

use std::{collections::HashMap, fs::File, num::NonZeroU64, path::Path, sync::Arc, time::Instant};

use harw_protocol::{
    PortError,
    session_wire::{StepUpChallenge, StepUpConfirmParams},
    uia::{
        AssistantBackgroundMode, AssistantCapability, AssistantInstanceRef,
        AssistantPolicyAction as Action, AssistantPolicyChange as Change, AssistantPolicyDeletion,
        AssistantPolicyLimitSource, AssistantPolicyReply as Reply,
        AssistantPolicyRequest as Request, AssistantPolicyResult as Outcome, AssistantPolicyStatus,
        AssistantPolicyView,
    },
};
use harw_session_host::{
    AssistantAdmission, AssistantGrantAuthority, AssistantNotebookWitness, AssistantPolicyProvider,
    HostError, SessionHost,
    membership::VerifiedUserMembership,
    stepup::{STEPUP_TTL_SECS, stepup_hash},
    uia_catalog::{PersonalUiaCatalog, PersonalUiaPolicy, PersonalUiaRecord},
    uia_grants::PersonalUiaGrantStore,
};
use jiff::{SignedDuration, Timestamp};
use serde::Serialize;
use serde_json::json;

use super::{
    Budget,
    access::{Access, Share, Shares, Visit},
    change::{self, ACTION},
    current,
    storage::{self, Writer},
    unavailable,
};
use crate::{admin::audit, personal_uia_workbench::setup::Source};

type Projection = (Reply, Box<dyn AssistantNotebookWitness>);

/// Bound of the protocol for one review.
const REVIEW_SECS: i64 = 90;
/// A review with a step-up may not outlive it, so all of them end this early.
const CONFIRM_SECS: i64 = if REVIEW_SECS < STEPUP_TTL_SECS {
    REVIEW_SECS
} else {
    STEPUP_TTL_SECS
};

/// One mounted instance.
pub(crate) struct Served {
    pub(crate) source: Source,
    pub(crate) grants: PersonalUiaGrantStore,
}

struct Fleet {
    instances: HashMap<AssistantInstanceRef, Served>,
    catalog: Arc<PersonalUiaCatalog>,
}

pub(crate) fn install(
    host: &SessionHost,
    catalog: Arc<PersonalUiaCatalog>,
    served: impl IntoIterator<Item = Served>,
) -> Result<(), HostError> {
    let mut instances = HashMap::new();
    for entry in served {
        if instances
            .insert(entry.source.instance.clone(), entry)
            .is_some()
        {
            return Err(HostError::Revoked);
        }
    }
    host.install_persistent_uia_policy(Arc::new(Fleet { instances, catalog }))
}

impl AssistantPolicyProvider for Fleet {
    fn execute(
        &self,
        admission: &AssistantAdmission,
        record: &PersonalUiaRecord,
        request: &Request,
        attached: &dyn Fn() -> bool,
    ) -> Result<Projection, HostError> {
        let served = self
            .instances
            .get(admission.instance())
            .ok_or(HostError::NotFound)?;
        request.validate().map_err(|_| HostError::Revoked)?;
        let visit = Visit {
            source: &served.source,
            record,
            member: admission.member(),
            revision: admission.grant_revision(),
            expires_at: admission.expires_at(),
        };
        if !attached()
            || request.instance != visit.source.instance
            || request.definition != record.definition
            || request.config_revision != record.config_revision
            || request.grant_revision != visit.revision
        {
            return Err(HostError::Revoked);
        }
        visit.current()?;
        served
            .grants
            .with_current_delivery(
                &visit.source.instance,
                visit.member,
                visit.revision,
                visit.expires_at,
                AssistantCapability::Configure,
                &mut || Ok(()),
            )
            .map_err(|error| match error {
                HostError::Busy(_) => error,
                _ => HostError::Denied("Personal UIA policy is unavailable".into()),
            })?;
        answer(&visit, &self.catalog, request, attached)
    }
}

/// The caller holds membership, grant, epoch and catalog. Lock order from
/// here: the release, then the policy or the ledger.
fn answer(
    visit: &Visit<'_>,
    catalog: &Arc<PersonalUiaCatalog>,
    request: &Request,
    attached: &dyn Fn() -> bool,
) -> Result<Projection, HostError> {
    let directory = &*visit.source.directory;
    let key = &visit.record.instance;
    let sharing = request.sharing_revision;
    let started = Instant::now();
    // Never create a file or a lock for a device without a release.
    let released = storage::read::<Shares>(directory, key)?.ok_or(HostError::Revoked)?;
    visit.share(&released, sharing)?;
    drop(released);
    let deletes = match &request.action {
        Action::Preview { change, .. } => counted(visit, catalog, change),
        _ => None,
    };
    let _access = Writer::begin::<Shares>(directory, key)?;
    let shares = storage::read::<Shares>(directory, key)?.ok_or(HostError::Revoked)?;
    let share = visit.share(&shares, sharing)?;
    let now = Timestamp::now();
    let until = now
        .checked_add(SignedDuration::from_secs(REVIEW_SECS))
        .map_err(|_| HostError::Revoked)?
        .min(visit.expires_at);
    let live = || attached() && visit.current().is_ok() && fresh(started, now, until);
    let desk = Desk {
        visit,
        catalog,
        share,
        now,
    };
    let answered = desk.act(&request.action, deletes, &live);
    if request.action.writes() {
        audited(&visit.source.home, &answered);
    }
    let (state, result) = answered?;
    let reply = Reply {
        instance: request.instance.clone(),
        definition: request.definition.clone(),
        config_revision: request.config_revision,
        grant_revision: visit.revision,
        sharing_revision: share.revision,
        policy_revision: state.map(|(revision, _)| revision),
        checked_at: now,
        expires_at: until,
        writable: share.access >= Access::Restrict,
        result,
    };
    reply
        .validate_for(request)
        .map_err(|_| HostError::Revoked)?;
    if !live() {
        return Err(HostError::Revoked);
    }
    let witness = Witness {
        source: visit.source.clone(),
        catalog: Arc::clone(catalog),
        record: visit.record.clone(),
        member: visit.member.clone(),
        grant_revision: visit.revision,
        grant_expires_at: visit.expires_at,
        sharing: share.revision,
        state,
        started,
        checked: now,
        until,
    };
    Ok((reply, Box::new(witness)))
}

/// Counted without any lock of the policy. The answer names a revision, so a
/// count from an older policy is never shown with a newer one.
fn counted(
    visit: &Visit<'_>,
    catalog: &PersonalUiaCatalog,
    change: &Change,
) -> Option<AssistantPolicyDeletion> {
    let old = catalog.policy(visit.record).ok()?;
    let next = change::successor(&old, change)?;
    change::deletes(&visit.source.directory, visit.record, &old, &next)
}

/// Revision and pause of a readable policy.
type State = Option<(u64, bool)>;

fn state(policy: &PersonalUiaPolicy) -> State {
    Some((policy.revision, policy.paused))
}

fn read_state(catalog: &PersonalUiaCatalog, record: &PersonalUiaRecord) -> State {
    catalog.policy(record).ok().as_ref().and_then(state)
}

/// One request under the lock of its release.
struct Desk<'a> {
    visit: &'a Visit<'a>,
    catalog: &'a PersonalUiaCatalog,
    share: &'a Share,
    now: Timestamp,
}

impl Desk<'_> {
    fn act(
        &self,
        action: &Action,
        deletes: Option<AssistantPolicyDeletion>,
        live: &dyn Fn() -> bool,
    ) -> Result<(State, Outcome), HostError> {
        let record = self.visit.record;
        let policy = self.catalog.policy(record).ok();
        let seen = policy.as_ref().and_then(state);
        if matches!(action, Action::Inspect) {
            let view = view(
                &self.visit.source.remote,
                &self.visit.source.directory,
                self.catalog,
                record,
                self.now,
            );
            let view = Box::new(view);
            return Ok((seen, Outcome::View { view }));
        }
        if self.share.access < Access::Restrict {
            return Ok((seen, Outcome::Protected));
        }
        match action {
            Action::Inspect => Err(HostError::Revoked),
            // An unreadable policy already stops all background work.
            Action::Pause if policy.is_none() => Ok((None, Outcome::Unchanged)),
            Action::Pause => {
                self.require(live)?;
                let epoch = self.visit.source.instance.coordinator.epoch;
                let host = record.lifecycle.host;
                Ok(match self.catalog.pause_policy(record, epoch, host)? {
                    Some(paused) => {
                        let revision = paused.revision;
                        (state(&paused), Outcome::Applied { revision })
                    }
                    None => (read_state(self.catalog, record), Outcome::Unchanged),
                })
            }
            Action::Preview { expected, change } => {
                let Some(old) = policy.filter(|policy| policy.revision == *expected) else {
                    return Ok((seen, Outcome::Conflict));
                };
                Ok((seen, self.preview(&old, change, deletes)?))
            }
            Action::Apply {
                expected,
                change,
                review,
                review_until,
                step_up,
            } => {
                let Some(old) = policy.filter(|policy| policy.revision == *expected) else {
                    return Ok((seen, Outcome::Conflict));
                };
                let Some(next) =
                    self.reviewed(&old, change, review, *review_until, step_up.as_ref())?
                else {
                    return Ok((seen, Outcome::Protected));
                };
                self.require(live)?;
                let epoch = self.visit.source.instance.coordinator.epoch;
                let host = record.lifecycle.host;
                match self
                    .catalog
                    .change_policy(record, *expected, next, epoch, host)
                {
                    Ok(stored) => {
                        let revision = stored.revision;
                        Ok((state(&stored), Outcome::Applied { revision }))
                    }
                    Err(error) => {
                        let seen = read_state(self.catalog, record);
                        // Another change won. After an uncertain write the
                        // error stays, so the device reads the policy again.
                        if matches!(error, HostError::Revoked)
                            && seen.is_none_or(|(revision, _)| revision != *expected)
                        {
                            return Ok((seen, Outcome::Conflict));
                        }
                        Err(error)
                    }
                }
            }
        }
    }

    fn require(&self, live: &dyn Fn() -> bool) -> Result<(), HostError> {
        live().then_some(()).ok_or(HostError::Revoked)
    }

    /// The next policy and whether it relaxes, if this release may ask for it.
    fn permitted(
        &self,
        old: &PersonalUiaPolicy,
        change: &Change,
    ) -> Option<(PersonalUiaPolicy, bool)> {
        let next = change::successor(old, change)?;
        // Nothing deletes memories by age yet, so no setting may promise it.
        if next.settings.retention.memory_days != old.settings.retention.memory_days {
            return None;
        }
        let relaxes = change::relaxes(old, &next);
        let needed = if relaxes {
            Access::Manage
        } else {
            Access::Restrict
        };
        (self.share.access >= needed).then_some((next, relaxes))
    }

    fn preview(
        &self,
        old: &PersonalUiaPolicy,
        change: &Change,
        deletes: Option<AssistantPolicyDeletion>,
    ) -> Result<Outcome, HostError> {
        let Some((next, relaxes)) = self.permitted(old, change) else {
            return Ok(Outcome::Protected);
        };
        let review_until = self
            .now
            .checked_add(SignedDuration::from_secs(CONFIRM_SECS))
            .map_err(|_| HostError::Revoked)?
            .min(self.visit.expires_at);
        let step_up = if relaxes {
            let Some(challenge) = self.challenge(old, &next, change, review_until)? else {
                return Ok(Outcome::Protected);
            };
            Some(Box::new(challenge))
        } else {
            None
        };
        Ok(Outcome::Review {
            review: self
                .keyed("review/v1", old.revision, change, review_until)?
                .to_hex()
                .to_string(),
            review_until,
            relaxes,
            step_up,
            deletes,
        })
    }

    /// The reviewed next policy, or None if anything differs from the review.
    fn reviewed(
        &self,
        old: &PersonalUiaPolicy,
        change: &Change,
        review: &str,
        review_until: Timestamp,
        step_up: Option<&StepUpConfirmParams>,
    ) -> Result<Option<PersonalUiaPolicy>, HostError> {
        let timely = self.now < review_until
            && review_until.duration_since(self.now) <= SignedDuration::from_secs(CONFIRM_SECS);
        let expected = self.keyed("review/v1", old.revision, change, review_until)?;
        // The hashes are compared in constant time.
        let same = |given: &str, expected: blake3::Hash| {
            blake3::Hash::from_hex(given).is_ok_and(|given| given == expected)
        };
        if !timely || !same(review, expected) {
            return Ok(None);
        }
        let Some((next, relaxes)) = self.permitted(old, change) else {
            return Ok(None);
        };
        if relaxes {
            let challenge = self.challenge(old, &next, change, review_until)?;
            let confirmed = challenge.zip(step_up).is_some_and(|(challenge, given)| {
                given.stepup_id == challenge.stepup_id
                    && blake3::Hash::from_hex(&challenge.hash)
                        .is_ok_and(|expected| same(&given.hash, expected))
            });
            if !confirmed {
                return Ok(None);
            }
        }
        Ok(Some(next))
    }

    /// The same request always yields the same challenge. None means that the
    /// text cannot show the whole change.
    fn challenge(
        &self,
        old: &PersonalUiaPolicy,
        next: &PersonalUiaPolicy,
        change: &Change,
        review_until: Timestamp,
    ) -> Result<Option<StepUpChallenge>, HostError> {
        let target = self.visit.record.instance.instance_id.as_str();
        let Some(text) = change::stepup_text(target, old, next) else {
            return Ok(None);
        };
        let id = self.keyed("step-up-id/v1", old.revision, change, review_until)?;
        let nonce = self.keyed("step-up-nonce/v1", old.revision, change, review_until)?;
        Ok(Some(StepUpChallenge {
            stepup_id: id.to_hex().as_str()[..32].to_owned(),
            action: ACTION.to_owned(),
            target: target.to_owned(),
            hash: stepup_hash(nonce.as_bytes(), &text),
            text,
            nonce: nonce.to_hex().to_string(),
            expires_at: review_until,
        }))
    }

    fn keyed(
        &self,
        purpose: &str,
        expected: u64,
        change: &Change,
        until: Timestamp,
    ) -> Result<blake3::Hash, HostError> {
        #[derive(Serialize)]
        struct Reviewed<'a> {
            domain: &'a str,
            purpose: &'a str,
            instance: &'a AssistantInstanceRef,
            sharing: NonZeroU64,
            expected: u64,
            change: &'a Change,
            until: Timestamp,
        }
        let bytes = serde_json::to_vec(&Reviewed {
            domain: "harw.personal-uia.assistant-policy",
            purpose,
            instance: &self.visit.source.instance,
            sharing: self.share.revision,
            expected,
            change,
            until,
        })
        .map_err(|_| unavailable())?;
        Ok(blake3::keyed_hash(&self.share.key, &bytes))
    }
}

/// The policy with its use today. A part which cannot be read stays unknown.
pub(super) fn view(
    remote: &Path,
    dir: &File,
    catalog: &PersonalUiaCatalog,
    record: &PersonalUiaRecord,
    now: Timestamp,
) -> AssistantPolicyView {
    let effective = current(catalog, record);
    let status = effective.status;
    let paused = effective.paused();
    let (settings, source) = match status {
        AssistantPolicyStatus::Default => (
            Some(PersonalUiaPolicy::default().settings),
            Some(AssistantPolicyLimitSource::BuiltIn),
        ),
        AssistantPolicyStatus::Stored => (
            effective.stored.map(|policy| policy.settings),
            Some(AssistantPolicyLimitSource::Policy),
        ),
        AssistantPolicyStatus::Unreadable => (None, None),
    };
    // Without a readable policy its limits are unknown, not absent.
    let standing = settings.as_ref().and_then(|_| {
        Budget::of(remote, dir, catalog, record)
            .and_then(|budget| budget.standing(now))
            .ok()
            .flatten()
    });
    let (usage, time_zone, resets_at) = standing.map_or_else(
        || (Vec::new(), None, None),
        |standing| (standing.rows, Some(standing.zone), Some(standing.resets_at)),
    );
    AssistantPolicyView {
        status,
        paused,
        work_paused: catalog
            .work_intake(record)
            .ok()
            .map(|intake| intake.paused),
        background: settings
            .as_ref()
            .map_or(AssistantBackgroundMode::Off, |settings| settings.background),
        settings,
        background_source: source,
        usage,
        time_zone,
        resets_at,
    }
}

/// Never topics, sources, projects, identifiers or texts.
fn audited(home: &Path, answered: &Result<(State, Outcome), HostError>) {
    let (outcome, revision) = match answered {
        Ok((_, Outcome::Applied { revision })) => ("applied", Some(*revision)),
        Ok((state, result)) => (
            match result {
                Outcome::Unchanged => "unchanged",
                Outcome::Conflict => "conflict",
                _ => "protected",
            },
            state.map(|(revision, _)| revision),
        ),
        Err(_) => ("failed", None),
    };
    audit::record(
        home,
        "assistant_policy",
        "remote",
        json!({"outcome": outcome, "revision": revision}),
    );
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
    catalog: Arc<PersonalUiaCatalog>,
    record: PersonalUiaRecord,
    member: VerifiedUserMembership,
    grant_revision: NonZeroU64,
    grant_expires_at: Timestamp,
    sharing: NonZeroU64,
    state: State,
    started: Instant,
    checked: Timestamp,
    until: Timestamp,
}

impl Witness {
    /// The numbers of the use may move on. The release and the policy may not.
    fn holds(&self) -> Result<bool, HostError> {
        let visit = Visit {
            source: &self.source,
            record: &self.record,
            member: &self.member,
            revision: self.grant_revision,
            expires_at: self.grant_expires_at,
        };
        visit.current()?;
        let shares =
            storage::read::<Shares>(&self.source.directory, &self.record.instance)?
                .ok_or(HostError::Revoked)?;
        visit.share(&shares, Some(self.sharing))?;
        Ok(read_state(&self.catalog, &self.record) == self.state
            && fresh(self.started, self.checked, self.until))
    }
}

impl AssistantNotebookWitness for Witness {
    fn while_current(
        &self,
        transmit: &mut dyn FnMut() -> Result<(), PortError>,
    ) -> Result<(), PortError> {
        // The enclosing host guard rechecks membership, epoch, catalogue and
        // the device grant.
        if !self.holds().unwrap_or(false) {
            return Err(PortError::Revoked);
        }
        transmit()
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use harw_session_host::uia_grants::UNTIL_REVOKED;

    use super::*;
    use crate::{
        personal_uia_policy::{
            access::tests::{member, released, source},
            tests::{TestResult, instance, store_policy},
        },
        personal_uia_provision::{STORE, open_private},
    };

    /// One released device at one instance. Locks and live checks around a
    /// request belong to `answer`.
    struct Fixture {
        _root: tempfile::TempDir,
        remote: PathBuf,
        catalog: PersonalUiaCatalog,
        record: PersonalUiaRecord,
        source: Source,
        member: VerifiedUserMembership,
        access: Access,
    }

    fn fixture(access: Access) -> TestResult<Fixture> {
        let (root, remote, record) = instance()?;
        let directory = open_private(&remote)?;
        Ok(Fixture {
            catalog: PersonalUiaCatalog::open(&remote.join(STORE).join("catalog"))?,
            source: source(&remote, directory, &record, 1)?,
            member: member(&record)?,
            _root: root,
            remote,
            record,
            access,
        })
    }

    impl Fixture {
        fn ask(&self, action: Action, now: Timestamp) -> TestResult<Outcome> {
            let visit = Visit {
                source: &self.source,
                record: &self.record,
                member: &self.member,
                revision: NonZeroU64::MIN,
                expires_at: UNTIL_REVOKED,
            };
            let shares = released(&visit, self.access)?;
            let share = visit.share(&shares, None)?;
            let desk = Desk {
                visit: &visit,
                catalog: &self.catalog,
                share,
                now,
            };
            let request = Request {
                instance: self.source.instance.clone(),
                definition: self.record.definition.clone(),
                config_revision: self.record.config_revision,
                grant_revision: visit.revision,
                sharing_revision: Some(share.revision),
                action,
            };
            let (state, result) = desk.act(&request.action, None, &|| true)?;
            let reply = Reply {
                instance: request.instance.clone(),
                definition: request.definition.clone(),
                config_revision: request.config_revision,
                grant_revision: request.grant_revision,
                sharing_revision: share.revision,
                policy_revision: state.map(|(revision, _)| revision),
                checked_at: now,
                expires_at: now.checked_add(SignedDuration::from_secs(REVIEW_SECS))?,
                writable: self.access >= Access::Restrict,
                result,
            };
            reply
                .validate_for(&request)
                .map_err(|_| "the reply does not match its request")?;
            Ok(reply.result)
        }

        fn mode(&self, background: AssistantBackgroundMode) -> TestResult<Change> {
            let mut settings = self.catalog.policy(&self.record)?.settings;
            settings.background = background;
            Ok(Change::Replace {
                settings: Box::new(settings),
            })
        }
    }

    fn preview(expected: u64, change: &Change) -> Action {
        Action::Preview {
            expected,
            change: change.clone(),
        }
    }

    /// The confirmed answer to a review.
    fn apply(expected: u64, change: &Change, outcome: &Outcome) -> TestResult<Action> {
        let Outcome::Review {
            review,
            review_until,
            step_up,
            ..
        } = outcome
        else {
            return Err("no review".into());
        };
        Ok(Action::Apply {
            expected,
            change: change.clone(),
            review: review.clone(),
            review_until: *review_until,
            step_up: step_up.as_ref().map(|challenge| StepUpConfirmParams {
                stepup_id: challenge.stepup_id.clone(),
                hash: challenge.hash.clone(),
            }),
        })
    }

    #[test]
    fn narrowing_needs_a_review_but_no_step_up_and_applies_once() -> TestResult {
        let fixture = fixture(Access::Restrict)?;
        let now = Timestamp::now();
        let change = fixture.mode(AssistantBackgroundMode::Observe)?;
        let review = fixture.ask(preview(0, &change), now)?;
        assert!(matches!(
            review,
            Outcome::Review {
                relaxes: false,
                step_up: None,
                deletes: None,
                ..
            }
        ));
        let apply = apply(0, &change, &review)?;
        let mut forged = apply.clone();
        if let Action::Apply { review, .. } = &mut forged {
            *review = "0".repeat(64);
        }
        assert!(matches!(fixture.ask(forged, now)?, Outcome::Protected));
        assert!(matches!(
            fixture.ask(apply.clone(), now)?,
            Outcome::Applied { revision: 1 }
        ));
        // The revision has moved on, so the same review never applies again.
        assert!(matches!(fixture.ask(apply, now)?, Outcome::Conflict));
        Ok(())
    }

    #[test]
    fn a_review_ends_and_covers_only_its_own_change() -> TestResult {
        let fixture = fixture(Access::Manage)?;
        let now = Timestamp::now();
        let change = fixture.mode(AssistantBackgroundMode::Observe)?;
        let review = fixture.ask(preview(0, &change), now)?;
        let applied = apply(0, &change, &review)?;
        let late = now.checked_add(SignedDuration::from_secs(CONFIRM_SECS))?;
        assert!(matches!(
            fixture.ask(applied, late)?,
            Outcome::Protected
        ));
        let other = fixture.mode(AssistantBackgroundMode::Off)?;
        assert!(matches!(
            fixture.ask(apply(0, &other, &review)?, now)?,
            Outcome::Protected
        ));
        assert_eq!(fixture.catalog.policy(&fixture.record)?.revision, 0);
        Ok(())
    }

    #[test]
    fn relaxing_needs_the_manage_release_and_the_exact_step_up() -> TestResult {
        let mut fixture = fixture(Access::Manage)?;
        store_policy(&fixture.remote, &fixture.record, |policy| {
            policy.settings.background = AssistantBackgroundMode::Off;
        })?;
        let now = Timestamp::now();
        let change = fixture.mode(AssistantBackgroundMode::Observe)?;
        let review = fixture.ask(preview(1, &change), now)?;
        let Outcome::Review {
            relaxes: true,
            step_up: Some(challenge),
            ..
        } = &review
        else {
            return Err("no step-up".into());
        };
        assert!(challenge.text.contains("hintergrund: aus → beobachten"));
        let confirmed = apply(1, &change, &review)?;
        for wrong in [None, Some("0".repeat(64))] {
            let mut action = confirmed.clone();
            if let Action::Apply { step_up, .. } = &mut action {
                *step_up = wrong.map(|hash| StepUpConfirmParams {
                    stepup_id: challenge.stepup_id.clone(),
                    hash,
                });
            }
            assert!(matches!(fixture.ask(action, now)?, Outcome::Protected));
        }
        fixture.access = Access::Restrict;
        assert!(matches!(
            fixture.ask(preview(1, &change), now)?,
            Outcome::Protected
        ));
        assert!(matches!(
            fixture.ask(confirmed.clone(), now)?,
            Outcome::Protected
        ));
        fixture.access = Access::Manage;
        assert!(matches!(
            fixture.ask(confirmed.clone(), now)?,
            Outcome::Applied { revision: 2 }
        ));
        assert!(matches!(fixture.ask(confirmed, now)?, Outcome::Conflict));
        Ok(())
    }

    #[test]
    fn a_restricted_device_pauses_and_only_a_managing_one_resumes() -> TestResult {
        let mut fixture = fixture(Access::Read)?;
        let now = Timestamp::now();
        assert!(matches!(
            fixture.ask(Action::Pause, now)?,
            Outcome::Protected
        ));
        fixture.access = Access::Restrict;
        assert!(matches!(
            fixture.ask(Action::Pause, now)?,
            Outcome::Applied { revision: 1 }
        ));
        assert!(matches!(
            fixture.ask(Action::Pause, now)?,
            Outcome::Unchanged
        ));
        assert!(matches!(
            fixture.ask(preview(1, &Change::Resume), now)?,
            Outcome::Protected
        ));
        assert!(matches!(
            fixture.ask(preview(0, &Change::Resume), now)?,
            Outcome::Conflict
        ));
        fixture.access = Access::Manage;
        let review = fixture.ask(preview(1, &Change::Resume), now)?;
        assert!(matches!(
            fixture.ask(apply(1, &Change::Resume, &review)?, now)?,
            Outcome::Applied { revision: 2 }
        ));
        Ok(())
    }

    #[test]
    fn a_view_tells_an_unset_policy_from_an_unreadable_one() -> TestResult {
        let fixture = fixture(Access::Read)?;
        let now = Timestamp::now();
        let Outcome::View { view } = fixture.ask(Action::Inspect, now)? else {
            return Err("no view".into());
        };
        assert!(view.status == AssistantPolicyStatus::Default && !view.paused);
        assert!(view.background == AssistantBackgroundMode::ApprovedWork);
        assert!(view.usage.iter().all(|row| row.used.is_none()));

        store_policy(&fixture.remote, &fixture.record, |_| {})?;
        let catalog = fixture.remote.join(STORE).join("catalog");
        for entry in std::fs::read_dir(catalog)? {
            let path = entry?.path();
            let name = path.file_name().unwrap_or_default().to_string_lossy();
            if name.starts_with(".policy-") && !name.ends_with(".lock") {
                std::fs::write(&path, b"{}")?;
            }
        }
        let Outcome::View { view } = fixture.ask(Action::Inspect, now)? else {
            return Err("no view".into());
        };
        assert!(view.status == AssistantPolicyStatus::Unreadable && view.settings.is_none());
        assert!(view.background == AssistantBackgroundMode::Off && view.usage.is_empty());
        Ok(())
    }

    #[test]
    fn no_device_can_promise_to_delete_memories() -> TestResult {
        let fixture = fixture(Access::Manage)?;
        let mut settings = fixture.catalog.policy(&fixture.record)?.settings;
        settings.retention.memory_days = Some(30);
        let change = Change::Replace {
            settings: Box::new(settings),
        };
        assert!(matches!(
            fixture.ask(preview(0, &change), Timestamp::now())?,
            Outcome::Protected
        ));
        Ok(())
    }
}
