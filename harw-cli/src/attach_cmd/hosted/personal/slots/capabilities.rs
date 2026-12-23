//! Tools and abilities of the selected assistant. Read only: no row starts,
//! grants or enables a tool, and a listed tool is not a tested one. No tool
//! name or ID reaches a log.

use std::time::{Duration, Instant};

use harw_config::UiLanguage;
use harw_tui::hosted::personal::slots::{
    Domain,
    capabilities::{self as text, Action},
};
use harwness_sdk::{
    AssistantCapabilitiesAction, AssistantCapabilitiesReply, AssistantCapabilitiesRequest,
    AssistantCapabilitiesResult, AssistantCapabilitySurface, RemoteConnectErrorKind,
    RemoteConnectStage, RolloverFailure, SdkError,
};
use serde_json::json;

use super::super::{
    CHANGED, Capability, Chat, Command, OptionRow, Report, UNAVAILABLE, projection_deadline,
};
use super::{Handled, Slot};

/// The list is optional. A slow answer must not hold back the conversation.
const PROBE_TIMEOUT: Duration = Duration::from_secs(5);

/// The entry appears only after the host has answered once.
pub(super) const SLOT: Slot<Action> = Slot {
    available: |chat| chat.enrolled_owner_candidate() && chat.capabilities.offered == Some(true),
    menu: true,
    run,
    ..Slot::HIDDEN
};

fn run<'a>(chat: &'a mut Chat, action: Action) -> Handled<'a> {
    Box::pin(chat.assistant_capabilities_run(action))
}

/// Belongs to one selection and ends with it.
#[derive(Default)]
pub(in super::super) struct State {
    /// None: not known, which keeps the entry hidden.
    offered: Option<bool>,
    asked: bool,
}

enum Answer {
    Reply(Box<AssistantCapabilitiesReply>, Instant),
    /// The function is not installed on the host.
    Missing,
}

/// Only the refusal of the session itself means a missing function.
fn missing_function(error: &SdkError) -> bool {
    matches!(
        error,
        SdkError::RemoteConnect(error) | SdkError::Rollover(RolloverFailure::Connect(error))
            if error.stage() == RemoteConnectStage::SessionHello
                && matches!(
                    error.kind(),
                    RemoteConnectErrorKind::AuthorityDenied
                        | RemoteConnectErrorKind::UnsupportedRoute
                        | RemoteConnectErrorKind::Protocol
                )
    )
}

fn inspect(surface: AssistantCapabilitySurface) -> AssistantCapabilitiesAction {
    AssistantCapabilitiesAction::Inspect {
        surface,
        offset: 0,
        inventory: None,
    }
}

fn offer(label: &str, action: Action) -> OptionRow {
    OptionRow {
        label: label.to_owned(),
        command: Command::Domain(Domain::Capabilities(action)),
        confirmation: None,
    }
}

type Lines = (Vec<String>, Vec<OptionRow>);

/// The page of one reply. `surface` and `offset` are the requested ones.
fn view(
    language: UiLanguage,
    surface: AssistantCapabilitySurface,
    offset: u16,
    result: &AssistantCapabilitiesResult,
) -> Lines {
    match result {
        AssistantCapabilitiesResult::View {
            surface: shown,
            rows,
            next_offset,
            inventory,
            parity,
        } => {
            let lines = text::page(
                language,
                *shown,
                offset,
                rows,
                next_offset.is_some(),
                parity.as_ref(),
            );
            let mut options = Vec::new();
            if let Some(next) = next_offset {
                options.push(offer(
                    text::more(language),
                    Action::Page {
                        surface: *shown,
                        offset: *next,
                        inventory: Some(*inventory),
                    },
                ));
            }
            let other = match shown {
                AssistantCapabilitySurface::Conversation => AssistantCapabilitySurface::Work,
                AssistantCapabilitySurface::Work => AssistantCapabilitySurface::Conversation,
            };
            options.push(offer(
                text::surface_choice(language, other),
                Action::Page {
                    surface: other,
                    offset: 0,
                    inventory: None,
                },
            ));
            (lines, options)
        }
        AssistantCapabilitiesResult::Changed {} => (
            vec![text::changed(language).to_owned()],
            vec![offer(
                text::again(language),
                Action::Page {
                    surface,
                    offset: 0,
                    inventory: None,
                },
            )],
        ),
    }
}

impl Chat {
    /// Best effort, once for each selection. Without a clear answer the entry
    /// stays hidden.
    pub(in super::super) async fn assistant_capabilities_probe(&mut self) {
        if self.capabilities.asked
            || !self.enrolled_owner_candidate()
            || self.require(Capability::ReadConversation).is_err()
        {
            return;
        }
        self.capabilities.asked = true;
        let first = inspect(AssistantCapabilitySurface::Conversation);
        let call = self.assistant_capabilities_call(first);
        let answer = tokio::time::timeout(PROBE_TIMEOUT, call).await;
        self.capabilities.offered = match answer {
            Ok(Ok(Answer::Reply(..))) => Some(true),
            Ok(Ok(Answer::Missing)) => Some(false),
            Ok(Err(_)) | Err(_) => None,
        };
    }

