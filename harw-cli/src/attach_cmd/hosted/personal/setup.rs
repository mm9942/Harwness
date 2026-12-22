//! A separate, uncached read of the owner's approved local observations.
//! A discoverable assistant or an approved model alone implies no setup access.

use super::{CHANGED, Capability, Chat, Report, UNAVAILABLE, projection_deadline};
use serde_json::json;
use std::time::Instant;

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
        self.require(Capability::ReadConversation)?;
        if !self.enrolled_owner_candidate() {
            return Err(UNAVAILABLE.into());
        }
        self.verify().await?;
        let started = Instant::now();
        let reply = self
            .client
            .setup_with_proposal(&self.selection)
            .await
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
        if let Some(proposal) = handoff.proposal {
            let harwness_sdk::AssistantSetupProposal::SelectUia {
                replaces_selection,
                personal_context_on_next_start,
                expires_at,
                ..
            } = proposal;
            let yes = self.label("personal.yes", "Yes");
            let no = self.label("personal.no", "No");
            report.view.rows.push(self.translated(
                "personal.setup_proposal",
                "Use this UIA at next start? Replace selection · {replace} · Personal context · {context} · Until {time}",
                &[("replace", if replaces_selection { yes } else { no }),
                  ("context", if personal_context_on_next_start { yes } else { no }),
                  ("time", &expires_at.to_string())],
            ));
            report.view.rows.push(
                self.label(
                    "personal.setup_review",
                    "The local operator must review a new plan and approve the change separately.",
                )
                .to_owned(),
            );
            // Present values separately. Never interpolate a remote identifier
            // into a command or send the proposal to the conversation.
            report
                .view
                .rows
                .push("harw setup plan --step select-uia".to_owned());
            report
                .view
                .rows
                .push(format!("--definition · {}", reply.definition.id));
            report
                .view
                .rows
                .push(format!("--expect-proposal · {}", proposal.review_key()));
            report.json["data"]["proposal_review_key"] = json!(proposal.review_key());
            report.json["data"]["definition"] = json!(reply.definition.id);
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
}
