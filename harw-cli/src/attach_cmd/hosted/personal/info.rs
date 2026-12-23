//! Effective device permissions come from the selected presentation. A
//! discovery row alone cannot read Persona, settings, history or job state.

use harwness_sdk::{
    AssistantLifecycleAction, AssistantLifecycleReply, AssistantModelChoice, AssistantSettingsReply,
};
use serde_json::json;

use super::{
    CHANGED, Capability, Chat, Command, OptionRow, Report, UNAVAILABLE, digest, selection_review,
};

fn model_name(choice: &AssistantModelChoice) -> String {
    let effort = choice
        .effort
        .as_ref()
        .map_or_else(String::new, |effort| format!(" · {effort}"));
    format!("{} · {}{effort}", choice.provider, choice.model)
}

/// The state one reviewed change concerns. The checksum binds it, so a review
/// of one state never confirms a change of the other.
#[derive(Clone, Copy)]
pub(super) enum LifecycleScope {
    Instance,
    Work,
}

impl LifecycleScope {
    /// `None` for a no-op and for a work state the host did not report.
    fn change(
        self,
        reply: &AssistantLifecycleReply,
        pause: bool,
    ) -> Option<AssistantLifecycleAction> {
        let paused = match self {
            Self::Instance => Some(reply.paused),
            Self::Work => reply.work_paused,
        };
        if paused != Some(!pause) {
            return None;
        }
        Some(match (self, pause) {
            (Self::Instance, true) => AssistantLifecycleAction::Pause,
            (Self::Instance, false) => AssistantLifecycleAction::Resume,
            (Self::Work, true) => AssistantLifecycleAction::PauseWork,
            (Self::Work, false) => AssistantLifecycleAction::ResumeWork,
        })
    }
}

impl Chat {
    pub(super) fn access_menu(&self) -> Result<Report, String> {
        use harw_tui::hosted::personal::NotebookCommand;

        let mut report = self.info()?;
        let mut offer = |name: &str, action: Command| {
            report.view.options.push(OptionRow {
                label: name.to_owned(),
                command: action,
                confirmation: None,
            });
        };
        if self.require(Capability::ReadConversation).is_ok() {
            offer(
                self.label("personal.conversation", "Conversation"),
                Command::Latest,
            );
            offer(self.label("personal.inbox", "Inbox"), Command::Inbox);
        }
        let granted = |capability| {
            self.permissions
                .as_ref()
                .is_some_and(|p| p.capabilities.contains(&capability))
        };
        if granted(Capability::Configure) {
            offer(
                self.label("personal.configure", "Choose an approved model"),
                Command::Settings,
            );
        }
        if granted(Capability::ReadPersonaRevision) {
            offer(
                self.label("personal.revision", "Read persona revision"),
                Command::Persona,
            );
        }
        if granted(Capability::ObserveActivity) && self.store.state().current()?.watch.is_some() {
            offer(
                self.label("personal.observe", "Check referenced job"),
                Command::Activity,
            );
        }
        if granted(Capability::ManageLifecycle) {
            offer(
                self.label("personal.operate", "Pause and resume"),
                Command::Lifecycle,
            );
        }
        // Each candidate invokes a separate, independently verified reader.
        // Presence in this menu is not an edit or operator grant.
        let separate = self.label("personal.deferred", "Separate check required");
        if self.enrolled_owner_candidate() {
            for (name, action) in [
                (self.label("personal.setup", "Setup"), Command::Setup),
                (
                    self.label("personal.schedule_manage", "Manage schedules"),
                    Command::scheduling(),
                ),
                (
                    self.label("personal.outreach", "Contact preferences"),
                    Command::outreach(),
                ),
                (
                    self.label("personal.learning", "Preference review"),
                    Command::learning(),
                ),
                (
                    self.label("personal.memories", "Memories"),
                    Command::memory(),
                ),
                (
                    self.label("personal.planning", "Goals and plans"),
                    Command::planning(),
                ),
                (
                    self.label("personal.notebook", "Notebook"),
                    Command::Notebook(NotebookCommand::first_page()),
                ),
                (
                    self.label("personal.schedules", "Schedules"),
                    Command::Notebook(NotebookCommand::Scheduled {
                        offset: 0,
                        review: None,
                    }),
                ),
            ] {
                offer(&format!("{name} · {separate}"), action);
            }
        }
        offer(
            &format!(
                "Ctrl+G · {} · {separate}",
                self.label("personal.nodes", "Endpoint status")
            ),
            Command::Endpoints { review: None },
        );
        offer(
            &format!(
                "Ctrl+D · {} · {separate}",
                self.label("personal.assigned", "DoD guidance · Assigned to this UIA")
            ),
            Command::Assigned,
        );
        Ok(report)
    }

