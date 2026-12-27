//! An explicit, visit-bound read and a one-shot, reviewed model change.
//!
//! The UI can return only an index into the coordinator's exact approved catalog.
//! No route, actor, grant, secret or revision supplied by Android reaches the wire.

use std::sync::Arc;

use super::MobilePersonalUiaVisit;

#[cfg(feature = "onion")]
use {
    super::{Duration, MobileError, PersonalUiaCarrier, PersonalUiaLane, PersonalUiaReader},
    harw_protocol::{
        PortError,
        uia::{
            AssistantModelChoice, AssistantSettingsChange, AssistantSettingsReply,
            AssistantSettingsRequest,
        },
    },
    harw_session_remote::ConnectFailureKind,
    std::sync::{Mutex, Weak},
};

#[derive(Clone, Copy, PartialEq, Eq, Debug, uniffi::Enum)]
pub enum MobilePersonalUiaSettingsStatus {
    Ready,
    Applied,
    Unsupported,
    Denied,
    Revoked,
    Busy,
    Unavailable,
    RefreshRequired,
    Unconfirmed,
}

use MobilePersonalUiaSettingsStatus as Status;

#[derive(Clone, Debug, PartialEq, Eq, uniffi::Record)]
pub struct MobilePersonalUiaModelChoice {
    pub provider: String,
    pub model: String,
    pub effort: Option<String>,
}

#[derive(uniffi::Record)]
pub struct MobilePersonalUiaSettings {
    pub status: MobilePersonalUiaSettingsStatus,
    pub config_revision: Option<u64>,
    pub current: Option<MobilePersonalUiaModelChoice>,
    pub choices: Vec<MobilePersonalUiaModelChoice>,
    pub review: Option<Arc<MobilePersonalUiaSettingsReview>>,
}

impl MobilePersonalUiaSettings {
    fn failed(status: Status) -> Self {
        Self {
            status,
            config_revision: None,
            current: None,
            choices: Vec::new(),
            review: None,
        }
    }
}

#[derive(uniffi::Object)]
pub struct MobilePersonalUiaSettingsReview {
    #[cfg(feature = "onion")]
    reader: Weak<PersonalUiaReader>,
    #[cfg(feature = "onion")]
    saved: Mutex<Option<AssistantSettingsReply>>,
}

#[uniffi::export]
impl MobilePersonalUiaVisit {
    /// Read settings on an independent carrier without consuming the chat cursor.
    pub async fn model_settings(&self) -> MobilePersonalUiaSettings {
        #[cfg(feature = "onion")]
        {
            match self.settings_exchange(None).await {
                Err(status) => MobilePersonalUiaSettings::failed(status),
                Ok(reply) => MobilePersonalUiaSettings {
                    status: Status::Ready,
                    config_revision: Some(reply.config_revision.get()),
                    current: reply.current.as_ref().map(Into::into),
                    choices: reply.choices.iter().map(Into::into).collect(),
                    review: Some(Arc::new(MobilePersonalUiaSettingsReview {
                        reader: Arc::downgrade(&self.reader),
                        saved: Mutex::new(Some(reply)),
                    })),
                },
            }
        }
        #[cfg(not(feature = "onion"))]
        MobilePersonalUiaSettings::failed(Status::Unsupported)
    }

    /// Consume the review before any await. The caller must reopen this selection
    /// after a change or an uncertain outcome. Never retry a mutation here.
    pub async fn apply_model_settings(
        &self,
        review: Arc<MobilePersonalUiaSettingsReview>,
        index: u32,
    ) -> MobilePersonalUiaSettingsStatus {
        #[cfg(feature = "onion")]
        {
            if !review.reader.ptr_eq(&Arc::downgrade(&self.reader)) || !self.reader.current() {
                return Status::RefreshRequired;
            }
            let Some(saved) = review.saved.lock().ok().and_then(|mut slot| slot.take()) else {
                return Status::RefreshRequired;
            };
            let Some(change) = reviewed_change(&self.settings_request(None), saved, index) else {
                return Status::RefreshRequired;
            };
            match self.settings_exchange(Some(change)).await {
                Ok(_) => Status::Applied,
                Err(status) => status,
            }
        }
        #[cfg(not(feature = "onion"))]
        {
            let _ = (review, index);
            Status::Unsupported
        }
    }
}

