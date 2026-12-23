//! Limits and models of the conversation. A change is previewed, confirmed
//! and sent once. A lost answer is shown as unconfirmed, and only the owner
//! can send exactly the same change again. The limits are changed elsewhere.

use std::time::Instant;

use harw_config::UiLanguage;
use harw_tui::{
    hosted::personal::slots::{
        Domain,
        chat_settings::{
            Action, Confirmed, PURPOSES, RESTRICTIONS, budget, context_line, disclosure,
            purpose_line, reflection_line, refusal, restriction_line, title, tool_line, tool_note,
            tools_unknown, worker_line,
        },
        policy,
    },
    i18n::{tr_args_for, tr_for},
};
use harw_types::SessionId;
use harwness_sdk::{
    AssistantChatRoute as Route, AssistantChatSettingsAction as Call,
    AssistantChatSettingsChange as Change, AssistantChatSettingsReply as Reply,
    AssistantChatSettingsResult as Outcome, AssistantModelChoice, AssistantWorkingContext,
    RemoteCallErrorKind, RemoteConnectErrorKind, RemoteConnectStage, RolloverFailure, SdkError,
};
use jiff::Timestamp;
use serde_json::json;

use super::super::{
    CHANGED, Capability, Chat, Command, OptionRow, Report, UNAVAILABLE, View, digest,
    projection_deadline,
};
use super::{Handled, Slot};

/// The menu entry is only a candidate. The host decides about the right.
pub(super) const SLOT: Slot<Action> = Slot {
    available: |chat| chat.enrolled_owner_candidate(),
    menu: true,
    run,
    ..Slot::HIDDEN
};

fn run<'a>(chat: &'a mut Chat, action: Action) -> Handled<'a> {
    Box::pin(chat.chat_settings(action))
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Missing {
    /// The function is not installed on the host.
    Function,
    /// The host refused this device.
    Right,
}

enum Answer {
    Reply(Box<Reply>, Instant),
    Missing(Missing),
    /// No usable answer. A change may have arrived.
    Lost,
}

/// Only the refusal of the session itself means a missing function. A refused
/// call on an open session means a missing right.
fn missing(error: &SdkError) -> Option<Missing> {
    match error {
        SdkError::RemoteConnect(error) | SdkError::Rollover(RolloverFailure::Connect(error))
            if error.stage() == RemoteConnectStage::SessionHello
                && matches!(
                    error.kind(),
                    RemoteConnectErrorKind::AuthorityDenied
                        | RemoteConnectErrorKind::UnsupportedRoute
                        | RemoteConnectErrorKind::Protocol
                ) =>
        {
            Some(Missing::Function)
        }
        SdkError::RemoteCall(
            RemoteCallErrorKind::AuthorityRevoked | RemoteCallErrorKind::AuthorityDenied,
        ) => Some(Missing::Right),
        _ => None,
    }
}

fn offer(label: impl Into<String>, action: Action) -> OptionRow {
    OptionRow {
        label: label.into(),
        command: Command::Domain(Domain::ChatSettings(action)),
        confirmation: None,
    }
}

fn reload(language: UiLanguage) -> OptionRow {
    offer(
        tr_for(language, "uia_chat_settings.reload", "Reload"),
        Action::Open,
    )
}

/// Another attempt is byte for byte the same request.
fn apply(ready: &Confirmed) -> Call {
    Call::Apply {
        expected: ready.expected,
        change: ready.change.clone(),
        review: ready.review.clone(),
        review_until: ready.review_until,
        request_id: ready.request_id.clone(),
    }
}

impl Chat {
    async fn chat_settings(&mut self, action: Action) -> Result<Report, String> {
        self.require(Capability::ReadConversation)?;
        if !self.enrolled_owner_candidate() {
            return Err(UNAVAILABLE.into());
        }
        let owner = self.chat_settings_owner()?;
        // A change never reaches another assistant or another server.
        let belongs = match &action {
            Action::Open => true,
            Action::Preview { owner: of, .. } => *of == owner,
            Action::Apply(ready) => ready.owner == owner,
        };
        if !belongs {
            return self.chat_settings_notice(
                "changed",
                self.label(
                    "uia_chat_settings.foreign",
                    "This change belongs to another UIA or to an older state of this one. Nothing was sent.",
                ),
            );
        }
        match action {
            Action::Open => self.chat_settings_open(owner).await,
            Action::Preview {
                expected, change, ..
            } => self.chat_settings_preview(owner, expected, change).await,
            Action::Apply(ready) => self.chat_settings_apply(*ready).await,
        }
    }

