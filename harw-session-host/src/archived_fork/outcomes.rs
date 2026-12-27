//! Keep a turn's fixed outcome when projecting an authenticated archive.
//! Ordinary diagnostics, tool output and message text cannot set these flags.
use super::{ArchivedForkError, ExportRowV1, MAX_EXPORT_BYTES, MAX_EXPORT_ROWS, RecordedItem};
use harw_protocol::items::{
    ANSWERED_IMAGES_NOTICE, ARCHIVED_IMAGE_ANSWER_NOTICE, CANCELLED_TURN_NOTICE, ContentPart,
    ErrorItem, REJECTED_IMAGES_NOTICE, TurnItem,
};
use harw_types::ItemId;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Outcome {
    required_from: u64,
    recorded_at: jiff::Timestamp,
    id: ItemId,
    notice: &'static str,
}

impl Outcome {
    pub(super) fn belongs_to_suffix(&self, first: u64) -> bool {
        self.required_from >= first
    }

    pub(super) fn into_item(self) -> (jiff::Timestamp, TurnItem) {
        (
            self.recorded_at,
            TurnItem::Error(ErrorItem {
                id: self.id,
                message: self.notice.to_owned(),
                retryable: false,
            }),
        )
    }
}

#[derive(Default)]
struct Turn {
    user: Option<u64>,
    latest_media: Option<u64>,
    earlier_unanswered: Option<u64>,
    waiting_images: bool,
}

impl Turn {
    fn answer(&mut self) -> Option<u64> {
        let earlier = self.earlier_unanswered.take();
        if self.waiting_images {
            self.waiting_images = false;
            self.user
        } else {
            earlier
        }
    }

    fn observe(&mut self, record: &RecordedItem, following: &[RecordedItem]) -> Option<Outcome> {
        match &record.item {
            TurnItem::UserMessage(user) => {
                // Refusing a new photo must not erase the fact that an older
                // one still needed its first answer.
                if self.waiting_images {
                    self.earlier_unanswered = self.user;
                }
                self.user = record.has_visible_row().then_some(record.sequence);
                self.waiting_images = user
                    .content
                    .iter()
                    .any(|part| matches!(part, ContentPart::Media { .. }));
                if self.waiting_images {
                    self.latest_media = self.user;
                }
            }
            TurnItem::AssistantMessage(_) | TurnItem::ToolCall(_) => {
                let media = self.answer()?;
                // A visible assistant reply already proves the images were seen.
                // If only a tool answered them, preserve just that fact when a
                // later image limit depends on it. No call id or arguments.
                if !record.has_visible_row() && needs_answer_evidence(following) {
                    return Some(Outcome {
                        required_from: media,
                        recorded_at: record.recorded_at,
                        id: record.id().clone(),
                        notice: ARCHIVED_IMAGE_ANSWER_NOTICE,
                    });
                }
            }
            TurnItem::Error(error) if !error.retryable => {
                let owner = self.user?;
                let (required_from, notice) = match error.message.as_str() {
                    CANCELLED_TURN_NOTICE => (owner, CANCELLED_TURN_NOTICE),
                    REJECTED_IMAGES_NOTICE if self.waiting_images => {
                        self.waiting_images = false;
                        (owner, REJECTED_IMAGES_NOTICE)
                    }
                    ANSWERED_IMAGES_NOTICE => (self.latest_media?, ANSWERED_IMAGES_NOTICE),
                    ARCHIVED_IMAGE_ANSWER_NOTICE => (self.answer()?, ARCHIVED_IMAGE_ANSWER_NOTICE),
                    // Tool results never enter the exported conversation. A
                    // refusal of a tool image must not reject a user's image.
                    _ => return None,
                };
                return Some(Outcome {
                    required_from,
                    recorded_at: record.recorded_at,
                    id: error.id.clone(),
                    notice,
                });
            }
            _ => {}
        }
        None
    }
}

fn needs_answer_evidence(following: &[RecordedItem]) -> bool {
    for next in following {
        match &next.item {
            TurnItem::AssistantMessage(_) if next.has_visible_row() => return false,
            TurnItem::Error(error)
                if !error.retryable && error.message == ANSWERED_IMAGES_NOTICE =>
            {
                return true;
            }
            _ => {}
        }
    }
    false
}

/// A terminal notice can follow a tool round after the selected row.
/// Inspect its outcome within this verified revision and stop at the next
/// conversation message, including one without a visible text part.
pub(super) fn project(
    mut items: Vec<RecordedItem>,
    through: usize,
) -> Result<(Vec<ExportRowV1>, usize), ArchivedForkError> {
    if !items
        .get(through)
        .is_some_and(RecordedItem::has_visible_row)
    {
        return Err(ArchivedForkError::ClickNotVisible);
    }
    let tail = through + 1;
    if let Some(next) = items[tail..].iter().position(|row| {
        matches!(
            row.item,
            TurnItem::UserMessage(_) | TurnItem::AssistantMessage(_)
        )
    }) {
        items.truncate(tail + next);
    }
    let mut turn = Turn::default();
    let mut rows: Vec<ExportRowV1> = Vec::new();
    let mut row_bytes = 0_usize;
    let mut outcome_bytes = 0_usize;
    let mut count = 0_usize;
    let mut records = items.into_iter();
    while let Some(record) = records.next() {
        if let Some(outcome) = turn.observe(&record, records.as_slice()) {
            let last = rows.last_mut().ok_or(ArchivedForkError::InvalidJournal)?;
            let encoded = serde_json::to_vec(&outcome.clone().into_item())
                .map_err(|_| ArchivedForkError::InvalidJournal)?;
            outcome_bytes = outcome_bytes.saturating_add(encoded.len());
            last.outcomes.push(outcome);
        } else if let Some(row) = record.into_visible_row() {
            let encoded =
                serde_json::to_vec(&row).map_err(|_| ArchivedForkError::InvalidJournal)?;
            row_bytes = row_bytes.saturating_add(encoded.len());
            rows.push(row);
        } else {
            continue;
        }
        count += 1;
        if count > MAX_EXPORT_ROWS || row_bytes.saturating_add(outcome_bytes) > MAX_EXPORT_BYTES {
            return Err(ArchivedForkError::ExceedsLimit);
        }
    }
    Ok((rows, outcome_bytes))
}
