//! Explicit owner repair of an unusable audit history (spec §4.2).
//!
//! A damaged history refuses every change until the files are restored. An
//! owner without a backup can start a new chain instead. Nothing in this crate
//! calls [`SecretStore::repair_audit_history`] on its own.
//!
//! There is one commit point: the atomic replacement of `audit.log`. Before
//! it, the unusable files are only copied, never moved, so a failure or a
//! crash leaves the store as unusable as it was. After it, the first event of
//! the new chain records what was lost and the digest of the old
//! `checkpoints.log`. If that file is still in place, the loader recognises it
//! by the digest (`checkpoints_set_aside` in `store.rs`).

use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};

use harw_fsutil::{AtomicWriteOutcome, OpenMode, open_nofollow};

use crate::audit::chain::{
    AUDIT_FORMAT_VERSION, AUDIT_MAGIC, AuditLog, load_persisted_audit_log, sha256,
};
use crate::audit::checkpoint::{CHECKPOINT_FORMAT_VERSION, CHECKPOINT_MAGIC, CheckpointLog};
use crate::audit::event::{Actor, AuditEvent, SubjectRef};
use crate::error::{AuditResult, SecretsError, SecretsResult};

use super::{
    AUDIT_FILE, CHECKPOINT_FILE, STORE_LOCK_TIMEOUT, SecretStore, atomic_write, entry_exists,
    load_audit_state, load_index, lock_store, persist_audit_log, persist_checkpoint_log,
    recover_secrets_directory, replacement_pending, require_durable, sync_directory,
};

/// Action of the event that starts a new chain after a repair. The text must
/// never change: persisted logs contain it.
pub(super) const HISTORY_BREAK_ACTION: &str = "audit.history_break";

/// Directory directly below the store root that keeps the set-aside files. It
/// must not be inside `secrets/`, where unknown entries are refused.
const SET_ASIDE_DIRECTORY: &str = "audit-set-aside";

/// Domain separation of the confirmation code.
const CONFIRMATION_DOMAIN: &[u8] = b"HARW-AUDIT-REPAIR\0";

/// Subject kinds of the break event. Persisted, like the action.
const REASON_SUBJECT: &str = "audit.break_reason";
const AUDIT_FILE_SUBJECT: &str = "audit.log";
const CHECKPOINT_FILE_SUBJECT: &str = "checkpoints.log";
const SET_ASIDE_SUBJECT: &str = "audit.set_aside";

/// Subject texts of the break event. Persisted, like the action.
const FILE_MISSING: &str = "missing";
const NOTHING_SET_ASIDE: &str = "none";

/// What a repair found at the place of one history file.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum HistoryFileState {
    /// The file did not exist.
    Missing,
    /// The file existed with this length and SHA-256 digest.
    Present { bytes: u64, sha256: [u8; 32] },
    /// The break event does not say it in a known form.
    Unknown,
}

impl HistoryFileState {
    fn of(content: Option<&[u8]>) -> Self {
        match content {
            None => Self::Missing,
            Some(content) => Self::Present {
                bytes: content.len() as u64,
                sha256: sha256(content),
            },
        }
    }

    /// The persisted text of this state.
    fn to_subject(self) -> String {
        match self {
            Self::Missing => FILE_MISSING.to_owned(),
            Self::Present { bytes, sha256 } => format!("sha256:{};bytes={bytes}", hex(&sha256)),
            Self::Unknown => "unknown".to_owned(),
        }
    }

    /// Read a persisted text. Only the exact form of [`Self::to_subject`]
    /// counts; everything else is [`Self::Unknown`].
    fn from_subject(text: &str) -> Self {
        if text == FILE_MISSING {
            return Self::Missing;
        }
        let state = text
            .strip_prefix("sha256:")
            .and_then(|rest| rest.split_once(";bytes="))
            .and_then(|(digest, bytes)| {
                Some(Self::Present {
                    bytes: bytes.parse().ok()?,
                    sha256: parse_digest(digest)?,
                })
            });
        match state {
            Some(state) if state.to_subject() == text => state,
            _ => Self::Unknown,
        }
    }
}