    /// The display name is left out, because a change of the name must not cut
    /// off a repetition.
    fn chat_settings_owner(&self) -> Result<String, String> {
        let row = self.selected()?;
        digest(&(
            "harw.cli.personal.chat-settings.v1",
            self.store.binding(),
            &row.instance,
            &row.definition,
            row.config_revision,
        ))
    }

    /// One exchange. It is never repeated here.
    async fn chat_settings_call(&self, action: Call) -> Result<Answer, String> {
        let grant = self.permissions.as_ref().ok_or(UNAVAILABLE)?.grant_revision;
        let writes = action.writes();
        self.verify().await?;
        let start = Instant::now();
        let deadline = self.valid_until.ok_or(CHANGED)?;
        if start >= deadline {
            return Err(CHANGED.into());
        }
        let call = self
            .client
            .chat_settings_if_current(&self.selection, grant, action, || {
                self.store.check().is_ok() && Instant::now() < deadline
            });
        let reply = match tokio::time::timeout_at(deadline.into(), call).await {
            Ok(Ok(reply)) => reply,
            Ok(Err(error)) if !writes => {
                return Ok(missing(&error).map_or(Answer::Lost, Answer::Missing));
            }
            _ => return Ok(Answer::Lost),
        };
        // The change is stored. No later check can make that uncertain again.
        let stored = matches!(reply.result, Outcome::Applied { .. });
        let current = stored
            || (self.verify().await.is_ok()
                && self.require_grant(reply.grant_revision).is_ok()
                && projection_deadline(start, reply.checked_at, reply.expires_at).is_ok());
        if current {
            Ok(Answer::Reply(Box::new(reply), start))
        } else if writes {
            Ok(Answer::Lost)
        } else {
            Err(CHANGED.into())
        }
    }

    fn chat_settings_report(&self, status: &str) -> Result<Report, String> {
        self.report(title(self.language), json!({ "status": status }))
    }

    /// The outcome of a change is shown even if the selection ended meanwhile.
    fn chat_settings_result(&self, status: &str) -> Report {
        self.chat_settings_report(status)
            .unwrap_or_else(|_| Report {
                view: View {
                    title: title(self.language).into(),
                    ..View::default()
                },
                json: json!({"version": 1, "data": {"status": status}}),
                cli_notes: Vec::new(),
            })
    }

    fn chat_settings_notice(&self, status: &str, text: &str) -> Result<Report, String> {
        let mut report = self.chat_settings_report(status)?;
        report.view.rows.push(text.to_owned());
        report.view.options.push(reload(self.language));
        Ok(report)
    }

    /// A withdrawn device grant looks the same, so the permissions are read
    /// first.
    async fn chat_settings_missing(&mut self, missing: Missing) -> Result<Report, String> {
        self.refresh(None).await?;
        self.require(Capability::ReadConversation)?;
        match missing {
            Missing::Right => self.chat_settings_notice(
                "no_access",
                self.label(
                    "uia_chat_settings.no_access",
                    "The server refused this request. The state may have changed, or this device is not an owner device.",
                ),
            ),
            Missing::Function => {
                let mut report = self.chat_settings_report("not_offered")?;
                let text = self.label(
                    "uia_chat_settings.not_offered",
                    "This server does not offer this function. It needs a newer harw version and a running gateway.",
                );
                report.view.rows.push(text.to_owned());
                Ok(report)
            }
        }
    }