#[cfg(feature = "onion")]
impl From<&AssistantModelChoice> for MobilePersonalUiaModelChoice {
    fn from(choice: &AssistantModelChoice) -> Self {
        Self {
            provider: choice.provider.clone(),
            model: choice.model.clone(),
            effort: choice.effort.clone(),
        }
    }
}

#[cfg(feature = "onion")]
impl From<MobileError> for Status {
    fn from(error: MobileError) -> Self {
        match error {
            MobileError::Busy { .. } => Self::Busy,
            MobileError::Revoked => Self::Revoked,
            _ => Self::Unavailable,
        }
    }
}

#[cfg(feature = "onion")]
fn dial_failure(kind: ConnectFailureKind) -> Status {
    match kind {
        ConnectFailureKind::UnsupportedRoute => Status::Unsupported,
        ConnectFailureKind::AuthorityDenied => Status::Denied,
        ConnectFailureKind::AuthorityRevoked => Status::Revoked,
        _ => Status::Unavailable,
    }
}

#[cfg(feature = "onion")]
fn operation_failure(error: &PortError, writing: bool) -> Status {
    match error {
        PortError::Revoked => Status::Revoked,
        PortError::Denied(_) => Status::Denied,
        PortError::Busy(_) => Status::Busy,
        _ if writing => Status::Unconfirmed,
        _ => Status::Unavailable,
    }
}

#[cfg(feature = "onion")]
fn reviewed_change(
    selection: &AssistantSettingsRequest,
    saved: AssistantSettingsReply,
    index: u32,
) -> Option<AssistantSettingsChange> {
    saved.validate_for(selection).ok()?;
    let choice = saved.choices.get(usize::try_from(index).ok()?)?;
    saved.change_request(choice).ok()?.change
}

#[cfg(feature = "onion")]
impl MobilePersonalUiaVisit {
    fn settings_request(
        &self,
        change: Option<AssistantSettingsChange>,
    ) -> AssistantSettingsRequest {
        AssistantSettingsRequest {
            instance: self.reader.expected.clone(),
            definition: self.definition.clone(),
            config_revision: self.config_revision,
            change,
        }
    }

    async fn settings_exchange(
        &self,
        change: Option<AssistantSettingsChange>,
    ) -> Result<AssistantSettingsReply, Status> {
        let request = self.settings_request(change);
        let writing = request.change.is_some();
        self.exchange_settings(request, writing).await
    }
}

// Keep cancellation, coordinator checks and the lost-ack rule identical
// across separately typed visits. No negotiated feature implies another.
/// A short-lived review can expire while an isolated carrier is dialing.
/// Recheck its local monotonic budget immediately before dispatch.
#[cfg(feature = "onion")]
pub(super) struct ReviewedOperation {
    writing: bool,
    until: Option<std::time::Instant>,
    visible: Option<Weak<super::history::VisibleNotes>>,
}

#[cfg(feature = "onion")]
impl ReviewedOperation {
    pub(super) fn note(
        writing: bool,
        until: Option<std::time::Instant>,
        page: Weak<super::history::VisibleNotes>,
    ) -> Self {
        Self {
            writing,
            until,
            visible: Some(page),
        }
    }
}

#[cfg(feature = "onion")]
impl From<bool> for ReviewedOperation {
    fn from(writing: bool) -> Self {
        Self {
            writing,
            until: None,
            visible: None,
        }
    }
}