/// What [`SecretStore::repair_audit_history`] would do now.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct AuditHistoryRepairPreview {
    /// Why the history is unusable, as in
    /// [`SecretsError::AuditHistoryUnusable`].
    pub reason: &'static str,
    /// The current `audit.log`.
    pub audit_log: HistoryFileState,
    /// The current `checkpoints.log`.
    pub checkpoints_log: HistoryFileState,
    /// Absolute directory that would receive the unchanged copies. `None` if
    /// both files are missing, because there is nothing to keep.
    pub set_aside: Option<PathBuf>,
    /// Number of stored secrets. They all stay as they are.
    pub secrets_kept: usize,
    /// A file has a higher format version than this build supports. The
    /// history may then be intact and only written by a newer harw: the owner
    /// should update harw first instead of repairing. This is a warning; it
    /// does not refuse the repair.
    pub possibly_newer_format: bool,
    /// Code that [`SecretStore::repair_audit_history`] requires, 32 lowercase
    /// hex digits. It is bound to the content of both files.
    pub confirmation: String,
}

/// The recorded start of a new chain after a repair. Everything that happened
/// before it is missing from the chain.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct AuditHistoryBreak {
    /// When the repair happened.
    pub recorded_at: jiff::Timestamp,
    /// Who asked for the repair.
    pub actor: Actor,
    /// Why the old history was unusable. `None` if the event does not say it.
    pub reason: Option<String>,
    /// The old `audit.log`.
    pub audit_log: HistoryFileState,
    /// The old `checkpoints.log`.
    pub checkpoints_log: HistoryFileState,
    /// Directory of the copies relative to the store root,
    /// `audit-set-aside/<code>`. `None` if nothing was set aside or the event
    /// does not say it in a known form.
    pub set_aside: Option<String>,
}

/// The break recorded in `audit`. Only the first event of a log can be one. A
/// subject that is missing or malformed becomes unknown and never hides the
/// break itself.
pub(super) fn break_of(audit: &AuditLog) -> Option<AuditHistoryBreak> {
    audit
        .events()
        .first()
        .filter(|event| event.action == HISTORY_BREAK_ACTION)
        .map(break_from_event)
}

fn break_from_event(event: &AuditEvent) -> AuditHistoryBreak {
    let subject = |kind: &str| {
        event
            .subjects
            .iter()
            .find(|subject| subject.kind == kind)
            .map(|subject| subject.id.as_str())
    };
    let file = |kind: &str| {
        subject(kind).map_or(HistoryFileState::Unknown, HistoryFileState::from_subject)
    };
    AuditHistoryBreak {
        recorded_at: event.recorded_at,
        actor: event.actor.clone(),
        reason: subject(REASON_SUBJECT).map(str::to_owned),
        audit_log: file(AUDIT_FILE_SUBJECT),
        checkpoints_log: file(CHECKPOINT_FILE_SUBJECT),
        set_aside: subject(SET_ASIDE_SUBJECT)
            .filter(|text| is_set_aside_text(text))
            .map(str::to_owned),
    }
}

