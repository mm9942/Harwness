//! Explicitly requested owner setup observations and separately authenticated
//! DoD assignments. Neither surface offers a write or an answer operation.
use harw_protocol::dod::AssignedIncidentDetail;
use harwness_sdk::{
    AssignedIncident, AssistantSetupHealth, AssistantSetupHealthAction, AssistantSetupProposal,
    AssistantSetupStepId, AssistantSetupSteps, DodError, DodQuestion,
};

use super::*;

const DISPLAY_SECONDS: u64 = 30;

#[derive(Default)]
pub(super) struct Questions(Vec<Review>);

struct Review {
    handle: String,
    occurrence: [u8; 32],
    expires: Instant,
}

impl Questions {
    fn consume(&mut self, handle: &str) -> Option<Review> {
        std::mem::take(&mut self.0)
            .into_iter()
            .find(|review| review.handle == handle && review.expires > Instant::now())
    }
}

/// Preserve no raw ticket or source in local state. Even a regenerated
/// question for the same finding invalidates the previous navigation handle.
fn occurrence(row: &AssignedIncident, question: &DodQuestion) -> Result<[u8; 32]> {
    let bytes = serde_json::to_vec(&(
        "harw:web:assigned-question:v1",
        row,
        question.asked_unix(),
        question.expires_unix(),
        question.sensor(),
        question.severity(),
    ))
    .map_err(|_| Failure::Invalid)?;
    Ok(*blake3::hash(&bytes).as_bytes())
}

fn display_until(start: Instant, as_of: i64, expires: i64) -> Option<Instant> {
    // The source uses integer seconds. Charge the full partial second as well
    // as all round trips to the independent display budget.
    let seconds = u64::try_from(expires.checked_sub(as_of)?)
        .ok()?
        .checked_sub(1)?;
    start
        .checked_add(Duration::from_secs(seconds.min(DISPLAY_SECONDS)))
        .filter(|limit| *limit > Instant::now())
}

/// The host ends a reply together with the proposal it carries. Any other
/// difference from the grant means that the grant has changed.
fn setup_expiry(
    grant: jiff::Timestamp,
    proposal: Option<&AssistantSetupProposal>,
) -> jiff::Timestamp {
    proposal.map_or(grant, |proposal| grant.min(proposal.expires_at()))
}

/// Fixed text for the operator of that computer. The identifiers and the key
/// stay separate. None for a repair which this version does not know as one.
fn proposal_command(proposal: &AssistantSetupProposal) -> Option<&'static str> {
    match proposal {
        AssistantSetupProposal::SelectUia { .. } => Some("harw setup plan --step select-uia"),
        AssistantSetupProposal::SelectModel { .. } => Some("harw setup plan --step select-model"),
        AssistantSetupProposal::CheckProvider { .. } => {
            Some("harw setup plan --step check-provider")
        }
        AssistantSetupProposal::CheckGateway { .. } => Some("harw setup plan --step check-gateway"),
        AssistantSetupProposal::RepairStep { repair, .. } => match repair {
            AssistantSetupStepId::ProtectHome => Some("harw setup plan --step protect-home"),
            AssistantSetupStepId::GatewayService => Some("harw setup plan --step gateway-service"),
            AssistantSetupStepId::ToolsMcp => Some("harw setup plan --step tools-mcp"),
            AssistantSetupStepId::WebAccess => Some("harw setup plan --step web-access"),
            _ => None,
        },
    }
}

