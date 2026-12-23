//! Memory, notes and conversation length of one phone UIA, sealed next to its first room.
use super::*;

const BOOK_MAGIC: &[u8; 8] = b"HUAB\x01\0\0\0";
const BOOK_INFO: &[u8] = b"harw/android/vault/uia-room/book/cgh3/v1";
const MAX_BOOK_BYTES: usize = 64 * 1024; // Encoded payload.
const MAX_BOOK_FILE: usize = MAX_BOOK_BYTES + 8 * 1024; // Plus signature and envelope.
const MAX_ENTRIES: usize = 128;
const MAX_ENTRY_TEXT: usize = 4096;
const MAX_MEMORY_TEXT: usize = 8 * 1024; // All memory texts together.
const MAX_REMINDERS: usize = 64;
const HEADER_BYTES: usize = 8 + 4 + 2; // Revision, segments, entry count.
const ENTRY_BYTES: usize = 16 + 1 + 8 + 8 + 2; // One entry without its text.

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum BookKind {
    Memory,
    Note,
}

/// Private text: deliberately without `Debug`.
#[derive(Clone, PartialEq, Eq)]
pub(crate) struct BookEntry {
    pub(crate) id: [u8; 16],
    pub(crate) kind: BookKind,
    pub(crate) text: String,
    pub(crate) created_at_ms: i64,
    pub(crate) remind_at_ms: Option<i64>,
}

/// Private text: deliberately without `Debug`.
#[derive(Clone, PartialEq, Eq)]
pub(crate) struct UiaBook {
    /// Guards the entries only.
    pub(crate) revision: u64,
    /// Number of conversation parts. The current one is `segments - 1`.
    pub(crate) segments: u32,
    pub(crate) entries: Vec<BookEntry>,
}

#[derive(Debug)]
pub(crate) enum BookError {
    Vault(VaultError),
    Changed,
    Limit,
}

impl From<VaultError> for BookError {
    fn from(error: VaultError) -> Self {
        Self::Vault(error)
    }
}

impl SealedRoomVault {
    /// The book of this first room, or `None` if it was never written.
    pub(crate) fn read_book(&self) -> Result<Option<UiaBook>, VaultError> {
        self.require_book_room()?;
        let keys = self.active_keys()?;
        self.confirm_private_root()?;
        let _exclusive = self.lock_mode(false)?;
        self.require_active()?;
        let book = self.read_book_record(&keys)?;
        self.require_active()?;
        Ok(book)
    }

    /// Write the first, empty book. Only for a room that is still empty:
    /// turns without a book mean that a book was lost.
    pub(crate) fn create_book(&self) -> Result<UiaBook, VaultError> {
        self.require_book_room()?;
        let keys = self.active_keys()?;
        self.confirm_private_root()?;
        let _exclusive = self.lock_mode(false)?;
        self.require_active()?;
        let room = self
            .load_record(&keys, &self.id)?
            .ok_or(VaultError::Corrupt)?;
        if room.revision() != 0 || self.read_book_record(&keys)?.is_some() {
            return Err(VaultError::Corrupt);
        }
        let book = UiaBook {
            revision: 1,
            segments: 1,
            entries: Vec::new(),
        };
        self.write_book_record(&keys, &book)?;
        self.require_active()?;
        Ok(book)
    }

    /// Compare-and-swap of all entries. A limit is an error before anything is
    /// written; texts are never trimmed, shortened or dropped.
    pub(crate) fn replace_entries(
        &self,
        expected_revision: u64,
        entries: Vec<BookEntry>,
    ) -> Result<UiaBook, BookError> {
        self.require_book_room()?;
        let keys = self.active_keys()?;
        encoded_len(&entries).ok_or(BookError::Limit)?;
        self.confirm_private_root()?;
        let _exclusive = self.lock_mode(false)?;
        self.require_active()?;
        let current = self.read_book_record(&keys)?.ok_or(VaultError::Corrupt)?;
        if current.revision != expected_revision {
            return Err(BookError::Changed);
        }
        let next = UiaBook {
            revision: current.revision.checked_add(1).ok_or(BookError::Limit)?,
            segments: current.segments,
            entries,
        };
        self.write_book_record(&keys, &next)?;
        self.require_active()?;
        Ok(next)
    }

