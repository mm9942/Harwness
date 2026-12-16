//! Continuations for the last history page on one Assistant connection.

use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, Ordering},
};

use harw_protocol::PortError;
use harw_session_host::AssistantDeliveryGuard;
use harw_session_ws::response_guard::PrivateResponseGuard;

pub(super) fn end_offset(offset: u32, text: &str) -> Result<u32, PortError> {
    let bytes = u32::try_from(text.len()).map_err(|_| PortError::Revoked)?;
    if bytes == 0 {
        return Err(PortError::Revoked);
    }
    offset.checked_add(bytes).ok_or(PortError::Revoked)
}

/// None reserves this reader until the guarded reply leaves the socket writer.
/// Independent dispatch tasks cannot overtake a page read or reuse its offset.
pub(super) struct Window<C>(Arc<Mutex<Option<Vec<C>>>>);

impl<C> Default for Window<C> {
    fn default() -> Self {
        Self(Arc::new(Mutex::new(Some(Vec::new()))))
    }
}

impl<C> Window<C> {
    pub(super) fn begin(&self) -> Result<Read<C>, PortError> {
        let previous = self
            .0
            .lock()
            .map_err(|_| super::unavailable())?
            .take()
            .ok_or_else(|| PortError::Busy("Assistant history is busy".into()))?;
        Ok(Read {
            slot: self.0.clone(),
            previous,
            staged: Vec::new(),
            released: AtomicBool::new(false),
        })
    }
}

/// No mutex or authority guard spans an await. A failed read or a discarded
/// reply restores the last page, even after preparing a replacement.
pub(super) struct Read<C> {
    slot: Arc<Mutex<Option<Vec<C>>>>,
    previous: Vec<C>,
    pub(super) staged: Vec<C>,
    released: AtomicBool,
}

impl<C: Clone> Read<C> {
    pub(super) fn select(&mut self, matches: impl Fn(&C) -> bool) -> Result<C, PortError> {
        let index = self
            .previous
            .iter()
            .position(matches)
            .ok_or(PortError::Revoked)?;
        self.staged = self.previous.clone();
        Ok(self.staged.swap_remove(index))
    }
}

impl<C: Send + Sync + 'static> Read<C> {
    pub(super) fn guard(self, held: AssistantDeliveryGuard) -> PrivateResponseGuard {
        PrivateResponseGuard::new_polling(move |transmit| {
            // A deferred authority check has not advanced the visible page.
            self.released.store(false, Ordering::Release);
            let decision = held.try_release(transmit)?;
            if decision.is_ready() {
                self.record_release(Ok(()))?;
            }
            Ok(decision)
        })
    }

    fn record_release(&self, result: Result<(), PortError>) -> Result<(), PortError> {
        self.released.store(result.is_ok(), Ordering::Release);
        result
    }
}

impl<C> Drop for Read<C> {
    fn drop(&mut self) {
        if let Ok(mut slot) = self.slot.lock() {
            *slot = Some(if self.released.load(Ordering::Acquire) {
                std::mem::take(&mut self.staged)
            } else {
                std::mem::take(&mut self.previous)
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // An opaque host cursor is represented here by a message and byte offset.
    type Cursor = (u8, u32);
    const FIRST: Cursor = (1, 16_384);
    const NEXT: Cursor = (1, 32_767);
    const OTHER: Cursor = (2, 16_383);

    fn page(parts: &Window<Cursor>, cursors: &[Cursor]) {
        let mut read = parts.begin().expect("page");
        read.staged.extend_from_slice(cursors);
        read.record_release(Ok(())).expect("authorized reply");
    }

    fn select(parts: &Window<Cursor>, cursor: Cursor) -> Result<Read<Cursor>, PortError> {
        let mut read = parts.begin()?;
        assert_eq!(read.select(|candidate| *candidate == cursor)?, cursor);
        Ok(read)
    }

    #[test]
    fn part_offsets_advance_by_visible_utf8_bytes_without_wrapping() {
        assert_eq!(end_offset(16_383, "ä🌱").expect("visible bytes"), 16_389);
        assert!(end_offset(16_383, "").is_err());
        assert!(end_offset(u32::MAX - 1, "ä").is_err());
    }

    #[test]
    fn only_the_last_page_on_this_connection_can_be_continued() {
        let parts = Window::default();
        let other = Window::default();
        page(&parts, &[FIRST, OTHER]);
        assert!(matches!(select(&other, FIRST), Err(PortError::Revoked)));
        assert!(matches!(select(&parts, NEXT), Err(PortError::Revoked)));

        {
            let mut part = select(&parts, FIRST).expect("exact prefix");
            part.staged.push(NEXT);
            part.record_release(Ok(())).expect("continued");
        }
        assert!(matches!(select(&parts, FIRST), Err(PortError::Revoked)));
        select(&parts, NEXT)
            .expect("exact successor")
            .record_release(Ok(()))
            .expect("final part");
        assert!(matches!(select(&parts, NEXT), Err(PortError::Revoked)));
        assert!(select(&parts, OTHER).is_ok());

        page(&parts, &[FIRST]);
        assert!(matches!(select(&parts, OTHER), Err(PortError::Revoked)));
        page(&parts, &[]);
        assert!(matches!(select(&parts, FIRST), Err(PortError::Revoked)));
    }

    #[test]
    fn an_in_flight_or_denied_reply_cannot_transfer_cursors() {
        let parts = Window::default();
        page(&parts, &[FIRST]);
        {
            let mut replacement = parts.begin().expect("new page");
            replacement.staged.push(OTHER);
            assert!(matches!(select(&parts, FIRST), Err(PortError::Busy(_))));
            // Response dropped before the socket writer ever polled it.
        }
        assert!(matches!(select(&parts, OTHER), Err(PortError::Revoked)));
        {
            let mut read = select(&parts, FIRST).expect("old page still current");
            read.staged.push(NEXT);
            assert!(matches!(select(&parts, FIRST), Err(PortError::Busy(_))));
            read.record_release(Ok(()))
                .expect("authorized poll returned pending");
            assert!(matches!(parts.begin(), Err(PortError::Busy(_))));
            assert!(matches!(select(&parts, NEXT), Err(PortError::Busy(_))));
            assert!(matches!(
                read.record_release(Err(PortError::Revoked)),
                Err(PortError::Revoked)
            ));
        }
        assert!(matches!(select(&parts, NEXT), Err(PortError::Revoked)));
        assert!(select(&parts, FIRST).is_ok());
    }
}