#[cfg(feature = "onion")]
impl From<(bool, Option<std::time::Instant>)> for ReviewedOperation {
    fn from((writing, until): (bool, Option<std::time::Instant>)) -> Self {
        Self {
            writing,
            until,
            visible: None,
        }
    }
}

#[cfg(feature = "onion")]
fn memory_rescan_supported(
    action: &harw_protocol::uia::AssistantMemoryAction,
    known: harw_session_remote::AssistantMemoryExtensions,
) -> bool {
    !action.requires_rescan()
        || known.spaces && known.rescan && (!action.requires_broad_rescan() || known.broad_rescan)
}

#[cfg(feature = "onion")]
macro_rules! reviewed_exchange {
    // An exchange can also return one fact about its connection.
    (@reply $reply:ty) => {
        $reply
    };
    (@reply $reply:ty, $shared:ident) => {
        ($reply, harw_session_remote::AssistantMemoryExtensions)
    };
    (@value $reply:ident) => {
        $reply
    };
    (@value $reply:ident, $shared:ident) => {
        ($reply, $shared)
    };
    // Only the reader's method, for callers that always name their lane.
    (
        @lane $name:ident, $request:ty, $response:ty, $dial:ident, $method:ident $(, $shared:ident)?
    ) => {
        impl PersonalUiaReader {
            pub(super) async fn $name(
                self: &Arc<Self>,
                request: $request,
                operation: impl Into<ReviewedOperation>,
                lane: PersonalUiaLane,
            ) -> Result<reviewed_exchange!(@reply $response $(, $shared)?), Status> {
                let ReviewedOperation {
                    writing,
                    until,
                    visible,
                } = operation.into();
                let epoch = request.instance.coordinator.epoch.get();
                // An optional background check has a shorter deadline and
                // cannot occupy either foreground operation lane.
                let budget = if matches!(lane, PersonalUiaLane::Alert) {
                    15
                } else {
                    45
                };

                let unverified = if writing {
                    Status::Unconfirmed
                } else {
                    Status::Unavailable
                };
                let (reply, _slot) = self
                    .run_exclusive(
                        lane,
                        Duration::from_secs(budget),
                        move |reader, deadline, cancellation| async move {
                            let dial = reader.shared.dialer.$dial(
                                &reader.route,
                                &reader.profile,
                                &reader.local,
                                reader.link.backend.managed_rollover(),
                                deadline,
                                &cancellation,
                            );
                            let connection = match PersonalUiaCarrier::open_classified(
                                &reader.shared,
                                || reader.current(),
                                dial,
                                |error| dial_failure(error.kind()),
                            )
                            .await
                            {
                                Ok(connection) => connection,
                                Err(status) => return Ok(Err(status)),
                            };
                            if !reader.current()
                                || reader.link.backend.host_epoch() != epoch
                                || connection.coordinator_epoch() != epoch
                                || visible
                                    .as_ref()
                                    .is_some_and(|page| page.strong_count() == 0)
                                || until.is_some_and(|time| std::time::Instant::now() >= time)
                            {
                                return Ok(Err(Status::RefreshRequired));
                            }
                            // Read from this connection before its only
                            // request, which consumes it.
                            $(
                                let $shared = connection.$shared();
                                // Only memory exchanges carry negotiated extensions.
                                // Refuse locally before sending a rescan to an older host.
                                if !memory_rescan_supported(&request.action, $shared)
                                {
                                    return Ok(Err(Status::Unsupported));
                                }
                            )?
                            let reply = connection
                                .$method(request.clone(), &cancellation)
                                .await
                                .map_err(|error| operation_failure(&error, writing))
                                .and_then(|reply| {
                                    reply.validate_for(&request).map_err(|_| unverified)?;
                                    Ok(reviewed_exchange!(@value reply $(, $shared)?))
                                });
                            Ok(reply)
                        },
                    )
                    .await
                    .map_err(|error| match error {
                        MobileError::Busy { .. } => Status::Busy,
                        _ => unverified,
                    })?;
                if !self.current() || self.link.backend.host_epoch() != epoch {
                    return Err(unverified);
                }
                reply
            }
        }
    };
    ($name:ident, $request:ty, $response:ty, $dial:ident, $method:ident $(, $shared:ident)?) => {
        impl MobilePersonalUiaVisit {
            pub(super) async fn $name(
                &self,
                request: $request,
                operation: impl Into<ReviewedOperation>,
            ) -> Result<reviewed_exchange!(@reply $response $(, $shared)?), Status> {
                self.reader
                    .$name(request, operation, PersonalUiaLane::Activity)
                    .await
            }
        }

        reviewed_exchange!(@lane $name, $request, $response, $dial, $method $(, $shared)?);
    };
}

