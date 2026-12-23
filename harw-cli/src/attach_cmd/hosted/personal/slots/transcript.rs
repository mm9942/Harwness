//! Encrypted offline copy of the newest page of each conversation. It is off
//! until the owner turns it on for one assistant. Only a verified page is
//! kept. Without a connection the copy is shown read-only and never as the
//! current state.

use std::{
    collections::HashMap,
    path::Path,
    sync::atomic::{AtomicBool, Ordering},
    time::{Duration, Instant},
};

use clap::{Args, Subcommand};
use harw_protocol::uia::is_personal_interaction_item_id;
use harw_tui::hosted::{
    HostedConnector as _,
    personal::slots::{
        Domain,
        transcript::{self as text, Action},
    },
};
use harwness_sdk::{
    AssistantHistoryMessage, AssistantHistoryRole, AssistantHistoryV2Message, RemoteCallErrorKind,
    RemoteConnectErrorKind, RolloverFailure, SdkError, ThreadId,
};
use serde_json::{Value, json};

use super::super::{
    CHANGED, Capability, Chat, Command, Operation, OptionRow, Report, Snapshot, UNAVAILABLE, View,
    projection_deadline, selection_review,
};
use super::{Handled, Slot};
use vault::{Conversation, Fault, Grounds, Message, Owner, Transcript, Vault, now, term};

/// Directory of the recovery files. The copy lies beside its own one.
const DIR: &str = "personal-uia-chat";

const LIMITS: text::Limits = text::Limits {
    messages: vault::MESSAGES,
    conversations: vault::CONVERSATIONS,
    days: vault::AGE / (24 * 3600),
};

pub(super) const SLOT: Slot<Action> = Slot {
    available: |chat| chat.require(Capability::ReadConversation).is_ok(),
    menu: true,
    run,
    ..Slot::HIDDEN
};

fn run<'a>(chat: &'a mut Chat, action: Action) -> Handled<'a> {
    Box::pin(async move { chat.copy_run(action) })
}

/// Sealed files of the offline copy. The web bridge uses the same ones in its
/// own directory. Nothing here decides about a right.
pub(crate) mod vault {
    use std::{
        ffi::{OsStr, OsString},
        fs::File,
        io::{self, Read as _},
        num::NonZeroU64,
        os::{fd::AsFd as _, unix::fs::MetadataExt as _},
        path::Path,
        time::Duration,
    };

    use harw_fsutil::{
        AtomicWriteOptions, AtomicWriteOutcome, OpenMode, ensure_owned_directory,
        ensure_private_regular, open_beneath, open_dir_at, open_dir_nofollow, read_dir_names,
        same_file_at, unlink_at, write_atomic_at_with_outcome,
    };
    use harw_protocol::uia::{
        AssistantHistoryRole, DefinitionRef, MAX_ASSISTANT_HISTORY_PAGE_MESSAGES,
        MAX_ASSISTANT_HISTORY_TEXT_BYTES, is_safe_display_name,
    };
    use harw_types::{ItemId, ThreadId};
    use harwness_sdk::AssistantPresentationSnapshot as Snapshot;
    use jiff::Timestamp;
    use serde::{Deserialize, Serialize};
    use zeroize::{Zeroize as _, Zeroizing};

    use crate::personal_uia_memory::custody;

    pub(super) const PURPOSE: &str = "chat-transcript-v1";
    const VERSION: u8 = 1;
    const PREFIX: &str = "transcript-";
    const SUFFIX: &str = ".v1";
    /// One newest page.
    pub(crate) const MESSAGES: usize = MAX_ASSISTANT_HISTORY_PAGE_MESSAGES as usize;
    pub(crate) const CONVERSATIONS: usize = 8;
    /// Seconds after the last confirmation.
    pub(crate) const AGE: i64 = 7 * 24 * 3600;
    const MAX_ID: usize = 256;
    pub(super) const MAX_PLAIN: usize = 512 * 1024;
    // The envelope writes its bytes as JSON numbers.
    pub(super) const MAX_FILE: u64 = 4 * MAX_PLAIN as u64 + 64 * 1024;

    /// Deliberately without a reason, so that none reaches a log.
    #[derive(Debug)]
    pub(crate) struct Fault;

    /// What the copy was read under. Any other state ends it.
    #[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
    #[serde(deny_unknown_fields)]
    pub(crate) struct Grounds {
        pub(crate) definition: DefinitionRef,
        pub(crate) config_revision: NonZeroU64,
        pub(crate) grant_revision: NonZeroU64,
    }

    impl Grounds {
        pub(crate) fn new(live: &Snapshot, grant_revision: NonZeroU64) -> Self {
            Self {
                definition: live.definition.clone(),
                config_revision: live.config_revision,
                grant_revision,
            }
        }
    }

    #[derive(Clone, Serialize, Deserialize)]
    #[serde(deny_unknown_fields)]
    pub(crate) struct Message {
        pub(crate) id: ItemId,
        pub(crate) role: AssistantHistoryRole,
        pub(crate) text: String,
        pub(crate) truncated: bool,
        /// The host had another part of this message.
        pub(crate) more: bool,
        /// Absent when the capture time is unknown.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub(crate) recorded_at: Option<String>,
    }

    impl Drop for Message {
        fn drop(&mut self) {
            self.text.zeroize();
        }
    }

    /// The newest page of one conversation as the host last confirmed it.
    #[derive(Clone, Serialize, Deserialize)]
    #[serde(deny_unknown_fields)]
    pub(crate) struct Conversation {
        /// `None` is the main conversation.
        pub(crate) thread: Option<ThreadId>,
        pub(crate) name: Option<String>,
        /// Unix seconds of this device.
        pub(crate) confirmed: i64,
        pub(crate) ttl: i64,
        pub(crate) messages: Vec<Message>,
    }

    impl Conversation {
        /// Seconds left, `None` when it ended or the clock was set back.
        pub(crate) fn remaining(&self, now: i64) -> Option<i64> {
            let age = now.checked_sub(self.confirmed).filter(|age| *age >= 0)?;
            Some(self.ttl - age).filter(|left| *left > 0)
        }

        pub(crate) fn confirmed_at(&self) -> Option<String> {
            let time = Timestamp::from_second(self.confirmed).ok()?;
            Some(time.to_string())
        }

        fn valid(&self) -> bool {
            self.thread
                .as_ref()
                .is_none_or(|thread| thread.as_str().len() <= MAX_ID)
                && self
                    .name
                    .as_deref()
                    .is_none_or(|name| self.thread.is_some() && is_safe_display_name(name))
                && self.confirmed >= 0
                && self.confirmed_at().is_some()
                && (1..=AGE).contains(&self.ttl)
                && self.messages.len() <= MESSAGES
                && self.messages.iter().enumerate().all(|(index, message)| {
                    message.id.as_str().len() <= MAX_ID
                        && message.text.len() <= MAX_ASSISTANT_HISTORY_TEXT_BYTES
                        && message
                            .recorded_at
                            .as_deref()
                            .is_none_or(|time| time.parse::<Timestamp>().is_ok())
                        && !self.messages[..index]
                            .iter()
                            .any(|other| other.id == message.id)
                })
        }
    }

    /// Everything that is kept of one assistant. A valid file means that the
    /// owner turned the copy on.
    #[derive(Clone, Serialize, Deserialize)]
    #[serde(deny_unknown_fields)]
    pub(crate) struct Transcript {
        version: u8,
        pub(crate) grounds: Grounds,
        pub(crate) display_name: String,
        pub(crate) conversations: Vec<Conversation>,
    }