    async fn chat_settings_open(&mut self, owner: String) -> Result<Report, String> {
        let answer = match self.chat_settings_call(Call::InspectAll {}).await? {
            // An older host refuses the form that names every tool class.
            // Neither read changes anything there.
            Answer::Lost => self.chat_settings_call(Call::Inspect {}).await?,
            answer => answer,
        };
        let (reply, start) = match answer {
            Answer::Reply(reply, start) => (*reply, start),
            Answer::Missing(missing) => return self.chat_settings_missing(missing).await,
            Answer::Lost => return Err(UNAVAILABLE.into()),
        };
        let until =
            projection_deadline(start, reply.checked_at, reply.expires_at).map_err(|_| CHANGED)?;
        self.valid_until = Some(self.valid_until.map_or(until, |lease| lease.min(until)));
        let mut report = self.report(
            title(self.language),
            json!({
                "status": "view",
                "settings_revision": reply.settings_revision, "writable": reply.writable,
                "checked_at": reply.checked_at, "expires_at": reply.expires_at,
                "result": reply.result,
            }),
        )?;
        let (rows, options) = page(self.language, &owner, &reply).ok_or(CHANGED)?;
        report.view.rows.extend(rows);
        // The limits have one place to change them, if this host offers it.
        if self.offers(&super::policy::SLOT) {
            report.view.options.push(OptionRow {
                label: self
                    .label("uia_chat_settings.policy", "Open the daily limits")
                    .into(),
                command: Command::Domain(Domain::Policy(policy::Action::Open)),
                confirmation: None,
            });
        }
        report.view.options.extend(options);
        Ok(report)
    }

    async fn chat_settings_preview(
        &mut self,
        owner: String,
        expected: u64,
        change: Change,
    ) -> Result<Report, String> {
        let language = self.language;
        let call = Call::Preview {
            expected,
            change: change.clone(),
        };
        let (reply, start) = match self.chat_settings_call(call).await? {
            Answer::Reply(reply, start) => (*reply, start),
            Answer::Missing(missing) => return self.chat_settings_missing(missing).await,
            Answer::Lost => {
                return self.chat_settings_notice(
                    "unavailable",
                    self.label(
                        "uia_chat_settings.unanswered",
                        "The server did not answer. Nothing was changed.",
                    ),
                );
            }
        };
        let Outcome::Review {
            review,
            review_until,
            invalidates,
        } = &reply.result
        else {
            return self.chat_settings_outcome(&reply.result);
        };
        let Ok(until) =
            projection_deadline(start, reply.checked_at, reply.expires_at.min(*review_until))
        else {
            return self.chat_settings_notice("expired", ended(language));
        };
        self.valid_until = Some(self.valid_until.map_or(until, |lease| lease.min(until)));
        let rows = review_rows(language, &change, *invalidates);
        let ready = Confirmed {
            owner,
            expected,
            change,
            review: review.clone(),
            review_until: *review_until,
            // Made once for this preview and never again.
            request_id: SessionId::new().as_str().to_owned(),
            grant: reply.grant_revision,
        };
        let mut report = self.chat_settings_report("review")?;
        report.view.options.push(OptionRow {
            confirmation: Some(rows.join("\n")),
            ..offer(
                tr_for(language, "uia_chat_settings.apply", "Save this change"),
                Action::Apply(Box::new(ready)),
            )
        });
        report.view.options.push(reload(language));
        report.view.rows.extend(rows);
        Ok(report)
    }

    async fn chat_settings_apply(&mut self, ready: Confirmed) -> Result<Report, String> {
        self.require_grant(ready.grant)?;
        let language = self.language;
        if Timestamp::now() >= ready.review_until {
            return self.chat_settings_notice("expired", ended(language));
        }
        let reply = match self.chat_settings_call(apply(&ready)).await? {
            Answer::Reply(reply, _) => *reply,
            Answer::Missing(_) | Answer::Lost => {
                let mut report = self.chat_settings_result("unconfirmed");
                let (rows, options) = unconfirmed(language, ready, Timestamp::now());
                report.view.rows.extend(rows);
                report.view.options.extend(options);
                return Ok(report);
            }
        };
        let Outcome::Applied {
            revision,
            receipt,
            replayed,
        } = &reply.result
        else {
            return self.chat_settings_outcome(&reply.result);
        };
        let (key, english) = if *replayed {
            (
                "uia_chat_settings.replayed",
                "This change was already saved as revision {revision}.",
            )
        } else {
            (
                "uia_chat_settings.applied",
                "The change was saved as revision {revision}.",
            )
        };
        let mut report = self.chat_settings_result("applied");
        report.view.rows.push(tr_args_for(
            language,
            key,
            english,
            &[("revision", &revision.to_string())],
        ));
        report.view.rows.push(tr_args_for(
            language,
            "uia_chat_settings.receipt",
            "Receipt: {receipt}",
            &[("receipt", &receipt.to_string())],
        ));
        report.view.options.push(reload(language));
        Ok(report)
    }

