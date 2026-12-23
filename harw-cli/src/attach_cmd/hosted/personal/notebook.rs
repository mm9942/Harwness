//! Human-operated, uncached private notebook views. A fresh device grant,
//! reviewed share generation and owner-authorized visit are all independent
//! of the foreground conversation and its processor.

pub(super) mod arguments;
mod display;
mod full;
mod links;
pub(super) mod review;
mod runs;
mod suggestion;

use std::time::Instant;

use harw_tui::hosted::personal::NotebookCommand;
use harwness_sdk::{
    AssistantWorkbenchAction as Action, AssistantWorkbenchReply as Reply, AssistantWorkbenchRequest,
};
use serde_json::json;

use super::{CHANGED, Capability, Chat, Report, UNAVAILABLE, digest};
pub(super) use arguments::Arguments;
use review::{Review, Scope};

enum Approval<'a> {
    /// The editor already displayed this exact mutation and required Y.
    Interactive,
    /// CLI mutations require a separate preview of the same input bytes.
    Cli(Option<&'a str>),
    /// Exact complete conversation item and authenticated suggestion preview.
    Suggestion(&'a str),
}

fn unpack(command: NotebookCommand) -> Result<(Action, Option<String>), String> {
    let pair = match command {
        NotebookCommand::List {
            query,
            archived,
            offset,
            review,
        } => {
            if offset > 0 && review.is_none() {
                return Err(CHANGED.into());
            }
            (
                Action::List {
                    query: query.as_str().to_owned(),
                    archived,
                    offset,
                },
                review,
            )
        }
        NotebookCommand::Get { id, review } => (Action::Get { id }, review),
        NotebookCommand::Scheduled { offset, review } => {
            if offset > 0 && review.is_none() {
                return Err(CHANGED.into());
            }
            (Action::Scheduled { offset }, review)
        }
        NotebookCommand::Save {
            id,
            expected,
            text,
            review,
        } => (
            Action::Save {
                id,
                expected,
                text: text.as_str().to_owned(),
            },
            Some(review),
        ),
        NotebookCommand::Delete {
            id,
            expected,
            review,
        } => (Action::Delete { id, expected }, Some(review)),
        // The complete notebook and the runs have their own routes and never
        // this one.
        NotebookCommand::Full(_)
        | NotebookCommand::Runs { .. }
        | NotebookCommand::SaveRun { .. } => return Err(CHANGED.into()),
    };
    Ok(pair)
}

impl Chat {
    pub(super) async fn notebook_cli(&mut self, arguments: Arguments) -> Result<Report, String> {
        match arguments.request()? {
            arguments::Request::Command(command, confirmation) => {
                self.notebook_route(command, Approval::Cli(confirmation.as_deref()))
                    .await
            }
            arguments::Request::Change(input) => self.full_change(input).await,
        }
    }

    pub(super) async fn notebook(&mut self, command: NotebookCommand) -> Result<Report, String> {
        self.notebook_route(command, Approval::Interactive).await
    }

    /// Only a first read without a review tries the complete notebook and may
    /// continue with the first version. Every review value stays on the route
    /// that issued it.
    async fn notebook_route(
        &mut self,
        command: NotebookCommand,
        approval: Approval<'_>,
    ) -> Result<Report, String> {
        let first = match &command {
            NotebookCommand::Full(_) => None,
            NotebookCommand::List {
                query,
                archived,
                offset: 0,
                review: None,
            } => {
                self.full_first(query.as_str().to_owned(), *archived, None)
                    .await?
            }
            NotebookCommand::Get { id, review: None } => {
                self.full_first(String::new(), true, Some(id.clone()))
                    .await?
            }
            _ => None,
        };
        match (first, command) {
            (Some(report), _) => Ok(report),
            (None, NotebookCommand::Full(command)) => self.full_note(command).await,
            (
                None,
                NotebookCommand::Runs {
                    schedule,
                    after,
                    review,
                },
            ) => self.runs_page(schedule, after, review).await,
            (
                None,
                NotebookCommand::SaveRun {
                    schedule,
                    run,
                    review,
                },
            ) => self.runs_save(schedule, run, review).await,
            (None, command) => self.notebook_call(command, approval).await,
        }
    }

    async fn notebook_call(
        &mut self,
        command: NotebookCommand,
        approval: Approval<'_>,
    ) -> Result<Report, String> {
        let presentation = self.require(Capability::ReadConversation)?;
        if !self.enrolled_owner_candidate() {
            return Err(UNAVAILABLE.into());
        }
        let (action, token) = unpack(command)?;
        let authority = self.permissions.as_ref().ok_or(UNAVAILABLE)?;
        let grant = authority.grant_revision;
        let context = review::context(self, authority)?;
        let reviewed = token
            .as_deref()
            .map(|token| {
                Review::verify(
                    token,
                    &context,
                    match &approval {
                        Approval::Suggestion(binding)
                            if matches!(action, Action::Save { expected: 0, .. }) =>
                        {
                            Scope::SuggestionApproval(binding)
                        }
                        Approval::Suggestion(_) => return Err(CHANGED.into()),
                        _ => Scope::for_action(&action),
                    },
                    authority.checked_at,
                    self.permission_start.ok_or(CHANGED)?,
                )
            })
            .transpose()?;
        let sharing = reviewed.map(|(sharing, _)| sharing);
        let grant_deadline = self.valid_until.ok_or(CHANGED)?;
        let deadline = reviewed.map_or(grant_deadline, |(_, until)| until.min(grant_deadline));
        let request = AssistantWorkbenchRequest {
            instance: presentation.instance.clone(),
            definition: presentation.definition.clone(),
            config_revision: presentation.config_revision,
            grant_revision: grant,
            sharing_revision: sharing,
            action,
        };
        request.validate().map_err(|_|self.label("personal.notes_invalid","Check the ID and text. Start the ID with a letter or digit. Maximum text size 16,384 bytes."))?;
        let writes = request.action.writes();
        if writes && let Approval::Cli(confirmation) = approval {
            let confirmation_digest =
                digest(&("harw.cli.notebook.confirm/v1", &context, &token, &request))?;
            match confirmation {
                None => {
                    let mut report = self.report(
                        self.label("personal.notes_preview", "Review note change"),
                        json!({
                            "state":"preview", "action":request.action,
                            "grant_revision":grant,"sharing_revision":sharing,
                            "confirmation":confirmation_digest,
                        }),
                    )?;
                    report
                        .view
                        .rows
                        .push(serde_json::to_string(&request.action).map_err(|_| CHANGED)?);
                    report.cli_notes.push(format!("Nach Prüfung mit --confirm {confirmation_digest} und denselben Daten bestätigen."));
                    report.view.valid_until = Some(deadline);
                    return Ok(report);
                }
                Some(token) if token != confirmation_digest => return Err(CHANGED.into()),
                Some(_) => {}
            }
        }
        self.verify().await?;
        self.require_grant(grant)?;
        let start = Instant::now();
        if start >= deadline {
            return Err(CHANGED.into());
        }
        let failure = if writes {
            self.label(
                "personal.notes_lost",
                "Change unconfirmed. Reopen the notebook and check the same ID before retrying.",
            )
        } else {
            UNAVAILABLE
        };
        let call = self.client.workbench_if_current(
            &self.selection,
            grant,
            sharing,
            request.action.clone(),
            || self.store.check().is_ok() && Instant::now() < deadline,
        );
        let reply = tokio::time::timeout_at(deadline.into(), call)
            .await
            .map_err(|_| failure)?
            .map_err(|_| failure)?;
        self.verify().await.map_err(|_| failure)?;
        self.require_grant(grant).map_err(|_| failure)?;
        if Instant::now() >= deadline {
            return Err(failure.into());
        }
        reply.validate_for(&request).map_err(|_| failure)?;
        let review = Review::new(&reply)?;
        let expiry = review.deadline(start).map_err(|_| failure)?;
        self.valid_until = Some(self.valid_until.map_or(expiry, |other| other.min(expiry)));
        self.notebook_report(&request.action, &reply, &context, review)
    }
}