    impl Transcript {
        pub(crate) fn empty(grounds: Grounds, display_name: String) -> Self {
            Self {
                version: VERSION,
                grounds,
                display_name,
                conversations: Vec::new(),
            }
        }

        /// Takes the place of the former page. The oldest others make room.
        /// `false` if the page alone is too large, so it is left out.
        pub(crate) fn replace(&mut self, page: Conversation) -> bool {
            self.forget(page.thread.as_ref());
            self.conversations.push(page);
            while self.conversations.len() > CONVERSATIONS || !self.fits() {
                let others = self.conversations.len() - 1;
                let oldest = (0..others).min_by_key(|index| self.conversations[*index].confirmed);
                let Some(oldest) = oldest else {
                    self.conversations.clear();
                    return false;
                };
                self.conversations.remove(oldest);
            }
            true
        }

        pub(crate) fn forget(&mut self, thread: Option<&ThreadId>) {
            self.conversations
                .retain(|kept| kept.thread.as_ref() != thread);
        }

        /// Whether something was over and is gone now.
        pub(crate) fn prune(&mut self, now: i64) -> bool {
            let count = self.conversations.len();
            self.conversations
                .retain(|kept| kept.remaining(now).is_some());
            self.conversations.len() != count
        }

        /// Exactly this conversation, never another one instead.
        pub(crate) fn shown(&self, thread: Option<&ThreadId>, now: i64) -> Option<&Conversation> {
            self.conversations
                .iter()
                .find(|kept| kept.thread.as_ref() == thread)
                .filter(|kept| kept.remaining(now).is_some())
        }

        fn plain(&self) -> Result<Zeroizing<Vec<u8>>, Fault> {
            let plain = Zeroizing::new(serde_json::to_vec(self).map_err(|_| Fault)?);
            if plain.len() > MAX_PLAIN {
                return Err(Fault);
            }
            Ok(plain)
        }

        fn fits(&self) -> bool {
            self.plain().is_ok()
        }

        fn valid(&self) -> bool {
            self.version == VERSION
                && self.grounds.definition.validate().is_ok()
                && is_safe_display_name(&self.display_name)
                && self.conversations.len() <= CONVERSATIONS
                && self.conversations.iter().enumerate().all(|(index, kept)| {
                    kept.valid()
                        && !self.conversations[..index]
                            .iter()
                            .any(|other| other.thread == kept.thread)
                })
        }
    }

    /// One assistant of one enrollment on its pinned host. The epoch is left
    /// out, because a restart of the host raises it.
    pub(crate) struct Owner {
        pub(super) name: String,
        scope: Vec<u8>,
    }

    impl Owner {
        pub(crate) fn new(binding: &str, row: &Snapshot) -> Result<Self, Fault> {
            let coordinator = &row.instance.coordinator;
            let scope = serde_json::to_vec(&(
                PURPOSE,
                binding,
                &row.instance.key,
                &coordinator.node,
                coordinator.key_fingerprint,
            ))
            .map_err(|_| Fault)?;
            let name = format!("{PREFIX}{}{SUFFIX}", blake3::hash(&scope).to_hex());
            Ok(Self { name, scope })
        }
    }

    fn is_copy(name: &OsStr) -> bool {
        name.to_str()
            .and_then(|name| name.strip_prefix(PREFIX)?.strip_suffix(SUFFIX))
            .is_some_and(|id| {
                id.len() == 64 && id.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
            })
    }

    /// Sealed rest of a write that did not finish.
    fn is_rest(name: &OsStr) -> bool {
        name.to_str().is_some_and(|name| {
            name.strip_prefix('.')
                .is_some_and(|name| name.starts_with(PREFIX) && name.ends_with(".tmp"))
        })
    }

    pub(crate) fn now() -> i64 {
        Timestamp::now().as_second()
    }

    /// Lifetime of a page under a grant that ends after `left`.
    pub(crate) fn term(left: Duration) -> Option<i64> {
        let left = i64::try_from(left.as_secs()).unwrap_or(AGE).min(AGE);
        Some(left).filter(|left| *left > 0)
    }

    /// One private directory with the copies of one enrollment.
    pub(crate) struct Vault {
        directory: File,
    }

    impl Vault {
        /// `None` if a directory is missing. Creates nothing.
        pub(crate) fn open(root: &Path, children: &[&str]) -> Result<Option<Self>, Fault> {
            let mut directory = match open_dir_nofollow(root) {
                Ok(directory) => File::from(directory),
                Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
                Err(_) => return Err(Fault),
            };
            ensure_owned_directory(&directory).map_err(|_| Fault)?;
            for child in children {
                let next = match open_dir_at(directory.as_fd(), Path::new(child)) {
                    Ok(next) => next,
                    Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
                    Err(_) => return Err(Fault),
                };
                ensure_owned_directory(&next).map_err(|_| Fault)?;
                if next.metadata().map_err(|_| Fault)?.mode() & 0o077 != 0 {
                    return Err(Fault);
                }
                directory = next;
            }
            Ok(Some(Self { directory }))
        }

        pub(super) fn names(&self) -> Result<Vec<OsString>, Fault> {
            read_dir_names(self.directory.as_fd()).map_err(|_| Fault)
        }

        /// Whether any copy lies here.
        pub(super) fn holds(&self) -> bool {
            self.names()
                .is_ok_and(|names| names.iter().any(|name| is_copy(name) || is_rest(name)))
        }

        /// A file that does not open, fit or belong here is deleted and never
        /// shown. An error means only that it could not be deleted.
        pub(crate) fn read(&self, owner: &Owner) -> Result<Option<Transcript>, Fault> {
            let name = Path::new(&owner.name);
            let copy = match open_beneath(self.directory.as_fd(), name, OpenMode::read_only()) {
                Ok(file) => self.decode(owner, &file),
                Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
                Err(_) => None,
            };
            if copy.is_none() {
                self.erase(owner)?;
            }
            Ok(copy)
        }

        fn decode(&self, owner: &Owner, file: &File) -> Option<Transcript> {
            ensure_private_regular(file).ok()?;
            if file.metadata().ok()?.nlink() != 1 {
                return None;
            }
            let mut bytes = Vec::new();
            file.take(MAX_FILE + 1).read_to_end(&mut bytes).ok()?;
            if bytes.len() as u64 > MAX_FILE {
                return None;
            }
            let plain = custody::open(&self.directory, PURPOSE, &owner.scope, &bytes).ok()?;
            let copy: Transcript = serde_json::from_slice(&plain).ok()?;
            let same = same_file_at(self.directory.as_fd(), Path::new(&owner.name), file);
            (plain.len() <= MAX_PLAIN && copy.valid() && same.is_ok_and(|same| same))
                .then_some(copy)
        }

        /// After a failure there is no file, because the former one would look
        /// like the newest.
        pub(crate) fn write(&self, owner: &Owner, copy: &Transcript) -> Result<(), Fault> {
            let written = self.publish(owner, copy);
            if written.is_err() {
                self.erase(owner)?;
            }
            written
        }