impl SecretStore {
    /// Say what [`Self::repair_audit_history`] would do, and return the code
    /// it requires. This writes nothing. It takes the store lock, so that no
    /// other handle changes the files meanwhile.
    ///
    /// # Errors
    /// - [`SecretsError::AuditHistoryIntact`]: there is nothing to repair. A
    ///   store that does not exist yet counts as intact.
    /// - [`SecretsError::AuditHistoryNotRepairable`]: a key rotation was
    ///   interrupted, or a history file is a symlink or a directory.
    /// - [`SecretsError::Io`]: the files could not be looked at. That is not
    ///   damage.
    /// - [`SecretsError::StoreBusy`] and the errors of [`Self::open`].
    pub fn preview_audit_history_repair(&self) -> SecretsResult<AuditHistoryRepairPreview> {
        // Taking the lock would create the root.
        if !entry_exists(&self.root)? {
            return Err(SecretsError::AuditHistoryIntact);
        }
        let _lock = lock_store(&self.root, STORE_LOCK_TIMEOUT)?;
        // Finishing the rotation would write.
        if replacement_pending(&self.root)? {
            return Err(SecretsError::AuditHistoryNotRepairable {
                reason: "a key rotation was interrupted; open the store again first",
            });
        }
        let index = load_index(&self.root, self.key_version)?;
        let plan = RepairPlan::inspect(&self.root, !index.is_empty())?;
        let set_aside = match plan.set_aside() {
            Some(relative) => Some(std::path::absolute(self.root.join(relative))?),
            None => None,
        };
        Ok(AuditHistoryRepairPreview {
            reason: plan.reason,
            audit_log: plan.audit_log.state,
            checkpoints_log: plan.checkpoints_log.state,
            set_aside,
            secrets_kept: index.len(),
            possibly_newer_format: plan.possibly_newer_format(),
            confirmation: plan.confirmation,
        })
    }

    /// Give up the unusable audit history and start a new chain, on the
    /// explicit order of the owner. `confirmation` is the code of
    /// [`Self::preview_audit_history_repair`], `operator` the name that the
    /// history records.
    ///
    /// The unusable files are first copied unchanged to
    /// `audit-set-aside/<code>/`. Then `audit.log` is replaced by a chain
    /// whose only event, `audit.history_break`, records the reason, both old
    /// files and the directory. The old events are not carried over: they
    /// exist only in the copies. The stored secrets are not touched, and no
    /// KEK is needed.
    ///
    /// On an error `audit.log` and `checkpoints.log` are still the old files,
    /// and the same code can be used again. After `audit.log` was replaced this
    /// returns `Ok`, even if the final directory sync failed
    /// ([`Self::audit_durability_uncertain`]). Of two handles that repair at
    /// once, one succeeds and the other finds the history intact.
    ///
    /// # Errors
    /// - [`SecretsError::AuditHistoryIntact`]: there is nothing to repair.
    /// - [`SecretsError::AuditHistoryChanged`]: `confirmation` does not belong
    ///   to the files as they are now.
    /// - [`SecretsError::AuditHistoryNotRepairable`]: `operator` is empty, a
    ///   history file is a symlink or a directory, or the set-aside directory
    ///   holds other content.
    /// - [`SecretsError::Io`], [`SecretsError::StoreBusy`] and the errors of
    ///   [`Self::open`].
    pub fn repair_audit_history(
        &mut self,
        operator: &str,
        confirmation: &str,
    ) -> SecretsResult<AuditHistoryBreak> {
        let operator = operator.trim();
        if operator.is_empty() {
            return Err(SecretsError::AuditHistoryNotRepairable {
                reason: "no operator was named",
            });
        }
        // Taking the lock would create the root.
        if !entry_exists(&self.root)? {
            return Err(SecretsError::AuditHistoryIntact);
        }
        // Not `begin_mutation`: it refuses an unusable history.
        let _lock = lock_store(&self.root, STORE_LOCK_TIMEOUT)?;
        recover_secrets_directory(&self.root)?;
        let index = load_index(&self.root, self.key_version)?;
        let plan = RepairPlan::inspect(&self.root, !index.is_empty())?;
        if confirmation.trim() != plan.confirmation {
            return Err(SecretsError::AuditHistoryChanged);
        }
        plan.copy_aside(&self.root)?;

        let mut next = AuditLog::new();
        let recorded = break_from_event(next.append(
            Actor::Operator(operator.to_owned()),
            HISTORY_BREAK_ACTION,
            plan.subjects(),
        ));
        let outcome = persist_audit_log(&self.root, &next)?;
        self.note_commit(&outcome);
        self.index = index;
        self.audit = next;
        self.checkpoints = CheckpointLog::new();
        self.audit_history_known = true;
        // If the commit may still be undone by a crash, the old checkpoints.log
        // must stay: beside the old audit.log an empty one would hide that
        // checkpoints were lost. A failure here is no failure of the repair,
        // because the loader recognises the old file by the recorded digest.
        if matches!(outcome, AtomicWriteOutcome::Committed) {
            let _ = persist_checkpoint_log(&self.root, &self.checkpoints);
        }
        Ok(recorded)
    }

