//! Which tools a reply used. One sealed file beside the conversation holds
//! the reply, the kind of each tool and how the call ended. No argument,
//! result, name or address is stored. Losing it changes no reply, so a
//! missing row means unknown and never that no tool was used.

use std::{
    ffi::OsStr,
    fs::{File, TryLockError},
    io::{self, Read as _},
    os::{fd::AsFd as _, unix::fs::MetadataExt as _},
    path::Path,
    time::Duration,
};

use harw_fsutil::{
    AtomicWriteOptions, AtomicWriteOutcome, EntryType, OpenMode, ensure_owned_directory,
    ensure_private_regular, entry_type_at, open_beneath, open_dir_at, same_file_at,
    write_atomic_at_checked,
};
use harw_protocol::uia::{AssistantChatToolClass, AssistantInstanceKey};
use harw_session_host::{HostError, uia_catalog::PersonalUiaRecord};
use harw_types::ItemId;
use serde::{Deserialize, Serialize};
use zeroize::Zeroizing;

use super::MAX_CALLS;
use crate::{
    personal_uia_memory::custody,
    personal_uia_provision::{STORE, open_private},
    session_serve_remote::personal_uia::load_profile,
};

const VERSION: u8 = 1;
const PURPOSE: &str = "chat-tools-used";
const FILE: &str = "chat-tools-used-v1.sealed";
const LOCK: &str = ".chat-tools-used.lock";
const MAX_CIPHERTEXT: u64 = 512 * 1024;
const MAX_PLAINTEXT: usize = 128 * 1024;
/// The newest replies with tools.
const MAX_ROWS: usize = 512;
/// Together about 100 ms. The holder writes one small file.
const LOCK_TRIES: u32 = 5;
const LOCK_POLL: Duration = Duration::from_millis(25);

/// The source of a tool. Several tools of one source look the same here.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum UsedTool {
    Peer,
    Investigation,
    Status,
    Sessions,
    Web,
    Work,
    Proposals,
    HostFiles,
    HostCommands,
}