/// A comparison for the local operator, never an approval. A proposal that
/// ran out in transit is left out, as the host would on the next read.
/// The selection of an assistant is the only kind without `kind`.
fn proposal_view(
    proposal: &AssistantSetupProposal,
    definition: &str,
    start: Instant,
    checked: jiff::Timestamp,
) -> Option<Value> {
    let expires_at = proposal.expires_at();
    let until = display_until(start, checked.as_second(), expires_at.as_second())?;
    let Some(command) = proposal_command(proposal) else {
        return Some(json!({"kind":"unsupported"}));
    };
    let mut view = match proposal {
        AssistantSetupProposal::SelectUia {
            replaces_selection,
            personal_context_on_next_start,
            ..
        } => json!({
            "definition":definition,
            "replaces_selection":replaces_selection,
            "personal_context_on_next_start":personal_context_on_next_start,
        }),
        AssistantSetupProposal::SelectModel {
            provider,
            model,
            replaces_selection,
            remote_processor,
            ..
        } => json!({
            "kind":"select_model", "command":command, "provider":provider, "model":model,
            "replaces_selection":replaces_selection, "remote_processor":remote_processor,
        }),
        AssistantSetupProposal::CheckProvider {
            provider,
            model,
            remote_processor,
            sends_credential,
            ..
        } => json!({
            "kind":"check_provider", "command":command, "provider":provider, "model":model,
            "remote_processor":remote_processor, "sends_credential":sends_credential,
        }),
        AssistantSetupProposal::CheckGateway { .. } => {
            json!({"kind":"check_gateway", "command":command})
        }
        AssistantSetupProposal::RepairStep { repair, .. } => {
            json!({"kind":"repair_step", "command":command, "repair":repair})
        }
    };
    view["review_key"] = json!(proposal.review_key());
    view["expires_at"] = json!(expires_at.to_string());
    view["valid_ms"] = json!(until.saturating_duration_since(Instant::now()).as_millis());
    Some(view)
}

/// Only a step whose check stays local can be asked for again.
fn recheck_step(name: String) -> Result<AssistantSetupStepId> {
    serde_json::from_value::<AssistantSetupStepId>(Value::String(name))
        .ok()
        .filter(|step| step.rechecks_locally())
        .ok_or(Failure::Invalid)
}

/// Fixed text for the operator of that computer. The browser cannot run it.
fn health_command(action: AssistantSetupHealthAction) -> &'static str {
    match action {
        AssistantSetupHealthAction::GatewayStatus => "harw gateway status",
        AssistantSetupHealthAction::UpdateCheck => "harw update --check",
        AssistantSetupHealthAction::DeviceList => "harw device list",
        AssistantSetupHealthAction::SetupStatus => "harw setup status",
        AssistantSetupHealthAction::SetupProgress => "harw setup progress",
    }
}

/// The local observation. Further checks are left out, never null, where
/// nothing was checked or sent.
fn health_view(health: &AssistantSetupHealth) -> Value {
    let mut view = json!({
        "observed_at":health.observed_at.to_string(),
        "local_configuration_valid":health.local_configuration_valid,
        "auth_file_private":health.auth_file_private,
        "local_storage_ready":health.local_storage_ready,
        "configured_model_available":health.configured_model_available,
        "configured_uia_installed":health.configured_uia_installed,
    });
    if let Some(extended) = &health.extended {
        view["extended"] = json!({
            "rows":extended.rows.iter().map(|row| json!({
                "check":row.check, "state":row.state, "reason":row.reason,
                "command":row.next_action().map(health_command),
            })).collect::<Vec<_>>(),
        });
        if let Some(within) = extended.expires_within {
            view["extended"]["expires_within"] = json!(within);
        }
        if let Some(version) = &extended.latest_version {
            view["extended"]["latest_version"] = json!(version);
        }
    }
    view
}

/// Approves the setup results for the model, for one device. Text for the
/// operator of that computer, who replaces the placeholder. The host does not
/// report whether this was done.
const QUESTION_APPROVAL: &str =
    "harw uia memory --device DEVICE setup-disclosure --allow-canonical-readership";

/// The setup plan of that computer. Every command is text for its operator.
/// Null counts mean that nothing is planned or known, never zero.
fn steps_view(steps: &AssistantSetupSteps) -> Value {
    let counts = steps.required_done();
    // `question_approval` tells the page that the host reported this extension
    // and therefore answers a question that starts with /setup.
    json!({
        "question_approval":QUESTION_APPROVAL,
        "observed_at":steps.observed_at.to_string(), "state":steps.state,
        "topology":steps.topology, "done":counts.map(|(done, _)| done),
        "total":counts.map(|(_, total)| total), "command":steps.plan_command(),
        "steps":steps.steps.iter().map(|step| json!({
            "id":step.id, "required":step.required, "state":step.state, "reason":step.reason,
            "observed_at":step.observed_at.map(|at| at.to_string()),
            "target":step.id.target().as_str(), "action":steps.action_for(step).as_str(),
            "command":steps.command_for(step), "recheckable":step.id.rechecks_locally(),
        })).collect::<Vec<_>>(),
    })
}

