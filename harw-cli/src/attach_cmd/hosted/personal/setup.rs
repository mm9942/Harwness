//! A separate, uncached read of the owner's approved local observations.
//! A discoverable assistant or an approved model alone implies no setup access.

use super::{
    CHANGED, Capability, Chat, Command, OptionRow, Report, UNAVAILABLE, projection_deadline,
};
use harw_config::UiLanguage;
use harwness_sdk::{
    AssistantSetupPlanState as PlanState, AssistantSetupProposal, AssistantSetupStep,
    AssistantSetupStepAction as Action, AssistantSetupStepId as StepId,
    AssistantSetupStepReason as Reason, AssistantSetupStepState as StepState, AssistantSetupSteps,
    AssistantSetupTopology as Topology,
};
use serde_json::json;
use std::time::Instant;

/// Catalog key and English text.
type Text = (&'static str, &'static str);

impl Chat {
    pub(super) fn enrolled_owner_candidate(&self) -> bool {
        self.permissions.as_ref().is_some_and(|permissions| {
            [
                Capability::Discover,
                Capability::ReadConversation,
                Capability::SendMessage,
            ]
            .iter()
            .all(|right| permissions.capabilities.contains(right))
        })
    }

    pub(super) async fn setup(&mut self) -> Result<Report, String> {
        self.setup_view(None).await
    }

    /// One new read of the whole setup with a fresh local observation. It is
    /// never repeated and never turned into an ordinary read.
    pub(super) async fn setup_recheck(&mut self, step: StepId) -> Result<Report, String> {
        self.setup_view(Some(step)).await
    }

    async fn setup_view(&mut self, recheck: Option<StepId>) -> Result<Report, String> {
        self.require(Capability::ReadConversation)?;
        if !self.enrolled_owner_candidate() {
            return Err(UNAVAILABLE.into());
        }
        self.verify().await?;
        let started = Instant::now();
        let reply = match recheck {
            Some(step) => self.client.recheck_setup_step(&self.selection, step).await,
            None => self.client.setup_with_steps(&self.selection).await,
        }
        .map_err(|_| UNAVAILABLE)?;
        self.verify().await?;
        let selected = self.selected()?;
        if selected.instance != reply.instance
            || selected.definition != reply.definition
            || selected.config_revision != reply.config_revision
            || self
                .permissions
                .as_ref()
                .is_none_or(|p| p.grant_revision != reply.grant_revision)
        {
            return Err(CHANGED.into());
        }
        let deadline = projection_deadline(started, reply.checked_at, reply.expires_at)?;
        self.valid_until = Some(
            self.valid_until
                .map_or(deadline, |other| other.min(deadline)),
        );
        let mut report = self.report(
            self.label("personal.setup", "Setup"),
            json!({
                "checked_at":reply.checked_at, "expires_at":reply.expires_at,
                "grant_revision":reply.grant_revision, "handoff":reply.handoff,
                "live_connectivity_verified":false,
            }),
        )?;
        let Some(handoff) = reply.handoff else {
            report.view.rows.push(
                self.label("personal.setup_absent", "No setup shared.")
                    .to_owned(),
            );
            return Ok(report);
        };
        report.view.rows.push(self.translated(
            "personal.setup_handoff",
            "Shared {time}",
            &[("time", &handoff.handed_off_at.to_string())],
        ));
        if let Some(proposal) = &handoff.proposal {
            report
                .view
                .rows
                .extend(proposal_rows(self.language, proposal, &reply.definition.id));
            if let Some(command) = proposal_command(proposal) {
                report.json["data"]["proposal_review_key"] = json!(proposal.review_key());
                if matches!(proposal, AssistantSetupProposal::SelectUia { .. }) {
                    report.json["data"]["definition"] = json!(reply.definition.id);
                } else {
                    report.json["data"]["proposal_command"] = json!(command);
                }
            }
        }
        // An older host or an enrollment without this share adds no row.
        if let Some(steps) = &handoff.steps {
            let proposed = handoff
                .proposal
                .as_ref()
                .filter(|proposal| proposal_command(proposal).is_some())
                .map(proposed_step);
            self.setup_steps(&mut report, steps, proposed);
        }
        let Some(local) = handoff.health else {
            report.view.rows.push(
                self.label("personal.setup_missing", "No local observations shared.")
                    .to_owned(),
            );
            return Ok(report);
        };
        report.view.rows.push(self.translated(
            "personal.setup_snapshot",
            "Local snapshot · {time}",
            &[("time", &local.observed_at.to_string())],
        ));
        for (label, observed) in [
            (
                self.label("personal.setup_configuration", "Local configuration valid"),
                local.local_configuration_valid,
            ),
            (
                self.label("personal.setup_file", "Authentication file private"),
                local.auth_file_private,
            ),
            (
                self.label("personal.setup_storage", "Local storage ready"),
                local.local_storage_ready,
            ),
            (
                self.label("personal.setup_model", "Model in local configuration"),
                local.configured_model_available,
            ),
            (
                self.label("personal.setup_assistant", "Selected UIA installed"),
                local.configured_uia_installed,
            ),
        ] {
            let value = if observed {
                self.label("personal.yes", "Yes")
            } else {
                self.label("personal.no", "No")
            };
            report.view.rows.push(format!("{label} · {value}"));
        }
        report.view.rows.push(
            self.label(
                "personal.setup_notice",
                "This snapshot cannot confirm a live provider or gateway connection.",
            )
            .to_owned(),
        );
        Ok(report)
    }