        fn publish(&self, owner: &Owner, copy: &Transcript) -> Result<(), Fault> {
            if !copy.valid() {
                return Err(Fault);
            }
            let plain = copy.plain()?;
            let bytes =
                custody::seal(&self.directory, PURPOSE, &owner.scope, &plain).map_err(|_| Fault)?;
            if bytes.len() as u64 > MAX_FILE
                || !matches!(
                    write_atomic_at_with_outcome(
                        self.directory.as_fd(),
                        OsStr::new(&owner.name),
                        &bytes,
                        AtomicWriteOptions::private()
                    ),
                    Ok(AtomicWriteOutcome::Committed)
                )
            {
                return Err(Fault);
            }
            Ok(())
        }

        /// Writes less than before. Without a new file the former one goes, so
        /// an error means that the removed part may still be there.
        pub(super) fn reduce(&self, owner: &Owner, copy: &Transcript) -> Result<(), Fault> {
            self.write(owner, copy).or_else(|_| self.erase(owner))
        }

        fn unlink(&self, name: &OsStr) -> Result<(), Fault> {
            match unlink_at(self.directory.as_fd(), Path::new(name)) {
                Ok(()) => Ok(()),
                Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
                Err(_) => Err(Fault),
            }
        }

        fn remove(&self, gone: impl Fn(&OsStr) -> bool) -> Result<(), Fault> {
            let mut result = Ok(());
            for name in self.names()?.iter().filter(|name| gone(name)) {
                // One that stays must not save the others.
                if self.unlink(name).is_err() {
                    result = Err(Fault);
                }
            }
            self.directory.sync_all().map_err(|_| Fault)?;
            result
        }

        /// Turns the copy off. Deleting a missing one is no error.
        pub(crate) fn erase(&self, owner: &Owner) -> Result<(), Fault> {
            self.remove(|name| name == OsStr::new(&owner.name) || is_rest(name))
        }

        /// Deletes the messages and keeps the choice of the owner.
        pub(crate) fn blank(&self, owner: &Owner) -> Result<(), Fault> {
            let Some(mut copy) = self.read(owner)? else {
                return Ok(());
            };
            if copy.conversations.is_empty() {
                return Ok(());
            }
            copy.conversations.clear();
            self.reduce(owner, &copy)
        }

        /// Deletes every copy of anyone else.
        pub(crate) fn keep_only(&self, owners: &[Owner]) -> Result<(), Fault> {
            if !self.holds() {
                return self.names().map(|_| ());
            }
            self.remove(|name| {
                let kept = owners.iter().any(|owner| name == OsStr::new(&owner.name));
                is_rest(name) || (is_copy(name) && !kept)
            })
        }

        /// The owner turned the copy on. An equal one stays as it is.
        pub(crate) fn start(
            &self,
            owner: &Owner,
            grounds: Grounds,
            display_name: &str,
        ) -> Result<(), Fault> {
            if self
                .read(owner)?
                .is_some_and(|copy| copy.grounds == grounds)
            {
                return Ok(());
            }
            self.write(owner, &Transcript::empty(grounds, display_name.to_owned()))
        }

        /// The host just confirmed the read right under these grounds. After a
        /// change no older message stays, only the choice of the owner.
        pub(crate) fn settle(
            &self,
            owner: &Owner,
            grounds: Grounds,
            display_name: &str,
        ) -> Result<(), Fault> {
            let Some(mut copy) = self.read(owner)? else {
                return Ok(());
            };
            if copy.grounds != grounds {
                self.erase(owner)?;
                let empty = Transcript::empty(grounds, display_name.to_owned());
                return self.reduce(owner, &empty);
            }
            if copy.prune(now()) {
                return self.reduce(owner, &copy);
            }
            Ok(())
        }

        /// Keeps one verified newest page if the copy is on. Conversations
        /// that are not `listed` any more go with it.
        pub(crate) fn keep(
            &self,
            owner: &Owner,
            grounds: &Grounds,
            page: Conversation,
            listed: impl Fn(&ThreadId) -> bool,
        ) -> Result<(), Fault> {
            let Some(mut copy) = self.read(owner)?.filter(|copy| copy.grounds == *grounds) else {
                return Ok(());
            };
            copy.prune(page.confirmed);
            copy.conversations
                .retain(|kept| kept.thread.as_ref().is_none_or(&listed));
            let kept = copy.replace(page);
            self.write(owner, &copy)?;
            if kept { Ok(()) } else { Err(Fault) }
        }
    }
}

/// What this client knows about its connection. It never authorizes anything.
#[derive(Default)]
pub(in super::super) struct State {
    /// The last request ended without an answer of the host.
    unreachable: AtomicBool,
}

/// What a failed command was about.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in super::super) enum Asked {
    /// The newest page of the conversation on display.
    Newest,
    /// Turning the copy off.
    Off,
    Other,
}

pub(in super::super) fn asked(command: &Command) -> Asked {
    match command {
        Command::Open | Command::Latest => Asked::Newest,
        _ => Asked::Other,
    }
}

pub(in super::super) fn asked_once(operation: &Operation) -> Asked {
    match operation {
        Operation::History {
            before: None,
            item: None,
            part: None,
            follow: false,
        } => Asked::Newest,
        Operation::OfflineCopy(arguments) => arguments.asked(),
        _ => Asked::Other,
    }
}

/// Zeigt die Offline-Kopie des Gesprächs, schaltet sie ein oder löscht sie.
#[derive(Debug, Args)]
pub(in super::super) struct Arguments {
    #[command(subcommand)]
    operation: Step,
}

#[derive(Clone, Copy, Debug, Subcommand)]
enum Step {
    /// Zeigt, ob die Kopie eingeschaltet ist. Ohne Verbindung zeigt es die Kopie.
    Show,
    /// Speichert ab jetzt die neuesten Nachrichten verschlüsselt auf diesem Gerät.
    On,
    /// Schaltet die Kopie aus und löscht sie. Geht auch ohne Verbindung.
    Off,
}

impl Arguments {
    pub(in super::super) fn action(self) -> Action {
        let on = match self.operation {
            Step::Show => return Action::Open,
            Step::On => true,
            Step::Off => false,
        };
        Action::Set { on, review: None }
    }

    fn asked(&self) -> Asked {
        match self.operation {
            Step::Show => Asked::Newest,
            Step::On => Asked::Other,
            Step::Off => Asked::Off,
        }
    }
}

/// The verified newest page of the main conversation without its tools.
pub(in super::super) fn copied<C>(
    messages: &[AssistantHistoryMessage],
    more: &[Option<C>],
    recorded: &HashMap<String, String>,
) -> Vec<Message> {
    let rows = messages.iter().zip(more);
    rows.map(|(message, more)| Message {
        id: message.id.clone(),
        role: message.role,
        text: message.text.clone(),
        truncated: message.truncated,
        more: more.is_some(),
        recorded_at: recorded.get(message.id.as_str()).cloned(),
    })
    .collect()
}

/// The same for a named conversation, without its files.
pub(in super::super) fn copied_thread(
    messages: &[AssistantHistoryV2Message],
    more: &[bool],
) -> Vec<Message> {
    let rows = messages.iter().zip(more);
    rows.map(|(message, more)| Message {
        id: message.id.clone(),
        role: message.role,
        text: message.text.clone(),
        truncated: message.truncated,
        more: *more,
        recorded_at: message.recorded_at.map(|time| time.to_string()),
    })
    .collect()
}

