//! The conversation settings for owner devices. Reading needs the device
//! grant. A change also needs its Configure right for exactly this record,
//! which is checked again directly before the commit and before the reply
//! leaves. The daily limits are only shown here, never changed.

#[cfg(test)]
mod tests;

use std::{
    collections::HashMap,
    fs::File,
    num::NonZeroU64,
    path::{Path, PathBuf},
    sync::Arc,
    time::{Duration, Instant},
};

use harw_config::ResolvedConfig;
use harw_protocol::{
    PortError,
    channel::MAX_ASSISTANT_REVIEW_MESSAGE_BYTES,
    uia::{
        ASSISTANT_REVIEW_SECS, AssistantBudgetResource, AssistantCapability, AssistantChatBudget,
        AssistantChatBudgetResource, AssistantChatBudgetRow, AssistantChatDisclosure,
        AssistantChatDisclosureKind, AssistantChatRoute, AssistantChatSettingsAction as Action,
        AssistantChatSettingsChange as Change, AssistantChatSettingsRefusal as Refusal,
        AssistantChatSettingsReply as Reply, AssistantChatSettingsRequest as Request,
        AssistantChatSettingsResult as Outcome, AssistantChatTool, AssistantInstanceRef,
        AssistantModelChoice, AssistantPolicyStatus, AssistantPolicyUsage, AssistantTurnPurpose,
        AssistantWorkingContext, MAX_ASSISTANT_MODEL_CHOICES,
    },
};
use harw_runtime::{
    personal_persona::PreferenceScope, personal_recall::processor_route_for_config,
};
use harw_session_host::{
    AssistantAdmission, AssistantChatSettingsProvider, AssistantGrantAuthority as _,
    AssistantNotebookWitness, HostError, SessionHost,
    membership::VerifiedUserMembership,
    uia_catalog::{PersonalUiaCatalog, PersonalUiaRecord},
    uia_grants::{PersonalUiaGrantStore, review_scopes},
};
use harw_types::ContentDigest;
use jiff::{SignedDuration, Timestamp};
use serde::Serialize;
use subtle::ConstantTimeEq as _;
use zeroize::Zeroizing;

use super::{
    model_route,
    storage::{self, Mark, Settings, TOOL_CLASSES, Writer, supported, tool_supported},
};
use crate::{
    personal_uia_context::StandingContext,
    personal_uia_grant::{require_delegate_owner, require_permanent_owner},
    personal_uia_memory::{StandingPersona, standing, withdraw_standing},
    personal_uia_model::approved_choice,
    personal_uia_persona::learning::policies_elsewhere,
    personal_uia_policy::{Budget, current as current_policy},
    personal_uia_workbench::setup::{Source, identity},
};

/// The carrier also needs room for its own envelope.
const MAX_REPLY_BYTES: usize = MAX_ASSISTANT_REVIEW_MESSAGE_BYTES - 4096;
/// A reply may hold the lock of the disclosures for a moment.
const WITHDRAW_TRIES: u32 = 5;
const WITHDRAW_POLL: Duration = Duration::from_millis(25);

type Projection = (Reply, Box<dyn AssistantNotebookWitness>);

fn digest(value: &impl Serialize) -> Result<ContentDigest, HostError> {
    serde_json::to_vec(value)
        .map(|bytes| ContentDigest::of(&bytes))
        .map_err(|_| HostError::Revoked)
}

/// One mounted instance.
#[derive(Clone)]
pub(crate) struct Served {
    pub(crate) source: Source,
    /// Only for the exact path check of a withdrawn disclosure.
    pub(crate) path: PathBuf,
    pub(crate) grants: Arc<PersonalUiaGrantStore>,
}

struct Fleet {
    instances: HashMap<AssistantInstanceRef, Served>,
    catalog: Arc<PersonalUiaCatalog>,
    /// Only for reviews. A restart ends every open review.
    key: Zeroizing<[u8; 32]>,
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
    let mut key = Zeroizing::new([0; 32]);
    getrandom::fill(&mut key[..]).map_err(|_| HostError::Revoked)?;
    host.install_persistent_uia_chat_settings(Arc::new(Fleet {
        instances,
        catalog,
        key,
    }))
}