    /// The break at the start of [`Self::audit_log`], if the history was ever
    /// given up by [`Self::repair_audit_history`]. `None` while
    /// [`Self::audit_history_known`] is `false` means unknown, not that there
    /// was no break.
    #[must_use]
    pub fn audit_history_break(&self) -> Option<AuditHistoryBreak> {
        if !self.audit_history_known {
            return None;
        }
        break_of(&self.audit)
    }

    /// Like [`Self::audit_history_break`], but from `audit.log` as it is on
    /// disk now. This changes neither the handle nor the disk, takes no lock
    /// and works on a handle from [`Self::new`]. `None` means that the file is
    /// missing or intact without a break.
    ///
    /// # Errors
    /// Those of [`crate::audit::chain::load_and_verify_persisted_chain`].
    pub fn persisted_audit_history_break(&self) -> AuditResult<Option<AuditHistoryBreak>> {
        let audit = load_persisted_audit_log(&self.root.join(AUDIT_FILE))?;
        Ok(audit.as_ref().and_then(break_of))
    }
}

/// One history file as it was read under the store lock.
struct HistoryFile {
    content: Option<Vec<u8>>,
    state: HistoryFileState,
}

impl HistoryFile {
    fn read(path: &Path) -> SecretsResult<Self> {
        let content = read_history_file(path)?;
        let state = HistoryFileState::of(content.as_deref());
        Ok(Self { content, state })
    }

    /// Whether the header names a higher format version than `supported`.
    fn has_newer_format(&self, magic: &[u8], supported: u32) -> bool {
        self.content
            .as_deref()
            .and_then(|content| content.strip_prefix(magic))
            .and_then(|rest| rest.first_chunk::<4>())
            .is_some_and(|version| u32::from_be_bytes(*version) > supported)
    }
}

/// The unusable history, read once. The caller holds the store lock.
struct RepairPlan {
    reason: &'static str,
    audit_log: HistoryFile,
    checkpoints_log: HistoryFile,
    confirmation: String,
}

impl RepairPlan {
    /// Judge the history with the regular loader. Only its verdict "unusable"
    /// leads to a plan: an I/O error means that nobody could look.
    fn inspect(root: &Path, has_secrets: bool) -> SecretsResult<Self> {
        let reason = match load_audit_state(root, has_secrets) {
            Ok(_) => return Err(SecretsError::AuditHistoryIntact),
            Err(SecretsError::AuditHistoryUnusable { reason }) => reason,
            Err(error) => return Err(error),
        };
        let audit_log = HistoryFile::read(&root.join(AUDIT_FILE))?;
        let checkpoints_log = HistoryFile::read(&root.join(CHECKPOINT_FILE))?;
        let confirmation = confirmation_code([&audit_log, &checkpoints_log]);
        Ok(Self {
            reason,
            audit_log,
            checkpoints_log,
            confirmation,
        })
    }

    /// Set-aside directory relative to the root, or `None` if there is no
    /// file to keep.
    fn set_aside(&self) -> Option<String> {
        (self.audit_log.content.is_some() || self.checkpoints_log.content.is_some())
            .then(|| format!("{SET_ASIDE_DIRECTORY}/{}", self.confirmation))
    }

    fn possibly_newer_format(&self) -> bool {
        self.audit_log
            .has_newer_format(AUDIT_MAGIC, AUDIT_FORMAT_VERSION)
            || self
                .checkpoints_log
                .has_newer_format(CHECKPOINT_MAGIC, CHECKPOINT_FORMAT_VERSION)
    }