/// What a failed read of the directory or the presentation means for a copy.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Refusal {
    /// No answer of the host. The copy may be shown.
    Unreachable,
    /// The host does not accept this device any more.
    Device,
    /// The host does not offer this assistant any more.
    Assistant,
    /// The host answered, or nothing is certain.
    Other,
}

fn connection(kind: RemoteConnectErrorKind) -> Refusal {
    use RemoteConnectErrorKind as Kind;
    match kind {
        Kind::Unavailable | Kind::Timeout | Kind::Cancelled => Refusal::Unreachable,
        Kind::AuthorityDenied | Kind::AuthorityRevoked | Kind::PinMismatch | Kind::UnknownPeer => {
            Refusal::Device
        }
        _ => Refusal::Other,
    }
}

fn refusal(error: &SdkError) -> Refusal {
    use RemoteCallErrorKind as Kind;
    match error {
        SdkError::RemoteConnect(error) | SdkError::Rollover(RolloverFailure::Connect(error)) => {
            connection(error.kind())
        }
        SdkError::Rollover(RolloverFailure::Probe) | SdkError::RemoteCall(Kind::Transport) => {
            Refusal::Unreachable
        }
        SdkError::RemoteCall(Kind::AuthorityRevoked) => Refusal::Device,
        SdkError::RemoteCall(Kind::AuthorityDenied | Kind::NotFound) => Refusal::Assistant,
        _ => Refusal::Other,
    }
}

/// Every enrollment below one profile that still holds a copy.
fn holders(profile_dir: &Path) -> Vec<(String, Vault)> {
    let Ok(Some(parent)) = Vault::open(profile_dir, &[DIR]) else {
        return Vec::new();
    };
    let names = parent.names().unwrap_or_default();
    names
        .into_iter()
        .filter_map(|name| {
            let name = name.into_string().ok()?;
            let vault = Vault::open(profile_dir, &[DIR, &name]).ok()??;
            vault.holds().then_some((name, vault))
        })
        .collect()
}

/// Real directories only. A link could lead back to the active profile.
fn other_profiles(home: &Path, profile: &str) -> Vec<String> {
    let Ok(entries) = std::fs::read_dir(home.join("profiles")) else {
        return Vec::new();
    };
    entries
        .flatten()
        .filter(|entry| entry.file_type().is_ok_and(|kind| kind.is_dir()))
        .filter_map(|entry| entry.file_name().into_string().ok())
        .filter(|name| name != profile)
        .collect()
}

/// Deletes the copies of other profiles and of enrollments that do not hold
/// any more. Best effort at the start of a client: such a copy is never shown.
pub(in super::super) async fn sweep_elsewhere(
    home: &Path,
    profile: &str,
    profile_dir: &Path,
    binding: &str,
) {
    for name in other_profiles(home, profile) {
        let Ok(dir) = crate::session_serve_remote::remote_state_dir_for_profile(home, &name) else {
            continue;
        };
        for (_, vault) in holders(&dir) {
            let _ = vault.keep_only(&[]);
        }
    }
    let mut others = holders(profile_dir);
    others.retain(|(name, _)| name != binding);
    if others.is_empty() {
        return;
    }
    // An enrollment that cannot be checked now may still hold.
    let Ok(found) = super::super::servers(home, profile).await else {
        return;
    };
    if found.failed > 0 {
        return;
    }
    for (name, vault) in others {
        if !found.verified.iter().any(|server| server.review == name) {
            let _ = vault.keep_only(&[]);
        }
    }
}

impl Chat {
    fn vault(&self) -> Result<Option<Vault>, Fault> {
        let profile_dir = &self.source.enrollment.profile_dir;
        Vault::open(profile_dir, &[DIR, self.store.binding()])
    }

    fn not_removed(&self) -> String {
        text::not_removed(self.language).to_owned()
    }

    /// The stored selection, unless the client was started for another one.
    fn stored(&self) -> Option<&Snapshot> {
        let row = &self.store.state().current().ok()?.snapshot;
        self.initial
            .as_deref()
            .is_none_or(|id| id == row.instance.key.instance_id.as_str())
            .then_some(row)
    }

    fn disconnected(&self, error: &str) -> bool {
        error == UNAVAILABLE && self.copy.unreachable.load(Ordering::Relaxed)
    }

    pub(in super::super) fn copy_request_started(&self) {
        self.copy.unreachable.store(false, Ordering::Relaxed);
    }

    /// Before the error of the directory or of the `picked` presentation loses
    /// its kind. A withdrawn right deletes the copy at once.
    pub(in super::super) fn copy_refused(&self, error: &SdkError, picked: Option<&Snapshot>) {
        let stored = self.store.state().current().ok();
        let stored = stored.map(|slot| &slot.snapshot);
        match refusal(error) {
            Refusal::Unreachable => {
                // The copy of one assistant never answers for another one.
                let selected = picked.is_none_or(|picked| {
                    stored.is_some_and(|stored| stored.instance.key == picked.instance.key)
                });
                self.copy.unreachable.store(selected, Ordering::Relaxed);
            }
            // The command fails either way, and the next refusal tries again.
            Refusal::Device => {
                if let Ok(Some(vault)) = self.vault() {
                    let _ = vault.keep_only(&[]);
                }
            }
            Refusal::Assistant => {
                if let Some(row) = picked.or(stored) {
                    let _ = self.erase_copy_of(row);
                }
            }
            Refusal::Other => {}
        }
    }

    /// Only with a complete authenticated directory.
    pub(in super::super) fn sweep_copies(&self, rows: &[Snapshot]) -> Result<(), String> {
        let sweep = || -> Result<(), Fault> {
            let Some(vault) = self.vault()? else {
                return Ok(());
            };
            let owners = rows
                .iter()
                .map(|row| Owner::new(self.store.binding(), row))
                .collect::<Result<Vec<_>, _>>()?;
            vault.keep_only(&owners)
        };
        sweep().map_err(|_| self.not_removed())
    }

    /// End of a successful refresh. An error means that something may still be
    /// stored that must go.
    pub(in super::super) fn settle_copy(&self, rows: &[Snapshot]) -> Result<(), String> {
        self.copy_request_started();
        self.settled(rows).map_err(|_| self.not_removed())
    }

    fn settled(&self, rows: &[Snapshot]) -> Result<(), Fault> {
        let Some(vault) = self.vault()? else {
            return Ok(());
        };
        let binding = self.store.binding();
        let live = self.selection.presentation();
        for row in rows {
            if live.is_none_or(|live| live.instance.key != row.instance.key) {
                vault.blank(&Owner::new(binding, row)?)?;
            }
        }
        let Some(live) = live else {
            return Ok(());
        };
        let owner = Owner::new(binding, live)?;
        let read = Capability::ReadConversation;
        let grant = self.permissions.as_ref();
        if !live.capabilities.contains(&read)
            || grant.is_some_and(|grant| !grant.capabilities.contains(&read))
        {
            return vault.erase(&owner);
        }
        // Without a reply the grant is unknown, which is no lost right.
        let Some(grant) = grant else {
            return Ok(());
        };
        let grounds = Grounds::new(live, grant.grant_revision);
        vault.settle(&owner, grounds, &live.display_name)
    }

    /// Only after a verified newest page. The page is shown either way.
    pub(in super::super) fn keep_copy(&self, report: &mut Report, newest: Vec<Message>) {
        if self.keep_page(newest).is_err() {
            let text = text::not_saved(self.language);
            report.view.rows.push(text.to_owned());
        }
    }

