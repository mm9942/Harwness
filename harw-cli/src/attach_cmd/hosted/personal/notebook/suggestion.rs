//! One explicit, complete item may be proposed as a private note. The
//! suggestion is never parsed as a command, model input, or timer. Recheck
//! the original message and approved target before the create-only CAS.
use super::super::{Capability, Command, OptionRow, Snapshot};
use super::{
    Action, Approval, CHANGED, Chat, NotebookCommand, Report, Review, Scope, UNAVAILABLE, digest,
    review,
};
use harw_protocol::uia::{AssistantHistoryMessage, AssistantHistoryPage, AssistantWorkbenchResult};
use harwness_sdk::AssistantNoteSuggestion;
use serde_json::json;
use std::time::Instant;
use zeroize::Zeroizing;

struct Source {
    current: Snapshot,
    page: AssistantHistoryPage,
    suggestion: AssistantNoteSuggestion,
    binding: String,
}

impl Source {
    fn new(current: Snapshot, message: &AssistantHistoryMessage) -> Result<Self, String> {
        let page = AssistantHistoryPage {
            instance: current.instance.clone(),
            config_revision: current.config_revision,
            messages: vec![message.clone()],
            next: None,
            submit_proof: None,
        };
        let suggestion =
            AssistantNoteSuggestion::from_visible(&current, &page, message.id.as_str())
                .map_err(|_| CHANGED)?;
        let binding = digest(&("harw.cli.notebook.item/v1", message, suggestion.id()))?;
        Ok(Self {
            current,
            page,
            suggestion,
            binding,
        })
    }
}

impl Chat {
    fn suggestion_source(&self, message: &AssistantHistoryMessage) -> Result<Source, String> {
        if !self.enrolled_owner_candidate() {
            return Err(UNAVAILABLE.into());
        }
        let mut current = self.require(Capability::ReadConversation)?.clone();
        self.require(Capability::SendMessage)?;
        let permissions = self.permissions.as_ref().ok_or(UNAVAILABLE)?;
        // Discover/Read are observed by the read-only presentation. The
        // live permissions visit independently supplies current Send.
        permissions.operator_routes(&current).map_err(|_| CHANGED)?;
        current.capabilities.clone_from(&permissions.capabilities);
        Source::new(current, message)
    }

    pub(in super::super) fn note_pick(
        &self,
        message: &AssistantHistoryMessage,
    ) -> Result<String, String> {
        let source = self.suggestion_source(message)?;
        let rights = self.permissions.as_ref().ok_or(UNAVAILABLE)?;
        let context = review::context(self, rights)?;
        Review::at(rights.grant_revision, rights.checked_at, rights.expires_at)?
            .token(&context, Scope::Suggestion(&source.binding))
    }