impl AssistantChatSettingsProvider for Fleet {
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
        let visit = Visit {
            served: served.clone(),
            record: record.clone(),
            member: admission.member().clone(),
            revision: admission.grant_revision(),
            expires_at: admission.expires_at(),
        };
        visit.execute(&self.catalog, &self.key, request, attached)
    }
}

/// One device with its exact grant on one mounted instance.
struct Visit {
    served: Served,
    record: PersonalUiaRecord,
    member: VerifiedUserMembership,
    revision: NonZeroU64,
    expires_at: Timestamp,
}

impl Visit {
    fn current(&self) -> Result<(), HostError> {
        let source = &self.served.source;
        let instance = &source.instance;
        if !self.record.is_active()
            || !self.record.lifecycle.visible_at(instance.coordinator.epoch)
            || self.record.instance != instance.key
            || self.record.coordinator_node != instance.coordinator.node
            || self.record.coordinator_key != instance.coordinator.key_fingerprint
            || !crate::personal_uia_lifecycle::hosted_here(&source.home, &self.record)
            || Timestamp::now() >= self.expires_at
        {
            return Err(HostError::Revoked);
        }
        source.current()?;
        require_delegate_owner(&source.remote, &self.member)
            .and_then(|()| require_permanent_owner(&source.remote, &self.member, self.expires_at))
            .map_err(|_| HostError::Revoked)
    }

    fn writable(&self) -> bool {
        configures(
            &self.served,
            &self.record,
            &self.member,
            self.revision,
            self.expires_at,
        )
    }

    fn binding(&self) -> Result<ContentDigest, HostError> {
        let source = &self.served.source;
        let (record, member) = (&self.record, &self.member);
        digest(&(
            "harw.personal-uia.chat-settings.device/v1",
            (
                &source.profile,
                source.identity,
                identity(&source.directory)?,
            ),
            (
                &source.instance,
                &record.canonical_session,
                &record.definition,
                record.config_revision,
            ),
            (
                &member.tenant,
                &member.user_id,
                &member.device,
                &member.node,
                member.key_fingerprint,
                member.issued_revision,
            ),
            (self.revision, self.expires_at),
        ))
    }

    fn execute(
        self,
        catalog: &PersonalUiaCatalog,
        key: &[u8; 32],
        request: &Request,
        attached: &dyn Fn() -> bool,
    ) -> Result<Projection, HostError> {
        request.validate().map_err(|_| HostError::Revoked)?;
        let source = &self.served.source;
        if !attached()
            || request.instance != source.instance
            || request.grant_revision != self.revision
            || request.definition != self.record.definition
            || request.config_revision != self.record.config_revision
        {
            return Err(HostError::Revoked);
        }
        self.current()?;
        let started = Instant::now();
        let now = Timestamp::now();
        let until = now
            .checked_add(SignedDuration::from_secs(ASSISTANT_REVIEW_SECS))
            .map_err(|_| HostError::Revoked)?
            .min(self.expires_at);
        let config = harw_home::profile_dir(&source.home, &source.profile)
            .ok()
            .and_then(|profile| harw_config::discover_config(&[source.home.clone(), profile]).ok());
        let writable = self.writable();
        let desk = Desk {
            remote_dir: &source.remote,
            directory: &source.directory,
            path: &self.served.path,
            catalog,
            record: &self.record,
            member: &self.member,
            config: config.as_ref(),
            binding: self.binding()?,
            writable,
            key,
            now,
            until,
        };
        let live = || {
            attached() && self.current().is_ok() && self.writable() && fresh(started, now, until)
        };
        let (result, settings) = desk.run(&request.action, &live)?;
        let shown =
            matches!(result, Outcome::View { .. }).then(|| references(desk.directory, desk.member));
        let reply = Reply {
            instance: request.instance.clone(),
            definition: request.definition.clone(),
            config_revision: request.config_revision,
            grant_revision: self.revision,
            settings_revision: settings.revision,
            checked_at: now,
            expires_at: until,
            writable,
            result,
        };
        let bytes = Zeroizing::new(serde_json::to_vec(&reply).map_err(|_| HostError::Revoked)?);
        if bytes.len() > MAX_REPLY_BYTES {
            return Err(HostError::Revoked);
        }
        reply
            .validate_for(request)
            .map_err(|_| HostError::Revoked)?;
        if !attached() || self.current().is_err() || !fresh(started, now, until) {
            return Err(HostError::Revoked);
        }
        let witness = Witness {
            visit: self,
            settings,
            shown,
            writable,
            started,
            checked: now,
            until,
        };
        Ok((reply, Box::new(witness)))
    }
}