    fn keep_page(&self, messages: Vec<Message>) -> Result<(), Fault> {
        let Ok(live) = self.require(Capability::ReadConversation) else {
            return Ok(());
        };
        let (Some(grant), Some(start)) = (&self.permissions, self.permission_start) else {
            return Ok(());
        };
        let Ok(until) = projection_deadline(start, grant.checked_at, grant.expires_at) else {
            return Ok(());
        };
        let Some(ttl) = term(until.saturating_duration_since(Instant::now())) else {
            return Ok(());
        };
        if self.source.verify().is_err() {
            return Ok(());
        }
        let Some(vault) = self.vault()? else {
            return Ok(());
        };
        let thread = self.thread();
        let name = thread.as_ref().and_then(|thread| {
            let mut names = self.threads.names.iter();
            let known = names.find(|(id, _)| id == thread.as_str());
            known.map(|(_, name)| name.clone())
        });
        let page = Conversation {
            thread,
            name,
            confirmed: now(),
            ttl,
            messages,
        };
        let owner = Owner::new(self.store.binding(), live)?;
        let grounds = Grounds::new(live, grant.grant_revision);
        vault.keep(&owner, &grounds, page, |_| true)
    }

    /// The host has no such conversation any more.
    pub(in super::super) fn drop_copy(&self, thread: &ThreadId) -> Result<(), String> {
        let drop = || -> Result<(), Fault> {
            let (Some(vault), Some(row)) = (self.vault()?, self.stored()) else {
                return Ok(());
            };
            let owner = Owner::new(self.store.binding(), row)?;
            let Some(mut copy) = vault.read(&owner)? else {
                return Ok(());
            };
            copy.forget(Some(thread));
            vault.reduce(&owner, &copy)
        };
        drop().map_err(|_| self.not_removed())
    }

    fn erase_copy_of(&self, row: &Snapshot) -> Result<(), Fault> {
        match self.vault()? {
            Some(vault) => vault.erase(&Owner::new(self.store.binding(), row)?),
            None => Ok(()),
        }
    }

    /// The copy of the stored selection, for example before it is removed.
    pub(in super::super) fn erase_copy(&self) -> Result<(), String> {
        let Ok(slot) = self.store.state().current() else {
            return Ok(());
        };
        self.erase_copy_of(&slot.snapshot)
            .map_err(|_| self.not_removed())
    }

    /// Answer of the interactive view to a failed command.
    pub(in super::super) fn offline_view(
        &self,
        asked: Asked,
        error: String,
    ) -> Result<View, String> {
        let thread = self.thread();
        let Some(report) = self.offline_copy(asked, thread.as_ref(), &error) else {
            return Err(self.issue(&error).to_owned());
        };
        let mut view = report.view;
        view.status = format!("{} · {}", view.status, text::keys(self.language));
        Ok(view)
    }

    /// Answer of one command alone, which always means the main conversation.
    pub(in super::super) fn offline_report(
        &self,
        asked: Asked,
        error: String,
    ) -> Result<Report, String> {
        if let Some(report) = self.offline_copy(asked, None, &error) {
            return Ok(report);
        }
        if asked != Asked::Off || !self.disconnected(&error) || self.stored().is_none() {
            return Err(error);
        }
        self.erase_copy()?;
        Ok(Report {
            view: View {
                title: text::title(self.language).into(),
                rows: vec![text::state(self.language, false).to_owned()],
                ..View::default()
            },
            json: json!({
                "version": 1, "scope": "personal_remote", "host": self.source.alias,
                "data": {"status": "off", "confirmed_at": null},
            }),
            cli_notes: Vec::new(),
        })
    }

    /// The copy instead of exactly the newest page that could not be read. It
    /// works from the stored selection, because the live one is retired.
    fn offline_copy(&self, asked: Asked, thread: Option<&ThreadId>, error: &str) -> Option<Report> {
        let vault = self.vault().ok()??;
        // Another profile, key, pin or alias ends every copy, whatever failed.
        if self.source.verify().is_err() {
            let _ = vault.keep_only(&[]);
            return None;
        }
        if asked != Asked::Newest || !self.disconnected(error) {
            return None;
        }
        self.store.check().ok()?;
        let row = self.stored()?;
        if !row.capabilities.contains(&Capability::ReadConversation) {
            return None;
        }
        let owner = Owner::new(self.store.binding(), row).ok()?;
        let mut copy = vault.read(&owner).ok()??;
        if copy.grounds.definition != row.definition
            || copy.grounds.config_revision != row.config_revision
        {
            let _ = vault.erase(&owner);
            return None;
        }
        let now = now();
        if copy.prune(now) {
            vault.reduce(&owner, &copy).ok()?;
        }
        self.offline_page(row, &copy, copy.shown(thread, now)?, now)
    }

    /// Without a review, an option, an offer or a live view, so that nothing
    /// can be sent or changed from here.
    fn offline_page(
        &self,
        row: &Snapshot,
        copy: &Transcript,
        shown: &Conversation,
        now: i64,
    ) -> Option<Report> {
        let language = self.language;
        let left = Duration::from_secs(u64::try_from(shown.remaining(now)?).ok()?);
        let confirmed = shown.confirmed_at()?;
        let mut rows = vec![text::notice(language, &confirmed)];
        rows.extend(shown.name.clone());
        if shown.messages.is_empty() {
            let text = self.label("personal.empty", "No visible messages yet.");
            rows.push(text.to_owned());
        }
        let mut data = Vec::with_capacity(shown.messages.len());
        for message in &shown.messages {
            let (origin, value) = self.offline_row(&copy.display_name, message);
            rows.push(origin);
            data.push(value);
        }
        if shown.messages.iter().any(|message| message.more) {
            rows.push(text::more(language).to_owned());
        }
        let thread = shown.thread.as_ref().map(ThreadId::as_str);
        Some(Report {
            view: View {
                title: format!("{} · {}", copy.display_name, text::title(language)),
                subtitle: self.source.alias.clone(),
                assistant: Some(copy.display_name.clone()),
                conversation: thread.map(str::to_owned),
                rows,
                status: text::read_only(language).into(),
                valid_until: Some(Instant::now().checked_add(left)?),
                ..View::default()
            },
            json: json!({
                "version": 1, "scope": "personal_remote", "host": self.source.alias,
                "instance_id": row.instance.key.instance_id.as_str(),
                "display_name": copy.display_name, "offline": true, "thread": thread,
                "data": {
                    "status": "offline_copy", "confirmed_at": confirmed, "messages": data,
                    "before": null, "review": null,
                },
            }),
            cli_notes: Vec::new(),
        })
    }

    /// One message like in the live history.
    fn offline_row(&self, assistant: &str, message: &Message) -> (String, Value) {
        let user = matches!(message.role, AssistantHistoryRole::User);
        let (origin, mut line) = if user {
            ("user", self.label("personal.you", "You").to_owned())
        } else if is_personal_interaction_item_id(&message.id) {
            let line = self.translated(
                "personal.initiative",
                "{name} · Reached out",
                &[("name", assistant)],
            );
            ("initiative", line)
        } else {
            ("assistant", assistant.to_owned())
        };
        if let Some(time) = &message.recorded_at {
            line = format!("{line} · {time}");
        }
        if message.more {
            line = format!("{line} · {}", self.label("personal.more", "More parts"));
        } else if message.truncated {
            line = format!("{line} · {}", self.label("personal.truncated", "Truncated"));
        }
        let body = if user {
            self.with_sources(&message.text)
        } else {
            message.text.clone()
        };
        let line = format!("{line}  ·  {}", body.replace('\n', "\n    "));
        let value = json!({
            "id": message.id.as_str(), "origin": origin, "text": message.text,
            "truncated": message.truncated, "has_more": message.more,
            "recorded_at": message.recorded_at,
        });
        (line, value)
    }