    pub(in super::super) async fn suggest_note(
        &mut self,
        item: String,
        pick: String,
        confirm: Option<String>,
    ) -> Result<Report, String> {
        if !self.enrolled_owner_candidate()
            || pick.len() > 192
            || item.is_empty()
            || item.len() > 128
        {
            return Err(CHANGED.into());
        }
        // Re-open this exact ID under a fresh history carrier. Never ask for
        // another fragment or join separately rendered parts of a long reply.
        let visible_page = self.history(None, Some(&item), None).await?;
        let visit = self.history.take().ok_or(CHANGED)?;
        let [message] = visit.latest() else {
            return Err(CHANGED.into());
        };
        if message.id.as_str() != item || message.truncated || !visit.complete_item() {
            return Err(CHANGED.into());
        }
        let source = self.suggestion_source(message)?;
        drop(visit);
        drop(visible_page);
        let rights = self.permissions.as_ref().ok_or(UNAVAILABLE)?;
        let context = review::context(self, rights)?;
        let (grant, deadline) = Review::verify(
            &pick,
            &context,
            Scope::Suggestion(&source.binding),
            rights.checked_at,
            self.permission_start.ok_or(CHANGED)?,
        )?;
        self.require_grant(grant)?;
        self.valid_until = Some(self.valid_until.ok_or(CHANGED)?.min(deadline));
        let binding = digest(&("harw.cli.notebook.suggestion/v1", &source.binding, &pick))?;
        if let Some(token) = confirm {
            let Action::Save {
                id,
                expected: 0,
                text,
            } = source
                .suggestion
                .into_save(&source.current, &source.page)
                .map_err(|_| CHANGED)?
            else {
                return Err(CHANGED.into());
            };
            return self
                .notebook_call(
                    NotebookCommand::Save {
                        id,
                        expected: 0,
                        text: Zeroizing::new(text),
                        review: token,
                    },
                    Approval::Suggestion(&binding),
                )
                .await;
        }
        let id = source.suggestion.id();
        let body = source.suggestion.text();
        let start = Instant::now();
        if start >= deadline {
            return Err(CHANGED.into());
        }
        self.verify().await?;
        let call = self.client.workbench_if_current(
            &self.selection,
            grant,
            None,
            Action::List {
                query: id.to_owned(),
                archived: true,
                offset: 0,
            },
            || self.store.check().is_ok() && Instant::now() < deadline,
        );
        let reply = tokio::time::timeout_at(deadline.into(), call)
            .await
            .map_err(|_| CHANGED)?
            .map_err(|_| UNAVAILABLE)?;
        self.verify().await?;
        self.require_grant(reply.grant_revision)?;
        let AssistantWorkbenchResult::Notes {
            rows,
            next_offset: None,
        } = &reply.result
        else {
            return Err(CHANGED.into());
        };
        if !reply.writable || rows.iter().any(|row| row.id == id) {
            return Err(self
                .label(
                    "personal.review_denied",
                    "Protected · Local owner review required",
                )
                .into());
        }
        let review = Review::new(&reply)?;
        self.valid_until = Some(
            deadline
                .min(review.deadline(start)?)
                .min(self.valid_until.ok_or(CHANGED)?),
        );
        let token = review.token(&context, Scope::SuggestionApproval(&binding))?;
        let save = self.label(
            "personal.suggestion_save",
            "Save this message as a new private note",
        );
        let mut report = self.report(
            save,
            json!({
                "state":"preview","item":item,"id":id,"text":body,"expected":0,
                "grant_revision":grant,"sharing_revision":reply.sharing_revision,
                "confirmation":token,
            }),
        )?;
        let visible = body.replace('\\', "\\\\").replace('\t', "\\t");
        report.view.rows.extend([id.to_owned(), visible.clone()]);
        report.cli_notes.push(format!(
            "Nach Prüfung · suggest-note --item {item} --review {pick} --confirm {token}"
        ));
        report.view.options.push(OptionRow {
            label: save.into(),
            confirmation: Some(format!("{id}\n\n{visible}\n\n{save}?")),
            command: Command::SuggestNote {
                item,
                review: pick,
                confirm: Some(token),
            },
        });
        Ok(report)
    }
}

#[cfg(test)]
mod tests {
    use super::super::super::tests::row;
    use super::*;
    use serde_json::json;
    #[test]
    fn only_a_complete_exact_turn_can_offer_a_create_only_suggestion()
    -> Result<(), Box<dyn std::error::Error>> {
        let mut target = row("sol")?;
        let mut message: AssistantHistoryMessage = serde_json::from_value(
            json!({"id":"00000000-0000-4000-8000-000000000001","role":"assistant","text":"This is a visible suggestion.","truncated":false}),
        )?;
        assert!(Source::new(target.clone(), &message).is_err());
        target.capabilities.push(Capability::SendMessage);
        let first = Source::new(target.clone(), &message)?;
        let original_id = first.suggestion.id().to_owned();
        let original = first.binding.clone();
        let action = first.suggestion.into_save(&first.current, &first.page)?;
        assert!(
            matches!(action,Action::Save{id,expected:0,text} if id==original_id && text==message.text)
        );
        message.text.push('!');
        let changed = Source::new(target.clone(), &message)?;
        assert_ne!(original, changed.binding);
        assert_eq!(original_id, changed.suggestion.id());
        message.truncated = true;
        assert!(Source::new(target, &message).is_err());
        Ok(())
    }
}