    fn setup_text(&self, (key, english): Text) -> &'static str {
        self.label(key, english)
    }

    /// The setup plan of that computer. It offers a new local check, never an
    /// approval or a change.
    fn setup_steps(
        &self,
        report: &mut Report,
        steps: &AssistantSetupSteps,
        proposed: Option<StepId>,
    ) {
        let counts = steps.required_done();
        report.json["data"]["setup_steps"] = json!({
            "required_done":counts.map(|(done, _)| done),
            "required_total":counts.map(|(_, total)| total),
            "command":steps.plan_command(),
            "steps":steps.steps.iter().map(|step| json!({
                "id":step.id, "target":step.id.target().as_str(),
                "action":steps.action_for(step).as_str(), "command":steps.command_for(step),
                "recheckable":step.id.rechecks_locally(),
            })).collect::<Vec<_>>(),
        });
        let rows = &mut report.view.rows;
        let state = self.setup_text(plan_state_text(steps.state));
        match steps.topology {
            Some(topology) => rows.push(self.translated(
                "uia_setup_steps.plan",
                "Setup plan · {topology} · {state}",
                &[
                    ("topology", self.setup_text(topology_text(topology))),
                    ("state", state),
                ],
            )),
            None => rows.push(state.to_owned()),
        }
        if let Some(command) = steps.plan_command() {
            rows.push(command.to_owned());
        }
        if let Some((done, total)) = counts {
            rows.push(self.translated(
                "uia_setup_steps.counts",
                "{done} of {total} required steps verified",
                &[("done", &done.to_string()), ("total", &total.to_string())],
            ));
        }
        rows.push(self.translated(
            "uia_setup_steps.observed",
            "Read on that computer · {time}",
            &[("time", &steps.observed_at.to_string())],
        ));
        if steps.steps.is_empty() {
            return;
        }
        rows.push(
            self.label(
                "uia_setup_steps.boundary",
                "Every plan is reviewed and confirmed on that computer. This view runs nothing.",
            )
            .to_owned(),
        );
        for step in &steps.steps {
            self.setup_step(report, steps, step, proposed);
        }
    }

    fn setup_step(
        &self,
        report: &mut Report,
        steps: &AssistantSetupSteps,
        step: &AssistantSetupStep,
        proposed: Option<StepId>,
    ) {
        let rows = &mut report.view.rows;
        let title = self.setup_text(step_title(step.id));
        let need = if step.required {
            self.label("uia_setup_steps.required", "Required")
        } else {
            self.label("uia_setup_steps.optional", "Optional")
        };
        let state = self.setup_text(step_state_text(step));
        rows.push(format!("{title} · {need} · {state}"));
        let mut line = |text: &str| rows.push(format!("  {text}"));
        if let Some(reason) = step.reason {
            line(self.setup_text(reason_text(reason)));
        }
        line(self.setup_text(step_detail(step.id)));
        line(self.setup_text(action_text(steps.action_for(step))));
        if let Some(command) = steps.command_for(step) {
            line(command);
        }
        if proposed == Some(step.id) {
            line(self.label(
                "uia_setup_steps.proposal",
                "The operator can compare this step with the proposal above.",
            ));
        }
        if let Some(at) = step.observed_at {
            line(&self.translated(
                "uia_setup_steps.receipt",
                "Receipt · {time}",
                &[("time", &at.to_string())],
            ));
        }
        if step.id.rechecks_locally() {
            report.view.options.push(OptionRow {
                label: self.translated(
                    "uia_setup_steps.recheck",
                    "Check again · {title}",
                    &[("title", title)],
                ),
                command: Command::SetupRecheck { step: step.id },
                confirmation: None,
            });
        } else {
            line(self.label(
                "uia_setup_steps.local_only",
                "A new check needs the network or a credential and runs only on that computer.",
            ));
        }
    }
}