    pub(super) fn info(&self) -> Result<Report, String> {
        let row = self.selected()?;
        let capabilities = self
            .permissions
            .as_ref()
            .map_or(&row.capabilities, |p| &p.capabilities);
        let routes = self
            .permissions
            .as_ref()
            .map(|permissions| permissions.operator_routes(row))
            .transpose()
            .map_err(|_| CHANGED)?;
        let until_revoked = self
            .permissions
            .as_ref()
            .map(|p| p.expires_at == jiff::Timestamp::MAX);
        let mut report = self.report(self.label("personal.permissions","Status and access"), json!({
            "operator_routes": routes,
            "checked_at":self.permissions.as_ref().map(|p|p.checked_at),
            "expires_at":self.permissions.as_ref().map(|p|p.expires_at).filter(|_| until_revoked != Some(true)),
            "until_revoked": until_revoked,
            "model_tools": [], "work_inventory": "requires_local_owner_workspace",
            "capabilities": capabilities, "permissions_verified": self.permissions.is_some(),
            "grant_revision": self.permissions.as_ref().map(|p| p.grant_revision), "last_verified_unix": row.last_verified_unix,
            "definition_revision": row.definition.revision, "description": row.description,
            "coordinator": row.instance.coordinator.node.as_str(),
            "observing": self.store.state().current()?.watch.is_some(),
        }))?;
        if let Some(description) = row.description.as_ref() {
            report.view.rows.push(description.clone());
        }
        report.view.rows.push(self.translated(
            "personal.host",
            "Onion · {node} · Epoch {epoch} · Definition {revision} · Verified {time} (Unix)",
            &[
                ("node", row.instance.coordinator.node.as_str()),
                ("epoch", &row.instance.coordinator.epoch.to_string()),
                ("revision", &row.definition.revision.to_string()),
                ("time", &row.last_verified_unix.to_string()),
            ],
        ));
        if let Some(p) = &self.permissions {
            let row = if until_revoked == Some(true) {
                self.translated(
                    "personal.grant_until_revoked",
                    "Grant {revision} · Checked {time} · Valid until revoked",
                    &[
                        ("revision", &p.grant_revision.to_string()),
                        ("time", &p.checked_at.to_string()),
                    ],
                )
            } else {
                self.translated(
                    "personal.grant_time",
                    "Grant {revision} · Checked {time} · Expires {expiry}",
                    &[
                        ("revision", &p.grant_revision.to_string()),
                        ("time", &p.checked_at.to_string()),
                        ("expiry", &p.expires_at.to_string()),
                    ],
                )
            };
            report.view.rows.push(row);
        }
        for (capability, label) in [
            (
                Capability::Discover,
                self.label("personal.discover", "Select an assistant"),
            ),
            (
                Capability::ReadConversation,
                self.label("personal.history", "Read history"),
            ),
            (
                Capability::SendMessage,
                self.label("personal.send", "Send messages"),
            ),
            (
                Capability::Configure,
                self.label("personal.configure", "Choose an approved model"),
            ),
            (
                Capability::ManageLifecycle,
                self.label("personal.operate", "Pause and resume"),
            ),
            (
                Capability::ReadPersonaRevision,
                self.label("personal.revision", "Read persona revision"),
            ),
            (
                Capability::ObserveActivity,
                self.label("personal.observe", "Check referenced job"),
            ),
            (
                Capability::SteerTasks,
                self.label("personal.steer", "Steer jobs"),
            ),
            (
                Capability::DelegateTasks,
                self.label("personal.delegate", "Delegate approved jobs"),
            ),
            (
                Capability::CancelTasks,
                self.label("personal.cancel", "Cancel jobs"),
            ),
            (
                Capability::ManageMemory,
                self.label("personal.memory", "General memory administration"),
            ),
            (
                Capability::ManageDevices,
                self.label("personal.devices", "Manage devices"),
            ),
            (
                Capability::ManageTriggers,
                self.label("personal.triggers", "Manage triggers"),
            ),
        ] {
            let state = if capabilities.contains(&capability) {
                self.label("personal.allowed", "Granted")
            } else if self.permissions.is_some() || capability == Capability::ReadConversation {
                self.label("personal.denied", "Not granted")
            } else {
                self.label("personal.deferred", "Separate check required")
            };
            report.view.rows.push(format!("{label}  ·  {state}"));
        }
        report.view.rows.extend([
            self.label("personal.chat_note","Chat messages enter the shared history and grant no tools.").into(),
            self.label("personal.jobs_note","F8 Job status · F10 Review an approved read-only job for your latest confirmed message.").into(),
            self.label("personal.owner_note","Owner tools and roles · harw uia capabilities. Persona, initiative and DoD require separate grants.").into(),
        ]);
        Ok(report)
    }