    /// Exactly what the host reports. Nothing was stored in all these cases.
    fn chat_settings_outcome(&self, result: &Outcome) -> Result<Report, String> {
        let language = self.language;
        let (status, text) = match result {
            Outcome::Conflict {} => (
                "conflict",
                tr_for(
                    language,
                    "uia_chat_settings.conflict",
                    "The settings have changed on the server. This change was not saved.",
                ),
            ),
            Outcome::Protected {} => ("protected", read_only(language)),
            Outcome::Unchanged {} => (
                "unchanged",
                tr_for(
                    language,
                    "uia_chat_settings.unchanged",
                    "This already applies. Nothing changes.",
                ),
            ),
            Outcome::Refused { reason } => ("refused", refusal(language, *reason)),
            Outcome::View { .. } | Outcome::Review { .. } | Outcome::Applied { .. } => {
                return Err(CHANGED.into());
            }
        };
        self.chat_settings_notice(status, text)
    }
}

fn read_only(language: UiLanguage) -> &'static str {
    tr_for(
        language,
        "uia_chat_settings.read_only",
        "This device can only read here. A change needs its right to choose an approved model. The owner approves it on the server.",
    )
}

fn ended(language: UiLanguage) -> &'static str {
    tr_for(
        language,
        "uia_chat_settings.ended",
        "The time for this confirmation is over. Nothing was sent now. If an earlier attempt was not confirmed, reload the settings first.",
    )
}

type Lines = (Vec<String>, Vec<OptionRow>);

/// The current settings and one row for each other value. A device without the
/// right sees no change at all.
fn page(language: UiLanguage, owner: &str, reply: &Reply) -> Option<Lines> {
    let Outcome::View {
        default_purpose,
        restriction,
        working_context,
        worker,
        reflection,
        choices,
        disclosures,
        budget: limits,
        tools,
    } = &reply.result
    else {
        return None;
    };
    let mut rows = budget(language, limits.as_deref());
    rows.extend([
        worker_line(language, worker),
        reflection_line(language, reflection),
        purpose_line(language, *default_purpose),
        restriction_line(language, *restriction),
        context_line(language, *working_context),
    ]);
    match tools {
        Some(tools) => rows.extend(
            tools
                .iter()
                .map(|tool| tool_line(language, tool.class, tool.enabled)),
        ),
        None => rows.push(tools_unknown(language).to_owned()),
    }
    if disclosures.is_empty() {
        rows.push(
            tr_for(
                language,
                "uia_chat_settings.no_disclosures",
                "No standing approvals",
            )
            .to_owned(),
        );
    }
    rows.extend(disclosures.iter().map(|row| disclosure(language, row)));
    let mut options = Vec::new();
    if reply.writable {
        let mut add = |label: String, change: Change| {
            options.push(offer(
                label,
                Action::Preview {
                    owner: owner.to_owned(),
                    expected: reply.settings_revision,
                    change,
                },
            ));
        };
        for route in other_routes(worker, choices) {
            add(worker_line(language, &route), Change::WorkerRoute { route });
        }
        for route in other_routes(reflection, choices) {
            add(
                reflection_line(language, &route),
                Change::ReflectionRoute { route },
            );
        }
        for purpose in std::iter::once(None).chain(PURPOSES.map(Some)) {
            if purpose != *default_purpose {
                add(
                    purpose_line(language, purpose),
                    Change::DefaultPurpose { purpose },
                );
            }
        }
        for value in std::iter::once(None).chain(RESTRICTIONS.map(Some)) {
            if value != *restriction {
                add(
                    restriction_line(language, value),
                    Change::Restriction { restriction: value },
                );
            }
        }
        // A missing approval is no switch.
        let switched = match working_context {
            AssistantWorkingContext::NotGranted => None,
            AssistantWorkingContext::Off => Some(AssistantWorkingContext::On),
            AssistantWorkingContext::On => Some(AssistantWorkingContext::Off),
        };
        if let Some(next) = switched {
            add(
                context_line(language, next),
                Change::WorkingContext {
                    enabled: next == AssistantWorkingContext::On,
                },
            );
        }
        for tool in tools.iter().flatten() {
            add(
                tool_line(language, tool.class, !tool.enabled),
                Change::Tool {
                    class: tool.class,
                    enabled: !tool.enabled,
                },
            );
        }
        for row in disclosures {
            add(
                tr_args_for(
                    language,
                    "uia_chat_settings.revoke",
                    "Revoke: {approval}",
                    &[("approval", &disclosure(language, row))],
                ),
                Change::RevokeDisclosure {
                    reference: row.reference,
                },
            );
        }
    } else {
        rows.push(read_only(language).to_owned());
    }
    options.push(reload(language));
    Some((rows, options))
}

