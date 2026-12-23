//! One sealed file next to the other private state of one instance. Reading
//! creates neither the file nor its lock, and a damaged file is an error,
//! never an empty one: it may have held a restriction.

use std::{
    ffi::OsStr,
    fs::{File, TryLockError},
    io::Read as _,
    os::{fd::AsFd as _, unix::fs::MetadataExt as _},
    path::Path,
    time::Duration,
};

use harw_fsutil::{
    AtomicWriteOptions, AtomicWriteOutcome, EntryType, OpenMode, ensure_owned_directory,
    ensure_private_regular, entry_type_at, open_beneath, same_file_at, write_atomic_at_checked,
};
use harw_protocol::uia::{
    AssistantChatRoute, AssistantChatToolClass, AssistantInstanceKey, AssistantTurnPurpose,
    AssistantTurnRestriction,
};
use harw_session_host::HostError;
use harw_types::ContentDigest;
use serde::{Deserialize, Deserializer, Serialize};
use zeroize::Zeroizing;

use super::unavailable;
use crate::personal_uia_memory::custody;

const VERSION: u8 = 1;
const PURPOSE: &str = "chat-settings";
pub(super) const FILE: &str = "chat-settings-v1.sealed";
const LOCK: &str = ".chat-settings.lock";
const MAX_CIPHERTEXT: u64 = 128 * 1024;
const MAX_PLAINTEXT: usize = 16 * 1024;
/// Enough for every request which one device can still repeat.
const MAX_MARKS: usize = 32;
/// Each one needs a revocation which was interrupted and never repeated.
const MAX_WITHDRAWALS: usize = 8;
/// Together about 100 ms. The holder writes one small file.
const LOCK_TRIES: u32 = 5;
const LOCK_POLL: Duration = Duration::from_millis(25);

/// The stored outcome of one confirmed request.
#[derive(Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Mark {
    pub(super) id: ContentDigest,
    pub(super) content: ContentDigest,
    pub(super) revision: u64,
    pub(super) receipt: ContentDigest,
}

/// What the owner chose for one conversation. It lasts until it is changed
/// and is never part of the catalog record.
#[derive(Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Settings {
    version: u8,
    /// Zero only for the defaults, which are never stored.
    pub(super) revision: u64,
    pub(super) default_purpose: Option<AssistantTurnPurpose>,
    pub(super) restriction: Option<AssistantTurnRestriction>,
    pub(super) worker: AssistantChatRoute,
    pub(super) reflection: AssistantChatRoute,
    /// The tools that the assistant may use in the conversation. Each class is
    /// enabled until withdrawn. A file of an earlier build enables none.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(super) tools: Vec<AssistantChatToolClass>,
    /// Confirmed revocations which may have ended only their disclosure. The
    /// same request finishes its own one, also after a restart and after
    /// other changes.
    #[serde(alias = "withdrawal", deserialize_with = "withdrawals")]
    pub(super) withdrawals: Vec<Mark>,
    pub(super) marks: Vec<Mark>,
}

/// Earlier builds stored at most one revocation, under the name `withdrawal`.
/// Such a file must stay readable, because an unreadable one refuses replies.
fn withdrawals<'de, D: Deserializer<'de>>(stored: D) -> Result<Vec<Mark>, D::Error> {
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum Stored {
        All(Vec<Mark>),
        One(Option<Mark>),
    }
    Ok(match Stored::deserialize(stored)? {
        Stored::All(marks) => marks,
        Stored::One(mark) => mark.into_iter().collect(),
    })
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            version: VERSION,
            revision: 0,
            default_purpose: None,
            restriction: None,
            worker: AssistantChatRoute::FollowAssistant {},
            reflection: AssistantChatRoute::FollowAssistant {},
            tools: Vec::new(),
            withdrawals: Vec::new(),
            marks: Vec::new(),
        }
    }
}

/// Only what the local rules of the host can resolve today.
pub(super) fn supported(purpose: AssistantTurnPurpose) -> bool {
    use AssistantTurnPurpose as P;
    matches!(
        purpose,
        P::Converse | P::Explain | P::ExploreIdea | P::Draft | P::Plan
    )
}

/// The classes that have tools today, in the order of the settings page. A
/// package that adds the first tool of another class adds it here.
pub(super) const TOOL_CLASSES: [AssistantChatToolClass; 7] = [
    AssistantChatToolClass::Status,
    AssistantChatToolClass::Sessions,
    AssistantChatToolClass::Web,
    AssistantChatToolClass::Work,
    AssistantChatToolClass::Proposals,
    AssistantChatToolClass::HostFiles,
    AssistantChatToolClass::HostCommands,
];

/// Every class is supported today. A later one is refused until its first tool
/// exists.
pub(super) fn tool_supported(class: AssistantChatToolClass) -> bool {
    TOOL_CLASSES.contains(&class)
}

impl Settings {
    /// Whether the owner enabled this class. It replaces no right of a device,
    /// and no such right replaces it.
    pub(crate) fn allows_tool(&self, class: AssistantChatToolClass) -> bool {
        self.tools.contains(&class)
    }

    fn valid(&self) -> bool {
        let route = |route: &AssistantChatRoute| match route {
            AssistantChatRoute::FollowAssistant {} => true,
            AssistantChatRoute::Model { choice } => {
                choice.effort.is_none() && choice.validate().is_ok()
            }
        };
        // Only an unfinished withdrawal is stored before the first revision.
        self.version == VERSION
            && (self.revision > 0 || !self.withdrawals.is_empty())
            && self.default_purpose.is_none_or(supported)
            && route(&self.worker)
            && route(&self.reflection)
            && self
                .tools
                .iter()
                .enumerate()
                .all(|(i, class)| tool_supported(*class) && !self.tools[..i].contains(class))
            && self.withdrawals.len() <= MAX_WITHDRAWALS
            && self.withdrawals.iter().enumerate().all(|(i, mark)| {
                (1..=self.revision.saturating_add(1)).contains(&mark.revision)
                    && self.committed(mark.id).is_none()
                    && !self.withdrawals[..i]
                        .iter()
                        .any(|other| other.id == mark.id)
            })
            && self.marks.len() <= MAX_MARKS
            && self.marks.iter().enumerate().all(|(i, mark)| {
                (1..=self.revision).contains(&mark.revision)
                    && !self.marks[..i].iter().any(|other| other.id == mark.id)
            })
    }