/// One row of the overview. `detail` is None when the host does not offer it,
/// and null in the result when it released or confirmed nothing.
/// A plan, second opinions and stored work appear only when the host sent
/// them. The free texts of the other assistant stay out.
fn detail_view(detail: &AssignedIncidentDetail) -> Value {
    let mut view = json!({
        "observed_unix":detail.observed_unix, "candidate":detail.candidate,
        "coverage":detail.coverage, "evidence":detail.evidence, "prior":detail.prior,
    });
    if let Some(plan) = &detail.containment {
        // Explicit nulls, so an unknown value is not read as an empty one.
        let known = plan.class.is_some() || !plan.protected.is_empty();
        view["containment"] = json!({
            "class":plan.class, "protected":known.then_some(&plan.protected),
            "tasks":plan.impact.tasks, "dimensions":plan.dimensions,
            "steps":plan.steps, "deadline_unix":plan.deadline_unix,
        });
    }
    if !detail.reviews.is_empty() {
        view["reviews"] = detail
            .reviews
            .iter()
            .map(|review| {
                json!({
                    "author":review.author, "outcome":review.outcome, "reading":review.reading,
                    "conclusion_included":review.conclusion_included, "stale":review.stale,
                    "created_unix":review.created_unix,
                })
            })
            .collect();
    }
    if let Some(work) = &detail.work {
        view["work"] = json!(work);
    }
    view
}

fn assignment_view(
    row: &AssignedIncident,
    review: Option<String>,
    detail: Option<Option<&AssignedIncidentDetail>>,
) -> Value {
    let mut view = json!({
        "finding":row.finding_id, "digest":row.record_digest, "rule":row.rule,
        "sentinel":row.sentinel, "sequence":row.sequence.to_string(),
        "revision":row.assignment_revision.to_string(), "advice":row.advice,
        "expires":row.expires_unix, "review":review,
    });
    if let Some(detail) = detail {
        view["detail"] = json!(detail.map(detail_view));
    }
    view
}

fn unavailable() -> Value {
    json!({"status":"unavailable"})
}

fn changed() -> Value {
    json!({"status":"changed"})
}

impl Session {
    /// A recheck is one new read of the whole reply. It is never repeated and
    /// never turned into an ordinary read.
    pub(super) async fn setup_evidence(&mut self, recheck: Option<String>) -> Result<Value> {
        let recheck = recheck.map(recheck_step).transpose()?;
        let Some(grant) = &self.permissions else {
            return Ok(unavailable());
        };
        if ![Capability::ReadConversation, Capability::SendMessage]
            .iter()
            .all(|cap| grant.capabilities.contains(cap))
        {
            return Ok(unavailable());
        }
        let start = Instant::now();
        let reply = match recheck {
            Some(step) => self.client.recheck_setup_step(&self.selection, step).await,
            None => self.client.setup_with_steps(&self.selection).await,
        };
        let reply = match reply {
            Ok(reply) => reply,
            Err(error) => {
                match Failure::from(error) {
                    // The independent notebook policy can refuse setup even
                    // while the same device remains entitled to chat.
                    Failure::Denied | Failure::Unsupported => {
                        self.refresh_permissions().await?;
                        return Ok(unavailable());
                    }
                    other => return Err(other),
                }
            }
        };
        let proposal = reply
            .handoff
            .as_ref()
            .and_then(|handoff| handoff.proposal.as_ref());
        // A proposal may end earlier than the grant. Its deadline limits only
        // its own display and must not end the session.
        let until = grant_deadline(start, reply.checked_at, grant.expires_at)?;
        if reply.instance != grant.instance
            || reply.definition != grant.definition
            || reply.config_revision != grant.config_revision
            || reply.grant_revision != grant.grant_revision
            || reply.expires_at != setup_expiry(grant.expires_at, proposal)
        {
            return Err(Failure::Changed);
        }
        self.grant_until = Some(until.min(self.grant_until.ok_or(Failure::Changed)?));
        let proposal = proposal.and_then(|proposal| {
            proposal_view(proposal, &reply.definition.id, start, reply.checked_at)
        });
        Ok(json!({
            "status":"ready",
            "handoff":reply.handoff.map(|handoff| {
                let mut view = json!({
                    "handed_off_at":handoff.handed_off_at.to_string(),
                    "proposal":proposal,
                    "health":handoff.health.as_ref().map(health_view)
                });
                // Left out for an older host and where they are not shared.
                if let Some(steps) = &handoff.steps {
                    view["steps"] = steps_view(steps);
                }
                view
            })
        }))
    }