fn other_routes<'a>(
    current: &'a Route,
    choices: &'a [AssistantModelChoice],
) -> impl Iterator<Item = Route> + 'a {
    std::iter::once(Route::FollowAssistant {})
        .chain(choices.iter().map(|choice| Route::Model {
            choice: choice.clone(),
        }))
        .filter(move |route| route != current)
}

fn review_rows(language: UiLanguage, change: &Change, invalidates: u16) -> Vec<String> {
    let mut rows = vec![match change {
        Change::DefaultPurpose { purpose } => purpose_line(language, *purpose),
        Change::Restriction { restriction } => restriction_line(language, *restriction),
        Change::WorkingContext { enabled } => context_line(
            language,
            if *enabled {
                AssistantWorkingContext::On
            } else {
                AssistantWorkingContext::Off
            },
        ),
        Change::Tool { class, enabled } => tool_line(language, *class, *enabled),
        Change::WorkerRoute { route } => worker_line(language, route),
        Change::ReflectionRoute { route } => reflection_line(language, route),
        Change::RevokeDisclosure { .. } => tr_for(
            language,
            "uia_chat_settings.revoke_note",
            "The approval ends for every later message. A time-limited approval with /persona is separate.",
        )
        .to_owned(),
    }];
    match change {
        Change::Tool { enabled: true, .. } => rows.push(tool_note(language).to_owned()),
        Change::WorkerRoute { .. } => rows.push(
            tr_for(
                language,
                "uia_chat_settings.worker_note",
                "Jobs which are already approved keep their model.",
            )
            .to_owned(),
        ),
        Change::ReflectionRoute { .. } => rows.push(
            tr_for(
                language,
                "uia_chat_settings.reflection_note",
                "The selected provider then receives the messages used for reflection.",
            )
            .to_owned(),
        ),
        _ => {}
    }
    if invalidates > 0 {
        rows.push(tr_args_for(
            language,
            "uia_chat_settings.invalidates",
            "Approvals that end with this change: {count}",
            &[("count", &invalidates.to_string())],
        ));
    }
    rows
}

/// A second attempt is the owner's decision and only possible in time.
fn unconfirmed(language: UiLanguage, ready: Confirmed, now: Timestamp) -> Lines {
    let rows = vec![
        tr_for(
            language,
            "uia_chat_settings.unconfirmed",
            "The change is not confirmed. It may already be saved.",
        )
        .to_owned(),
    ];
    let mut options = Vec::new();
    if now < ready.review_until {
        options.push(OptionRow {
            confirmation: Some(
                tr_for(
                    language,
                    "uia_chat_settings.again_confirm",
                    "Send exactly the same change once more? The server saves it only once.",
                )
                .into(),
            ),
            ..offer(
                tr_for(
                    language,
                    "uia_chat_settings.again",
                    "Send the same change again",
                ),
                Action::Apply(Box::new(ready)),
            )
        });
    }
    options.push(reload(language));
    (rows, options)
}

#[cfg(test)]
mod tests {
    use std::num::NonZeroU64;

    use harwness_sdk::AssistantTurnRestriction;

    use super::*;

    type TestResult = Result<(), Box<dyn std::error::Error>>;