#[cfg(feature = "onion")]
reviewed_exchange!(
    exchange_settings,
    AssistantSettingsRequest,
    AssistantSettingsReply,
    connect_assistant_settings,
    settings
);
#[cfg(feature = "onion")]
reviewed_exchange!(
    exchange_inbox,
    harw_protocol::uia::AssistantInboxRequest,
    harw_protocol::uia::AssistantInboxReply,
    connect_assistant_inbox,
    inbox
);
#[cfg(feature = "onion")]
reviewed_exchange!(
    exchange_learning,
    harw_protocol::uia::AssistantLearningRequest,
    harw_protocol::uia::AssistantLearningReply,
    connect_assistant_learning,
    learning
);
#[cfg(feature = "onion")]
reviewed_exchange!(
    exchange_scheduling,
    harw_protocol::uia::AssistantSchedulingRequest,
    harw_protocol::uia::AssistantSchedulingReply,
    connect_assistant_scheduling,
    scheduling
);
#[cfg(feature = "onion")]
reviewed_exchange!(
    exchange_automation,
    harw_protocol::uia::AssistantAutomationRequest,
    harw_protocol::uia::AssistantAutomationReply,
    connect_assistant_automation,
    automation
);
#[cfg(feature = "onion")]
reviewed_exchange!(
    exchange_outreach,
    harw_protocol::uia::AssistantOutreachRequest,
    harw_protocol::uia::AssistantOutreachReply,
    connect_assistant_outreach,
    outreach
);
#[cfg(feature = "onion")]
reviewed_exchange!(
    exchange_planning,
    harw_protocol::uia::AssistantPlanningRequest,
    harw_protocol::uia::AssistantPlanningReply,
    connect_assistant_planning,
    planning
);
#[cfg(feature = "onion")]
reviewed_exchange!(
    exchange_memory,
    harw_protocol::uia::AssistantMemoryRequest,
    harw_protocol::uia::AssistantMemoryReply,
    connect_assistant_memory,
    memory,
    extensions
);
#[cfg(feature = "onion")]
reviewed_exchange!(
    exchange_workbench,
    harw_protocol::uia::AssistantWorkbenchRequest,
    harw_protocol::uia::AssistantWorkbenchReply,
    connect_assistant_workbench,
    workbench
);
#[cfg(feature = "onion")]
reviewed_exchange!(
    exchange_setup,
    harw_protocol::uia::AssistantSetupRequest,
    harw_protocol::uia::AssistantSetupReply,
    connect_assistant_setup,
    setup
);
#[cfg(feature = "onion")]
reviewed_exchange!(
    exchange_permissions,
    harw_protocol::uia::AssistantPermissionsRequest,
    harw_protocol::uia::AssistantPermissionsReply,
    connect_assistant_permissions,
    permissions
);
#[cfg(feature = "onion")]
reviewed_exchange!(
    exchange_lifecycle,
    harw_protocol::uia::AssistantLifecycleRequest,
    harw_protocol::uia::AssistantLifecycleReply,
    connect_assistant_lifecycle,
    lifecycle
);
#[cfg(feature = "onion")]
reviewed_exchange!(
    exchange_defense,
    harw_protocol::uia::AssistantDefenseRequest,
    harw_protocol::uia::AssistantDefenseReply,
    connect_assistant_defense,
    defense
);
#[cfg(feature = "onion")]
reviewed_exchange!(
    exchange_work_list,
    harw_protocol::uia::AssistantWorkListRequest,
    harw_protocol::uia::AssistantWorkListReply,
    connect_assistant_work_list,
    work_list
);
#[cfg(feature = "onion")]
reviewed_exchange!(
    @lane exchange_work_control,
    harw_protocol::uia::AssistantWorkControlRequest,
    harw_protocol::uia::AssistantWorkControlReply,
    connect_assistant_work_control,
    work_control
);
#[cfg(feature = "onion")]
reviewed_exchange!(
    @lane exchange_session_control,
    harw_protocol::uia::AssistantSessionRequest,
    harw_protocol::uia::AssistantSessionReply,
    connect_assistant_session_control,
    session_control
);
#[cfg(feature = "onion")]
reviewed_exchange!(
    exchange_project,
    harw_protocol::uia::AssistantProjectRequest,
    harw_protocol::uia::AssistantProjectReply,
    connect_assistant_project,
    project
);

