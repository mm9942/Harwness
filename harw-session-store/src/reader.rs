//! Sequential JSONL reader/iterator over a session transcript.
//!
//! Spec: `docs/design/knowledge-surfaces.md` §1.4 — the read pattern is
//! sequential replay by session. This reader is fully implemented on `std`
//! (`BufReader::read_line`); it needs neither `fs4` nor `tempfile`. Blank lines
//! are skipped; every newline-terminated non-blank line is decoded into a
//! `TranscriptRecord`.

use std::fs::File;
#[cfg(not(unix))]
use std::fs::OpenOptions;
use std::io::{BufRead, BufReader, Read, Seek, SeekFrom};
use std::path::Path;

use crate::error::{SessionStoreError, SessionStoreResult};
use crate::record::TranscriptRecord;

/// Maximale Größe einer JSONL-Zeile inklusive abschließendem `\n` (1 MiB).
///
/// Gilt lesend hier und — seit A-STORE (F-156) — schreibend in
/// `TranscriptStore::append`/`rewrite`, damit jede geschriebene Zeile lesbar bleibt.
pub const MAX_RECORD_BYTES: usize = 1024 * 1024;

/// Streaming, non-buffering iterator over a transcript file's records.
pub struct TranscriptReader {
    /// Buffered transcript stream, retained so record terminators can be checked.
    reader: BufReader<File>,
    snapshot_remaining: Option<u64>,
    snapshot_metadata: Option<std::fs::Metadata>,
}

impl TranscriptReader {
    /// Opens a transcript file for sequential replay.
    pub fn open(path: &Path) -> SessionStoreResult<Self> {
        match std::fs::symlink_metadata(path) {
            Ok(metadata) if metadata.file_type().is_symlink() => {
                return Err(symlink_error(path));
            }
            Ok(_) => {}
            Err(error) => return Err(SessionStoreError::Io(error)),
        }

        // F-006: das architekturabhängig falsche `O_NOFOLLOW` wurde durch
        // `harw_fsutil::open_nofollow` ersetzt (plattformkorrekt über
        // `rustix::fs::OFlags::NOFOLLOW`).
        #[cfg(unix)]
        let file = harw_fsutil::open_nofollow(path, harw_fsutil::OpenMode::read_only())
            .map_err(SessionStoreError::Io)?;
        #[cfg(not(unix))]
        let file = {
            let mut options = OpenOptions::new();
            options.read(true);
            options.open(path).map_err(SessionStoreError::Io)?
        };
        // Metadata repair may reopen the transcript after the catalog lookup.
        crate::store::check_session_file(&file.metadata()?)?;
        Ok(Self {
            reader: BufReader::new(file),
            snapshot_remaining: None,
            snapshot_metadata: None,
        })
    }

    /// Pin the byte horizon of this already opened inode. Callers check the
    /// authoritative record head after replay; this does not fence writers.
    pub(crate) fn pin_snapshot(&mut self, max_bytes: u64) -> SessionStoreResult<()> {
        let file = self.reader.get_mut();
        let metadata = file.metadata()?;
        let bytes = metadata.len();
        if bytes > max_bytes {
            return Err(SessionStoreError::CorruptRecord {
                detail: "transcript exceeds snapshot byte limit".into(),
            });
        }
        if bytes != 0 {
            file.seek(SeekFrom::Start(bytes - 1))?;
            let mut last = [0u8; 1];
            file.read_exact(&mut last)?;
            if last != [b'\n'] {
                return Err(SessionStoreError::CorruptRecord {
                    detail: "unterminated final JSONL record".into(),
                });
            }
            file.seek(SeekFrom::Start(0))?;
        }
        self.snapshot_remaining = Some(bytes);
        self.snapshot_metadata = Some(metadata);
        Ok(())
    }

    pub(crate) fn matches_snapshot(&self, metadata: &std::fs::Metadata) -> bool {
        let Some(original) = &self.snapshot_metadata else {
            return false;
        };
        if !metadata.is_file()
            || metadata.len() != original.len()
            || metadata
                .modified()
                .ok()
                .zip(original.modified().ok())
                .is_none_or(|(at, old)| at != old)
        {
            return false;
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt as _;
            if original.dev() != metadata.dev()
                || original.ino() != metadata.ino()
                || original.ctime() != metadata.ctime()
                || original.ctime_nsec() != metadata.ctime_nsec()
            {
                return false;
            }
        }
        true
    }

    pub(crate) fn sync_snapshot_data(&self) -> SessionStoreResult<()> {
        self.reader
            .get_ref()
            .sync_data()
            .map_err(SessionStoreError::Io)
    }