    fn lifecycle_review(
        &self,
        reply: &AssistantLifecycleReply,
        scope: LifecycleScope,
    ) -> Result<String, String> {
        let domain = match scope {
            LifecycleScope::Instance => "harw.cli.personal.lifecycle.v1",
            LifecycleScope::Work => "harw.cli.personal.lifecycle.work.v1",
        };
        digest(&(
            domain,
            self.store.binding(),
            selection_review(self.selected()?)?,
            reply,
        ))
    }

    /// `apply` names the direction, the states this caller may change and the
    /// reviewed checksum, which selects exactly one of them.
    pub(super) async fn lifecycle(
        &mut self,
        apply: Option<(bool, &[LifecycleScope], &str)>,
    ) -> Result<Report, String> {
        self.require(Capability::ManageLifecycle)?;
        self.verify().await?;
        let mut reply = self
            .client
            .lifecycle(&self.selection)
            .await
            .map_err(|_| UNAVAILABLE)?;
        self.verify().await?;
        self.require_grant(reply.grant_revision)?;
        if let Some((pause, scopes, review)) = apply {
            let mut reviewed = None;
            for scope in scopes {
                if self.lifecycle_review(&reply, *scope)? == review {
                    reviewed = Some(*scope);
                    break;
                }
            }
            let action = reviewed
                .and_then(|scope| scope.change(&reply, pause))
                .ok_or(CHANGED)?;
            reply = self
                .client
                .apply_lifecycle(&self.selection, &reply, action)
                .await
                .map_err(|_| {
                    self.label(
                        "personal.change_unknown",
                        "Change unconfirmed. Read the current settings before retrying.",
                    )
                })?;
            self.verify().await?;
            self.refresh(None).await.map_err(|_| {
                self.label(
                    "personal.change_reload",
                    "Change confirmed. Reload the selection.",
                )
            })?;
            let current = self.require(Capability::ManageLifecycle)?;
            if current.instance != reply.instance
                || current.config_revision != reply.config_revision
                || current.definition != reply.definition
            {
                return Err(CHANGED.into());
            }
        }
        self.require_grant(reply.grant_revision)?;
        let review = self.lifecycle_review(&reply, LifecycleScope::Instance)?;
        // Without a reported work state there is nothing to review or change.
        let work = reply
            .work_paused
            .map(|paused| {
                self.lifecycle_review(&reply, LifecycleScope::Work)
                    .map(|review| (paused, review))
            })
            .transpose()?;
        let mut report = self.report(
            self.label("personal.lifecycle", "Operating state"),
            json!({
                "paused": reply.paused, "grant_revision": reply.grant_revision,
                "review": review, "applied": apply.is_some(),
                "work_paused": reply.work_paused, "work_revision": reply.work_revision,
                "work_review": work.as_ref().map(|(_, review)| review),
            }),
        )?;
        let (state, operation, label) = if reply.paused {
            (
                self.label("personal.paused", "Paused"),
                "resume",
                self.label("personal.resume", "Resume this assistant"),
            )
        } else {
            (
                self.label("personal.active", "Active"),
                "pause",
                self.label("personal.pause", "Pause this assistant"),
            )
        };
        let work_state = match &work {
            Some((true, _)) => self.label("personal.paused", "Paused"),
            Some((false, _)) => self.label("personal.active", "Active"),
            None => self.label("personal.work_unknown", "Not reported by the host"),
        };
        report.view.rows.extend([
            format!("{}  ·  {state}",self.label("personal.state","State")),
            format!("{}  ·  {work_state}",self.label("personal.new_work","New work")),
            format!("{}  ·  {}",self.label("personal.device_grant","Device grant"),reply.grant_revision),
            self.label("personal.pause_effect","Pausing blocks new messages and jobs. Authorized history stays readable.").into(),
            // Only this action advances the revision. A work change keeps it.
            format!("{label}  ·  {}",self.label("personal.revision_effect","A change advances the configuration revision and can invalidate pending receipts or job references.")),
        ]);
        report.view.options.push(OptionRow {
            label: label.to_owned(),
            command: Command::Transition {
                pause: !reply.paused,
                review: review.clone(),
            },
            confirmation: Some(format!("{label}?")),
        });
        report.cli_notes.push(format!(
            "Nach Prüfung übernehmen mit {operation} --review {review}"
        ));
        if let Some((paused, review)) = work {
            let (operation, label) = if paused {
                (
                    "resume-work",
                    self.label("personal.work_resume", "Resume new work"),
                )
            } else {
                (
                    "pause-work",
                    self.label("personal.work_pause", "Pause new work"),
                )
            };
            report.view.rows.push(
                self.label(
                    "personal.work_effect",
                    "Pausing new work blocks only new jobs. Conversation and running work continue.",
                )
                .into(),
            );
            report.cli_notes.push(format!(
                "Nach Prüfung übernehmen mit {operation} --review {review}"
            ));
            report.view.options.push(OptionRow {
                label: label.to_owned(),
                command: Command::Transition {
                    pause: !paused,
                    review,
                },
                confirmation: Some(format!("{label}?")),
            });
        }
        Ok(report)
    }