#[cfg(feature = "onion")]
reviewed_exchange!(
    exchange_notices,
    harw_protocol::uia::AssistantNoticesRequest,
    harw_protocol::uia::AssistantNoticesReply,
    connect_assistant_notices,
    notices
);

#[cfg(feature = "onion")]
reviewed_exchange!(
    @lane exchange_approvals,
    harw_protocol::uia::AssistantApprovalsRequest,
    harw_protocol::uia::AssistantApprovalsReply,
    connect_assistant_approvals,
    approvals
);

#[cfg(feature = "onion")]
reviewed_exchange!(
    exchange_devices,
    harw_protocol::uia::AssistantDevicesRequest,
    harw_protocol::uia::AssistantDevicesReply,
    connect_assistant_devices,
    devices
);

#[cfg(feature = "onion")]
reviewed_exchange!(
    exchange_contact,
    harw_protocol::uia::AssistantContactRequest,
    harw_protocol::uia::AssistantContactReply,
    connect_assistant_contact,
    contact
);

#[cfg(feature = "onion")]
reviewed_exchange!(
    exchange_result_decision,
    harw_protocol::uia::AssistantResultDecisionRequest,
    harw_protocol::uia::AssistantResultDecisionReply,
    connect_assistant_result_decision,
    result_decision
);

#[cfg(feature = "onion")]
reviewed_exchange!(
    exchange_provisioning,
    harw_protocol::uia::AssistantProvisioningRequest,
    harw_protocol::uia::AssistantProvisioningReply,
    connect_assistant_provisioning,
    provisioning
);

#[cfg(feature = "onion")]
reviewed_exchange!(
    exchange_topics,
    harw_protocol::uia::AssistantTopicsRequest,
    harw_protocol::uia::AssistantTopicsReply,
    connect_assistant_topics,
    topics
);
#[cfg(feature = "onion")]
reviewed_exchange!(
    exchange_watches,
    harw_protocol::uia::AssistantWatchesRequest,
    harw_protocol::uia::AssistantWatchesReply,
    connect_assistant_watches,
    watches
);

#[cfg(feature = "onion")]
reviewed_exchange!(
    exchange_policy,
    harw_protocol::uia::AssistantPolicyRequest,
    harw_protocol::uia::AssistantPolicyReply,
    connect_assistant_policy,
    policy
);

#[cfg(feature = "onion")]
reviewed_exchange!(
    exchange_cooperation,
    harw_protocol::uia::AssistantCooperationRequest,
    harw_protocol::uia::AssistantCooperationReply,
    connect_assistant_cooperation,
    cooperation
);