    fn subjects(&self) -> Vec<SubjectRef> {
        let set_aside = self.set_aside();
        vec![
            SubjectRef::new(REASON_SUBJECT, self.reason),
            SubjectRef::new(AUDIT_FILE_SUBJECT, &self.audit_log.state.to_subject()),
            SubjectRef::new(
                CHECKPOINT_FILE_SUBJECT,
                &self.checkpoints_log.state.to_subject(),
            ),
            SubjectRef::new(
                SET_ASIDE_SUBJECT,
                set_aside.as_deref().unwrap_or(NOTHING_SET_ASIDE),
            ),
        ]
    }

    /// Copy the files that exist to the set-aside directory and make the
    /// copies durable. The directory name follows from the content, so a
    /// repeated attempt finds its own copies again.
    fn copy_aside(&self, root: &Path) -> SecretsResult<()> {
        if self.set_aside().is_none() {
            return Ok(());
        }
        let parent = root.join(SET_ASIDE_DIRECTORY);
        create_real_directory(&parent)?;
        sync_directory(root)?;
        let directory = parent.join(&self.confirmation);
        create_real_directory(&directory)?;
        sync_directory(&parent)?;

        let files = [
            (AUDIT_FILE, self.audit_log.content.as_deref()),
            (CHECKPOINT_FILE, self.checkpoints_log.content.as_deref()),
        ];
        for (name, content) in files {
            let copy = directory.join(name);
            let existing = read_regular_file(&copy, OTHER_CONTENT)?;
            match (content, existing) {
                (None, None) => continue,
                (Some(content), None) => {
                    atomic_write(&directory, name, content).and_then(require_durable)?;
                }
                (Some(content), Some(existing)) if existing == content => {}
                (_, Some(_)) => {
                    return Err(SecretsError::AuditHistoryNotRepairable {
                        reason: OTHER_CONTENT,
                    });
                }
            }
            let permissions = fs::symlink_metadata(root.join(name))?.permissions();
            fs::set_permissions(&copy, permissions)?;
        }
        // Reused copies may come from an attempt that failed to sync them.
        sync_directory(&directory)?;
        for (name, content) in files {
            if read_regular_file(&directory.join(name), OTHER_CONTENT)?.as_deref() != content {
                return Err(SecretsError::AuditHistoryNotRepairable {
                    reason: "a set-aside copy does not match its original",
                });
            }
        }
        Ok(())
    }
}

/// Reason for refusing a set-aside directory that this repair did not fill.
const OTHER_CONTENT: &str = "the set-aside directory already holds other content";

/// First 16 bytes, in hex, of a digest over which files exist and what they
/// contain.
fn confirmation_code(files: [&HistoryFile; 2]) -> String {
    let mut input = Vec::from(CONFIRMATION_DOMAIN);
    for file in files {
        match file.content.as_deref() {
            None => input.push(0),
            Some(content) => {
                input.push(1);
                input.extend_from_slice(&(content.len() as u64).to_be_bytes());
                input.extend_from_slice(&sha256(content));
            }
        }
    }
    hex(&sha256(&input)[..16])
}

/// Read `audit.log` or `checkpoints.log`; `None` means that it is missing.
fn read_history_file(path: &Path) -> SecretsResult<Option<Vec<u8>>> {
    read_regular_file(path, "audit.log or checkpoints.log is not a regular file")
}