/// Whether this exact grant may configure exactly this record. A right for
/// another menu, route or definition counts for nothing.
fn configures(
    served: &Served,
    record: &PersonalUiaRecord,
    member: &VerifiedUserMembership,
    revision: NonZeroU64,
    expires_at: Timestamp,
) -> bool {
    let Ok(Some(grant)) = served.grants.current_grant(&served.source.instance, member) else {
        return false;
    };
    grant.revision == revision
        && grant.expires_at == expires_at
        && grant.capabilities.contains(&AssistantCapability::Configure)
        && grant.settings_scope.is_some()
        && review_scopes(record, &grant.capabilities)
            .is_ok_and(|(settings, _)| settings == grant.settings_scope)
}

fn fresh(started: Instant, checked: Timestamp, until: Timestamp) -> bool {
    let now = Timestamp::now();
    checked <= now
        && now < until
        && SignedDuration::try_from(started.elapsed())
            .is_ok_and(|age| age < until.duration_since(checked))
}

struct Witness {
    visit: Visit,
    /// The state after a commit, never the one before it.
    settings: Settings,
    /// The disclosures which a view named, if it was a view.
    shown: Option<Vec<ContentDigest>>,
    writable: bool,
    started: Instant,
    checked: Timestamp,
    until: Timestamp,
}

impl Witness {
    fn holds(&self) -> Result<bool, HostError> {
        let visit = &self.visit;
        visit.current()?;
        let directory = &visit.served.source.directory;
        Ok(visit.writable() == self.writable
            && storage::read(directory, &visit.record.instance)? == self.settings
            && self
                .shown
                .as_ref()
                .is_none_or(|shown| *shown == references(directory, &visit.member))
            && fresh(self.started, self.checked, self.until))
    }
}

impl AssistantNotebookWitness for Witness {
    fn while_current(
        &self,
        transmit: &mut dyn FnMut() -> Result<(), PortError>,
    ) -> Result<(), PortError> {
        // The enclosing host guard keeps the device policy, membership and
        // grant store shared through the transmission.
        if !self.holds().map_err(|_| PortError::Revoked)? {
            return Err(PortError::Revoked);
        }
        transmit()
    }
}

/// The standing persona approval of this device with the reference which names
/// exactly this version of it. An unreadable one authorizes nothing and is
/// not shown.
fn persona(
    directory: &File,
    member: &VerifiedUserMembership,
) -> Option<(StandingPersona, ContentDigest)> {
    let row = standing(directory, &member.device).ok()??;
    let reference = reference(&row, member).ok()?;
    (!row.revoked).then_some((row, reference))
}

fn reference(
    row: &StandingPersona,
    member: &VerifiedUserMembership,
) -> Result<ContentDigest, HostError> {
    digest(&(
        "harw.personal-uia.chat-settings.disclosure/v1",
        &member.device,
        row.revision,
        row,
    ))
}

/// The working-context approval of this device, also a paused one. An
/// unreadable one authorizes nothing and is not shown.
fn context(
    directory: &File,
    member: &VerifiedUserMembership,
) -> Option<(StandingContext, ContentDigest)> {
    let row = StandingContext::load(directory, &member.device).ok()??;
    let reference = context_reference(&row, member).ok()?;
    (!row.revoked).then_some((row, reference))
}