    fn read_line_bounded(&mut self) -> SessionStoreResult<Option<String>> {
        let mut bytes = Vec::new();

        loop {
            if self.snapshot_remaining == Some(0) && bytes.is_empty() {
                return Ok(None);
            }
            let buffer = self.reader.fill_buf()?;
            let limit = self
                .snapshot_remaining
                .map_or(usize::MAX, |n| usize::try_from(n).unwrap_or(usize::MAX));
            let buffer = &buffer[..buffer.len().min(limit)];
            if buffer.is_empty() {
                if self.snapshot_remaining.is_some_and(|n| n != 0) {
                    return Err(SessionStoreError::CorruptRecord {
                        detail: "transcript snapshot became shorter".into(),
                    });
                }
                return if bytes.is_empty() {
                    Ok(None)
                } else {
                    String::from_utf8(bytes).map(Some).map_err(|error| {
                        SessionStoreError::from(std::io::Error::new(
                            std::io::ErrorKind::InvalidData,
                            error,
                        ))
                    })
                };
            }

            let newline = buffer.iter().position(|byte| *byte == b'\n');
            let consumed = newline.map_or(buffer.len(), |index| index + 1);
            if bytes.len().saturating_add(consumed) > MAX_RECORD_BYTES {
                return Err(SessionStoreError::CorruptRecord {
                    detail: format!(
                        "transcript record exceeds maximum size of {MAX_RECORD_BYTES} bytes"
                    ),
                });
            }

            bytes.extend_from_slice(&buffer[..consumed]);
            self.reader.consume(consumed);
            if let Some(remaining) = self.snapshot_remaining.as_mut() {
                *remaining -= consumed as u64;
            }
            if newline.is_some() {
                return String::from_utf8(bytes).map(Some).map_err(|error| {
                    SessionStoreError::from(std::io::Error::new(
                        std::io::ErrorKind::InvalidData,
                        error,
                    ))
                });
            }
        }
    }
}

fn symlink_error(path: &Path) -> SessionStoreError {
    SessionStoreError::Io(std::io::Error::new(
        std::io::ErrorKind::InvalidInput,
        format!(
            "transcript must not be a symbolic link: {}",
            crate::session_route::shown_path(path)
        ),
    ))
}

impl Iterator for TranscriptReader {
    type Item = SessionStoreResult<TranscriptRecord>;

    /// Yields the next decoded record, skipping blank lines, or `None` at EOF.
    ///
    /// A non-blank record must end in a newline. This prevents an interrupted
    /// append whose bytes happen to form valid JSON from being replayed as a
    /// durable record.
    fn next(&mut self) -> Option<Self::Item> {
        loop {
            match self.read_line_bounded() {
                Err(error) => return Some(Err(error)),
                Ok(None) => return None,
                Ok(Some(line)) if line.trim().is_empty() => continue,
                Ok(Some(line)) if !line.ends_with('\n') => {
                    return Some(Err(SessionStoreError::CorruptRecord {
                        detail: "unterminated final JSONL record".to_owned(),
                    }));
                }
                Ok(Some(line)) => return Some(TranscriptRecord::from_jsonl_line(&line)),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::io::Write;

    use harw_types::{SessionId, ThreadRef};

    use super::TranscriptReader;
    use crate::error::SessionStoreError;
    use crate::record::{RecordKind, TranscriptRecord};
    use crate::test_support::{TestError, TestResult};

    fn record() -> TranscriptRecord {
        TranscriptRecord::new(
            SessionId::from_str("session-a"),
            ThreadRef::from_str("root"),
            0,
            jiff::Timestamp::now(),
            RecordKind::Turn,
            serde_json::json!({ "message": "durable" }),
        )
    }

    #[test]
    fn rejects_unterminated_final_record_even_when_json_is_complete() -> TestResult {
        let mut file = tempfile::NamedTempFile::new()?;
        let line = record().to_jsonl_line()?;
        file.write_all(line.trim_end_matches('\n').as_bytes())?;

        let Some(result) = TranscriptReader::open(file.path())?.next() else {
            return Err(TestError::Missing("the partial record must be observed"));
        };
        let Err(error) = result else {
            return Err(TestError::Unexpected(
                "expected the partial record to be rejected".to_owned(),
            ));
        };

        assert!(matches!(
            error,
            SessionStoreError::CorruptRecord { detail }
                if detail == "unterminated final JSONL record"
        ));
        Ok(())
    }

    #[test]
    fn rejects_a_record_that_exceeds_the_maximum_size() -> TestResult {
        let mut file = tempfile::NamedTempFile::new()?;
        file.write_all(&vec![b' '; super::MAX_RECORD_BYTES])?;
        file.write_all(b"{}\n")?;

        let Some(result) = TranscriptReader::open(file.path())?.next() else {
            return Err(TestError::Missing("the oversized record must be observed"));
        };
        let Err(error) = result else {
            return Err(TestError::Unexpected(
                "expected the oversized record to be rejected".to_owned(),
            ));
        };

        assert!(matches!(
            error,
            SessionStoreError::CorruptRecord { detail }
                if detail == format!(
                    "transcript record exceeds maximum size of {} bytes",
                    super::MAX_RECORD_BYTES
                )
        ));
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn rejects_symlink_without_reading_target() -> TestResult {
        use std::os::unix::fs::symlink;

        let temp = tempfile::tempdir()?;
        let target = temp.path().join("outside-transcript.jsonl");
        let link = temp.path().join("session.jsonl");
        std::fs::write(&target, b"not a transcript\n")?;
        symlink(&target, &link)?;

        let error = match TranscriptReader::open(&link) {
            Err(error) => error,
            Ok(_) => {
                return Err(TestError::Unexpected(
                    "expected a symlink rejection".to_owned(),
                ));
            }
        };

        match error {
            SessionStoreError::Io(error) => {
                assert_eq!(error.kind(), std::io::ErrorKind::InvalidInput);
            }
            error => {
                return Err(TestError::Unexpected(format!(
                    "expected a symlink rejection, got {error:?}"
                )));
            }
        }
        assert_eq!(std::fs::read_to_string(target)?, "not a transcript\n");
        Ok(())
    }
}