/// The step of the setup plan which the proposal concerns.
fn proposed_step(proposal: &AssistantSetupProposal) -> StepId {
    match proposal {
        AssistantSetupProposal::SelectUia { .. } => StepId::SelectUia,
        AssistantSetupProposal::SelectModel { .. } => StepId::SelectModel,
        AssistantSetupProposal::CheckProvider { .. } => StepId::CheckProvider,
        AssistantSetupProposal::CheckGateway { .. } => StepId::CheckGateway,
        AssistantSetupProposal::RepairStep { repair, .. } => *repair,
    }
}

/// Fixed text for the local operator. None for a repair which this version
/// does not know as one.
fn proposal_command(proposal: &AssistantSetupProposal) -> Option<&'static str> {
    match proposal {
        AssistantSetupProposal::SelectUia { .. } => Some("harw setup plan --step select-uia"),
        AssistantSetupProposal::SelectModel { .. } => Some("harw setup plan --step select-model"),
        AssistantSetupProposal::CheckProvider { .. } => {
            Some("harw setup plan --step check-provider")
        }
        AssistantSetupProposal::CheckGateway { .. } => Some("harw setup plan --step check-gateway"),
        AssistantSetupProposal::RepairStep { repair, .. } => match repair {
            StepId::ProtectHome => Some("harw setup plan --step protect-home"),
            StepId::GatewayService => Some("harw setup plan --step gateway-service"),
            StepId::ToolsMcp => Some("harw setup plan --step tools-mcp"),
            StepId::WebAccess => Some("harw setup plan --step web-access"),
            _ => None,
        },
    }
}