fn context_reference(
    row: &StandingContext,
    member: &VerifiedUserMembership,
) -> Result<ContentDigest, HostError> {
    digest(&(
        "harw.personal-uia.chat-settings.context-disclosure/v1",
        &member.device,
        row.revision,
        row,
    ))
}

/// Exactly the approvals which a view shows.
fn references(directory: &File, member: &VerifiedUserMembership) -> Vec<ContentDigest> {
    persona(directory, member)
        .map(|(_, reference)| reference)
        .into_iter()
        .chain(context(directory, member).map(|(_, reference)| reference))
        .collect()
}

/// Only the purposes of a conversation. A disclosure never names the instance.
fn purpose(scope: PreferenceScope) -> Option<AssistantTurnPurpose> {
    Some(match scope {
        PreferenceScope::Instance => return None,
        PreferenceScope::Converse => AssistantTurnPurpose::Converse,
        PreferenceScope::Explain => AssistantTurnPurpose::Explain,
        PreferenceScope::ExploreIdea => AssistantTurnPurpose::ExploreIdea,
        PreferenceScope::Draft => AssistantTurnPurpose::Draft,
        PreferenceScope::Plan => AssistantTurnPurpose::Plan,
    })
}

fn budget_row(row: &AssistantPolicyUsage) -> Option<AssistantChatBudgetRow> {
    use AssistantBudgetResource as Daily;
    use AssistantChatBudgetResource as Shown;
    let resource = match row.resource {
        Daily::ModelCalls => return None,
        Daily::Tokens => Shown::Tokens,
        Daily::CostMicroUsd => Shown::Cost,
        Daily::WallSeconds => Shown::WallSeconds,
        Daily::WebRequests => Shown::WebRequests,
        Daily::Wakes => Shown::Wakes,
        Daily::Concurrent => Shown::Concurrency,
    };
    let remaining = match (row.limit, row.used, row.reserved) {
        (Some(limit), Some(used), Some(reserved)) => {
            Some(limit.saturating_sub(used.saturating_add(reserved)))
        }
        _ => None,
    };
    Some(AssistantChatBudgetRow {
        resource,
        limit: row.limit,
        used: row.used,
        reserved: row.reserved,
        remaining,
    })
}

/// One request. Its caller has checked the device and its grant, and
/// `writable` tells whether the grant may configure this record.
struct Desk<'a> {
    remote_dir: &'a Path,
    directory: &'a File,
    path: &'a Path,
    catalog: &'a PersonalUiaCatalog,
    record: &'a PersonalUiaRecord,
    member: &'a VerifiedUserMembership,
    /// None while the configuration is unreadable. No model is offered then.
    config: Option<&'a ResolvedConfig>,
    binding: ContentDigest,
    writable: bool,
    key: &'a [u8; 32],
    now: Timestamp,
    until: Timestamp,
}

/// What a permitted change does.
struct Candidate {
    next: Settings,
    invalidates: u16,
    withdraw: Option<Withdrawal>,
    /// The exact approval and its paused or resumed successor.
    switch: Option<(StandingContext, StandingContext)>,
}

/// The one approval which a revocation ends.
enum Withdrawal {
    Persona(StandingPersona),
    Context(StandingContext),
}

struct Apply<'a> {
    expected: u64,
    change: &'a Change,
    review: &'a str,
    review_until: Timestamp,
    request_id: &'a str,
}

fn refused(reason: Refusal) -> Outcome {
    Outcome::Refused { reason }
}