/// Read a regular file without following a symlink; `None` means that it is
/// missing. Anything that is not a regular file is refused with `not_regular`.
fn read_regular_file(path: &Path, not_regular: &'static str) -> SecretsResult<Option<Vec<u8>>> {
    let refused = || SecretsError::AuditHistoryNotRepairable {
        reason: not_regular,
    };
    match fs::symlink_metadata(path) {
        Ok(metadata) if metadata.file_type().is_file() => {}
        Ok(_) => return Err(refused()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(SecretsError::Io(error)),
    }
    let mut file = open_nofollow(path, OpenMode::read_only())?;
    if !file.metadata()?.is_file() {
        return Err(refused());
    }
    let mut content = Vec::new();
    file.read_to_end(&mut content)?;
    Ok(Some(content))
}

/// Create `path` unless it already is a directory. A symlink to one is refused.
/// On Unix a new directory is private to its owner from creation.
fn create_real_directory(path: &Path) -> SecretsResult<()> {
    if is_real_directory(path)? {
        return Ok(());
    }
    #[cfg_attr(not(unix), expect(unused_mut, reason = "only Unix sets a mode"))]
    let mut builder = fs::DirBuilder::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    match builder.create(path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
            if is_real_directory(path)? {
                Ok(())
            } else {
                Err(SecretsError::Io(error))
            }
        }
        Err(error) => Err(SecretsError::Io(error)),
    }
}

fn is_real_directory(path: &Path) -> SecretsResult<bool> {
    match fs::symlink_metadata(path) {
        Ok(metadata) if metadata.is_dir() => Ok(true),
        Ok(_) => Err(SecretsError::AuditHistoryNotRepairable {
            reason: "the set-aside path is not a directory",
        }),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(SecretsError::Io(error)),
    }
}

/// Whether `text` is `audit-set-aside/<code>`. The text comes from a file, so
/// it is only shown and never opened.
fn is_set_aside_text(text: &str) -> bool {
    text.strip_prefix(SET_ASIDE_DIRECTORY)
        .and_then(|rest| rest.strip_prefix('/'))
        .is_some_and(|code| {
            code.len() == 32
                && code
                    .bytes()
                    .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
        })
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

fn parse_digest(text: &str) -> Option<[u8; 32]> {
    if text.len() != 64 || !text.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return None;
    }
    let mut digest = [0u8; 32];
    for (byte, pair) in digest.iter_mut().zip(text.as_bytes().as_chunks::<2>().0) {
        *byte = u8::from_str_radix(std::str::from_utf8(pair).ok()?, 16).ok()?;
    }
    Some(digest)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_exact_persisted_form_of_a_file_state_is_known() {
        for state in [
            HistoryFileState::Missing,
            HistoryFileState::of(Some(b"content")),
        ] {
            assert_eq!(HistoryFileState::from_subject(&state.to_subject()), state);
        }
        let digest = "ab".repeat(32);
        for text in [
            String::new(),
            "unknown".to_owned(),
            format!("sha256:{digest}"),
            format!("sha256:{digest};bytes="),
            format!("sha256:{digest};bytes=+7"),
            format!("sha256:{digest};bytes=07"),
            format!("sha256:{};bytes=7", digest.to_uppercase()),
            format!("sha256:{};bytes=7", &digest[..62]),
        ] {
            assert_eq!(
                HistoryFileState::from_subject(&text),
                HistoryFileState::Unknown,
                "{text}"
            );
        }
    }

    #[test]
    fn a_break_with_unreadable_subjects_is_still_a_break() {
        let mut audit = AuditLog::new();
        audit.append(
            Actor::System,
            HISTORY_BREAK_ACTION,
            vec![
                SubjectRef::new(AUDIT_FILE_SUBJECT, "something else"),
                SubjectRef::new(SET_ASIDE_SUBJECT, "audit-set-aside/../secrets"),
            ],
        );

        let recorded = break_of(&audit);

        assert!(matches!(
            recorded,
            Some(AuditHistoryBreak {
                reason: None,
                audit_log: HistoryFileState::Unknown,
                checkpoints_log: HistoryFileState::Unknown,
                set_aside: None,
                ..
            })
        ));
    }

    #[test]
    fn only_the_first_event_of_a_log_can_be_a_break() {
        let mut audit = AuditLog::new();
        assert!(break_of(&audit).is_none());
        audit.append(Actor::System, "secret.create", Vec::new());
        audit.append(Actor::System, HISTORY_BREAK_ACTION, Vec::new());

        assert!(break_of(&audit).is_none());
    }
}