/// The proposal with its effects, its expiry and the comparison values for the
/// local operator. Nothing here approves or runs it.
fn proposal_rows(
    language: UiLanguage,
    proposal: &AssistantSetupProposal,
    definition: &str,
) -> Vec<String> {
    let label = |(key, english): Text| harw_tui::i18n::tr_for(language, key, english).to_owned();
    let translated = |(key, english): Text, args: &[(&str, &str)]| {
        harw_tui::i18n::tr_args_for(language, key, english, args)
    };
    let answer = |value: bool| {
        label(if value {
            ("personal.yes", "Yes")
        } else {
            ("personal.no", "No")
        })
    };
    let effect = |text: Text, value: bool| translated(text, &[("value", &answer(value))]);
    let Some(command) = proposal_command(proposal) else {
        return vec![label((
            "uia_setup_steps.offer_unsupported",
            "This version does not support this proposal.",
        ))];
    };
    let remote = (
        "uia_setup_steps.offer_remote",
        "External provider · {value}",
    );
    let only_check = (
        "uia_setup_steps.offer_check_effect",
        "Only a check. Changes and restarts nothing.",
    );
    // Present values separately. Never interpolate a remote identifier
    // into a command or send the proposal to the conversation.
    let mut identifiers = Vec::new();
    let mut rows = match proposal {
        AssistantSetupProposal::SelectUia {
            expires_at,
            replaces_selection,
            personal_context_on_next_start,
            ..
        } => {
            return vec![
                translated(
                    (
                        "personal.setup_proposal",
                        "Use this UIA at next start? Replace selection · {replace} · Personal context · {context} · Until {time}",
                    ),
                    &[
                        ("replace", &answer(*replaces_selection)),
                        ("context", &answer(*personal_context_on_next_start)),
                        ("time", &expires_at.to_string()),
                    ],
                ),
                label((
                    "personal.setup_review",
                    "The local operator must review a new plan and approve the change separately.",
                )),
                command.to_owned(),
                format!("--definition · {definition}"),
                format!("--expect-proposal · {}", proposal.review_key()),
            ];
        }
        AssistantSetupProposal::SelectModel {
            provider,
            model,
            replaces_selection,
            remote_processor,
            ..
        } => {
            identifiers.push(format!("--provider · {provider}"));
            identifiers.push(format!("--model-id · {model}"));
            vec![
                label((
                    "uia_setup_steps.offer_model",
                    "Use this model as the profile default on next start?",
                )),
                effect(
                    (
                        "uia_setup_steps.offer_replaces",
                        "Replaces the current selection · {value}",
                    ),
                    *replaces_selection,
                ),
                effect(remote, *remote_processor),
                label((
                    "uia_setup_steps.offer_model_effect",
                    "Applies from the next start. Restarts nothing.",
                )),
            ]
        }
        AssistantSetupProposal::CheckProvider {
            provider,
            model,
            remote_processor,
            sends_credential,
            ..
        } => {
            identifiers.push(format!("--provider · {provider}"));
            identifiers.push(format!("--model-id · {model}"));
            vec![
                label((
                    "uia_setup_steps.offer_provider",
                    "Ask this provider once for its model list?",
                )),
                effect(remote, *remote_processor),
                effect(
                    (
                        "uia_setup_steps.offer_credential",
                        "Sends the configured credential · {value}",
                    ),
                    *sends_credential,
                ),
                label(only_check),
            ]
        }
        AssistantSetupProposal::CheckGateway { .. } => vec![
            label((
                "uia_setup_steps.offer_gateway",
                "Check the gateway on that computer?",
            )),
            label(only_check),
        ],
        AssistantSetupProposal::RepairStep { repair, .. } => vec![
            translated(
                ("uia_setup_steps.offer_repair", "Proposed repair · {title}"),
                &[("title", &label(step_title(*repair)))],
            ),
            label(step_detail(*repair)),
        ],
    };
    rows.push(translated(
        ("uia_setup_steps.offer_until", "Proposal valid until {time}"),
        &[("time", &proposal.expires_at().to_string())],
    ));
    rows.push(label((
        "uia_setup_steps.offer_operator",
        "On that computer, the operator runs this command with the values below, reviews the new plan and approves it separately. A changed configuration makes the key invalid.",
    )));
    rows.push(command.to_owned());
    rows.append(&mut identifiers);
    rows.push(format!("--expect-proposal · {}", proposal.review_key()));
    rows
}

fn plan_state_text(state: PlanState) -> Text {
    match state {
        PlanState::NotStarted => (
            "uia_setup_steps.plan_not_started",
            "No setup plan has been started.",
        ),
        PlanState::Active => ("uia_setup_steps.plan_active", "In progress"),
        PlanState::Complete => ("uia_setup_steps.plan_complete", "Complete"),
        PlanState::Cancelled => ("uia_setup_steps.plan_cancelled", "Cancelled"),
        PlanState::Stale => (
            "uia_setup_steps.plan_stale",
            "Belongs to an earlier state of this installation, for example before an update",
        ),
        PlanState::Unknown => (
            "uia_setup_steps.plan_unknown",
            "The setup plan could not be read.",
        ),
    }
}