impl UsedTool {
    /// What the owner enables for it. The first two have a permission of
    /// their own.
    pub(super) fn class(self) -> Option<AssistantChatToolClass> {
        match self {
            Self::Peer | Self::Investigation => None,
            Self::Status => Some(AssistantChatToolClass::Status),
            Self::Sessions => Some(AssistantChatToolClass::Sessions),
            Self::Web => Some(AssistantChatToolClass::Web),
            Self::Work => Some(AssistantChatToolClass::Work),
            Self::Proposals => Some(AssistantChatToolClass::Proposals),
            Self::HostFiles => Some(AssistantChatToolClass::HostFiles),
            Self::HostCommands => Some(AssistantChatToolClass::HostCommands),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum UsedOutcome {
    Done,
    Refused,
    /// Something may have happened.
    Unknown,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Used {
    pub(crate) tool: UsedTool,
    pub(crate) outcome: UsedOutcome,
}

#[derive(Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Row {
    reply: ItemId,
    used: Vec<Used>,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Stored {
    version: u8,
    /// Oldest first.
    rows: Vec<Row>,
}

impl Default for Stored {
    fn default() -> Self {
        Self {
            version: VERSION,
            rows: Vec::new(),
        }
    }
}

impl Stored {
    fn add(&mut self, reply: &ItemId, used: &[Used]) {
        self.rows.push(Row {
            reply: reply.clone(),
            used: used.to_vec(),
        });
        let surplus = self.rows.len().saturating_sub(MAX_ROWS);
        self.rows.drain(..surplus);
    }

    fn valid(&self) -> bool {
        self.version == VERSION
            && self.rows.len() <= MAX_ROWS
            && self
                .rows
                .iter()
                .all(|row| (1..=MAX_CALLS).contains(&row.used.len()))
    }
}

fn unavailable() -> HostError {
    HostError::Storage("Personal UIA tool record is unavailable".into())
}

/// Remember the tools of one stored reply. Blocks. A reply without a tool has
/// no row, and an existing row is never changed.
pub(crate) fn record(
    remote_dir: &Path,
    record: &PersonalUiaRecord,
    reply: &ItemId,
    used: &[Used],
) -> Result<(), HostError> {
    if used.is_empty() {
        return Ok(());
    }
    let key = &record.instance;
    let remote = open_private(remote_dir)?;
    let slot = load_profile(&remote)?
        .slot(key)
        .ok_or(HostError::NotFound)?;
    let state = open_dir_at(remote.as_fd(), Path::new(STORE))?;
    append(&slot.open_root(&state, key)?, key, reply, used)
}

/// The tools of these replies, in the same order. None means not recorded,
/// which is not the same as no tool.
pub(crate) fn recorded(
    dir: &File,
    record: &PersonalUiaRecord,
    replies: &[ItemId],
) -> Result<Vec<Option<Vec<Used>>>, HostError> {
    let stored = read(dir, &record.instance)?;
    Ok(replies
        .iter()
        .map(|reply| {
            let row = stored.rows.iter().find(|row| row.reply == *reply)?;
            Some(row.used.clone())
        })
        .collect())
}

fn append(
    instance: &File,
    key: &AssistantInstanceKey,
    reply: &ItemId,
    used: &[Used],
) -> Result<(), HostError> {
    let lock = lock(instance)?;
    let mut stored = read(instance, key)?;
    if stored.rows.iter().any(|row| row.reply == *reply) {
        return Ok(());
    }
    stored.add(reply, used);
    if !stored.valid() {
        return Err(unavailable());
    }
    let clear = Zeroizing::new(serde_json::to_vec(&stored).map_err(|_| unavailable())?);
    if clear.len() > MAX_PLAINTEXT {
        return Err(unavailable());
    }
    let bytes = custody::seal(instance, PURPOSE, &scope(key)?, &clear)?;
    if bytes.len() as u64 > MAX_CIPHERTEXT {
        return Err(unavailable());
    }
    match write_atomic_at_checked(
        instance.as_fd(),
        OsStr::new(FILE),
        &bytes,
        AtomicWriteOptions::private(),
        || {
            if holds(instance, &lock)? {
                Ok(())
            } else {
                Err(io::ErrorKind::PermissionDenied.into())
            }
        },
    )? {
        AtomicWriteOutcome::Committed => Ok(()),
        AtomicWriteOutcome::DurabilityUncertain(_) => Err(unavailable()),
    }
}

/// Waits only for a few short polls and then reports `Busy`.
fn lock(instance: &File) -> Result<File, HostError> {
    require_private(instance)?;
    let path = Path::new(LOCK);
    if entry_type_at(instance.as_fd(), path)?.is_some_and(|kind| kind != EntryType::File) {
        return Err(unavailable());
    }
    let lock = open_beneath(
        instance.as_fd(),
        path,
        OpenMode {
            create: true,
            ..OpenMode::read_write()
        },
    )?;
    ensure_private_regular(&lock)?;
    for attempt in 1.. {
        match lock.try_lock() {
            Ok(()) => break,
            Err(TryLockError::WouldBlock) if attempt < LOCK_TRIES => {
                std::thread::sleep(LOCK_POLL);
            }
            Err(TryLockError::WouldBlock) => {
                return Err(HostError::Busy("Personal UIA tool record is busy".into()));
            }
            Err(TryLockError::Error(error)) => return Err(error.into()),
        }
    }
    if !holds(instance, &lock)? {
        return Err(unavailable());
    }
    Ok(lock)
}

fn holds(instance: &File, lock: &File) -> io::Result<bool> {
    Ok(lock.metadata()?.nlink() == 1 && same_file_at(instance.as_fd(), Path::new(LOCK), lock)?)
}

fn scope(key: &AssistantInstanceKey) -> Result<Vec<u8>, HostError> {
    serde_json::to_vec(&("harw.personal-uia.chat-tools-used/v1", FILE, key))
        .map_err(|_| unavailable())
}

/// Without a file nothing was recorded yet. A damaged one is an error.
fn read(instance: &File, key: &AssistantInstanceKey) -> Result<Stored, HostError> {
    require_private(instance)?;
    let path = Path::new(FILE);
    match entry_type_at(instance.as_fd(), path)? {
        None => return Ok(Stored::default()),
        Some(EntryType::File) => {}
        Some(_) => return Err(unavailable()),
    }
    let open = || open_beneath(instance.as_fd(), path, OpenMode::read_only());
    let mut file = open()?;
    // A reader holds no lock. A file that was just replaced has no link left,
    // and one more try finds its successor.
    if file.metadata()?.nlink() == 0 {
        file = open()?;
    }
    ensure_private_regular(&file)?;
    let meta = file.metadata()?;
    if meta.nlink() != 1 || meta.len() > MAX_CIPHERTEXT {
        return Err(unavailable());
    }
    let mut sealed = Vec::new();
    (&file).take(MAX_CIPHERTEXT + 1).read_to_end(&mut sealed)?;
    if sealed.len() as u64 != meta.len() {
        return Err(unavailable());
    }
    let clear = custody::open(instance, PURPOSE, &scope(key)?, &sealed)?;
    if clear.len() > MAX_PLAINTEXT {
        return Err(unavailable());
    }
    let stored: Stored = serde_json::from_slice(&clear).map_err(|_| unavailable())?;
    stored.valid().then_some(stored).ok_or_else(unavailable)
}

fn require_private(instance: &File) -> Result<(), HostError> {
    ensure_owned_directory(instance)?;
    if instance.metadata()?.mode() & 0o077 != 0 {
        return Err(unavailable());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::personal_uia_policy::tests::{TestResult, instance};

    const WEB: Used = Used {
        tool: UsedTool::Web,
        outcome: UsedOutcome::Done,
    };
    const WORK: Used = Used {
        tool: UsedTool::Work,
        outcome: UsedOutcome::Unknown,
    };

    #[test]
    fn a_reply_keeps_its_tools_and_others_stay_unknown() -> TestResult {
        let (_root, remote, assistant) = instance()?;
        let directory = open_private(&remote.join(STORE))?;
        let (with, without) = (ItemId::new(), ItemId::new());
        let ids = [without.clone(), with.clone()];
        assert_eq!(recorded(&directory, &assistant, &ids)?, [None, None]);
        record(&remote, &assistant, &without, &[])?;
        // Neither the read nor a reply without a tool creates a file.
        assert!(!remote.join(STORE).join(FILE).exists());

        record(&remote, &assistant, &with, &[WEB, WORK])?;
        record(&remote, &assistant, &with, &[WEB])?;
        assert_eq!(
            recorded(&directory, &assistant, &ids)?,
            [None, Some(vec![WEB, WORK])]
        );
        let too_many = record(&remote, &assistant, &without, &[WEB, WEB, WEB]);
        assert!(too_many.is_err());
        let sealed = std::fs::read(remote.join(STORE).join(FILE))?;
        assert!(!String::from_utf8_lossy(&sealed).contains(with.as_str()));

        std::fs::write(remote.join(STORE).join(FILE), b"{}")?;
        assert!(recorded(&directory, &assistant, &ids).is_err());
        Ok(())
    }

    #[test]
    fn only_the_newest_rows_stay() -> TestResult {
        let (_root, remote, assistant) = instance()?;
        let directory = open_private(&remote.join(STORE))?;
        let ids: Vec<ItemId> = (0..=MAX_ROWS).map(|_| ItemId::new()).collect();
        let mut full = Stored::default();
        for reply in &ids {
            full.add(reply, &[WEB, WORK]);
        }
        assert_eq!(full.rows.len(), MAX_ROWS);
        assert_eq!(full.rows.first().map(|row| &row.reply), ids.get(1));
        assert_eq!(full.rows.last().map(|row| &row.reply), ids.last());

        // A full record has room in the file.
        assert!(full.valid() && serde_json::to_vec(&full)?.len() <= MAX_PLAINTEXT);
        let sealed = custody::seal(
            &directory,
            PURPOSE,
            &scope(&assistant.instance)?,
            &serde_json::to_vec(&full)?,
        )?;
        assert!(sealed.len() as u64 <= MAX_CIPHERTEXT);
        Ok(())
    }

    #[test]
    fn only_the_two_older_tools_have_no_class() {
        for (tool, class) in [
            (UsedTool::Peer, None),
            (UsedTool::Investigation, None),
            (UsedTool::Status, Some(AssistantChatToolClass::Status)),
            (UsedTool::Sessions, Some(AssistantChatToolClass::Sessions)),
            (UsedTool::Web, Some(AssistantChatToolClass::Web)),
            (UsedTool::Work, Some(AssistantChatToolClass::Work)),
            (UsedTool::Proposals, Some(AssistantChatToolClass::Proposals)),
            (UsedTool::HostFiles, Some(AssistantChatToolClass::HostFiles)),
            (
                UsedTool::HostCommands,
                Some(AssistantChatToolClass::HostCommands),
            ),
        ] {
            assert_eq!(tool.class(), class);
        }
    }
}