    /// Compare-and-swap on the number of conversation parts. `revision` stays:
    /// it guards the entries, and continuing a conversation must not
    /// invalidate a note that is being edited.
    pub(crate) fn raise_book_segments(&self, expected_segments: u32) -> Result<UiaBook, BookError> {
        self.require_book_room()?;
        let keys = self.active_keys()?;
        self.confirm_private_root()?;
        let _exclusive = self.lock_mode(false)?;
        self.require_active()?;
        let mut book = self.read_book_record(&keys)?.ok_or(VaultError::Corrupt)?;
        if book.segments != expected_segments {
            return Err(BookError::Changed);
        }
        book.segments = book.segments.checked_add(1).ok_or(BookError::Limit)?;
        self.write_book_record(&keys, &book)?;
        self.require_active()?;
        Ok(book)
    }

    /// The anchor is the anonymous room and has no book.
    fn require_book_room(&self) -> Result<(), VaultError> {
        if self.is_anchor {
            return Err(VaultError::InvalidKeyScope);
        }
        Ok(())
    }

    fn book_name(&self) -> PathBuf {
        PathBuf::from(format!(
            "{}.book.cgr",
            blake3::hash(self.id.as_str().as_bytes())
        ))
    }

    fn book_aad(&self) -> Vec<u8> {
        [
            BOOK_MAGIC.as_slice(),
            &self.scope,
            self.id.as_str().as_bytes(),
        ]
        .concat()
    }

    /// Caller holds the transaction lock.
    fn read_book_record(&self, keys: &SealingKeys) -> Result<Option<UiaBook>, VaultError> {
        let file = match open_beneath(
            self.root_fd.as_fd(),
            &self.book_name(),
            OpenMode::read_only(),
        ) {
            Ok(file) => file,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error.into()),
        };
        check_private_file(&file)?;
        let length = usize::try_from(file.metadata()?.len()).map_err(|_| VaultError::Corrupt)?;
        if !(BOOK_MAGIC.len() + SIGNATURE_BYTES + 1..=MAX_BOOK_FILE).contains(&length) {
            return Err(VaultError::Corrupt);
        }
        let mut bytes = Vec::with_capacity(length);
        file.take(MAX_BOOK_FILE as u64 + 1)
            .read_to_end(&mut bytes)?;
        if bytes.len() != length {
            return Err(VaultError::Corrupt);
        }
        let (sig, wire) = bytes
            .strip_prefix(BOOK_MAGIC)
            .ok_or(VaultError::Corrupt)?
            .split_at_checked(SIGNATURE_BYTES)
            .ok_or(VaultError::Corrupt)?;
        let aad = self.book_aad();
        MlDsa65Impl::verify(
            &keys.trusted_verifier,
            signature_digest(&aad, wire).as_bytes(),
            &MlDsaSignature::from_bytes(sig.to_vec()),
        )
        .map_err(|_| VaultError::Corrupt)?;
        let envelope = HpkeEnvelope::from_bytes(wire).map_err(|_| VaultError::Corrupt)?;
        if envelope.suite() != SUITE {
            return Err(VaultError::Corrupt);
        }
        let payload = envelope
            .open_zeroizing(keys.recipient.private_key(), BOOK_INFO, &aad)
            .map_err(|_| VaultError::Corrupt)?;
        decode_book(&payload).map(Some)
    }

    /// Caller holds the transaction lock and has compared the current book.
    fn write_book_record(&self, keys: &SealingKeys, book: &UiaBook) -> Result<(), VaultError> {
        let payload = encode_book(book)?;
        let aad = self.book_aad();
        let wire = HpkeEnvelope::seal(
            SUITE,
            keys.recipient.public_key(),
            BOOK_INFO,
            &aad,
            &payload,
        )
        .map_err(|_| VaultError::Crypto)?
        .try_to_bytes()
        .map_err(|_| VaultError::Crypto)?;
        let sig = MlDsa65Impl::sign(&keys.signing_key, signature_digest(&aad, &wire).as_bytes())
            .map_err(|_| VaultError::Crypto)?;
        let record = [BOOK_MAGIC.as_slice(), sig.as_ref(), &wire].concat();
        if sig.as_ref().len() != SIGNATURE_BYTES || record.len() > MAX_BOOK_FILE {
            return Err(VaultError::Crypto);
        }
        self.confirm_private_root()?;
        self.require_active()?;
        match write_atomic_with_outcome(
            &self.root.join(self.book_name()),
            &record,
            AtomicWriteOptions::private(),
        )? {
            AtomicWriteOutcome::Committed => self
                .root_fd
                .sync_all()
                .map_err(|_| VaultError::UncertainCommit),
            AtomicWriteOutcome::DurabilityUncertain(_) => Err(VaultError::UncertainCommit),
        }
    }
}