impl Desk<'_> {
    fn run(
        &self,
        action: &Action,
        live: &dyn Fn() -> bool,
    ) -> Result<(Outcome, Settings), HostError> {
        if self.writable
            && let Action::Apply {
                expected,
                change,
                review,
                review_until,
                request_id,
            } = action
        {
            return self.apply(
                &Apply {
                    expected: *expected,
                    change,
                    review,
                    review_until: *review_until,
                    request_id,
                },
                live,
            );
        }
        let settings = storage::read(self.directory, &self.record.instance)?;
        let outcome = match action {
            Action::Inspect {} => self.view(&settings, false),
            Action::InspectAll {} => self.view(&settings, true),
            Action::Preview { expected, change } if self.writable => {
                self.preview(&settings, *expected, change)?
            }
            Action::Preview { .. } | Action::Apply { .. } => Outcome::Protected {},
        };
        Ok((outcome, settings))
    }

    fn persona(&self) -> Option<(StandingPersona, ContentDigest)> {
        persona(self.directory, self.member)
    }

    fn context(&self) -> Option<(StandingContext, ContentDigest)> {
        context(self.directory, self.member)
    }

    /// Whether the approval still names this assistant, device and processor.
    fn binds(&self, row: &StandingContext) -> bool {
        let route = row.model();
        self.config.is_some_and(|config| {
            processor_route_for_config(
                config,
                &route.provider,
                &route.model,
                self.record.config_revision,
            )
            .is_ok_and(|processor| {
                row.binds_installed(self.record, self.member, config, &processor)
            })
        })
    }

    /// An outdated approval is not used, so it is no switch either.
    fn working_context(&self) -> AssistantWorkingContext {
        match self.context() {
            Some((row, _)) if self.binds(&row) => {
                if row.is_off() {
                    AssistantWorkingContext::Off
                } else {
                    AssistantWorkingContext::On
                }
            }
            _ => AssistantWorkingContext::NotGranted,
        }
    }

    /// An older client cannot read the name of a new tool class, so only
    /// `all` names each of them.
    fn view(&self, settings: &Settings, all: bool) -> Outcome {
        Outcome::View {
            default_purpose: settings.default_purpose,
            restriction: settings.restriction,
            working_context: self.working_context(),
            worker: settings.worker.clone(),
            reflection: settings.reflection.clone(),
            choices: self.choices(),
            disclosures: self
                .persona()
                .map(|(row, reference)| self.disclosure(&row, reference))
                .into_iter()
                .chain(
                    self.context()
                        .map(|(row, reference)| self.context_disclosure(&row, reference)),
                )
                .collect(),
            budget: self.budget().map(Box::new),
            tools: Some(
                TOOL_CLASSES
                    .into_iter()
                    .filter(|class| all || class.in_first_view())
                    .map(|class| AssistantChatTool {
                        class,
                        enabled: settings.allows_tool(class),
                    })
                    .collect(),
            ),
        }
    }

    /// Models from the approved menu which still have their confirmed
    /// destination. The effort belongs to the assistant itself.
    fn choices(&self) -> Vec<AssistantModelChoice> {
        let (Some(config), Some(policy)) = (self.config, &self.record.profile_policy) else {
            return Vec::new();
        };
        let mut choices: Vec<AssistantModelChoice> = Vec::new();
        for entry in policy.device_choices.iter().flat_map(|menu| &menu.approved) {
            let choice = AssistantModelChoice {
                effort: None,
                ..entry.clone()
            };
            let approved = model_route(&choice)
                .is_ok_and(|route| approved_choice(config, policy, &route).is_ok());
            if approved && !choices.contains(&choice) && choices.len() < MAX_ASSISTANT_MODEL_CHOICES
            {
                choices.push(choice);
            }
        }
        choices
    }

    fn disclosure(
        &self,
        row: &StandingPersona,
        reference: ContentDigest,
    ) -> AssistantChatDisclosure {
        let route = row.model();
        let current = self.config.is_some_and(|config| {
            processor_route_for_config(
                config,
                &route.provider,
                &route.model,
                self.record.config_revision,
            )
            .is_ok_and(|processor| {
                row.purposes.iter().any(|purpose| {
                    row.permits_installed(
                        self.record,
                        self.member,
                        config,
                        &processor,
                        *purpose,
                        &row.fields,
                    )
                })
            })
        });
        AssistantChatDisclosure {
            kind: AssistantChatDisclosureKind::Persona,
            reference,
            purposes: row.purposes.iter().copied().filter_map(purpose).collect(),
            route: Some(AssistantModelChoice {
                provider: route.provider.as_str().to_owned(),
                model: route.model.as_str().to_owned(),
                effort: None,
            }),
            granted_at: None,
            expires_at: None,
            current,
        }
    }

    /// It covers every ordinary message, whatever its purpose.
    fn context_disclosure(
        &self,
        row: &StandingContext,
        reference: ContentDigest,
    ) -> AssistantChatDisclosure {
        let route = row.model();
        AssistantChatDisclosure {
            kind: AssistantChatDisclosureKind::WorkingContext,
            reference,
            purposes: vec![
                AssistantTurnPurpose::Converse,
                AssistantTurnPurpose::Explain,
                AssistantTurnPurpose::ExploreIdea,
                AssistantTurnPurpose::Draft,
                AssistantTurnPurpose::Plan,
            ],
            route: Some(AssistantModelChoice {
                provider: route.provider.as_str().to_owned(),
                model: route.model.as_str().to_owned(),
                effort: None,
            }),
            granted_at: None,
            expires_at: None,
            current: self.binds(row),
        }
    }

    /// Absent without a readable policy. Nothing here may look like zero use
    /// or like a missing limit when it is only unknown.
    fn budget(&self) -> Option<AssistantChatBudget> {
        if current_policy(self.catalog, self.record).status != AssistantPolicyStatus::Stored {
            return None;
        }
        let standing = Budget::of(self.remote_dir, self.directory, self.catalog, self.record)
            .ok()?
            .standing(self.now)
            .ok()??;
        Some(AssistantChatBudget {
            resets_at: Some(standing.resets_at),
            currency: Some("USD".to_owned()),
            rows: standing.rows.iter().filter_map(budget_row).collect(),
        })
    }

    /// `Err` holds the answer when there is nothing to review.
    fn candidate(
        &self,
        old: &Settings,
        expected: u64,
        change: &Change,
    ) -> Result<Result<Candidate, Outcome>, HostError> {
        if expected != old.revision {
            return Ok(Err(Outcome::Conflict {}));
        }
        let mut next = old.clone();
        let (mut invalidates, mut withdraw, mut switch) = (0, None, None);
        match change {
            Change::DefaultPurpose { purpose } => {
                if !purpose.is_none_or(supported) {
                    return Ok(Err(refused(Refusal::NotSupported)));
                }
                next.default_purpose = *purpose;
            }
            Change::Restriction { restriction } => next.restriction = *restriction,
            // This enables the class only. The rights of the device still
            // decide what its tools can reach.
            Change::Tool { class, enabled } => {
                if !tool_supported(*class) {
                    return Ok(Err(refused(Refusal::NotSupported)));
                }
                next.tools = TOOL_CLASSES
                    .into_iter()
                    .filter(|tool| {
                        if tool == class {
                            *enabled
                        } else {
                            old.allows_tool(*tool)
                        }
                    })
                    .collect();
            }
            Change::WorkingContext { enabled } => {
                // A pause needs no current binding. A resume does, and neither
                // creates an approval.
                let row = match self.context() {
                    Some((row, _)) if !*enabled || self.binds(&row) => row,
                    _ => return Ok(Err(refused(Refusal::NotGranted))),
                };
                if row.is_off() == *enabled {
                    let switched = row.switched(successor(&row)?, !*enabled);
                    switch = Some((row, switched));
                }
            }
            Change::WorkerRoute { route } if *route != old.worker => {
                if !self.offered(route) {
                    return Ok(Err(refused(Refusal::ChoiceNotOffered)));
                }
                next.worker = route.clone();
            }
            Change::ReflectionRoute { route } if *route != old.reflection => {
                if !self.offered(route) {
                    return Ok(Err(refused(Refusal::ChoiceNotOffered)));
                }
                invalidates = self.ended_reviews(route)?;
                next.reflection = route.clone();
            }
            Change::WorkerRoute { .. } | Change::ReflectionRoute { .. } => {}
            Change::RevokeDisclosure { reference } => {
                withdraw = match (self.persona(), self.context()) {
                    (Some((row, shown)), _) if shown == *reference => {
                        Some(Withdrawal::Persona(row))
                    }
                    (_, Some((row, shown))) if shown == *reference => {
                        Some(Withdrawal::Context(row))
                    }
                    _ => return Ok(Err(refused(Refusal::NotGranted))),
                };
                invalidates = 1;
            }
        }
        if withdraw.is_none() && switch.is_none() && next == *old {
            return Ok(Err(Outcome::Unchanged {}));
        }
        Ok(Ok(Candidate {
            next,
            invalidates,
            withdraw,
            switch,
        }))
    }

    fn offered(&self, route: &AssistantChatRoute) -> bool {
        match route {
            AssistantChatRoute::FollowAssistant {} => true,
            AssistantChatRoute::Model { choice } => self.choices().contains(choice),
        }
    }

    /// Learning rules with a model check name their processor. Those of any
    /// other processor end with the new route.
    fn ended_reviews(&self, route: &AssistantChatRoute) -> Result<u16, HostError> {
        let config = self.config.ok_or(HostError::Revoked)?;
        let route = match route {
            AssistantChatRoute::Model { choice } => model_route(choice)?,
            AssistantChatRoute::FollowAssistant {} => match &self.record.model_route {
                Some(route) => route.clone(),
                None => return Ok(0),
            },
        };
        policies_elsewhere(config, self.directory, self.record, &route)
    }

    fn preview(
        &self,
        old: &Settings,
        expected: u64,
        change: &Change,
    ) -> Result<Outcome, HostError> {
        Ok(match self.candidate(old, expected, change)? {
            Ok(candidate) => Outcome::Review {
                review: self.review(old, change, candidate.invalidates, self.until)?,
                review_until: self.until,
                invalidates: candidate.invalidates,
            },
            Err(outcome) => outcome,
        })
    }

    /// Only this process can create a review, and it covers the exact device
    /// grant, the settings it saw, the change and the end of the review.
    fn review(
        &self,
        old: &Settings,
        change: &Change,
        invalidates: u16,
        until: Timestamp,
    ) -> Result<String, HostError> {
        let bytes = serde_json::to_vec(&(
            "harw.personal-uia.chat-settings.review/v1",
            self.binding,
            old.choices(),
            change,
            invalidates,
            until,
        ))
        .map_err(|_| HostError::Revoked)?;
        Ok(blake3::keyed_hash(self.key, &bytes).to_hex().to_string())
    }

    /// The whole change happens under the lock of the settings. An uncertain
    /// write is an error and is never repeated here. The request ID finds its
    /// result later.
    fn apply(
        &self,
        request: &Apply<'_>,
        live: &dyn Fn() -> bool,
    ) -> Result<(Outcome, Settings), HostError> {
        let writer = Writer::begin(self.directory, &self.record.instance)?;
        let old = writer.read()?;
        let id = digest(&(
            "harw.personal-uia.chat-settings.request/v1",
            &self.record.instance,
            &self.member.device,
            self.member.key_fingerprint,
            request.request_id,
        ))?;
        let content = digest(&(
            request.expected,
            request.change,
            request.review,
            request.review_until,
        ))?;
        if let Some(mark) = old.committed(id) {
            // One request ID names one change for ever.
            if mark.content != content {
                return Err(HostError::Revoked);
            }
            return Ok((applied(mark, true), old));
        }
        if let Some(mark) = old.interrupted(id).cloned() {
            if mark.content != content {
                return Err(HostError::Revoked);
            }
            return self.finish(&writer, old, mark, request.change, live);
        }
        let candidate = match self.candidate(&old, request.expected, request.change)? {
            Ok(candidate) => candidate,
            Err(outcome) => return Ok((outcome, old)),
        };
        let latest = self
            .now
            .checked_add(SignedDuration::from_secs(ASSISTANT_REVIEW_SECS))
            .map_err(|_| HostError::Revoked)?;
        let review = self.review(
            &old,
            request.change,
            candidate.invalidates,
            request.review_until,
        )?;
        if request.review_until <= self.now
            || request.review_until > latest
            || !bool::from(request.review.as_bytes().ct_eq(review.as_bytes()))
        {
            return Err(HostError::Revoked);
        }
        let mark = Mark {
            id,
            content,
            revision: old.revision.checked_add(1).ok_or(HostError::Revoked)?,
            receipt: digest(&(
                "harw.personal-uia.chat-settings.receipt/v1",
                (self.binding, id, content),
                old.choices(),
                candidate.next.choices(),
            ))?,
        };
        let authorized = || live() && Timestamp::now() < request.review_until;
        if let Some(row) = &candidate.withdraw {
            // Two files change. The first write lets the same request finish
            // when the process ends in between.
            writer.save(&old.begin_withdrawal(mark.clone()), authorized)?;
            self.withdraw(row)?;
        } else if !authorized() {
            return Err(HostError::Revoked);
        }
        if let Some((row, next)) = &candidate.switch {
            // An interrupted switch is never repeated. The next view shows the
            // state of the approval itself.
            self.replace_context(row, next)?;
        }
        let outcome = applied(&mark, false);
        let stored = candidate.next.commit(mark);
        writer.save(&stored, authorized)?;
        Ok((outcome, stored))
    }

    /// Complete a revocation which was confirmed before. A newer approval
    /// has another reference and stays.
    fn finish(
        &self,
        writer: &Writer<'_>,
        old: Settings,
        mark: Mark,
        change: &Change,
        live: &dyn Fn() -> bool,
    ) -> Result<(Outcome, Settings), HostError> {
        let Change::RevokeDisclosure { reference: named } = change else {
            return Err(HostError::Revoked);
        };
        if !live() {
            return Err(HostError::Revoked);
        }
        if let Some(row) = standing(self.directory, &self.member.device)?
            && !row.revoked
            && reference(&row, self.member)? == *named
        {
            self.withdraw(&Withdrawal::Persona(row))?;
        } else if let Some(row) = StandingContext::load(self.directory, &self.member.device)?
            && !row.revoked
            && context_reference(&row, self.member)? == *named
        {
            self.withdraw(&Withdrawal::Context(row))?;
        }
        let outcome = applied(&mark, true);
        let stored = old.commit(mark);
        writer.save(&stored, live)?;
        Ok((outcome, stored))
    }

    fn withdraw(&self, approval: &Withdrawal) -> Result<(), HostError> {
        match approval {
            Withdrawal::Persona(row) => {
                patiently(|| withdraw_standing(self.directory, self.path, row))
            }
            Withdrawal::Context(row) => self.replace_context(row, &row.revoke(successor(row)?)),
        }
    }

    fn replace_context(
        &self,
        row: &StandingContext,
        next: &StandingContext,
    ) -> Result<(), HostError> {
        patiently(|| StandingContext::publish(self.directory, self.path, Some(row), next))
    }
}

/// Nothing waits for a disclosure in use beyond a few short polls.
fn patiently(step: impl Fn() -> Result<(), HostError>) -> Result<(), HostError> {
    for _ in 1..WITHDRAW_TRIES {
        match step() {
            Err(HostError::Busy(_)) => std::thread::sleep(WITHDRAW_POLL),
            result => return result,
        }
    }
    step()
}

fn successor(row: &StandingContext) -> Result<NonZeroU64, HostError> {
    row.revision.checked_add(1).ok_or(HostError::Revoked)
}

fn applied(mark: &Mark, replayed: bool) -> Outcome {
    Outcome::Applied {
        revision: mark.revision,
        receipt: mark.receipt,
        replayed,
    }
}