#[cfg(feature = "onion")]
reviewed_exchange!(
    exchange_persona_editor,
    harw_protocol::uia::AssistantPersonaEditorRequest,
    harw_protocol::uia::AssistantPersonaEditorReply,
    connect_assistant_persona_editor,
    persona_editor
);
#[cfg(feature = "onion")]
reviewed_exchange!(
    exchange_chat_settings,
    harw_protocol::uia::AssistantChatSettingsRequest,
    harw_protocol::uia::AssistantChatSettingsReply,
    connect_assistant_chat_settings,
    chat_settings
);
#[cfg(feature = "onion")]
reviewed_exchange!(
    exchange_threads,
    harw_protocol::uia::AssistantThreadsRequest,
    harw_protocol::uia::AssistantThreadsReply,
    connect_assistant_threads,
    threads
);
#[cfg(feature = "onion")]
reviewed_exchange!(
    exchange_learning_control,
    harw_protocol::uia::AssistantLearningControlRequest,
    harw_protocol::uia::AssistantLearningControlReply,
    connect_assistant_learning_control,
    learning_control
);

#[cfg(feature = "onion")]
reviewed_exchange!(
    exchange_notebook2,
    harw_protocol::uia::AssistantNotebook2Request,
    harw_protocol::uia::AssistantNotebook2Reply,
    connect_assistant_notebook2,
    notebook2
);

#[cfg(feature = "onion")]
reviewed_exchange!(
    @lane exchange_intents,
    harw_protocol::uia::AssistantIntentsRequest,
    harw_protocol::uia::AssistantIntentsReply,
    connect_assistant_intents,
    intents
);

#[cfg(feature = "onion")]
reviewed_exchange!(
    exchange_capabilities,
    harw_protocol::uia::AssistantCapabilitiesRequest,
    harw_protocol::uia::AssistantCapabilitiesReply,
    connect_assistant_capabilities,
    capabilities
);

#[cfg(all(test, feature = "onion"))]
mod tests {
    use super::*;

    #[test]
    fn broader_rescans_require_the_additive_feature_without_downgrading_quick_actions() {
        use harw_protocol::uia::AssistantMemoryAction as Action;
        use harw_session_remote::AssistantMemoryExtensions as Extensions;
        let proof = harw_types::ContentDigest::of(b"preview");
        let quick = [
            Action::PreviewRescan {
                space: "home".into(),
                expected: 7,
            },
            Action::Rescan {
                space: "home".into(),
                expected: 7,
                proof,
            },
            Action::RescanStatus { proof },
        ];
        let broad = [
            Action::PreviewBroadRescan {
                space: "home".into(),
                expected: 7,
            },
            Action::BroadRescan {
                space: "home".into(),
                expected: 7,
                proof,
            },
            Action::BroadRescanStatus { proof },
            Action::CancelBroadRescan { proof },
        ];
        let v1 = Extensions {
            spaces: true,
            release: true,
            rescan: true,
            broad_rescan: false,
        };
        let v2 = Extensions {
            broad_rescan: true,
            ..v1
        };
        assert!(
            quick
                .iter()
                .all(|action| memory_rescan_supported(action, v1))
        );
        assert!(
            quick
                .iter()
                .all(|action| memory_rescan_supported(action, v2))
        );
        assert!(
            broad
                .iter()
                .all(|action| !memory_rescan_supported(action, v1))
        );
        assert!(
            broad
                .iter()
                .all(|action| memory_rescan_supported(action, v2))
        );
        for features in [
            Extensions::default(),
            Extensions {
                spaces: false,
                ..v2
            },
            Extensions {
                rescan: false,
                ..v2
            },
        ] {
            assert!(
                broad
                    .iter()
                    .all(|action| !memory_rescan_supported(action, features))
            );
        }
        assert!(memory_rescan_supported(
            &Action::Overview,
            Extensions::default()
        ));
        assert!(broad[1].writes() && broad[3].writes());
        assert!(!broad[0].writes() && !broad[2].writes());
    }