    fn copy_run(&self, action: Action) -> Result<Report, String> {
        let live = self.require(Capability::ReadConversation)?;
        let mut saved = true;
        if let Action::Set { on, review } = action {
            if let Some(review) = review
                && review != selection_review(live)?
            {
                return Err(CHANGED.into());
            }
            if on {
                saved = self.start_copy(live).is_ok();
            } else {
                self.erase_copy()?;
            }
        }
        let mut report = self.copy_page(live)?;
        if !saved {
            let text = text::not_saved(self.language);
            report.view.rows.insert(0, text.to_owned());
        }
        Ok(report)
    }

    fn start_copy(&self, live: &Snapshot) -> Result<(), Fault> {
        let grant = self.permissions.as_ref().ok_or(Fault)?;
        self.source.verify().map_err(|_| Fault)?;
        let vault = self.vault()?.ok_or(Fault)?;
        let owner = Owner::new(self.store.binding(), live)?;
        let grounds = Grounds::new(live, grant.grant_revision);
        vault.start(&owner, grounds, &live.display_name)
    }

    /// Whether the copy is on, what it holds and the one step to change it.
    fn copy_page(&self, live: &Snapshot) -> Result<Report, String> {
        let language = self.language;
        let read = || -> Result<Option<Transcript>, Fault> {
            match self.vault()? {
                Some(vault) => vault.read(&Owner::new(self.store.binding(), live)?),
                None => Ok(None),
            }
        };
        let copy = read().map_err(|_| self.not_removed())?;
        let on = copy.is_some();
        let time = copy
            .as_ref()
            .and_then(|copy| copy.shown(self.thread().as_ref(), now())?.confirmed_at());
        let status = if on { "on" } else { "off" };
        let mut report = self.report(
            text::title(language),
            json!({"status": status, "confirmed_at": time}),
        )?;
        let view = &mut report.view;
        view.rows.push(text::state(language, on).to_owned());
        if on {
            view.rows.push(text::saved(language, time.as_deref()));
        }
        view.rows.push(text::limits(language, LIMITS));
        view.options.push(OptionRow {
            label: text::switch(language, !on).to_owned(),
            command: Command::Domain(Domain::Transcript(Action::Set {
                on: !on,
                review: Some(selection_review(live)?),
            })),
            confirmation: (!on).then(|| text::question(language, &live.display_name, LIMITS)),
        });
        Ok(report)
    }
}

#[cfg(test)]
mod tests {
    use std::{
        fs, io,
        num::NonZeroU64,
        os::unix::fs::{PermissionsExt as _, symlink},
        path::PathBuf,
    };

    use harw_types::{ItemId, NodeId};

    use super::super::super::tests::row;
    use super::vault::{AGE, CONVERSATIONS, MAX_FILE, MESSAGES, PURPOSE};
    use super::*;

    type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

    const BINDING: &str = "binding";