/// Encoded payload size of a valid book, or `None` if any limit is broken.
fn encoded_len(entries: &[BookEntry]) -> Option<usize> {
    if entries.len() > MAX_ENTRIES {
        return None;
    }
    let mut size = HEADER_BYTES;
    let mut memory = 0;
    let mut reminders = 0;
    for (index, entry) in entries.iter().enumerate() {
        let length = entry.text.len();
        if entry.id == [0; 16]
            || entries[..index].iter().any(|other| other.id == entry.id)
            || !(1..=MAX_ENTRY_TEXT).contains(&length)
        {
            return None;
        }
        if entry.kind == BookKind::Memory {
            memory += length;
        }
        if let Some(time) = entry.remind_at_ms {
            // Zero encodes "no reminder" on disk.
            if entry.kind != BookKind::Note || time <= 0 {
                return None;
            }
            reminders += 1;
        }
        size += ENTRY_BYTES + length;
    }
    (memory <= MAX_MEMORY_TEXT && reminders <= MAX_REMINDERS && size <= MAX_BOOK_BYTES)
        .then_some(size)
}

/// Big-endian: revision u64, segments u32, count u16, then per entry id,
/// kind u8, created i64, reminder i64 (0 = none), text length u16 and text.
fn encode_book(book: &UiaBook) -> Result<Zeroizing<Vec<u8>>, VaultError> {
    let size = encoded_len(&book.entries).ok_or(VaultError::Corrupt)?;
    let count = u16::try_from(book.entries.len()).map_err(|_| VaultError::Corrupt)?;
    let mut payload = Zeroizing::new(Vec::with_capacity(size));
    payload.extend_from_slice(&book.revision.to_be_bytes());
    payload.extend_from_slice(&book.segments.to_be_bytes());
    payload.extend_from_slice(&count.to_be_bytes());
    for entry in &book.entries {
        let length = u16::try_from(entry.text.len()).map_err(|_| VaultError::Corrupt)?;
        payload.extend_from_slice(&entry.id);
        payload.push(match entry.kind {
            BookKind::Memory => 1,
            BookKind::Note => 2,
        });
        payload.extend_from_slice(&entry.created_at_ms.to_be_bytes());
        payload.extend_from_slice(&entry.remind_at_ms.unwrap_or(0).to_be_bytes());
        payload.extend_from_slice(&length.to_be_bytes());
        payload.extend_from_slice(entry.text.as_bytes());
    }
    Ok(payload)
}

