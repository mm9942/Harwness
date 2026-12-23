//! Explicit conversion of one complete on-screen message. Page selectors
//! are random and local. The confirmation can neither edit the text nor
//! supply the destination name, page, right or expected notebook revision.
use super::super::super::{history::VisibleNotes, settings::ReviewedOperation};
use super::{Binding, MobilePersonalUiaVisit, Projection, Status, View, valid_interval};
use harw_protocol::uia::{
    AssistantCapability, AssistantNoteSuggestion, AssistantPresentationSnapshot,
    AssistantWorkbenchAction as Write, AssistantWorkbenchRequest,
    AssistantWorkbenchResult as Outcome,
};
use std::{
    num::NonZeroU64,
    sync::{Arc, Weak},
    time::Instant,
};

pub(super) struct Bound {
    visible: Weak<VisibleNotes>,
    capabilities: Vec<AssistantCapability>,
    draft: AssistantNoteSuggestion,
}

pub(super) enum Operation {
    Inspect {
        selector: String,
        capabilities: Vec<AssistantCapability>,
    },
    Confirm(Box<Bound>),
}

impl MobilePersonalUiaVisit {
    fn current_note_page(&self) -> Result<Arc<VisibleNotes>, Status> {
        self.visible_notes
            .lock()
            .ok()
            .and_then(|page| page.clone())
            .ok_or(Status::RefreshRequired)
    }

    fn note_subject(
        &self,
        capabilities: Vec<AssistantCapability>,
    ) -> AssistantPresentationSnapshot {
        // Discovery deliberately withholds optional capabilities. The
        // permissions visit verified this exact instance and definition.
        let mut current = self.verified_presentation.clone();
        current.capabilities = capabilities;
        current
    }

    pub(super) async fn suggest_note(
        &self,
        operation: Operation,
        grant_revision: NonZeroU64,
        sharing_revision: Option<NonZeroU64>,
        until: Option<Instant>,
    ) -> Result<Projection, Status> {
        let (action, visible, reviewed) = {
            let page = self.current_note_page()?;
            let visible = Arc::downgrade(&page);
            match operation {
                Operation::Inspect {
                    selector,
                    capabilities,
                } => {
                    let item = page.item(&selector).ok_or(Status::RefreshRequired)?;
                    let current = self.note_subject(capabilities.clone());
                    let draft = AssistantNoteSuggestion::from_visible(&current, &page.page, item)
                        .map_err(|_| Status::Denied)?;
                    let action = Write::List {
                        query: draft.id().to_owned(),
                        archived: true,
                        offset: 0,
                    };
                    let reviewed = Bound {
                        visible: visible.clone(),
                        capabilities,
                        draft,
                    };
                    (action, visible, Some(Box::new(reviewed)))
                }
                Operation::Confirm(reviewed) => {
                    if !reviewed.visible.ptr_eq(&visible) || sharing_revision.is_none() {
                        return Err(Status::RefreshRequired);
                    }
                    let Bound {
                        capabilities,
                        draft,
                        ..
                    } = *reviewed;
                    let action = draft
                        .into_save(&self.note_subject(capabilities), &page.page)
                        .map_err(|_| Status::RefreshRequired)?;
                    (action, visible, None)
                }
            }
        };
        let request = AssistantWorkbenchRequest {
            instance: self.reader.expected.clone(),
            definition: self.definition.clone(),
            config_revision: self.config_revision,
            grant_revision,
            sharing_revision,
            action,
        };
        request.validate().map_err(|_| Status::Denied)?;
        let operation = ReviewedOperation::note(request.action.writes(), until, visible.clone());
        let reply = self.exchange_workbench(request, operation).await?;
        if visible.strong_count() == 0 {
            return Err(if reviewed.is_some() {
                Status::RefreshRequired
            } else {
                Status::Unconfirmed
            });
        }
        let (result, next) = match (reviewed, reply.result) {
            (Some(_), _) if !reply.writable => return Err(Status::Denied),
            (Some(selection), Outcome::Notes { rows, .. }) => {
                let id = selection.draft.id().to_owned();
                if let Some(existing) = rows.iter().find(|row| row.id == id) {
                    (
                        View::Conflict {
                            current_revision: Some(existing.revision),
                        },
                        None,
                    )
                } else {
                    let text = selection.draft.text().to_owned();
                    (
                        View::Suggestion { id, text },
                        Some(Binding::Suggestion(selection)),
                    )
                }
            }
            (
                None,
                Outcome::Saved {
                    id,
                    revision,
                    current_revision,
                    replay,
                    deleted: false,
                },
            ) => (
                View::NoteSaved {
                    id,
                    revision,
                    current_revision,
                    replay,
                },
                None,
            ),
            (
                None,
                Outcome::Conflict {
                    current_revision, ..
                },
            ) => (View::Conflict { current_revision }, None),
            (None, Outcome::Protected { .. }) => (View::Protected, None),
            _ => return Err(Status::Unavailable),
        };
        Ok(Projection {
            grant: reply.grant_revision,
            sharing: Some(reply.sharing_revision),
            lifetime: valid_interval(reply.checked_at, reply.expires_at),
            result,
            next,
        })
    }
}