    pub(super) async fn incidents(&mut self, review: Option<String>) -> Result<Value> {
        let expected = match review {
            Some(handle) => match self.questions.consume(&handle) {
                Some(review) => Some(review),
                None => return Ok(changed()),
            },
            None => None,
        };
        let Some(grant) = &self.permissions else {
            return Ok(unavailable());
        };
        if !grant.capabilities.contains(&Capability::Discover) {
            return Err(Failure::Denied);
        }
        let reader = self.client.open_dod_reader()?;
        let start = Instant::now();
        let snapshot = match reader.read().await {
            Ok(snapshot) => snapshot,
            Err(DodError::PeerRevoked) => return Err(Failure::Denied),
            Err(DodError::Busy) => return Err(Failure::Busy),
            Err(DodError::Stale | DodError::Invalid) => return Ok(changed()),
            Err(_) => {
                self.refresh_permissions().await?;
                return Ok(unavailable());
            }
        };
        if !snapshot.assignments_supported {
            return Ok(unavailable());
        }
        // Keep the DoD visit alive through validation. A grant change on the
        // assistant channel invalidates the entire selection.
        self.refresh_permissions().await?;
        let view = self.selection.presentation().ok_or(Failure::Changed)?;
        let mut rows = Vec::new();
        let mut reviews = Vec::new();
        let mut until = start + Duration::from_secs(DISPLAY_SECONDS);
        for row in snapshot.current_assignments() {
            if row.assistant_instance != view.instance.key.instance_id.as_str()
                || row.assistant_name != view.display_name
                || row.coordinator_epoch != view.instance.coordinator.epoch.get()
            {
                continue;
            }
            let Some(limit) = display_until(start, snapshot.as_of_unix, row.expires_unix) else {
                continue;
            };
            let question = snapshot.assigned_question(row);
            if let Some(expected) = &expected {
                let Some(question) = question else {
                    continue;
                };
                if expected.expires <= Instant::now()
                    || expected.occurrence != occurrence(row, question)?
                {
                    continue;
                }
                return Ok(json!({
                    "status":"original", "valid_ms":limit.saturating_duration_since(start).as_millis(),
                    "finding":row.finding_id, "digest":row.record_digest, "rule":row.rule,
                    "sentinel":row.sentinel, "sequence":row.sequence.to_string(),
                    "revision":question.revision().to_string(), "sensor":question.sensor(),
                    "severity":question.severity(), "asked":question.asked_unix(),
                    "expires":question.expires_unix(),
                    "assignment_expires":row.expires_unix
                }));
            }
            let review = if let Some(question) = question {
                let handle = token()?;
                reviews.push(Review {
                    handle: handle.clone(),
                    occurrence: occurrence(row, question)?,
                    expires: limit,
                });
                Some(handle)
            } else {
                None
            };
            until = until.min(limit);
            let detail = snapshot
                .assignment_details_supported
                .then(|| snapshot.assignment_detail(row));
            rows.push(assignment_view(row, review, detail));
        }
        if expected.is_some() || until <= Instant::now() {
            return Ok(changed());
        }
        self.questions = Questions(reviews);
        Ok(json!({
            "status":"ready","rows":rows,
            "valid_ms":until.saturating_duration_since(start).as_millis(),
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn second(value: i64) -> std::result::Result<jiff::Timestamp, &'static str> {
        jiff::Timestamp::from_second(value).map_err(|_| "valid timestamp")
    }

    fn proposal(expires: i64) -> std::result::Result<AssistantSetupProposal, &'static str> {
        Ok(AssistantSetupProposal::SelectUia {
            reference: harw_types::ContentDigest::of(b"reviewed"),
            expires_at: second(expires)?,
            replaces_selection: true,
            personal_context_on_next_start: false,
        })
    }

    #[test]
    fn setup_reply_ends_with_the_earlier_of_grant_and_proposal()
    -> std::result::Result<(), &'static str> {
        let grant = second(2_000)?;
        assert_eq!(setup_expiry(grant, None), grant);
        assert_eq!(setup_expiry(grant, Some(&proposal(1_600)?)), second(1_600)?);
        assert_eq!(setup_expiry(grant, Some(&proposal(2_400)?)), grant);
        Ok(())
    }

    #[test]
    fn proposal_view_carries_the_comparison_and_drops_an_elapsed_proposal()
    -> std::result::Result<(), &'static str> {
        let checked = second(1_000)?;
        let offer = proposal(1_600)?;
        let view =
            proposal_view(&offer, "personal", Instant::now(), checked).ok_or("current proposal")?;
        assert!(view.get("kind").is_none() && view.get("command").is_none());
        assert_eq!(view.as_object().map(|fields| fields.len()), Some(6));
        assert_eq!(view.get("definition"), Some(&json!("personal")));
        assert_eq!(view.get("review_key"), Some(&json!(offer.review_key())));
        assert_eq!(
            view.get("expires_at"),
            Some(&json!(second(1_600)?.to_string()))
        );
        assert_eq!(view.get("replaces_selection"), Some(&json!(true)));
        assert_eq!(
            view.get("personal_context_on_next_start"),
            Some(&json!(false))
        );
        let valid = view
            .get("valid_ms")
            .and_then(Value::as_u64)
            .ok_or("display lifetime")?;
        assert!(valid > 0 && valid <= DISPLAY_SECONDS * 1_000);
        for expires in [1_001, 1_000] {
            assert!(
                proposal_view(&proposal(expires)?, "personal", Instant::now(), checked).is_none()
            );
        }
        Ok(())
    }