    fn ok<T>(result: Result<T, Fault>) -> Result<T, &'static str> {
        result.map_err(|_| "vault")
    }

    struct Fixture {
        home: tempfile::TempDir,
        vault: Vault,
        owner: Owner,
        grounds: Grounds,
    }

    impl Fixture {
        fn new() -> TestResult<Self> {
            let home = tempfile::Builder::new()
                .permissions(fs::Permissions::from_mode(0o700))
                .tempdir()?;
            let live = row("first")?;
            Ok(Self {
                vault: ok(Vault::open(home.path(), &[]))?.ok_or("missing directory")?,
                owner: ok(Owner::new(BINDING, &live))?,
                grounds: Grounds::new(&live, NonZeroU64::MIN),
                home,
            })
        }

        fn empty(&self) -> Transcript {
            Transcript::empty(self.grounds.clone(), "Sol".into())
        }

        fn file(&self, owner: &Owner) -> PathBuf {
            self.home.path().join(&owner.name)
        }

        fn read(&self, owner: &Owner) -> Result<Option<Transcript>, &'static str> {
            ok(self.vault.read(owner))
        }

        /// A copy with one page of the main conversation.
        fn saved(&self) -> TestResult {
            ok(self.vault.start(&self.owner, self.grounds.clone(), "Sol"))?;
            ok(self
                .vault
                .keep(&self.owner, &self.grounds, page(None, now(), 2)?, |_| true))?;
            Ok(())
        }
    }

    fn message(id: &str, text: &str) -> TestResult<Message> {
        Ok(Message {
            id: ItemId::try_from_str(id)?,
            role: AssistantHistoryRole::User,
            text: text.to_owned(),
            truncated: false,
            more: false,
            recorded_at: Some("2030-01-01T10:00:00Z".into()),
        })
    }

    fn page(thread: Option<&str>, confirmed: i64, messages: usize) -> TestResult<Conversation> {
        Ok(Conversation {
            thread: thread.map(ThreadId::try_from_str).transpose()?,
            name: thread.map(str::to_owned),
            confirmed,
            ttl: AGE,
            messages: (0..messages)
                .map(|index| message(&format!("item-{index}"), "private-words"))
                .collect::<TestResult<_>>()?,
        })
    }

    #[test]
    fn a_page_survives_a_restart_and_is_sealed() -> TestResult {
        let fixture = Fixture::new()?;
        // Nothing is kept before the owner turned it on.
        let first = page(None, now(), 1)?;
        ok(fixture
            .vault
            .keep(&fixture.owner, &fixture.grounds, first, |_| true))?;
        assert_eq!(fs::read_dir(fixture.home.path())?.count(), 0);

        fixture.saved()?;
        let file = fixture.file(&fixture.owner);
        assert_eq!(fs::metadata(&file)?.permissions().mode() & 0o777, 0o600);
        let bytes = fs::read(&file)?;
        let wire = String::from_utf8_lossy(&bytes);
        assert!(!wire.contains("private-words") && !wire.contains("private-owner"));

        let again = ok(Vault::open(fixture.home.path(), &[]))?.ok_or("missing directory")?;
        let copy = ok(again.read(&fixture.owner))?.ok_or("no copy")?;
        let shown = copy.shown(None, now()).ok_or("no page")?;
        assert_eq!(shown.messages.len(), 2);
        assert_eq!(shown.messages[0].text, "private-words");
        assert_eq!(copy.display_name, "Sol");
        Ok(())
    }

    #[test]
    fn a_copy_belongs_to_one_enrollment_assistant_and_host() -> TestResult {
        let fixture = Fixture::new()?;
        fixture.saved()?;
        let live = row("first")?;
        let mut node = live.clone();
        node.instance.coordinator.node = NodeId::try_from_str("other-host")?;
        let mut key = live.clone();
        key.instance.coordinator.key_fingerprint = [9; 32];
        for (binding, row) in [
            ("other", &live),
            (BINDING, &row("second")?),
            (BINDING, &node),
            (BINDING, &key),
        ] {
            let other = ok(Owner::new(binding, row))?;
            assert!(fixture.read(&other)?.is_none());
            // A copy under the name of another one is deleted.
            fs::copy(fixture.file(&fixture.owner), fixture.file(&other))?;
            assert!(fixture.read(&other)?.is_none());
            assert!(!fixture.file(&other).exists());
        }
        // A restart of the host changes only its epoch.
        let mut restarted = live;
        restarted.instance.coordinator.epoch = NonZeroU64::new(7).ok_or("epoch")?;
        let same = ok(Owner::new(BINDING, &restarted))?;
        assert!(fixture.read(&same)?.is_some());
        Ok(())
    }

    #[test]
    fn a_damaged_copy_is_deleted_and_never_shown() -> TestResult {
        let fixture = Fixture::new()?;
        let file = fixture.file(&fixture.owner);
        let gone = || -> TestResult {
            assert!(fixture.read(&fixture.owner)?.is_none());
            assert!(!file.exists());
            Ok(())
        };
        fixture.saved()?;
        let mut bytes = fs::read(&file)?;
        let middle = bytes.len() / 2;
        let digit = bytes[middle..]
            .iter_mut()
            .find(|byte| byte.is_ascii_digit())
            .ok_or("no digit")?;
        *digit = if *digit == b'1' { b'2' } else { b'1' };
        fs::write(&file, &bytes)?;
        gone()?;

        fixture.saved()?;
        fs::write(&file, b"{}")?;
        gone()?;

        fixture.saved()?;
        fs::write(&file, vec![b' '; usize::try_from(MAX_FILE)? + 1])?;
        gone()?;

        fixture.saved()?;
        fs::set_permissions(&file, fs::Permissions::from_mode(0o644))?;
        gone()?;

        fixture.saved()?;
        let link = fixture.home.path().join("second-link");
        fs::hard_link(&file, &link)?;
        gone()?;
        fs::remove_file(link)?;

        fixture.saved()?;
        let key = fixture.home.path().join(format!(".uia-key-{PURPOSE}"));
        fs::remove_dir_all(&key)?;
        gone()?;
        assert!(!key.exists());
        Ok(())
    }

    #[test]
    fn size_and_age_are_limited() -> TestResult {
        let fixture = Fixture::new()?;
        let refused = |page: Conversation| -> TestResult {
            fixture.saved()?;
            let mut copy = fixture.empty();
            copy.conversations.push(page);
            assert!(fixture.vault.write(&fixture.owner, &copy).is_err());
            // The former copy is not left behind as the newest one.
            assert!(!fixture.file(&fixture.owner).exists());
            Ok(())
        };
        refused(page(None, now(), MESSAGES + 1)?)?;
        let mut long = page(None, now(), 1)?;
        long.ttl = AGE + 1;
        refused(long)?;

        let mut copy = fixture.empty();
        for index in 0..=CONVERSATIONS {
            let confirmed = now() + i64::try_from(index)?;
            assert!(copy.replace(page(Some(&format!("thread-{index}")), confirmed, 1)?));
        }
        assert_eq!(copy.conversations.len(), CONVERSATIONS);
        let oldest = ThreadId::try_from_str("thread-0")?;
        assert!(
            copy.conversations
                .iter()
                .all(|kept| kept.thread != Some(oldest.clone()))
        );

        // Control characters need six bytes each.
        let heavy = |thread, confirmed, count| -> TestResult<Conversation> {
            let mut page = page(thread, confirmed, count)?;
            for message in &mut page.messages {
                message.text = "\u{1}".repeat(16 * 1024);
            }
            Ok(page)
        };
        let mut copy = fixture.empty();
        assert!(copy.replace(heavy(None, 1, 4)?));
        assert!(copy.replace(heavy(Some("house"), 2, 4)?));
        assert_eq!(copy.conversations.len(), 1);
        assert!(copy.conversations[0].thread.is_some());
        assert!(!copy.replace(heavy(Some("garden"), 3, MESSAGES)?));
        Ok(())
    }

    #[test]
    fn an_old_or_future_page_is_not_shown() -> TestResult {
        let fixture = Fixture::new()?;
        let mut copy = fixture.empty();
        assert!(copy.replace(page(None, 1_000, 1)?));
        assert!(copy.shown(None, 1_000).is_some());
        assert!(copy.shown(None, 999 + AGE).is_some());
        for wrong in [999, 1_000 + AGE] {
            assert!(copy.shown(None, wrong).is_none());
            assert!(copy.clone().prune(wrong));
        }
        assert_eq!(term(Duration::from_secs(5)), Some(5));
        assert_eq!(term(Duration::MAX), Some(AGE));
        assert_eq!(term(Duration::from_millis(900)), None);
        Ok(())
    }

    #[test]
    fn a_newer_page_replaces_only_its_own_conversation() -> TestResult {
        let fixture = Fixture::new()?;
        let house = ThreadId::try_from_str("house")?;
        let mut copy = fixture.empty();
        assert!(copy.replace(page(None, 10, 3)?));
        assert!(copy.replace(page(Some("house"), 11, 2)?));
        assert!(copy.replace(page(None, 12, 1)?));
        let count =
            |thread: Option<&ThreadId>| copy.shown(thread, 12).map(|kept| kept.messages.len());
        assert_eq!(count(None), Some(1));
        assert_eq!(count(Some(&house)), Some(2));
        assert_eq!(count(Some(&ThreadId::try_from_str("other")?)), None);
        copy.forget(Some(&house));
        assert!(copy.shown(Some(&house), 12).is_none());
        assert!(copy.shown(None, 12).is_some());
        Ok(())
    }

    #[test]
    fn a_changed_grant_deletes_the_messages_and_keeps_the_choice() -> TestResult {
        let fixture = Fixture::new()?;
        fixture.saved()?;
        let mut newer = fixture.grounds.clone();
        newer.grant_revision = NonZeroU64::new(2).ok_or("revision")?;
        // A page under another grant is not kept.
        let other = page(Some("house"), now(), 1)?;
        ok(fixture.vault.keep(&fixture.owner, &newer, other, |_| true))?;
        let copy = fixture.read(&fixture.owner)?.ok_or("no copy")?;
        assert_eq!(copy.conversations.len(), 1);

        ok(fixture.vault.settle(&fixture.owner, newer.clone(), "Sol"))?;
        let copy = fixture.read(&fixture.owner)?.ok_or("no copy")?;
        assert!(copy.conversations.is_empty() && copy.grounds == newer);
        Ok(())
    }

    #[test]
    fn an_unlisted_conversation_leaves_with_the_next_page() -> TestResult {
        let fixture = Fixture::new()?;
        fixture.saved()?;
        let keep = |thread, listed: bool| -> TestResult {
            let page = page(thread, now(), 1)?;
            ok(fixture
                .vault
                .keep(&fixture.owner, &fixture.grounds, page, |_| listed))?;
            Ok(())
        };
        keep(Some("house"), true)?;
        let count = || -> TestResult<usize> {
            let copy = fixture.read(&fixture.owner)?.ok_or("no copy")?;
            Ok(copy.conversations.len())
        };
        assert_eq!(count()?, 2);
        keep(None, false)?;
        assert_eq!(count()?, 1);
        Ok(())
    }

    #[test]
    fn erasing_reaches_exactly_what_it_should() -> TestResult {
        let fixture = Fixture::new()?;
        // No file means off, and looking for one creates nothing.
        assert!(fixture.read(&fixture.owner)?.is_none());
        ok(fixture.vault.blank(&fixture.owner))?;
        ok(fixture.vault.erase(&fixture.owner))?;
        assert!(ok(Vault::open(fixture.home.path(), &["missing"]))?.is_none());
        assert_eq!(fs::read_dir(fixture.home.path())?.count(), 0);

        fixture.saved()?;
        ok(fixture.vault.blank(&fixture.owner))?;
        let copy = fixture.read(&fixture.owner)?.ok_or("the choice is gone")?;
        assert!(copy.conversations.is_empty());

        let second = ok(Owner::new(BINDING, &row("second")?))?;
        ok(fixture.vault.write(&second, &fixture.empty()))?;
        let state = fixture.home.path().join("state.v1");
        fs::write(&state, b"kept")?;
        let rest = fixture.home.path().join(".transcript-ab.v1.1.0.0.tmp");
        fs::write(&rest, b"rest")?;
        ok(fixture
            .vault
            .keep_only(std::slice::from_ref(&fixture.owner)))?;
        assert!(fixture.file(&fixture.owner).exists());
        assert!(!fixture.file(&second).exists() && !rest.exists());
        ok(fixture.vault.keep_only(&[]))?;
        assert!(!fixture.vault.holds());
        assert!(state.exists());
        Ok(())
    }

    #[test]
    fn a_shared_directory_is_refused() -> TestResult {
        let fixture = Fixture::new()?;
        let shared = fixture.home.path().join("shared");
        fs::create_dir(&shared)?;
        fs::set_permissions(&shared, fs::Permissions::from_mode(0o750))?;
        assert!(Vault::open(fixture.home.path(), &["shared"]).is_err());
        Ok(())
    }

    #[test]
    fn only_real_directories_count_as_other_profiles() -> TestResult {
        let home = tempfile::tempdir()?;
        assert!(other_profiles(home.path(), "main").is_empty());
        let profiles = home.path().join("profiles");
        fs::create_dir_all(profiles.join("main"))?;
        fs::create_dir(profiles.join("work"))?;
        symlink(profiles.join("main"), profiles.join("alias"))?;
        fs::write(profiles.join("note"), b"")?;
        assert_eq!(other_profiles(home.path(), "main"), ["work"]);
        Ok(())
    }

    #[test]
    fn only_enrollments_with_a_copy_are_found() -> TestResult {
        let home = tempfile::Builder::new()
            .permissions(fs::Permissions::from_mode(0o700))
            .tempdir()?;
        assert!(holders(home.path()).is_empty());
        let private = |path: PathBuf| -> io::Result<()> {
            fs::create_dir(&path)?;
            fs::set_permissions(path, fs::Permissions::from_mode(0o700))
        };
        private(home.path().join(DIR))?;
        for name in ["with", "without"] {
            private(home.path().join(DIR).join(name))?;
        }
        let vault = ok(Vault::open(home.path(), &[DIR, "with"]))?.ok_or("missing directory")?;
        let live = row("first")?;
        let grounds = Grounds::new(&live, NonZeroU64::MIN);
        ok(vault.start(&ok(Owner::new(BINDING, &live))?, grounds, "Sol"))?;
        let found = holders(home.path());
        let names: Vec<_> = found.iter().map(|(name, _)| name.as_str()).collect();
        assert_eq!(names, ["with"]);
        Ok(())
    }

    #[test]
    fn only_a_missing_answer_shows_the_copy() {
        use RemoteCallErrorKind as Call;
        use RemoteConnectErrorKind as Connect;
        for (kind, wanted) in [
            (Connect::Unavailable, Refusal::Unreachable),
            (Connect::Timeout, Refusal::Unreachable),
            (Connect::Cancelled, Refusal::Unreachable),
            (Connect::AuthorityDenied, Refusal::Device),
            (Connect::AuthorityRevoked, Refusal::Device),
            (Connect::PinMismatch, Refusal::Device),
            (Connect::UnknownPeer, Refusal::Device),
            (Connect::Protocol, Refusal::Other),
            (Connect::Unknown, Refusal::Other),
        ] {
            assert_eq!(connection(kind), wanted, "{kind:?}");
        }
        for (error, wanted) in [
            (SdkError::RemoteCall(Call::Transport), Refusal::Unreachable),
            (
                SdkError::Rollover(RolloverFailure::Probe),
                Refusal::Unreachable,
            ),
            (
                SdkError::RemoteCall(Call::AuthorityRevoked),
                Refusal::Device,
            ),
            (
                SdkError::RemoteCall(Call::AuthorityDenied),
                Refusal::Assistant,
            ),
            (SdkError::RemoteCall(Call::NotFound), Refusal::Assistant),
            (SdkError::RemoteCall(Call::Busy), Refusal::Other),
            (SdkError::RemoteCall(Call::Protocol), Refusal::Other),
            (
                SdkError::RemoteCall(Call::AssistantCoordinatorChanged),
                Refusal::Other,
            ),
            (
                SdkError::Rollover(RolloverFailure::Signature),
                Refusal::Other,
            ),
        ] {
            assert_eq!(refusal(&error), wanted, "{error:?}");
        }
    }

    #[test]
    fn only_the_newest_page_is_answered_from_the_copy() {
        for command in [Command::Open, Command::Latest] {
            assert_eq!(asked(&command), Asked::Newest);
        }
        for command in [Command::Older, Command::Settings, Command::Directory] {
            assert_eq!(asked(&command), Asked::Other);
        }
        let history = |before: Option<&str>, follow| Operation::History {
            before: before.map(str::to_owned),
            item: None,
            part: None,
            follow,
        };
        assert_eq!(asked_once(&history(None, false)), Asked::Newest);
        assert_eq!(asked_once(&history(Some("a"), false)), Asked::Other);
        assert_eq!(asked_once(&history(None, true)), Asked::Other);
        assert_eq!(asked_once(&Operation::Receipt), Asked::Other);
        for (operation, wanted) in [
            (Step::Show, Asked::Newest),
            (Step::On, Asked::Other),
            (Step::Off, Asked::Off),
        ] {
            let arguments = Arguments { operation };
            assert_eq!(asked_once(&Operation::OfflineCopy(arguments)), wanted);
        }
        let off = Arguments {
            operation: Step::Off,
        };
        assert!(matches!(
            off.action(),
            Action::Set {
                on: false,
                review: None
            }
        ));
    }

    #[test]
    fn a_page_is_copied_without_its_cursors_and_tools() -> TestResult {
        let messages: Vec<AssistantHistoryMessage> = serde_json::from_value(json!([
            {"id":"one","role":"user","text":"first","truncated":false},
            {"id":"two","role":"assistant","text":"second","truncated":true}
        ]))?;
        let recorded = HashMap::from([("one".to_owned(), "2030-01-01T10:00:00Z".to_owned())]);
        let rows = copied(&messages, &[None, Some("private-cursor")], &recorded);
        assert!(rows[0].recorded_at.is_some() && rows[1].recorded_at.is_none());
        assert!(!rows[0].more && rows[1].more);
        assert!(!serde_json::to_string(&rows)?.contains("private-cursor"));

        let messages: Vec<AssistantHistoryV2Message> = serde_json::from_value(json!([
            {"id":"one","role":"user","text":"first","truncated":false}
        ]))?;
        let rows = copied_thread(&messages, &[true]);
        assert!(rows[0].more && rows[0].recorded_at.is_none());
        Ok(())
    }
}