    /// One exchange. It is never repeated here.
    async fn assistant_capabilities_call(
        &self,
        action: AssistantCapabilitiesAction,
    ) -> Result<Answer, String> {
        let selected = self.require(Capability::ReadConversation)?;
        if !self.enrolled_owner_candidate() {
            return Err(UNAVAILABLE.into());
        }
        let grant = self.permissions.as_ref().ok_or(UNAVAILABLE)?.grant_revision;
        let request = AssistantCapabilitiesRequest {
            instance: selected.instance.clone(),
            definition: selected.definition.clone(),
            config_revision: selected.config_revision,
            grant_revision: grant,
            action,
        };
        request.validate().map_err(|_| CHANGED)?;
        self.verify().await?;
        let start = Instant::now();
        let deadline = self.valid_until.ok_or(CHANGED)?;
        let call = self.client.capabilities_if_current(
            &self.selection,
            grant,
            request.action.clone(),
            || self.store.check().is_ok() && Instant::now() < deadline,
        );
        let reply = match tokio::time::timeout_at(deadline.into(), call)
            .await
            .map_err(|_| UNAVAILABLE)?
        {
            Ok(reply) => reply,
            Err(error) if missing_function(&error) => return Ok(Answer::Missing),
            Err(_) => return Err(UNAVAILABLE.into()),
        };
        self.verify().await?;
        self.require_grant(reply.grant_revision)?;
        reply.validate_for(&request).map_err(|_| CHANGED)?;
        let until = projection_deadline(start, reply.checked_at, reply.expires_at)?;
        Ok(Answer::Reply(Box::new(reply), until))
    }

    async fn assistant_capabilities_run(&mut self, action: Action) -> Result<Report, String> {
        let (surface, offset, inventory) = match action {
            Action::Open => (AssistantCapabilitySurface::Conversation, 0, None),
            Action::Page {
                surface,
                offset,
                inventory,
            } => (surface, offset, inventory),
        };
        let call = AssistantCapabilitiesAction::Inspect {
            surface,
            offset,
            inventory,
        };
        let (reply, until) = match self.assistant_capabilities_call(call).await? {
            Answer::Reply(reply, until) => (reply, until),
            // An error would drop the selection, although the chat still works.
            Answer::Missing => {
                self.capabilities.offered = Some(false);
                let mut report = self.report(
                    text::title(self.language),
                    json!({ "status": "not_offered" }),
                )?;
                report
                    .view
                    .rows
                    .push(text::not_offered(self.language).to_owned());
                return Ok(report);
            }
        };
        self.valid_until = Some(self.valid_until.ok_or(CHANGED)?.min(until));
        let data = match &reply.result {
            AssistantCapabilitiesResult::View {
                surface,
                rows,
                next_offset,
                parity,
                ..
            } => json!({
                "surface": surface, "offset": offset, "rows": rows,
                // Null means unknown, which is not zero.
                "next_offset": next_offset, "parity": parity,
                "checked_at": reply.checked_at, "expires_at": reply.expires_at,
            }),
            AssistantCapabilitiesResult::Changed {} => json!({ "status": "changed" }),
        };
        let (rows, options) = view(self.language, surface, offset, &reply.result);
        let mut report = self.report(text::title(self.language), data)?;
        report.view.rows.extend(rows);
        report.view.options.extend(options);
        Ok(report)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use harw_types::ContentDigest;
    use harwness_sdk::RemoteCallErrorKind;

    const ENGLISH: UiLanguage = UiLanguage::English;

    fn page(next_offset: Option<u16>) -> AssistantCapabilitiesResult {
        AssistantCapabilitiesResult::View {
            surface: AssistantCapabilitySurface::Work,
            rows: Vec::new(),
            next_offset,
            inventory: ContentDigest::of(b"inventory"),
            parity: None,
        }
    }

    fn actions(result: &AssistantCapabilitiesResult) -> Vec<Action> {
        let surface = AssistantCapabilitySurface::Work;
        let (_, options) = view(ENGLISH, surface, 0, result);
        options
            .into_iter()
            .filter_map(|row| match row.command {
                Command::Domain(Domain::Capabilities(action)) if row.confirmation.is_none() => {
                    Some(action)
                }
                _ => None,
            })
            .collect()
    }

    #[test]
    fn a_next_page_stays_with_its_inventory_and_surface() {
        let actions = actions(&page(Some(100)));
        assert_eq!(actions.len(), 2);
        assert!(matches!(
            actions.first(),
            Some(Action::Page {
                surface: AssistantCapabilitySurface::Work,
                offset: 100,
                inventory: Some(inventory),
            }) if *inventory == ContentDigest::of(b"inventory")
        ));
    }

    #[test]
    fn the_last_page_offers_only_the_other_surface() {
        assert!(matches!(
            actions(&page(None)).as_slice(),
            [Action::Page {
                surface: AssistantCapabilitySurface::Conversation,
                offset: 0,
                inventory: None,
            }]
        ));
    }

    #[test]
    fn a_changed_list_starts_again_at_its_first_page() {
        assert!(matches!(
            actions(&AssistantCapabilitiesResult::Changed {}).as_slice(),
            [Action::Page {
                surface: AssistantCapabilitySurface::Work,
                offset: 0,
                inventory: None,
            }]
        ));
    }

    #[test]
    fn a_refused_call_is_no_missing_function() {
        let refused = SdkError::RemoteCall(RemoteCallErrorKind::AuthorityDenied);
        assert!(!missing_function(&refused));
    }

    #[test]
    fn an_unknown_host_stays_unknown() {
        assert_eq!(State::default().offered, None);
    }
}