    pub(super) fn committed(&self, id: ContentDigest) -> Option<&Mark> {
        self.marks.iter().find(|mark| mark.id == id)
    }

    pub(super) fn interrupted(&self, id: ContentDigest) -> Option<&Mark> {
        self.withdrawals.iter().find(|mark| mark.id == id)
    }

    /// The same settings with a revocation which is about to happen. Only the
    /// oldest unfinished one is dropped, because a revocation must not wait.
    pub(super) fn begin_withdrawal(mut self, mark: Mark) -> Self {
        self.withdrawals.push(mark);
        let surplus = self.withdrawals.len().saturating_sub(MAX_WITHDRAWALS);
        self.withdrawals.drain(..surplus);
        self
    }

    /// The successor of these settings, with the oldest marks dropped. The
    /// late end of an interrupted revocation keeps a newer revision, and
    /// unfinished revocations of other requests stay.
    pub(super) fn commit(mut self, mark: Mark) -> Self {
        self.revision = self.revision.max(mark.revision);
        self.withdrawals.retain(|pending| pending.id != mark.id);
        self.marks.push(mark);
        let surplus = self.marks.len().saturating_sub(MAX_MARKS);
        self.marks.drain(..surplus);
        self
    }

    /// Everything a review binds. The marks change no setting.
    pub(super) fn choices(&self) -> impl Serialize + '_ {
        (
            self.revision,
            self.default_purpose,
            self.restriction,
            &self.worker,
            &self.reflection,
            &self.tools,
        )
    }
}

/// The exclusive right to replace the settings of one instance.
pub(super) struct Writer<'a> {
    instance: &'a File,
    key: &'a AssistantInstanceKey,
    lock: File,
}

impl<'a> Writer<'a> {
    /// Waits only for a few short polls and then reports `Busy`.
    pub(super) fn begin(
        instance: &'a File,
        key: &'a AssistantInstanceKey,
    ) -> Result<Self, HostError> {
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
                    return Err(HostError::Busy(
                        "Die Gesprächseinstellungen werden gerade geändert.".into(),
                    ));
                }
                Err(TryLockError::Error(error)) => return Err(error.into()),
            }
        }
        let writer = Self {
            instance,
            key,
            lock,
        };
        if !writer.holds()? {
            return Err(unavailable());
        }
        Ok(writer)
    }

    fn holds(&self) -> std::io::Result<bool> {
        Ok(self.lock.metadata()?.nlink() == 1
            && same_file_at(self.instance.as_fd(), Path::new(LOCK), &self.lock)?)
    }

    pub(super) fn read(&self) -> Result<Settings, HostError> {
        read(self.instance, self.key)
    }

    /// `authorized` is checked again directly before the file is replaced.
    /// After an uncertain write the caller must not repeat it.
    pub(super) fn save(
        &self,
        settings: &Settings,
        authorized: impl FnOnce() -> bool,
    ) -> Result<(), HostError> {
        if !settings.valid() {
            return Err(unavailable());
        }
        let clear = Zeroizing::new(serde_json::to_vec(settings).map_err(|_| unavailable())?);
        if clear.len() > MAX_PLAINTEXT {
            return Err(unavailable());
        }
        let bytes = custody::seal(self.instance, PURPOSE, &scope(self.key)?, &clear)?;
        if bytes.len() as u64 > MAX_CIPHERTEXT {
            return Err(unavailable());
        }
        match write_atomic_at_checked(
            self.instance.as_fd(),
            OsStr::new(FILE),
            &bytes,
            AtomicWriteOptions::private(),
            || {
                if !self.holds()? || !authorized() {
                    return Err(std::io::Error::from(std::io::ErrorKind::PermissionDenied));
                }
                Ok(())
            },
        )? {
            AtomicWriteOutcome::Committed => Ok(()),
            AtomicWriteOutcome::DurabilityUncertain(_) => Err(HostError::Storage(
                "Der Speicherstatus der Gesprächseinstellungen ist unklar. Prüfe den Stand erneut."
                    .into(),
            )),
        }
    }
}

fn scope(key: &AssistantInstanceKey) -> Result<Vec<u8>, HostError> {
    serde_json::to_vec(&("harw.personal-uia.chat-settings/v1", FILE, key))
        .map_err(|_| unavailable())
}

/// Without a file the defaults hold.
pub(super) fn read(instance: &File, key: &AssistantInstanceKey) -> Result<Settings, HostError> {
    require_private(instance)?;
    let path = Path::new(FILE);
    match entry_type_at(instance.as_fd(), path)? {
        None => return Ok(Settings::default()),
        Some(EntryType::File) => {}
        Some(_) => return Err(unavailable()),
    }
    let file = open_beneath(instance.as_fd(), path, OpenMode::read_only())?;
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
    let settings: Settings = serde_json::from_slice(&clear).map_err(|_| unavailable())?;
    settings.valid().then_some(settings).ok_or_else(unavailable)
}

fn require_private(instance: &File) -> Result<(), HostError> {
    ensure_owned_directory(instance)?;
    if instance.metadata()?.mode() & 0o077 != 0 {
        return Err(unavailable());
    }
    Ok(())
}