fn topology_text(topology: Topology) -> Text {
    match topology {
        Topology::ThisComputer => ("uia_setup_steps.topology_computer", "This computer"),
        Topology::ThisComputerWithGateway => (
            "uia_setup_steps.topology_gateway",
            "This computer with gateway",
        ),
        Topology::PersonalAssistant => ("uia_setup_steps.topology_assistant", "Personal assistant"),
        Topology::PersonalAssistantWithDevices => (
            "uia_setup_steps.topology_devices",
            "Personal assistant with devices",
        ),
    }
}

fn step_title(id: StepId) -> Text {
    match id {
        StepId::ProtectHome => (
            "uia_setup_steps.title_protect_home",
            "Protect the data folder",
        ),
        StepId::Bootstrap => ("uia_setup_steps.title_bootstrap", "Create the basic setup"),
        StepId::SelectModel => ("uia_setup_steps.title_select_model", "Choose a model"),
        StepId::SelectUia => ("uia_setup_steps.title_select_uia", "Choose the assistant"),
        StepId::CheckProvider => (
            "uia_setup_steps.title_check_provider",
            "Test the model provider",
        ),
        StepId::CheckGateway => ("uia_setup_steps.title_check_gateway", "Test the gateway"),
        StepId::CheckDevice => ("uia_setup_steps.title_check_device", "Test a device"),
        StepId::Handoff => ("uia_setup_steps.title_handoff", "Share the setup status"),
        StepId::GatewayService => (
            "uia_setup_steps.title_gateway_service",
            "Run the gateway as a service",
        ),
        StepId::OnionIdentity => (
            "uia_setup_steps.title_onion_identity",
            "Create the private address",
        ),
        StepId::EnrollDevice => ("uia_setup_steps.title_enroll_device", "Enroll a device"),
        StepId::DeviceMembership => (
            "uia_setup_steps.title_device_membership",
            "Confirm the device's membership",
        ),
        StepId::ProvisionAssistant => (
            "uia_setup_steps.title_provision_assistant",
            "Set up the personal assistant",
        ),
        StepId::MemorySpace => (
            "uia_setup_steps.title_memory_space",
            "Set up a memory space",
        ),
        StepId::TrustProject => ("uia_setup_steps.title_trust_project", "Trust a project"),
        StepId::ToolsMcp => ("uia_setup_steps.title_tools_mcp", "Check tool servers"),
        StepId::WebAccess => ("uia_setup_steps.title_web_access", "Check browser access"),
    }
}

