//! Explicit conversion of one previously displayed turn into an owner note.
//! The client can never set its ID or provide text to the confirmation.
use harw_protocol::uia::AssistantNoteSuggestion;
use harw_tui::hosted::HostedConnector as _;

use super::*;

pub(super) struct Offer {
    head: String,
    turn: String,
    handle: String,
    version: blake3::Hash,
    grant: NonZeroU64,
}

pub(super) struct Draft {
    offer: Offer,
    note: AssistantNoteSuggestion,
}

impl Session {
    pub(super) async fn suggest(
        &self,
        book: &mut Notebook,
        command: Op,
        home: &Path,
        permissions: &AssistantPermissionsReply,
    ) -> Result<Plan> {
        let start = Instant::now();
        let prior = book.suggested.take();
        let (head, turn, expected, until) = match command {
            Op::Suggest { head, turn } => {
                *book = Notebook::default();
                (head, turn, None, start + LEASE)
            }
            Op::ConfirmSuggestion { review } => {
                let prior = prior
                    .filter(|row| row.handle == review && row.grant == permissions.grant_revision)
                    .ok_or(Failure::Review)?;
                let share = book
                    .share
                    .as_ref()
                    .filter(|row| row.writable && row.until > start)
                    .ok_or(Failure::Review)?;
                (prior.head, prior.turn, Some(prior.version), share.until)
            }
            _ => return Err(Failure::Invalid),
        };
        let current = || {
            self.source.verify().is_ok()
                && self.binding.current(home)
                && self.expires > Instant::now()
                && until > Instant::now()
                && self
                    .grant_until
                    .is_some_and(|deadline| deadline > Instant::now())
        };
        if !current() {
            return Err(Failure::Review);
        }
        let mut view = self
            .selection
            .presentation()
            .ok_or(Failure::Changed)?
            .clone();
        if view.instance != permissions.instance
            || view.definition != permissions.definition
            || view.config_revision != permissions.config_revision
        {
            return Err(Failure::Changed);
        }
        // The public presentation is deliberately restricted to discovery
        // and reading. Only the authenticated permissions reply adds Send.
        view.capabilities.clone_from(&permissions.capabilities);
        let page = self
            .chat
            .displayed_page(&self.client, &self.selection, &head, &turn, current)
            .await?;
        let note = AssistantNoteSuggestion::from_visible(&view, &page, &turn)
            .map_err(|_| Failure::Review)?;
        let version = stamp(&(
            "web/suggested-note/v1",
            &self.binding,
            &self.selected,
            &permissions.instance,
            &permissions.definition,
            permissions.config_revision,
            permissions.grant_revision,
            &head,
            &turn,
            note.id(),
            note.text(),
        ))?;
        if let Some(expected) = expected {
            if version != expected || !current() {
                return Err(Failure::Review);
            }
            let action = note.into_save(&view, &page).map_err(|_| Failure::Review)?;
            if !matches!(action, Action::Save { expected: 0, .. }) {
                return Err(Failure::Review);
            }
            return Ok(Plan {
                action,
                step: Step::Confirm,
            });
        }
        let action = Action::List {
            query: note.id().to_owned(),
            archived: true,
            offset: 0,
        };
        let offer = Offer {
            head,
            turn,
            version,
            handle: token()?,
            grant: permissions.grant_revision,
        };
        Ok(Plan {
            action,
            step: Step::Suggest(Draft { offer, note }),
        })
    }
}

impl Notebook {
    pub(super) fn preview_suggestion(&mut self, result: Outcome, draft: Draft) -> Result<Value> {
        let Outcome::Notes { rows, next_offset } = result else {
            return Err(Failure::Changed);
        };
        if !self
            .share
            .as_ref()
            .is_some_and(|share| share.writable && share.until > Instant::now())
        {
            return Ok(json!({"status":"unavailable"}));
        }
        if next_offset.is_some() || rows.iter().any(|row| row.id == draft.note.id()) {
            return Ok(json!({"status":"changed"}));
        }
        let data = json!({"status":"suggestion","review":draft.offer.handle,"turn":draft.note.item_id(),
            "id":draft.note.id(),"text":draft.note.text()});
        self.suggested = Some(draft.offer);
        Ok(data)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use harw_protocol::uia::{AssistantHistoryMessage, AssistantHistoryPage, AssistantHistoryRole};

    fn draft() -> Result<Draft> {
        let view: Snapshot = serde_json::from_value(json!({
            "instance": {
                "key":{"scope":{"issuer":"issuer", "issuer_key_fingerprint":vec![1_u8;32],
                    "tenant":"tenant","user_id":"user"},"instance_id":"assistant"},
                "coordinator":{"node":"issuer","key_fingerprint":vec![1_u8;32],"epoch":1}
            },
            "display_name":"Assistant","config_revision":1,
            "definition":{"id":"definition","revision":1,"digest":"ab".repeat(32)},
            "availability":"available","last_verified_unix":1,
            "capabilities":["discover","read_conversation","send_message"]
        }))
        .map_err(|_| Failure::Invalid)?;
        let page = AssistantHistoryPage {
            instance: view.instance.clone(),
            config_revision: view.config_revision,
            messages: vec![AssistantHistoryMessage {
                id: harw_types::ItemId::from_str("visible"),
                role: AssistantHistoryRole::Assistant,
                text: "Literal <input> from a visible turn".into(),
                truncated: false,
            }],
            next: None,
            submit_proof: None,
        };
        let note = AssistantNoteSuggestion::from_visible(&view, &page, "visible")
            .map_err(|_| Failure::Invalid)?;
        Ok(Draft {
            note,
            offer: Offer {
                head: "head".into(),
                turn: "visible".into(),
                handle: "once".into(),
                version: blake3::hash(b"version"),
                grant: NonZeroU64::MIN,
            },
        })
    }

    fn notebook(writable: bool) -> Notebook {
        Notebook {
            share: Some(Share {
                revision: NonZeroU64::MIN,
                writable,
                until: Instant::now() + LEASE,
            }),
            ..Default::default()
        }
    }

    #[test]
    fn only_a_writable_unoccupied_target_can_have_a_review() -> Result<()> {
        let empty = || Outcome::Notes {
            rows: vec![],
            next_offset: None,
        };
        let mut read = notebook(false);
        let denied = read.preview_suggestion(empty(), draft()?)?;
        assert_eq!(denied["status"], "unavailable");
        assert!(read.suggested.is_none());
        let mut existing = notebook(true);
        let taken = draft()?;
        let row = AssistantNoteRow {
            id: taken.note.id().to_owned(),
            revision: 1,
            title: None,
            excerpt: "existing".into(),
            author: harwness_sdk::AssistantNoteAuthor::Owner,
            updated_at: jiff::Timestamp::UNIX_EPOCH,
            archived: true,
            pinned: false,
            protected: true,
        };
        let denied = existing.preview_suggestion(
            Outcome::Notes {
                rows: vec![row],
                next_offset: None,
            },
            taken,
        )?;
        assert_eq!(denied["status"], "changed");
        assert!(existing.suggested.is_none());
        let mut fresh = notebook(true);
        let ready = fresh.preview_suggestion(empty(), draft()?)?;
        assert_eq!(ready["text"], "Literal <input> from a visible turn");
        assert_eq!(ready["turn"], "visible");
        assert!(fresh.suggested.is_some());
        // The general edit path never acquires the create-only confirmation.
        assert!(fresh.review.is_none() && fresh.observation.is_none());
        Ok(())
    }
}