fn decode_book(mut payload: &[u8]) -> Result<UiaBook, VaultError> {
    fn bytes<const N: usize>(source: &mut &[u8]) -> Result<[u8; N], VaultError> {
        let (value, rest) = source.split_at_checked(N).ok_or(VaultError::Corrupt)?;
        *source = rest;
        value.try_into().map_err(|_| VaultError::Corrupt)
    }
    let revision = u64::from_be_bytes(bytes(&mut payload)?);
    let segments = u32::from_be_bytes(bytes(&mut payload)?);
    let count = usize::from(u16::from_be_bytes(bytes(&mut payload)?));
    if revision == 0 || segments == 0 || count > MAX_ENTRIES {
        return Err(VaultError::Corrupt);
    }
    let mut entries = Vec::with_capacity(count);
    for _ in 0..count {
        let id = bytes::<16>(&mut payload)?;
        let kind = match bytes::<1>(&mut payload)? {
            [1] => BookKind::Memory,
            [2] => BookKind::Note,
            _ => return Err(VaultError::Corrupt),
        };
        let created_at_ms = i64::from_be_bytes(bytes(&mut payload)?);
        let remind_at_ms = i64::from_be_bytes(bytes(&mut payload)?);
        let length = usize::from(u16::from_be_bytes(bytes(&mut payload)?));
        let (text, rest) = payload
            .split_at_checked(length)
            .ok_or(VaultError::Corrupt)?;
        payload = rest;
        entries.push(BookEntry {
            id,
            kind,
            text: std::str::from_utf8(text)
                .map_err(|_| VaultError::Corrupt)?
                .to_owned(),
            created_at_ms,
            remind_at_ms: (remind_at_ms != 0).then_some(remind_at_ms),
        });
    }
    if !payload.is_empty() || encoded_len(&entries).is_none() {
        return Err(VaultError::Corrupt);
    }
    Ok(UiaBook {
        revision,
        segments,
        entries,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::uia_room_store::commit_turn;
    use crate::uia_room_vault::tests::{TestResult, Unlock, room, uia_room};

    fn entry(id: u8, kind: BookKind, text: &str) -> BookEntry {
        BookEntry {
            id: [id; 16],
            kind,
            text: text.to_owned(),
            created_at_ms: 1_700_000_000_000,
            remind_at_ms: None,
        }
    }

    fn note(id: u8, text: &str) -> BookEntry {
        entry(id, BookKind::Note, text)
    }

    fn remind(mut entry: BookEntry, at: i64) -> BookEntry {
        entry.remind_at_ms = Some(at);
        entry
    }

    fn notes(count: u8, length: usize) -> Vec<BookEntry> {
        (1..=count)
            .map(|id| note(id, &"x".repeat(length)))
            .collect()
    }

    /// A UIA's first room with its fresh book.
    fn with_book(unlock: &Unlock, uia_id: &str) -> SealedRoomVault {
        let store = unlock.anchor().sibling(uia_room(uia_id)).expect("sibling");
        assert!(matches!(store.create_sibling_room(), Ok(true)));
        let book = store.create_book().expect("fresh book");
        assert!(book.revision == 1 && book.segments == 1 && book.entries.is_empty());
        store
    }

    fn book_file(store: &SealedRoomVault) -> PathBuf {
        store.root.join(store.book_name())
    }

    #[test]
    fn entries_survive_reopen_exactly_and_a_stale_writer_changes_nothing() -> TestResult {
        let unlock = Unlock::new()?;
        unlock.anchor_with_room();
        let store = with_book(&unlock, "reader");
        let entries = vec![
            entry(1, BookKind::Memory, "  Grüße an Jörg \n"),
            remind(note(2, "\tMüll rausbringen "), 1_800_000_000_000),
        ];
        let saved = store.replace_entries(1, entries.clone()).expect("saved");
        assert!(saved.revision == 2 && saved.segments == 1 && saved.entries == entries);
        let wire = std::fs::read(book_file(&store))?;
        assert!(!wire.windows(10).any(|chunk| chunk == b"ausbringen"));
        assert_eq!(
            std::fs::metadata(book_file(&store))?.permissions().mode() & 0o777,
            0o600
        );
        store.revoke();

        let store = unlock.anchor().sibling(uia_room("reader")).expect("reopen");
        assert!(store.read_book().expect("authorized") == Some(saved));
        assert!(matches!(
            store.replace_entries(1, Vec::new()),
            Err(BookError::Changed)
        ));
        assert_eq!(std::fs::read(book_file(&store))?, wire);
        Ok(())
    }

    #[test]
    fn every_limit_holds_at_its_edge_and_refuses_before_writing() -> TestResult {
        let unlock = Unlock::new()?;
        unlock.anchor_with_room();
        let store = with_book(&unlock, "reader");
        let memory = |id, length: usize| entry(id, BookKind::Memory, &"m".repeat(length));
        let reminders = |count| -> Vec<BookEntry> {
            notes(count, 1)
                .into_iter()
                .map(|note| remind(note, 1))
                .collect()
        };
        let filled = |rest: usize| {
            let mut entries = notes(15, MAX_ENTRY_TEXT);
            entries.push(note(16, &"x".repeat(rest)));
            entries
        };

        let mut revision = 1;
        for accepted in [
            notes(128, 1),
            notes(15, MAX_ENTRY_TEXT),
            filled(3522), // Exactly 64 KiB encoded.
            vec![memory(1, 4096), memory(2, 4096), note(3, "x")],
            reminders(64),
        ] {
            let book = store
                .replace_entries(revision, accepted.clone())
                .expect("within the limits");
            assert!(book.entries == accepted);
            revision = book.revision;
            assert!(store.read_book().expect("authorized") == Some(book));
        }

        let before = std::fs::read(book_file(&store))?;
        for refused in [
            notes(129, 1),
            notes(1, 0),
            notes(1, MAX_ENTRY_TEXT + 1),
            notes(16, MAX_ENTRY_TEXT),
            filled(3523),
            vec![memory(1, 4096), memory(2, 4096), memory(3, 1)],
            reminders(65),
            vec![remind(memory(1, 1), 1)],
            vec![remind(note(1, "x"), 0)],
            vec![remind(note(1, "x"), -1)],
            vec![note(0, "x")],
            vec![note(1, "x"), note(1, "y")],
        ] {
            assert!(matches!(
                store.replace_entries(revision, refused),
                Err(BookError::Limit)
            ));
        }
        assert_eq!(std::fs::read(book_file(&store))?, before);
        Ok(())
    }

    #[test]
    fn malformed_payloads_are_corrupt() {
        let book = UiaBook {
            revision: 3,
            segments: 2,
            entries: vec![note(1, "x")],
        };
        let valid = encode_book(&book).expect("valid book");
        assert!(matches!(decode_book(&valid), Ok(decoded) if decoded == book));
        let changed = |range: std::ops::Range<usize>, value: u8| {
            let mut wire = valid.to_vec();
            wire[range].fill(value);
            wire
        };
        let mut trailing = valid.to_vec();
        trailing.push(0);
        // Length, then revision, segments, entry id, kind, a negative
        // reminder and a text that is not UTF-8.
        for wire in [
            trailing,
            valid[..valid.len() - 1].to_vec(),
            Vec::new(),
            changed(0..8, 0),
            changed(8..12, 0),
            changed(14..30, 0),
            changed(30..31, 3),
            changed(39..47, 0xff),
            changed(49..50, 0xff),
        ] {
            assert!(matches!(decode_book(&wire), Err(VaultError::Corrupt)));
        }
    }

    #[test]
    fn tampered_or_foreign_book_is_corrupt_and_kept() -> TestResult {
        let unlock = Unlock::new()?;
        unlock.anchor_with_room();
        let reader = with_book(&unlock, "reader");
        let writer = with_book(&unlock, "writer");
        std::fs::copy(book_file(&reader), book_file(&writer))?;
        let mut tampered = std::fs::read(book_file(&reader))?;
        *tampered.last_mut().ok_or("empty book")? ^= 0x80;
        std::fs::write(book_file(&reader), &tampered)?;
        for store in [&reader, &writer] {
            let before = std::fs::read(book_file(store))?;
            assert!(matches!(store.read_book(), Err(VaultError::Corrupt)));
            assert!(matches!(store.create_book(), Err(VaultError::Corrupt)));
            assert!(matches!(
                store.replace_entries(1, Vec::new()),
                Err(BookError::Vault(VaultError::Corrupt))
            ));
            assert!(matches!(
                store.raise_book_segments(1),
                Err(BookError::Vault(VaultError::Corrupt))
            ));
            assert_eq!(std::fs::read(book_file(store))?, before);
        }
        Ok(())
    }

    #[test]
    fn raising_segments_keeps_revision_and_entries() -> TestResult {
        let unlock = Unlock::new()?;
        unlock.anchor_with_room();
        let store = with_book(&unlock, "reader");
        let saved = store
            .replace_entries(1, vec![note(1, "kept")])
            .expect("saved");
        let raised = store.raise_book_segments(1).expect("raised");
        assert!(raised.segments == 2 && raised.revision == saved.revision);
        assert!(raised.entries == saved.entries);
        assert!(matches!(
            store.raise_book_segments(1),
            Err(BookError::Changed)
        ));
        let edited = store
            .replace_entries(saved.revision, Vec::new())
            .expect("open edit stays valid");
        assert_eq!(edited.segments, 2);
        Ok(())
    }

    #[test]
    fn a_book_belongs_to_an_existing_empty_uia_room_only() -> TestResult {
        let unlock = Unlock::new()?;
        let anchor = unlock.anchor_with_room();
        assert!(matches!(
            anchor.read_book(),
            Err(VaultError::InvalidKeyScope)
        ));
        assert!(matches!(
            anchor.create_book(),
            Err(VaultError::InvalidKeyScope)
        ));
        assert!(matches!(
            anchor.replace_entries(1, Vec::new()),
            Err(BookError::Vault(VaultError::InvalidKeyScope))
        ));
        assert!(matches!(
            anchor.raise_book_segments(1),
            Err(BookError::Vault(VaultError::InvalidKeyScope))
        ));
        assert!(anchor.load_existing(&room(true)).is_ok());

        let store = anchor.sibling(uia_room("reader")).expect("sibling");
        assert!(matches!(store.create_book(), Err(VaultError::Corrupt)));
        assert!(matches!(store.create_sibling_room(), Ok(true)));
        assert!(matches!(store.read_book(), Ok(None)));
        assert!(matches!(
            store.replace_entries(1, Vec::new()),
            Err(BookError::Vault(VaultError::Corrupt))
        ));
        let empty = store
            .load_existing(store.id())
            .expect("authorized")
            .expect("room");
        commit_turn(&store, &empty, "Question", "Answer").expect("turn");
        assert!(matches!(store.create_book(), Err(VaultError::Corrupt)));
        assert!(matches!(store.read_book(), Ok(None)));
        Ok(())
    }
}