/// Why the step exists and what its reviewed plan changes.
fn step_detail(id: StepId) -> Text {
    match id {
        StepId::ProtectHome => (
            "uia_setup_steps.detail_protect_home",
            "Only your account may read harw's data. Restricts the folder's permissions.",
        ),
        StepId::Bootstrap => (
            "uia_setup_steps.detail_bootstrap",
            "harw needs its profile and configuration. Creates the missing files.",
        ),
        StepId::SelectModel => (
            "uia_setup_steps.detail_select_model",
            "Answers need a model. Changes the profile's default model for the next start.",
        ),
        StepId::SelectUia => (
            "uia_setup_steps.detail_select_uia",
            "Decides which assistant starts. Changes the profile's default assistant for the next start.",
        ),
        StepId::CheckProvider => (
            "uia_setup_steps.detail_check_provider",
            "Confirms that the provider offers the model. Uses its credential and changes nothing.",
        ),
        StepId::CheckGateway => (
            "uia_setup_steps.detail_check_gateway",
            "Confirms that the gateway answers on that computer. Changes nothing.",
        ),
        StepId::CheckDevice => (
            "uia_setup_steps.detail_check_device",
            "Confirms that an enrolled device is authorized. Changes nothing.",
        ),
        StepId::Handoff => (
            "uia_setup_steps.detail_handoff",
            "Lets enrolled devices read this status. Saves a note in the assistant's notebook.",
        ),
        StepId::GatewayService => (
            "uia_setup_steps.detail_gateway_service",
            "Keeps the assistant reachable. Installs and starts a service for your account only.",
        ),
        StepId::OnionIdentity => (
            "uia_setup_steps.detail_onion_identity",
            "Devices need it to connect. Creates the gateway's identity once and publishes nothing.",
        ),
        StepId::EnrollDevice => (
            "uia_setup_steps.detail_enroll_device",
            "Only enrolled devices may connect. Approves one waiting device with the lowest rights.",
        ),
        StepId::DeviceMembership => (
            "uia_setup_steps.detail_device_membership",
            "The gateway must know the device as yours. Issues its membership, but no access to an assistant.",
        ),
        StepId::ProvisionAssistant => (
            "uia_setup_steps.detail_provision_assistant",
            "Gives you a permanent assistant. Creates its instance, but no access for a device.",
        ),
        StepId::MemorySpace => (
            "uia_setup_steps.detail_memory_space",
            "Lets the assistant keep knowledge. Creates one private space and selects it for one device.",
        ),
        StepId::TrustProject => (
            "uia_setup_steps.detail_trust_project",
            "Project settings load only from trusted folders. Trusts exactly the reviewed content of one folder.",
        ),
        StepId::ToolsMcp => (
            "uia_setup_steps.detail_tools_mcp",
            "Shows whether configured tool servers are usable. Can enable one server, but starts none.",
        ),
        StepId::WebAccess => (
            "uia_setup_steps.detail_web_access",
            "Confirms that the admin page is configured and answers on that computer. Changes nothing.",
        ),
    }
}

/// A step that no longer matches is open again, never ready or verified.
fn step_state_text(step: &AssistantSetupStep) -> Text {
    if step.reason == Some(Reason::Drift)
        && matches!(step.state, StepState::Ready | StepState::Verified)
    {
        return ("uia_setup_steps.state_reopened", "Open again");
    }
    match step.state {
        StepState::Draft => ("uia_setup_steps.state_draft", "Not open yet"),
        StepState::Preflight => ("uia_setup_steps.state_preflight", "Not checked yet"),
        StepState::AwaitingInput => ("uia_setup_steps.state_awaiting_input", "Needs a choice"),
        StepState::AwaitingApproval => {
            ("uia_setup_steps.state_awaiting_approval", "Needs approval")
        }
        StepState::Ready => ("uia_setup_steps.state_ready", "Can be planned"),
        StepState::Running => ("uia_setup_steps.state_running", "Running"),
        StepState::Verifying => (
            "uia_setup_steps.state_verifying",
            "Result not confirmed yet",
        ),
        StepState::Verified => ("uia_setup_steps.state_verified", "Verified"),
        StepState::Blocked => ("uia_setup_steps.state_blocked", "Blocked"),
        StepState::Failed => ("uia_setup_steps.state_failed", "Failed"),
        StepState::Uncertain => ("uia_setup_steps.state_uncertain", "Result unknown"),
        StepState::Skipped => ("uia_setup_steps.state_skipped", "Skipped"),
        StepState::Unsupported => ("uia_setup_steps.state_unsupported", "Not available there"),
    }
}