    fn reply(writable: bool) -> serde_json::Result<Reply> {
        serde_json::from_value(json!({
            "instance": {
                "key": {
                    "scope": {"issuer":"hub","issuer_key_fingerprint":vec![1u8;32],
                              "tenant":"tenant","user_id":"member"},
                    "instance_id":"assistant-1"
                },
                "coordinator":{"node":"host","key_fingerprint":vec![2u8;32],"epoch":1}
            },
            "definition":{"id":"personal","revision":1,"digest":"ab".repeat(32)},
            "config_revision":5, "grant_revision":2, "settings_revision":3,
            "checked_at":"2026-01-02T10:00:00Z", "expires_at":"2026-01-02T10:01:30Z",
            "writable":writable,
            "result":{
                "kind":"view","restriction":"no_tools","working_context":"not_granted",
                "worker":{"kind":"follow_assistant"},
                "reflection":{"kind":"model","choice":{"provider":"p","model":"b"}},
                "choices":[{"provider":"p","model":"a"},{"provider":"p","model":"b"}],
                "disclosures":[{"kind":"persona","reference":"a1".repeat(32),
                                "purposes":["converse"],"current":true}]
            }
        }))
    }

    #[test]
    fn a_device_without_the_right_gets_no_change() -> TestResult {
        let (rows, options) =
            page(UiLanguage::English, "owner", &reply(false)?).ok_or("no page")?;
        assert_eq!(options.len(), 1);
        assert!(rows.iter().any(|row| row.contains("only read here")));
        assert!(
            rows.iter()
                .any(|row| row == "Model for newly approved jobs: Same as the assistant")
        );
        Ok(())
    }

    #[test]
    fn each_offered_change_names_the_shown_revision() -> TestResult {
        let (_, options) = page(UiLanguage::English, "owner", &reply(true)?).ok_or("no page")?;
        let mut changes = Vec::new();
        for option in &options {
            if let Command::Domain(Domain::ChatSettings(Action::Preview {
                owner,
                expected,
                change,
            })) = &option.command
            {
                assert_eq!((owner.as_str(), *expected), ("owner", 3));
                changes.push(change);
            }
        }
        // Two other worker routes, two for reflection, five purposes, three
        // restrictions and one revocation. No working context is offered.
        assert_eq!(changes.len(), 13);
        assert!(
            !changes
                .iter()
                .any(|change| matches!(change, Change::WorkingContext { .. }))
        );
        assert!(changes.iter().any(|change| matches!(
            change,
            Change::RevokeDisclosure { reference } if reference.to_string() == "a1".repeat(32)
        )));
        Ok(())
    }

    #[test]
    fn a_lost_answer_repeats_exactly_the_same_request_in_time() -> TestResult {
        let ready = Confirmed {
            owner: "owner".into(),
            expected: 3,
            change: Change::Restriction {
                restriction: Some(AssistantTurnRestriction::ReadOnly),
            },
            review: "cd".repeat(32),
            review_until: "2026-01-02T10:01:30Z".parse()?,
            request_id: "request-1".into(),
            grant: NonZeroU64::MIN,
        };
        let sent = apply(&ready);
        let (_, options) = unconfirmed(
            UiLanguage::English,
            ready.clone(),
            "2026-01-02T10:01:00Z".parse()?,
        );
        let Command::Domain(Domain::ChatSettings(Action::Apply(again))) = &options[0].command
        else {
            return Err("expected the same change".into());
        };
        assert!(apply(again) == sent);
        let (_, late) = unconfirmed(UiLanguage::English, ready, "2026-01-02T10:01:30Z".parse()?);
        assert_eq!(late.len(), 1);
        Ok(())
    }

    #[test]
    fn a_review_says_what_ends() {
        let route = Route::FollowAssistant {};
        let rows = review_rows(UiLanguage::English, &Change::ReflectionRoute { route }, 2);
        assert_eq!(rows.len(), 3);
        assert!(rows[2].ends_with(": 2"));
        let route = Route::FollowAssistant {};
        let rows = review_rows(UiLanguage::English, &Change::WorkerRoute { route }, 0);
        assert!(rows.iter().any(|row| row.contains("already approved")));
        assert_eq!(rows.len(), 2);
    }
}
