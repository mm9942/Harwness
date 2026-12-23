//! The browser never supplies a revision, owner, raw cursor or sharing grant.
use super::*;

pub(super) enum Step {
    List,
    Open(Entry),
    Preview(Change),
    Suggest(suggestion::Draft),
    Confirm,
    Renew,
}

pub(super) struct Plan {
    pub(super) action: Action,
    pub(super) step: Step,
}

impl Notebook {
    pub(super) fn edit(&self, handle: &str, text: Option<String>) -> Result<Action> {
        let row = self
            .opened
            .as_ref()
            .filter(|row| row.handle == handle && !row.protected)
            .ok_or(Failure::Review)?;
        Ok(match text {
            Some(text) => Action::Save {
                id: row.id.clone(),
                expected: row.revision,
                text,
            },
            None => Action::Delete {
                id: row.id.clone(),
                expected: row.revision,
            },
        })
    }

    fn preview(&self, grant: &AssistantPermissionsReply, action: Action) -> Result<Plan> {
        if self.share.as_ref().is_none_or(|share| !share.writable) {
            return Err(Failure::Review);
        }
        let action = self.checked(grant, action)?;
        let (id, expected, delete) = match &action {
            Action::Save { id, expected, .. } => (id, *expected, false),
            Action::Delete { id, expected } => (id, *expected, true),
            _ => return Err(Failure::Invalid),
        };
        let change = Change {
            id: id.clone(),
            expected,
            delete,
            proof: stamp(&action)?,
        };
        // Explicitly re-read the current note or owner sharing scope before
        // asking the human to approve. The eventual write is still a CAS.
        let read = if expected == 0 {
            Action::List {
                query: id.clone(),
                archived: true,
                offset: 0,
            }
        } else {
            Action::Get { id: id.clone() }
        };
        Ok(Plan {
            action: read,
            step: Step::Preview(change),
        })
    }

    pub(super) fn plan(
        &mut self,
        operation: Op,
        grant: &AssistantPermissionsReply,
    ) -> Result<Plan> {
        let initial = matches!(operation, Op::List { .. } | Op::Scheduled {});
        if initial {
            *self = Self::default();
        } else if self
            .share
            .as_ref()
            .is_none_or(|share| share.until <= Instant::now())
        {
            return Err(Failure::Page);
        }
        // Every interaction consumes the preceding proposal, even on stale
        // data, a wrong handle or an interrupted transmission.
        let proposed = self.review.take();
        let (action, step) = match operation {
            Op::Suggest { .. }
            | Op::ConfirmSuggestion { .. }
            | Op::PreviewFullCreate { .. }
            | Op::PreviewFull { .. }
            | Op::ApplyFull { .. }
            | Op::Related { .. }
            | Op::Targets { .. }
            | Op::Remember { .. }
            | Op::Runs { .. }
            | Op::SaveRun { .. } => return Err(Failure::Review),
            Op::List { query, archived } => (
                Action::List {
                    query,
                    archived,
                    offset: 0,
                },
                Step::List,
            ),
            Op::Scheduled {} => (Action::Scheduled { offset: 0 }, Step::List),
            Op::More { cursor } => {
                let (_, action) = self
                    .next
                    .take()
                    .filter(|(token, _)| token == &cursor)
                    .ok_or(Failure::Page)?;
                (action, Step::List)
            }
            Op::Get { note } => {
                let row = self
                    .rows
                    .iter()
                    .find(|r| r.handle == note)
                    .ok_or(Failure::Page)?
                    .clone();
                (Action::Get { id: row.id.clone() }, Step::Open(row))
            }
            Op::Renew {} => {
                let (action, _) = self.observation.as_ref().ok_or(Failure::Page)?;
                if action.writes() {
                    return Err(Failure::Review);
                }
                (action.clone(), Step::Renew)
            }
            Op::PreviewCreate { id, text } => {
                if !matches!(self.observation.as_ref(), Some((Action::List { .. }, _))) {
                    return Err(Failure::Review);
                }
                return self.preview(
                    grant,
                    Action::Save {
                        id,
                        expected: 0,
                        text,
                    },
                );
            }
            Op::PreviewSave { note, text } => {
                return self.preview(grant, self.edit(&note, Some(text))?);
            }
            Op::PreviewDelete { note } => return self.preview(grant, self.edit(&note, None)?),
            Op::Save { review, text } => {
                let proposal = proposed.ok_or(Failure::Review)?;
                (proposal.confirm(&review, Some(text))?, Step::Confirm)
            }
            Op::Delete { review } => {
                let proposal = proposed.ok_or(Failure::Review)?;
                (proposal.confirm(&review, None)?, Step::Confirm)
            }
        };
        Ok(Plan {
            action: self.checked(grant, action)?,
            step,
        })
    }

    fn checked(&self, grant: &AssistantPermissionsReply, action: Action) -> Result<Action> {
        let request = harw_protocol::uia::AssistantWorkbenchRequest {
            instance: grant.instance.clone(),
            definition: grant.definition.clone(),
            config_revision: grant.config_revision,
            grant_revision: grant.grant_revision,
            sharing_revision: self.share.as_ref().map(|share| share.revision),
            action,
        };
        request.validate().map_err(|_| Failure::Invalid)?;
        Ok(request.action)
    }
}

impl Review {
    pub(super) fn confirm(self, handle: &str, text: Option<String>) -> Result<Action> {
        if self.handle != handle
            || self.until <= Instant::now()
            || self.change.delete != text.is_none()
        {
            return Err(Failure::Review);
        }
        let Change {
            id,
            expected,
            proof,
            ..
        } = self.change;
        let action = match text {
            Some(text) => Action::Save { id, expected, text },
            None => Action::Delete { id, expected },
        };
        if stamp(&action)? != proof {
            return Err(Failure::Review);
        }
        Ok(action)
    }
}