fn reason_text(reason: Reason) -> Text {
    match reason {
        Reason::DependencyOpen => (
            "uia_setup_steps.reason_dependency_open",
            "Another step comes first.",
        ),
        Reason::DependencySkipped => (
            "uia_setup_steps.reason_dependency_skipped",
            "A step it needs was skipped.",
        ),
        Reason::DependencyUnsupported => (
            "uia_setup_steps.reason_dependency_unsupported",
            "A step it needs is not available on that computer.",
        ),
        Reason::PlatformUnsupported => (
            "uia_setup_steps.reason_platform_unsupported",
            "That computer cannot carry out this step.",
        ),
        Reason::InputRequired => (
            "uia_setup_steps.reason_input_required",
            "The operator has to choose the target.",
        ),
        Reason::LocalCheckPending => (
            "uia_setup_steps.reason_local_check_pending",
            "The local check is still missing.",
        ),
        Reason::LocalCheckFailed => (
            "uia_setup_steps.reason_local_check_failed",
            "The local check failed.",
        ),
        Reason::AlreadySatisfied => (
            "uia_setup_steps.reason_already_satisfied",
            "It was already set up.",
        ),
        Reason::ReceiptOnly => (
            "uia_setup_steps.reason_receipt_only",
            "Only the saved receipt confirms this. The current state cannot be compared.",
        ),
        Reason::Drift => (
            "uia_setup_steps.reason_drift",
            "Changed since the last check.",
        ),
        Reason::ProbeNegative => (
            "uia_setup_steps.reason_probe_negative",
            "The last test failed.",
        ),
        Reason::EffectObserved => (
            "uia_setup_steps.reason_effect_observed",
            "The change is visible, but its result is not confirmed yet.",
        ),
        Reason::OutcomeUnknown => (
            "uia_setup_steps.reason_outcome_unknown",
            "The result is unknown. Check it on that computer before trying again.",
        ),
        Reason::ReceiptUnavailable => (
            "uia_setup_steps.reason_receipt_unavailable",
            "The receipt cannot be read. Check it on that computer before trying again.",
        ),
    }
}