    #[test]
    fn lost_mutation_reply_is_uncertain_but_dial_failure_is_not() {
        let lost = PortError::Transport("fixture".into());
        assert_eq!(operation_failure(&lost, true), Status::Unconfirmed);
        assert_eq!(operation_failure(&lost, false), Status::Unavailable);
        assert_eq!(
            operation_failure(&PortError::Revoked, true),
            Status::Revoked
        );
        assert_eq!(
            dial_failure(ConnectFailureKind::UnsupportedRoute),
            Status::Unsupported
        );
        assert_eq!(
            dial_failure(ConnectFailureKind::AuthorityDenied),
            Status::Denied
        );
        assert_eq!(
            dial_failure(ConnectFailureKind::AuthorityRevoked),
            Status::Revoked
        );
        assert_eq!(
            dial_failure(ConnectFailureKind::Timeout),
            Status::Unavailable
        );
    }

    #[test]
    fn review_uses_the_exact_grant_and_rejects_stale_or_repeated_choices()
    -> Result<(), Box<dyn std::error::Error>> {
        let request: AssistantSettingsRequest = serde_json::from_value(serde_json::json!({
            "instance": {
                "key": { "scope": {
                    "issuer": "gateway", "issuer_key_fingerprint": vec![1;32],
                    "tenant": "tenant", "user_id": "owner"
                }, "instance_id": "first" },
                "coordinator": { "node": "gateway", "key_fingerprint": vec![1;32], "epoch": 5 }
            },
            "config_revision": 7,
            "definition": { "id": "fixture", "revision": 3, "digest": "ab".repeat(32) }
        }))?;
        let first = AssistantModelChoice {
            provider: "first".into(),
            model: "same".into(),
            effort: None,
        };
        let second = AssistantModelChoice {
            provider: "second".into(),
            ..first.clone()
        };
        let reply = AssistantSettingsReply {
            instance: request.instance.clone(),
            definition: request.definition.clone(),
            config_revision: request.config_revision,
            grant_revision: std::num::NonZeroU64::new(4).ok_or("revision")?,
            current: Some(first.clone()),
            choices: vec![first, second.clone()],
        };
        let change = reviewed_change(&request, reply.clone(), 1).ok_or("missing change")?;
        assert!(change.choice == second && change.grant_revision == reply.grant_revision);
        assert!(reviewed_change(&request, reply.clone(), 0).is_none());
        assert!(reviewed_change(&request, reply.clone(), u32::MAX).is_none());
        let mut stale = request.clone();
        stale.config_revision = std::num::NonZeroU64::MIN;
        assert!(reviewed_change(&stale, reply.clone(), 1).is_none());
        let mut other = request.clone();
        other.instance.key.instance_id = harw_protocol::uia::AssistantInstanceId::parse("second")?;
        assert!(reviewed_change(&other, reply.clone(), 1).is_none());
        let mut repeated = reply;
        repeated.choices.push(second);
        assert!(reviewed_change(&request, repeated, 1).is_none());
        Ok(())
    }

    #[test]
    fn failed_settings_never_expose_old_selection_or_review() {
        for failure in [
            Status::Denied,
            Status::Revoked,
            Status::Unsupported,
            Status::Unavailable,
        ] {
            let response = MobilePersonalUiaSettings::failed(failure);
            assert_eq!(response.status, failure);
            assert!(response.config_revision.is_none() && response.current.is_none());
            assert!(response.choices.is_empty() && response.review.is_none());
        }
    }
}

#[cfg(all(test, not(feature = "onion")))]
#[tokio::test]
async fn settings_cannot_fall_back_to_an_ordinary_chat() {
    let visit = MobilePersonalUiaVisit {};
    assert_eq!(visit.model_settings().await.status, Status::Unsupported);
    let review = Arc::new(MobilePersonalUiaSettingsReview {});
    assert_eq!(
        visit.apply_model_settings(review, 0).await,
        Status::Unsupported
    );
}