    pub(super) async fn persona(&self) -> Result<Report, String> {
        self.require(Capability::ReadPersonaRevision)?;
        self.verify().await?;
        let persona = self
            .client
            .persona_revision(&self.selection)
            .await
            .map_err(|_| UNAVAILABLE)?;
        self.verify().await?;
        let mut report = self.report(
            self.label("personal.persona", "Persona"),
            json!({"persona_revision": persona.persona_revision}),
        )?;
        let label = if persona.persona_revision == 0 {
            self.label("personal.installed", "Installed persona").into()
        } else {
            self.translated(
                "personal.persona_revision",
                "Active persona revision {revision}",
                &[("revision", &persona.persona_revision.to_string())],
            )
        };
        report.view.rows.push(label);
        Ok(report)
    }

    fn settings_review(&self, reply: &AssistantSettingsReply) -> Result<String, String> {
        digest(&(
            "harw.cli.personal.settings.v1",
            self.store.binding(),
            selection_review(self.selected()?)?,
            reply,
        ))
    }

    pub(super) async fn settings(
        &mut self,
        apply: Option<(usize, &str)>,
    ) -> Result<Report, String> {
        self.require(Capability::Configure)?;
        self.verify().await?;
        let mut reply = self
            .client
            .settings(&self.selection)
            .await
            .map_err(|_| UNAVAILABLE)?;
        self.verify().await?;
        self.require_grant(reply.grant_revision)?;
        let pending = self.store.state().current()?.pending.is_some();
        if let Some((index, review)) = apply {
            if pending {
                return Err("Zuerst den offenen Versand prüfen.".into());
            }
            if self.settings_review(&reply)? != review {
                return Err(CHANGED.into());
            }
            let choice = reply
                .choices
                .get(index.checked_sub(1).ok_or(CHANGED)?)
                .ok_or(CHANGED)?;
            if Some(choice) == reply.current.as_ref() {
                return Err("Dieses Modell ist bereits ausgewählt.".into());
            }
            reply = self
                .client
                .apply_settings(&self.selection, &reply, choice)
                .await
                .map_err(|_| {
                    self.label(
                        "personal.change_unknown",
                        "Change unconfirmed. Read the current settings before retrying.",
                    )
                })?;
            self.verify().await?;
            self.refresh(None).await.map_err(|_| {
                self.label(
                    "personal.change_reload",
                    "Change confirmed. Reload the selection.",
                )
            })?;
            let current = self.require(Capability::Configure)?;
            if current.instance != reply.instance
                || current.config_revision != reply.config_revision
                || current.definition != reply.definition
            {
                return Err(CHANGED.into());
            }
        }
        self.require_grant(reply.grant_revision)?;
        let review = self.settings_review(&reply)?;
        let mut report = self.report(self.label("personal.model","Model"), json!({
            "current": reply.current, "choices": reply.choices, "grant_revision": reply.grant_revision,
            "review": review, "applied": apply.is_some(),
        }))?;
        let current = reply.current.as_ref().map_or_else(
            || {
                self.label("personal.host_managed", "Managed on the host")
                    .into()
            },
            model_name,
        );
        report.view.rows.push(format!(
            "{}  ·  {current}",
            self.label("personal.current", "Current")
        ));
        report.view.rows.push(format!(
            "{}  ·  {}",
            self.label("personal.device_grant", "Device grant"),
            reply.grant_revision
        ));
        for (position, choice) in reply.choices.iter().enumerate() {
            let index = position + 1;
            let model = model_name(choice);
            if Some(choice) == reply.current.as_ref() || pending {
                report.view.rows.push(format!("{index} · {model}"));
            } else {
                report.view.options.push(OptionRow {
                    label: format!("{index} · {model}"),
                    command: Command::Apply {
                        index,
                        review: review.clone(),
                    },
                    confirmation: Some(self.translated(
                        "personal.model_confirm",
                        "Change this assistant’s model from {current} to {model}?",
                        &[("current", &current), ("model", &model)],
                    )),
                });
            }
        }
        if !report.view.options.is_empty() {
            report.cli_notes.push(format!(
                "Nach Prüfung übernehmen mit apply --index NUMMER --review {review}"
            ));
        }
        if self.enrolled_owner_candidate() {
            report.view.options.push(OptionRow {
                label: self.label("personal.setup", "Setup").into(),
                command: Command::Setup,
                confirmation: None,
            });
        }
        if apply.is_some() {
            report.view.status = self
                .label(
                    "personal.model_committed",
                    "Model updated. Press F5 to open the chat.",
                )
                .into();
        }
        Ok(report)
    }
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, Instant};

    use clap::Parser as _;

    use super::super::projection_deadline;
    use super::*;

    type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

    fn reply(paused: bool, work: Option<bool>) -> TestResult<AssistantLifecycleReply> {
        let mut reply: AssistantLifecycleReply = serde_json::from_value(json!({
            "instance": {
                "key": {
                    "scope": {"issuer":"hub","issuer_key_fingerprint":vec![1u8;32],
                              "tenant":"tenant","user_id":"member"},
                    "instance_id":"first"
                },
                "coordinator":{"node":"host","key_fingerprint":vec![2u8;32],"epoch":1}
            },
            "definition":{"id":"fixture","revision":1,"digest":"ab".repeat(32)},
            "config_revision":5, "grant_revision":9, "paused":paused
        }))?;
        reply.work_revision = work.map(|_| 4);
        reply.work_paused = work;
        Ok(reply)
    }

    #[test]
    fn a_reviewed_change_compares_only_its_own_state() -> TestResult {
        use AssistantLifecycleAction::{Pause, PauseWork, Resume, ResumeWork};
        use LifecycleScope::{Instance, Work};

        // Both states differ, so a comparison with the wrong one is visible.
        let state = reply(true, Some(false))?;
        assert!(matches!(Work.change(&state, true), Some(PauseWork)));
        assert!(Work.change(&state, false).is_none());
        assert!(matches!(Instance.change(&state, false), Some(Resume)));
        assert!(Instance.change(&state, true).is_none());

        let state = reply(false, Some(true))?;
        assert!(matches!(Work.change(&state, false), Some(ResumeWork)));
        assert!(Work.change(&state, true).is_none());
        assert!(matches!(Instance.change(&state, true), Some(Pause)));
        assert!(Instance.change(&state, false).is_none());

        for paused in [true, false] {
            let state = reply(paused, None)?;
            assert!(Work.change(&state, true).is_none());
            assert!(Work.change(&state, false).is_none());
        }
        Ok(())
    }

    #[test]
    fn a_grant_until_revoked_never_ends_locally_and_a_timed_one_keeps_its_end() -> TestResult {
        let day = Duration::from_secs(24 * 3_600);
        let checked = jiff::Timestamp::from_second(1_900_000_000)?;
        let start = Instant::now();
        assert!(projection_deadline(start, checked, jiff::Timestamp::MAX)? > start + 30 * day);
        let timed = jiff::Timestamp::from_second(1_900_000_000 + 48 * 3_600)?;
        assert_eq!(projection_deadline(start, checked, timed)?, start + 2 * day);
        let ended = jiff::Timestamp::from_second(1_899_999_999)?;
        assert!(projection_deadline(start, checked, ended).is_err());
        Ok(())
    }

    #[test]
    fn a_work_change_requires_its_review() {
        let parse = |args: &[&str]| {
            crate::cli::Cli::try_parse_from(
                ["harw", "uia", "chat", "--host", "studio"]
                    .into_iter()
                    .chain(args.iter().copied()),
            )
        };
        for action in ["pause-work", "resume-work"] {
            assert!(parse(&[action]).is_err());
            assert!(parse(&[action, "--review", "token"]).is_ok());
        }
    }
}