    #[test]
    fn each_new_kind_has_its_effects_and_a_command_without_identifiers()
    -> std::result::Result<(), &'static str> {
        let checked = second(1_000)?;
        let reference = harw_types::ContentDigest::of(b"reviewed");
        let offers = |expires_at| {
            [
                (
                    AssistantSetupProposal::SelectModel {
                        reference,
                        expires_at,
                        provider: "fixture-provider".into(),
                        model: "fixture/model".into(),
                        replaces_selection: true,
                        remote_processor: false,
                    },
                    json!({
                        "kind":"select_model", "command":"harw setup plan --step select-model",
                        "provider":"fixture-provider", "model":"fixture/model",
                        "replaces_selection":true, "remote_processor":false,
                    }),
                ),
                (
                    AssistantSetupProposal::CheckProvider {
                        reference,
                        expires_at,
                        provider: "fixture-provider".into(),
                        model: "fixture/model".into(),
                        remote_processor: true,
                        sends_credential: false,
                    },
                    json!({
                        "kind":"check_provider", "command":"harw setup plan --step check-provider",
                        "provider":"fixture-provider", "model":"fixture/model",
                        "remote_processor":true, "sends_credential":false,
                    }),
                ),
                (
                    AssistantSetupProposal::CheckGateway {
                        reference,
                        expires_at,
                    },
                    json!({
                        "kind":"check_gateway", "command":"harw setup plan --step check-gateway",
                    }),
                ),
                (
                    AssistantSetupProposal::RepairStep {
                        reference,
                        expires_at,
                        repair: AssistantSetupStepId::ToolsMcp,
                    },
                    json!({
                        "kind":"repair_step", "command":"harw setup plan --step tools-mcp",
                        "repair":"tools_mcp",
                    }),
                ),
            ]
        };
        for (offer, mut expected) in offers(second(1_600)?) {
            let mut view = proposal_view(&offer, "personal", Instant::now(), checked)
                .ok_or("current proposal")?;
            let valid = view["valid_ms"].take().as_u64().ok_or("display lifetime")?;
            assert!(valid > 0 && valid <= DISPLAY_SECONDS * 1_000);
            expected["valid_ms"] = Value::Null;
            expected["review_key"] = json!(offer.review_key());
            expected["expires_at"] = json!(second(1_600)?.to_string());
            assert_eq!(view, expected);
        }
        for (offer, _) in offers(second(1_001)?) {
            assert!(proposal_view(&offer, "personal", Instant::now(), checked).is_none());
        }
        Ok(())
    }

    #[test]
    fn a_repair_without_a_known_command_is_only_named_unsupported()
    -> std::result::Result<(), &'static str> {
        let offer = AssistantSetupProposal::RepairStep {
            reference: harw_types::ContentDigest::of(b"reviewed"),
            expires_at: second(1_600)?,
            repair: AssistantSetupStepId::EnrollDevice,
        };
        assert_eq!(
            proposal_view(&offer, "personal", Instant::now(), second(1_000)?),
            Some(json!({"kind":"unsupported"}))
        );
        Ok(())
    }

    #[test]
    fn only_a_known_local_step_can_be_checked_again() {
        assert_eq!(
            recheck_step("select_uia".into()).ok(),
            Some(AssistantSetupStepId::SelectUia)
        );
        for name in ["check_provider", "web_access", "SelectUia", "other", ""] {
            assert!(matches!(recheck_step(name.into()), Err(Failure::Invalid)));
        }
    }

    #[test]
    fn steps_view_derives_the_action_and_keeps_unknown_apart_from_zero()
    -> std::result::Result<(), Box<dyn std::error::Error>> {
        let steps: AssistantSetupSteps = serde_json::from_value(json!({
            "observed_at":"2026-03-01T12:00:00Z", "state":"active", "topology":"this_computer",
            "steps":[
                {"id":"protect_home", "required":true, "state":"verified"},
                {"id":"check_provider", "required":false, "state":"uncertain",
                 "reason":"outcome_unknown", "observed_at":"2026-03-01T11:00:00Z"},
            ],
        }))?;
        let view = steps_view(&steps);
        assert_eq!((&view["done"], &view["total"]), (&json!(1), &json!(1)));
        assert_eq!(
            view["question_approval"],
            "harw uia memory --device DEVICE setup-disclosure --allow-canonical-readership"
        );
        assert!(view["command"].is_null());
        assert_eq!(
            view["steps"][1],
            json!({
                "id":"check_provider", "required":false, "state":"uncertain",
                "reason":"outcome_unknown", "observed_at":"2026-03-01T11:00:00Z",
                "target":"this_computer", "action":"reconcile", "command":"harw setup next",
                "recheckable":false,
            })
        );
        let unknown: AssistantSetupSteps = serde_json::from_value(
            json!({"observed_at":"2026-03-01T12:00:00Z", "state":"unknown", "steps":[]}),
        )?;
        let view = steps_view(&unknown);
        assert!(view["done"].is_null() && view["total"].is_null() && view["topology"].is_null());
        assert_eq!(view["question_approval"], QUESTION_APPROVAL);
        let stale: AssistantSetupSteps = serde_json::from_value(json!({
            "observed_at":"2026-03-01T12:00:00Z", "state":"stale", "topology":"this_computer",
            "steps":[{"id":"bootstrap", "required":true, "state":"ready"}],
        }))?;
        let view = steps_view(&stale);
        assert_eq!(view["command"], "harw setup cancel");
        assert_eq!(view["steps"][0]["action"], "wait");
        assert!(view["steps"][0]["command"].is_null());
        Ok(())
    }

    #[test]
    fn further_checks_are_omitted_when_missing_and_name_a_command_only_for_findings()
    -> std::result::Result<(), Box<dyn std::error::Error>> {
        let base = json!({
            "observed_at":"2026-03-01T12:00:00Z", "local_configuration_valid":true,
            "auth_file_private":true, "local_storage_ready":false,
            "configured_model_available":true, "configured_uia_installed":true,
        });
        let plain: AssistantSetupHealth = serde_json::from_value(base.clone())?;
        assert_eq!(health_view(&plain), base);

        let mut input = base.clone();
        input["extended"] = json!({"rows":[
            {"check":"gateway_service", "state":"pass", "reason":"running"},
            {"check":"update", "state":"warn", "reason":"not_checked"},
            {"check":"configuration", "state":"fail", "reason":"drifted"},
            {"check":"local_listener", "state":"unknown", "reason":"check_failed"},
            {"check":"onion_identity", "state":"absent", "reason":"not_configured"},
        ]});
        let health: AssistantSetupHealth = serde_json::from_value(input.clone())?;
        assert_eq!(
            health_view(&health)["extended"],
            json!({"rows":[
                {"check":"gateway_service", "state":"pass", "reason":"running", "command":null},
                {"check":"update", "state":"warn", "reason":"not_checked",
                 "command":"harw update --check"},
                {"check":"configuration", "state":"fail", "reason":"drifted",
                 "command":"harw setup status"},
                {"check":"local_listener", "state":"unknown", "reason":"check_failed",
                 "command":null},
                {"check":"onion_identity", "state":"absent", "reason":"not_configured",
                 "command":null},
            ]})
        );

        input["extended"] = json!({
            "rows":[
                {"check":"access_expiry", "state":"warn", "reason":"expires_soon"},
                {"check":"update", "state":"warn", "reason":"update_available"},
            ],
            "expires_within":"day1", "latest_version":"1.2.3",
        });
        let health: AssistantSetupHealth = serde_json::from_value(input)?;
        let view = health_view(&health);
        assert_eq!(view["extended"]["expires_within"], "day1");
        assert_eq!(view["extended"]["latest_version"], "1.2.3");
        Ok(())
    }

    #[test]
    fn an_older_host_an_unconfirmed_detail_and_a_detail_look_different()
    -> std::result::Result<(), Box<dyn std::error::Error>> {
        let row: AssignedIncident = serde_json::from_value(json!({
            "finding_id":"finding", "record_digest":"digest", "rule":"rule",
            "assistant_instance":"primary", "assistant_name":"Mira", "source":"source",
            "coordinator_epoch":7, "sentinel":"sentinel", "sequence":5,
            "assignment_revision":3, "grant_revision":4, "expires_unix":54,
            "advice":"monitor_only",
        }))?;
        let old = assignment_view(&row, None, None);
        assert!(old.get("detail").is_none());
        assert_eq!(old["sequence"], "5");
        assert_eq!(
            assignment_view(&row, None, Some(None)).get("detail"),
            Some(&Value::Null)
        );
        let detail = json!({
            "incident":{"instance":"sentinel", "sequence":5}, "observed_unix":50,
            "candidate":{"state":"unreadable"}, "evidence":{"answers_withheld":true},
            "prior":{"state":"not_comparable"},
        });
        let mut detail: AssignedIncidentDetail = serde_json::from_value(detail)?;
        assert_eq!(
            assignment_view(&row, None, Some(Some(&detail)))["detail"],
            json!({
                "observed_unix":50, "candidate":{"state":"unreadable"}, "coverage":[],
                "evidence":{"answers_withheld":true}, "prior":{"state":"not_comparable"},
            })
        );
        // Stored work crosses with the state of every part.
        let work = json!({
            "assessment":{"state":"not_granted"}, "links":{"state":"none_observed"},
            "checks":{"state":"unreadable"}, "evidence":{"state":"none_stored"},
            "analysis":{"state":"reserved"},
            "recovery":{"state":"planned", "revision":1, "steps":3, "done":0, "blockers":0},
        });
        detail.work = Some(serde_json::from_value(work.clone())?);
        assert_eq!(
            assignment_view(&row, None, Some(Some(&detail)))["detail"]["work"],
            work
        );
        Ok(())
    }

    #[test]
    fn question_handles_are_one_use_even_on_mismatch_and_expire_independently()
    -> std::result::Result<(), &'static str> {
        let current = Instant::now();
        let make = |expires| {
            Questions(vec![Review {
                handle: "review".into(),
                occurrence: [7; 32],
                expires,
            }])
        };
        let until = display_until(current, 10, 180).ok_or("valid lifetime")?;
        assert_eq!(
            until.duration_since(current),
            Duration::from_secs(DISPLAY_SECONDS)
        );
        assert!(display_until(current, 10, 11).is_none());
        assert!(display_until(current, 10, 10).is_none());
        assert!(display_until(current, 10, 8).is_none());
        assert!(display_until(current, i64::MIN, i64::MAX).is_none());
        let mut bound = make(until);
        assert!(bound.consume("foreign").is_none());
        assert!(bound.consume("review").is_none());
        let mut bound = make(until);
        assert!(bound.consume("review").is_some());
        assert!(bound.consume("review").is_none());
        assert!(make(current).consume("review").is_none());
        Ok(())
    }
}