fn action_text(action: Action) -> Text {
    match action {
        Action::Nothing => ("uia_setup_steps.action_nothing", "Nothing to do."),
        Action::Wait => ("uia_setup_steps.action_wait", "Nothing to do yet."),
        Action::Operator => (
            "uia_setup_steps.action_operator",
            "Plan and confirm this step on that computer.",
        ),
        Action::Reconcile => (
            "uia_setup_steps.action_reconcile",
            "Settle the open result on that computer. Do not start the step again.",
        ),
        Action::Repair => (
            "uia_setup_steps.action_repair",
            "Fix the cause on that computer, then check again.",
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use harw_types::ContentDigest;

    const OPERATOR: &str = "On that computer, the operator runs this command with the values below, reviews the new plan and approves it separately. A changed configuration makes the key invalid.";
    const UNTIL: &str = "Proposal valid until 1970-01-01T00:26:40Z";

    type TestResult = Result<(), jiff::Error>;

    fn rows(proposal: &AssistantSetupProposal) -> Vec<String> {
        proposal_rows(UiLanguage::English, proposal, "uia-ada")
    }

    fn repair(repair: StepId) -> Result<AssistantSetupProposal, jiff::Error> {
        Ok(AssistantSetupProposal::RepairStep {
            reference: ContentDigest::of(b"reviewed"),
            expires_at: jiff::Timestamp::from_second(1_600)?,
            repair,
        })
    }

    fn model() -> Result<AssistantSetupProposal, jiff::Error> {
        Ok(AssistantSetupProposal::SelectModel {
            reference: ContentDigest::of(b"reviewed"),
            expires_at: jiff::Timestamp::from_second(1_600)?,
            provider: "fixture-provider".into(),
            model: "fixture/model".into(),
            replaces_selection: true,
            remote_processor: false,
        })
    }

    #[test]
    fn an_assistant_selection_keeps_its_five_rows() -> TestResult {
        let proposal = AssistantSetupProposal::SelectUia {
            reference: ContentDigest::of(b"reviewed"),
            expires_at: jiff::Timestamp::from_second(1_600)?,
            replaces_selection: true,
            personal_context_on_next_start: false,
        };
        assert_eq!(
            rows(&proposal),
            [
                "Use this UIA at next start? Replace selection · Yes · Personal context · No · Until 1970-01-01T00:26:40Z".to_owned(),
                "The local operator must review a new plan and approve the change separately.".into(),
                "harw setup plan --step select-uia".into(),
                "--definition · uia-ada".into(),
                format!("--expect-proposal · {}", proposal.review_key()),
            ]
        );
        Ok(())
    }

    #[test]
    fn a_new_kind_shows_effects_expiry_and_separate_comparison_values() -> TestResult {
        let provider = AssistantSetupProposal::CheckProvider {
            reference: ContentDigest::of(b"reviewed"),
            expires_at: jiff::Timestamp::from_second(1_600)?,
            provider: "fixture-provider".into(),
            model: "fixture/model".into(),
            remote_processor: true,
            sends_credential: false,
        };
        let gateway = AssistantSetupProposal::CheckGateway {
            reference: ContentDigest::of(b"reviewed"),
            expires_at: jiff::Timestamp::from_second(1_600)?,
        };
        let identifiers = [
            "--provider · fixture-provider",
            "--model-id · fixture/model",
        ];
        let cases: [(AssistantSetupProposal, &[&str], &str, &[&str]); 7] = [
            (
                model()?,
                &[
                    "Use this model as the profile default on next start?",
                    "Replaces the current selection · Yes",
                    "External provider · No",
                    "Applies from the next start. Restarts nothing.",
                ],
                "harw setup plan --step select-model",
                &identifiers,
            ),
            (
                provider,
                &[
                    "Ask this provider once for its model list?",
                    "External provider · Yes",
                    "Sends the configured credential · No",
                    "Only a check. Changes and restarts nothing.",
                ],
                "harw setup plan --step check-provider",
                &identifiers,
            ),
            (
                gateway,
                &[
                    "Check the gateway on that computer?",
                    "Only a check. Changes and restarts nothing.",
                ],
                "harw setup plan --step check-gateway",
                &[],
            ),
            (
                repair(StepId::ProtectHome)?,
                &[
                    "Proposed repair · Protect the data folder",
                    step_detail(StepId::ProtectHome).1,
                ],
                "harw setup plan --step protect-home",
                &[],
            ),
            (
                repair(StepId::GatewayService)?,
                &[
                    "Proposed repair · Run the gateway as a service",
                    step_detail(StepId::GatewayService).1,
                ],
                "harw setup plan --step gateway-service",
                &[],
            ),
            (
                repair(StepId::ToolsMcp)?,
                &[
                    "Proposed repair · Check tool servers",
                    step_detail(StepId::ToolsMcp).1,
                ],
                "harw setup plan --step tools-mcp",
                &[],
            ),
            (
                repair(StepId::WebAccess)?,
                &[
                    "Proposed repair · Check browser access",
                    step_detail(StepId::WebAccess).1,
                ],
                "harw setup plan --step web-access",
                &[],
            ),
        ];
        for (proposal, effects, command, identifiers) in cases {
            let key = proposal.review_key();
            let mut expected: Vec<String> = effects.iter().map(|row| (*row).to_owned()).collect();
            expected.extend([UNTIL, OPERATOR, command].map(str::to_owned));
            expected.extend(identifiers.iter().map(|row| (*row).to_owned()));
            expected.push(format!("--expect-proposal · {key}"));
            let shown = rows(&proposal);
            assert_eq!(shown, expected);
            for row in shown.iter().filter(|row| row.contains("harw setup")) {
                assert!(!row.contains("fixture") && !row.contains(&key));
            }
        }
        Ok(())
    }

    #[test]
    fn a_repair_without_a_known_command_shows_neither_command_nor_key() -> TestResult {
        assert_eq!(
            rows(&repair(StepId::EnrollDevice)?),
            ["This version does not support this proposal."]
        );
        Ok(())
    }

    #[test]
    fn the_note_belongs_to_the_proposed_step() -> TestResult {
        assert_eq!(proposed_step(&model()?), StepId::SelectModel);
        assert_eq!(proposed_step(&repair(StepId::ToolsMcp)?), StepId::ToolsMcp);
        Ok(())
    }
}
