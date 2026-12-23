//! One action that the assistant prepared, and the owner's confirmation of it.
//!
//! The model only fills in what should happen. The host writes the preview
//! itself, puts it before the reply and adds a code that the model never sees
//! during that turn. Only a later message of the same device that is exactly
//! `ok` and this code confirms it. The host decides that from the digest of the
//! message before any model is asked, so no text of a model or a tool can
//! confirm anything.
//!
//! One sealed file of the assistant holds at most one prepared action and the
//! last confirmation, for all its conversations together. Preparing replaces an
//! earlier action of any conversation, but a message only confirms or ends one
//! of its own. The confirmation is stored before the action
//! starts, and without that nothing starts. A repeated submission has the same
//! message ID and gets the stored answer. If there is none, the outcome is
//! unknown, and the action is never started again.

use std::{
    ffi::OsStr,
    fmt::Write as _,
    fs::{File, TryLockError},
    io::{self, Read as _},
    num::NonZeroU64,
    os::{fd::AsFd as _, unix::fs::MetadataExt as _},
    path::{Path, PathBuf},
    sync::{Arc, Mutex, PoisonError},
    time::Duration,
};

use harw_config::UiLanguage;
use harw_fsutil::{
    AtomicWriteOptions, AtomicWriteOutcome, EntryType, OpenMode, ensure_owned_directory,
    ensure_private_regular, entry_type_at, open_beneath, same_file_at, write_atomic_at_checked,
};
use harw_protocol::uia::{
    AssistantInstanceKey, AssistantThreadId, MAX_ASSISTANT_HISTORY_TEXT_BYTES,
};
use harw_session_host::{HostError, membership::VerifiedUserMembership};
use harw_tool_hosts::HOSTS_RUN_TOOL;
use harw_tui::i18n::{tr_args_for, tr_for};
use harw_types::{ContentDigest, DeviceId, ItemId, NodeId, SessionId, TenantId};
use jiff::{SignedDuration, Timestamp};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use zeroize::Zeroizing;

use super::{
    Message, Reply,
    context::Context,
    used::{Used, UsedOutcome, UsedTool},
};
use crate::personal_uia_memory::custody;

const VERSION: u8 = 1;
const PURPOSE: &str = "chat-confirmations";
const FILE: &str = "chat-confirmations-v1.sealed";
const LOCK: &str = ".chat-confirmations.lock";
const MAX_CIPHERTEXT: u64 = 512 * 1024;
const MAX_PLAINTEXT: usize = 128 * 1024;
/// Together about 100 ms. The holder writes one small file.
const LOCK_TRIES: u32 = 5;
const LOCK_POLL: Duration = Duration::from_millis(25);
/// The arguments of one host tool, encoded.
const MAX_ARGUMENTS: usize = 64 * 1024;
const MAX_ANSWER: usize = 8 * 1024;
/// A client shows this much of a message before the owner asks for more. The
/// whole preview with the code must be in it.
const MAX_PREVIEW: usize = MAX_ASSISTANT_HISTORY_TEXT_BYTES;
/// How long a prepared action can be confirmed, at most.
const MINUTES: i64 = 10;

const PREPARED: &str = "This is only prepared, NOT done. The host shows the owner exactly what would happen, above your reply. Only the owner can confirm it, in a new message. Do not claim that it happened, do not repeat its content and do not ask for it again. Only the last prepared action counts.";
const TOO_LARGE: &str = "Nothing was prepared. This is too large to show it to the owner completely. Prepare a smaller change.";
const ENDS: &str = "Nothing was prepared. The permission of this device ends too soon.";
const NOT_WRITTEN: &str = "The action could not be prepared now. Nothing was done.";

/// What a confirmation starts. It has no `Debug`, because it holds the owner's
/// texts and names.
#[derive(Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub(super) enum Action {
    Steer {
        session: SessionId,
        /// The revision of the chat when the owner saw the preview.
        expected: u64,
        text: String,
    },
    Stop {
        session: SessionId,
        expected: u64,
    },
    Host {
        tool: String,
        /// Exactly what the tool gets after the confirmation.
        arguments: Value,
        /// Of everything that the preview showed.
        question: ContentDigest,
    },
}

impl Action {
    fn tool(&self) -> UsedTool {
        match self {
            Self::Steer { .. } | Self::Stop { .. } => UsedTool::Sessions,
            Self::Host { tool, .. } if tool == HOSTS_RUN_TOOL => UsedTool::HostCommands,
            Self::Host { .. } => UsedTool::HostFiles,
        }
    }

    /// A name without any content.
    fn kind(&self) -> &str {
        match self {
            Self::Steer { .. } => "steer",
            Self::Stop { .. } => "stop",
            Self::Host { tool, .. } => tool,
        }
    }

    fn event(&self) -> &'static str {
        match self {
            Self::Steer { .. } | Self::Stop { .. } => "assistant_session_control",
            Self::Host { .. } => "assistant_host_action",
        }
    }
}

/// The device behind a message, from its authenticated connection.
#[derive(Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Sender {
    tenant: TenantId,
    device: DeviceId,
    node: NodeId,
    key_fingerprint: [u8; 32],
}

impl Sender {
    fn of(member: &VerifiedUserMembership) -> Self {
        Self {
            tenant: member.tenant.clone(),
            device: member.device.clone(),
            node: member.node.clone(),
            key_fingerprint: member.key_fingerprint,
        }
    }
}

#[derive(Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Prepared {
    /// The message in whose turn the assistant asked for it.
    pub(super) prepared_by: ItemId,
    sender: Sender,
    grant_revision: NonZeroU64,
    config_revision: NonZeroU64,
    pub(super) action: Action,
    code: String,
    created_at: Timestamp,
    expires_at: Timestamp,
    /// The conversation of that message. None is the main one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    thread: Option<AssistantThreadId>,
}

impl Prepared {
    fn valid(&self) -> bool {
        self.code.len() == 6
            && self.code.bytes().all(|byte| byte.is_ascii_digit())
            && self.created_at < self.expires_at
    }

    /// Whether this is the digest of an accepted answer.
    fn accepts(&self, digest: ContentDigest) -> bool {
        ["ok", "OK", "Ok"].into_iter().any(|word| {
            ["", "\n"].into_iter().any(|end| {
                ContentDigest::of(format!("{word} {}{end}", self.code).as_bytes()) == digest
            })
        })
    }
}

/// The last confirmation. It answers the same message again.
#[derive(Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Last {
    confirmed_by: ItemId,
    tool: UsedTool,
    kind: String,
    outcome: UsedOutcome,
    /// None means that the action was started and its end was never stored.
    answer: Option<String>,
    /// The conversation of the message. None is the main one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    thread: Option<AssistantThreadId>,
}

#[derive(Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Stored {
    version: u8,
    pending: Option<Prepared>,
    last: Option<Last>,
}

impl Default for Stored {
    fn default() -> Self {
        Self {
            version: VERSION,
            pending: None,
            last: None,
        }
    }
}

impl Stored {
    fn valid(&self) -> bool {
        self.version == VERSION
            && self.pending.as_ref().is_none_or(Prepared::valid)
            && self.last.as_ref().is_none_or(|last| {
                last.answer
                    .as_ref()
                    .is_none_or(|answer| answer.len() <= MAX_ANSWER)
            })
    }
}

/// What became of a confirmed action, in the owner's words.
pub(super) struct Outcome {
    pub(super) text: String,
    pub(super) outcome: UsedOutcome,
}

/// The effect of a confirmed action. It runs at most once.
pub(super) type Act = Box<dyn FnOnce() -> Outcome>;

/// The complete reply to a confirming message.
pub(super) struct Answer {
    pub(super) text: String,
    pub(super) used: Used,
}

/// What the owner sees before a confirmation. The texts of the host are in the
/// owner's language, everything else is data and stays in a closed block.
#[derive(Default)]
pub(super) struct Preview {
    pub(super) title: String,
    /// What it is and its value, each on one line.
    pub(super) rows: Vec<(String, String)>,
    /// A label and one text of several lines.
    pub(super) body: Option<(String, String)>,
    pub(super) notes: Vec<String>,
}

impl Preview {
    fn text(&self, language: UiLanguage, code: &str, minutes: i64) -> String {
        let mut rows = String::new();
        for (label, value) in &self.rows {
            // Writing to a string cannot fail.
            let _ = writeln!(rows, "{label}: {}", visible(value, false));
        }
        let mut parts = vec![self.title.clone(), block(rows.trim_end_matches('\n'))];
        if let Some((label, text)) = &self.body {
            parts.push(format!("{label}:"));
            parts.push(block(&visible(text, true)));
        }
        parts.extend(self.notes.iter().cloned());
        parts.push(tr_args_for(
            language,
            "uia_chat_confirm.ask",
            "Nothing has been done yet. To do exactly this, answer within {minutes} minutes with exactly: `ok {code}`\nIf you write anything else, it is not done.",
            &[("minutes", &minutes.to_string()), ("code", code)],
        ));
        parts.join("\n\n")
    }
}

/// Text that cannot end its own block, whatever it holds.
pub(super) fn block(text: &str) -> String {
    let mut longest = 0;
    let mut run = 0;
    for ch in text.chars() {
        run = if ch == '`' { run + 1 } else { 0 };
        longest = longest.max(run);
    }
    let fence = "`".repeat(longest.max(2) + 1);
    format!("{fence}\n{text}\n{fence}")
}

/// Shows every character that is invisible or changes the direction of text.
/// Without `lines` a line break is one of them.
pub(super) fn visible(text: &str, lines: bool) -> String {
    let mut shown = String::with_capacity(text.len());
    for ch in text.chars() {
        let hidden = (ch.is_control() && !(lines && matches!(ch, '\n' | '\t')))
            || matches!(ch,
                '\u{ad}' | '\u{34f}' | '\u{61c}' | '\u{115f}' | '\u{1160}'
                | '\u{17b4}' | '\u{17b5}' | '\u{180b}'..='\u{180f}'
                | '\u{200b}'..='\u{200f}' | '\u{2028}'..='\u{202e}'
                | '\u{2060}'..='\u{206f}' | '\u{3164}' | '\u{fe00}'..='\u{fe0f}'
                | '\u{feff}' | '\u{ffa0}' | '\u{fff0}'..='\u{fffb}'
                | '\u{e0000}'..='\u{e0fff}');
        if hidden {
            shown.extend(ch.escape_unicode());
        } else {
            shown.push(ch);
        }
    }
    shown
}

/// What the message of this turn means for the stored state.
enum Met {
    Nothing,
    /// This message was already handled.
    Answered(Answer),
    /// It is another message, so the prepared action ends.
    Drops,
    Confirms(Prepared),
}

/// The confirmations of one assistant, for one message of the owner.
pub(super) struct Confirm {
    home: PathBuf,
    directory: Arc<File>,
    key: AssistantInstanceKey,
    sender: Sender,
    grant_revision: NonZeroU64,
    config_revision: NonZeroU64,
    expires_at: Timestamp,
    message: Message,
    /// The preview of this turn, with the code.
    notice: Mutex<Option<String>>,
}

impl Confirm {
    pub(super) fn new(context: &Context, message: &Message) -> Self {
        Self {
            home: context.source.home.clone(),
            directory: Arc::clone(&context.source.directory),
            key: context.record.instance.clone(),
            sender: Sender::of(&context.member),
            grant_revision: context.revision,
            config_revision: context.record.config_revision,
            expires_at: context.expires_at,
            message: message.clone(),
            notice: Mutex::default(),
        }
    }

    /// The language of the owner's texts. English if none is set.
    pub(super) fn language(&self) -> UiLanguage {
        crate::onboarding::setup_language(&self.home).unwrap_or_default()
    }

    /// Whether [`Self::confirmed`] has something to do for this message.
    pub(super) fn waits(&self) -> bool {
        self.read()
            .is_ok_and(|stored| !matches!(self.meets(&stored), Met::Nothing))
    }

    /// What the reply of this turn must show first.
    pub(super) fn notice(&self) -> Option<String> {
        self.notice
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    /// Write down one action. It replaces an earlier one and does nothing else.
    pub(super) fn prepare(&self, action: Action, preview: &Preview) -> Reply {
        match self.write_down(action, preview, Timestamp::now()) {
            Ok(text) => {
                *self.notice.lock().unwrap_or_else(PoisonError::into_inner) = Some(text);
                Reply::done(json!({"state": "prepared", "note": PREPARED}))
            }
            Err(text) => Reply::refused(text),
        }
    }

    fn write_down(
        &self,
        action: Action,
        preview: &Preview,
        now: Timestamp,
    ) -> Result<String, &'static str> {
        if let Action::Host { arguments, .. } = &action
            && serde_json::to_vec(arguments).map_or(usize::MAX, |bytes| bytes.len()) > MAX_ARGUMENTS
        {
            return Err(TOO_LARGE);
        }
        let expires_at = now
            .checked_add(SignedDuration::from_mins(MINUTES))
            .map_err(|_| NOT_WRITTEN)?
            .min(self.expires_at);
        let minutes = expires_at.duration_since(now).as_mins();
        if minutes < 1 {
            return Err(ENDS);
        }
        let code = code().ok_or(NOT_WRITTEN)?;
        let text = preview.text(self.language(), &code, minutes);
        if text.len() > MAX_PREVIEW {
            return Err(TOO_LARGE);
        }
        let prepared = Prepared {
            prepared_by: self.message.id.clone(),
            sender: self.sender.clone(),
            grant_revision: self.grant_revision,
            config_revision: self.config_revision,
            action,
            code,
            created_at: now,
            expires_at,
            thread: self.message.thread.clone(),
        };
        self.change(|stored| {
            stored.pending = Some(prepared);
            true
        })
        .map_err(|_| NOT_WRITTEN)?;
        Ok(text)
    }

    /// The reply to this message if it confirms the prepared action. `ready`
    /// makes every check without an effect and returns the effect, or says why
    /// nothing is done.
    pub(super) fn confirmed(
        &self,
        ready: impl FnOnce(&Prepared) -> Result<Act, String>,
    ) -> Option<Answer> {
        // A damaged file confirms nothing, and the conversation goes on.
        match self.meets(&self.read().ok()?) {
            Met::Nothing => None,
            Met::Answered(answer) => Some(answer),
            Met::Drops => {
                // If this fails, the action still needs its code and expires.
                let _ = self.change(|stored| {
                    let drops = matches!(self.meets(stored), Met::Drops);
                    if drops {
                        stored.pending = None;
                    }
                    drops
                });
                None
            }
            Met::Confirms(prepared) => Some(self.carry_out(&prepared, ready)),
        }
    }

    fn meets(&self, stored: &Stored) -> Met {
        if let Some(last) = &stored.last
            && self.confirmed_last(last)
        {
            return Met::Answered(Answer {
                text: last
                    .answer
                    .clone()
                    .unwrap_or_else(|| unknown(self.language())),
                used: Used {
                    tool: last.tool,
                    outcome: last.outcome,
                },
            });
        }
        match &stored.pending {
            None => Met::Nothing,
            // Neither confirmed nor ended from another conversation.
            Some(prepared) if prepared.thread != self.message.thread => Met::Nothing,
            // The same submission again. Its own turn prepared this.
            Some(prepared) if prepared.prepared_by == self.message.id => Met::Nothing,
            Some(prepared)
                if prepared.sender == self.sender && prepared.accepts(self.message.digest) =>
            {
                Met::Confirms(prepared.clone())
            }
            Some(_) => Met::Drops,
        }
    }

    /// Whether exactly this message of this conversation confirmed it.
    fn confirmed_last(&self, last: &Last) -> bool {
        last.confirmed_by == self.message.id && last.thread == self.message.thread
    }

    /// Ends the action that an earlier message of this conversation prepared.
    /// It never confirms anything.
    pub(super) fn drop_prepared(&self) {
        if !self.read().is_ok_and(|stored| stored.pending.is_some()) {
            return;
        }
        // If this fails, the action still needs its code and expires.
        let _ = self.change(|stored| {
            let drops = stored.pending.as_ref().is_some_and(|prepared| {
                prepared.thread == self.message.thread && prepared.prepared_by != self.message.id
            });
            if drops {
                stored.pending = None;
            }
            drops
        });
    }

    fn holds(&self, prepared: &Prepared) -> bool {
        let now = Timestamp::now();
        prepared.created_at <= now
            && now < prepared.expires_at
            && prepared.grant_revision == self.grant_revision
            && prepared.config_revision == self.config_revision
    }

    fn carry_out(
        &self,
        prepared: &Prepared,
        ready: impl FnOnce(&Prepared) -> Result<Act, String>,
    ) -> Answer {
        let language = self.language();
        let tool = prepared.action.tool();
        let answer = |text: String, outcome| Answer {
            text,
            used: Used { tool, outcome },
        };
        // The checks can ask a host, so they run without the lock. What counts
        // is that exactly this action is still there when it is taken.
        let checked = if self.holds(prepared) {
            ready(prepared)
        } else {
            Err(ended(language))
        };
        let checked = checked.and_then(|act| {
            if self.holds(prepared) {
                Ok(act)
            } else {
                Err(ended(language))
            }
        });
        let mark = Last {
            confirmed_by: self.message.id.clone(),
            tool,
            kind: prepared.action.kind().to_owned(),
            outcome: match checked {
                Ok(_) => UsedOutcome::Unknown,
                Err(_) => UsedOutcome::Refused,
            },
            answer: checked.as_ref().err().map(|text| bounded(text)),
            thread: self.message.thread.clone(),
        };
        let taken = self.change(|stored| {
            let there = stored.pending.as_ref() == Some(prepared);
            if there {
                stored.pending = None;
                stored.last = Some(mark);
            }
            there
        });
        let act = match (taken, checked) {
            (Ok(true), Ok(act)) => act,
            (Ok(true) | Err(_), Err(text)) => {
                self.report(&prepared.action, UsedOutcome::Refused);
                return answer(text, UsedOutcome::Refused);
            }
            // Another turn took it in between, maybe for the same message.
            (Ok(false), _) => {
                return match self.read().map(|stored| self.meets(&stored)) {
                    Ok(Met::Answered(answer)) => answer,
                    Ok(_) => answer(ended(language), UsedOutcome::Refused),
                    Err(_) => answer(unknown(language), UsedOutcome::Unknown),
                };
            }
            // Whoever holds the lock may be handling the same message.
            (Err(HostError::Busy(_)), Ok(_)) => {
                return answer(unknown(language), UsedOutcome::Unknown);
            }
            (Err(_), Ok(_)) => {
                self.report(&prepared.action, UsedOutcome::Refused);
                return answer(
                    tr_for(
                        language,
                        "uia_chat_confirm.not_recorded",
                        "The confirmation could not be stored safely. Nothing was done.",
                    )
                    .to_owned(),
                    UsedOutcome::Refused,
                );
            }
        };
        let Outcome { text, outcome } = act();
        let text = bounded(&text);
        // Without this a repeated submission only learns that it is unknown.
        let _ = self.change(|stored| match &mut stored.last {
            Some(last) if self.confirmed_last(last) => {
                last.outcome = outcome;
                last.answer = Some(text.clone());
                true
            }
            _ => false,
        });
        self.report(&prepared.action, outcome);
        answer(text, outcome)
    }

    /// Names neither a chat, a host nor any content.
    fn report(&self, action: &Action, outcome: UsedOutcome) {
        crate::admin::audit::record(
            &self.home,
            action.event(),
            "chat",
            json!({"change": action.kind(), "outcome": outcome}),
        );
    }

    /// Change the file under its lock. `edit` returns whether to write. An
    /// error means that the change may or may not be there.
    fn change(&self, edit: impl FnOnce(&mut Stored) -> bool) -> Result<bool, HostError> {
        let instance = &*self.directory;
        let lock = lock(instance)?;
        let mut stored = read(instance, &self.key)?;
        if !edit(&mut stored) {
            return Ok(false);
        }
        write(instance, &self.key, &lock, &stored)?;
        Ok(true)
    }

    fn read(&self) -> Result<Stored, HostError> {
        read(&self.directory, &self.key)
    }
}

/// Six random digits.
fn code() -> Option<String> {
    let mut bytes = [0; 8];
    getrandom::fill(&mut bytes).ok()?;
    Some(format!("{:06}", u64::from_le_bytes(bytes) % 1_000_000))
}

/// Something may have happened.
pub(super) fn unknown(language: UiLanguage) -> String {
    tr_for(
        language,
        "uia_chat_confirm.unknown",
        "The outcome is unknown. It may have happened, so it is not repeated. Please look at the current state.",
    )
    .to_owned()
}

/// The preview no longer counts.
pub(super) fn ended(language: UiLanguage) -> String {
    tr_for(
        language,
        "uia_chat_confirm.ended",
        "The confirmation expired, or something changed since you saw it. Nothing was done.",
    )
    .to_owned()
}

/// A right, a class or a service is missing now.
pub(super) fn not_possible(language: UiLanguage) -> String {
    tr_for(
        language,
        "uia_chat_confirm.not_possible",
        "This is not allowed or not possible now. Nothing was done.",
    )
    .to_owned()
}

fn bounded(text: &str) -> String {
    if text.len() <= MAX_ANSWER {
        return text.to_owned();
    }
    let mut end = MAX_ANSWER - '…'.len_utf8();
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}…", &text[..end])
}

fn unavailable() -> HostError {
    HostError::Storage("Personal UIA confirmations are unavailable".into())
}

fn write(
    instance: &File,
    key: &AssistantInstanceKey,
    lock: &File,
    stored: &Stored,
) -> Result<(), HostError> {
    if !stored.valid() {
        return Err(unavailable());
    }
    let clear = Zeroizing::new(serde_json::to_vec(stored).map_err(|_| unavailable())?);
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
            if holds(instance, lock)? {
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
                return Err(HostError::Busy(
                    "Personal UIA confirmations are busy".into(),
                ));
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
    serde_json::to_vec(&("harw.personal-uia.chat-confirmations/v1", FILE, key))
        .map_err(|_| unavailable())
}

/// Without a file nothing was prepared yet. A damaged one is an error.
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

/// A conversation without a grant store, for the tests of every adapter that
/// prepares something.
#[cfg(test)]
pub(super) mod fixture {
    use super::*;
    use crate::{
        personal_uia_policy::tests::instance,
        personal_uia_provision::{STORE, open_private},
    };

    pub(in super::super) type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

    pub(in super::super) struct Chat {
        pub(super) root: tempfile::TempDir,
        directory: Arc<File>,
        key: AssistantInstanceKey,
        pub(super) sender: Sender,
        pub(super) grant_revision: NonZeroU64,
    }

    impl Chat {
        pub(in super::super) fn new() -> TestResult<Self> {
            let (root, remote, record) = instance()?;
            Ok(Self {
                directory: Arc::new(open_private(&remote.join(STORE))?),
                root,
                key: record.instance,
                sender: Sender {
                    tenant: TenantId::try_from_str("fixture-tenant")?,
                    device: DeviceId::try_from_str("phone")?,
                    node: NodeId::try_from_str("phone-node")?,
                    key_fingerprint: [7; 32],
                },
                grant_revision: NonZeroU64::MIN,
            })
        }

        /// The turn of one message in the main conversation.
        pub(in super::super) fn turn(&self, id: &ItemId, text: &str) -> TestResult<Arc<Confirm>> {
            self.turn_in(None, id, text)
        }

        pub(super) fn turn_in(
            &self,
            thread: Option<&AssistantThreadId>,
            id: &ItemId,
            text: &str,
        ) -> TestResult<Arc<Confirm>> {
            Ok(Arc::new(Confirm {
                home: self.root.path().to_owned(),
                directory: Arc::clone(&self.directory),
                key: self.key.clone(),
                sender: self.sender.clone(),
                grant_revision: self.grant_revision,
                config_revision: NonZeroU64::MIN,
                expires_at: Timestamp::now().checked_add(SignedDuration::from_hours(1))?,
                message: Message {
                    id: id.clone(),
                    digest: ContentDigest::of(text.as_bytes()),
                    thread: thread.cloned(),
                },
                notice: Mutex::default(),
            }))
        }

        pub(super) fn stored(&self) -> TestResult<Stored> {
            Ok(read(&self.directory, &self.key)?)
        }

        pub(super) fn store(&self, stored: &Stored) -> TestResult {
            let lock = lock(&self.directory)?;
            Ok(write(&self.directory, &self.key, &lock, stored)?)
        }

        /// The answer that confirms what is prepared now.
        pub(in super::super) fn phrase(&self) -> TestResult<String> {
            let pending = self.stored()?.pending.ok_or("nothing is prepared")?;
            Ok(format!("ok {}", pending.code))
        }

        /// The action that is prepared now.
        pub(in super::super) fn action(&self) -> TestResult<Option<Action>> {
            Ok(self.stored()?.pending.map(|pending| pending.action))
        }
    }
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;

    use super::{
        fixture::{Chat, TestResult},
        *,
    };

    fn steer() -> TestResult<Action> {
        Ok(Action::Steer {
            session: SessionId::try_from_str("chat")?,
            expected: 5,
            text: "Go on".into(),
        })
    }

    fn preview(body: &str) -> Preview {
        Preview {
            title: "Title".into(),
            rows: vec![("Chat".into(), "Release".into())],
            body: Some(("Instruction".into(), body.into())),
            notes: vec!["Note".into()],
        }
    }

    /// One turn that prepares the action. Returns its message and the answer
    /// that confirms it.
    fn prepared(chat: &Chat) -> TestResult<(ItemId, String)> {
        let id = ItemId::new();
        let turn = chat.turn(&id, "Tell the chat to go on")?;
        let reply = turn.prepare(steer()?, &preview("Go on"));
        assert!(reply.result.is_success());
        Ok((id, chat.phrase()?))
    }

    /// Runs a confirmation and counts how often an effect was asked for. An
    /// effect that follows always succeeds.
    fn confirm(turn: &Confirm, acted: &Cell<u32>) -> Option<(String, UsedOutcome)> {
        turn.confirmed(|_| {
            acted.set(acted.get() + 1);
            Ok(Box::new(|| Outcome {
                text: "Queued".into(),
                outcome: UsedOutcome::Done,
            }))
        })
        .map(|answer| (answer.text, answer.used.outcome))
    }

    #[test]
    fn the_exact_answer_of_the_same_device_acts_once() -> TestResult {
        for (word, end) in [("ok", ""), ("OK", ""), ("Ok", "\n")] {
            let chat = Chat::new()?;
            let (_, phrase) = prepared(&chat)?;
            let code = phrase.trim_start_matches("ok ");
            let (id, acted) = (ItemId::new(), Cell::new(0));
            let turn = chat.turn(&id, &format!("{word} {code}{end}"))?;
            assert!(turn.waits());
            let done = Some(("Queued".to_owned(), UsedOutcome::Done));
            assert_eq!(confirm(&turn, &acted), done);
            assert_eq!(acted.get(), 1);
            assert!(chat.stored()?.pending.is_none());

            // The same submission again gets the stored answer.
            let again = chat.turn(&id, &format!("{word} {code}{end}"))?;
            assert!(again.waits());
            assert_eq!(confirm(&again, &acted), done);
            // Another message with the same text finds nothing.
            let later = chat.turn(&ItemId::new(), &phrase)?;
            assert!(!later.waits() && confirm(&later, &acted).is_none());
            assert_eq!(acted.get(), 1);
        }
        Ok(())
    }

    #[test]
    fn every_other_message_drops_the_action() -> TestResult {
        let chat = Chat::new()?;
        for text in [
            "ok",
            "ok 1",
            "yes",
            "oK {code}",
            "ok  {code}",
            " ok {code}",
            "ok {code}.",
            "ok {code}\n\n",
            "> ok {code}",
        ] {
            let (_, phrase) = prepared(&chat)?;
            let code = phrase.trim_start_matches("ok ");
            let acted = Cell::new(0);
            let turn = chat.turn(&ItemId::new(), &text.replace("{code}", code))?;
            assert!(confirm(&turn, &acted).is_none(), "{text}");
            assert!(chat.stored()?.pending.is_none(), "{text}");
            // The right answer comes too late then.
            let late = chat.turn(&ItemId::new(), &phrase)?;
            assert!(confirm(&late, &acted).is_none());
            assert_eq!(acted.get(), 0);
        }
        Ok(())
    }

    #[test]
    fn another_device_confirms_nothing() -> TestResult {
        let edits: [fn(&mut Sender) -> TestResult; 4] = [
            |sender| Ok(sender.tenant = TenantId::try_from_str("other")?),
            |sender| Ok(sender.device = DeviceId::try_from_str("other")?),
            |sender| Ok(sender.node = NodeId::try_from_str("other")?),
            |sender| {
                sender.key_fingerprint = [8; 32];
                Ok(())
            },
        ];
        for edit in edits {
            let mut chat = Chat::new()?;
            let (_, phrase) = prepared(&chat)?;
            edit(&mut chat.sender)?;
            let acted = Cell::new(0);
            let turn = chat.turn(&ItemId::new(), &phrase)?;
            assert!(confirm(&turn, &acted).is_none());
            assert_eq!(acted.get(), 0);
            assert!(chat.stored()?.pending.is_none());
        }
        Ok(())
    }

    fn thread(name: &str) -> TestResult<AssistantThreadId> {
        Ok(AssistantThreadId::parse(name).map_err(|_| "thread")?)
    }

    #[test]
    fn a_message_of_another_conversation_neither_confirms_nor_ends_it() -> TestResult {
        let chat = Chat::new()?;
        let (holiday, garden) = (thread("holiday")?, thread("garden")?);
        for (own, others) in [
            (None, [Some(&holiday), Some(&garden)]),
            (Some(&holiday), [None, Some(&garden)]),
        ] {
            let turn = chat.turn_in(own, &ItemId::new(), "Tell the chat to go on")?;
            assert!(
                turn.prepare(steer()?, &preview("Go on"))
                    .result
                    .is_success()
            );
            let phrase = chat.phrase()?;
            let (id, acted) = (ItemId::new(), Cell::new(0));
            for other in others {
                for text in [phrase.as_str(), "Something else"] {
                    let turn = chat.turn_in(other, &id, text)?;
                    assert!(!turn.waits() && confirm(&turn, &acted).is_none());
                    turn.drop_prepared();
                    assert_eq!(chat.phrase()?, phrase);
                }
            }
            assert_eq!(acted.get(), 0);

            let done = Some(("Queued".to_owned(), UsedOutcome::Done));
            assert_eq!(confirm(&*chat.turn_in(own, &id, &phrase)?, &acted), done);
            // The same message ID elsewhere is another message.
            for other in others {
                let turn = chat.turn_in(other, &id, &phrase)?;
                assert!(!turn.waits() && confirm(&turn, &acted).is_none());
            }
            assert_eq!(confirm(&*chat.turn_in(own, &id, &phrase)?, &acted), done);
            assert_eq!(acted.get(), 1);
        }
        Ok(())
    }

    #[test]
    fn a_message_only_for_discussion_ends_an_earlier_action() -> TestResult {
        let chat = Chat::new()?;
        chat.turn(&ItemId::new(), "Discuss it")?.drop_prepared();
        let (id, phrase) = prepared(&chat)?;
        // The turn that prepared it does not end it.
        chat.turn(&id, "Tell the chat to go on")?.drop_prepared();
        assert_eq!(chat.phrase()?, phrase);
        // Not even the right answer is a confirmation here.
        chat.turn(&ItemId::new(), &phrase)?.drop_prepared();
        let stored = chat.stored()?;
        assert!(stored.pending.is_none() && stored.last.is_none());
        Ok(())
    }

    #[test]
    fn the_main_conversation_keeps_its_stored_form() -> TestResult {
        let chat = Chat::new()?;
        let (_, phrase) = prepared(&chat)?;
        let first = serde_json::to_value(chat.stored()?)?;
        assert!(first["pending"].is_object() && first["pending"].get("thread").is_none());
        let acted = Cell::new(0);
        assert!(confirm(&*chat.turn(&ItemId::new(), &phrase)?, &acted).is_some());
        let second = serde_json::to_value(chat.stored()?)?;
        assert!(second["last"].is_object() && second["last"].get("thread").is_none());

        let holiday = thread("holiday")?;
        chat.turn_in(Some(&holiday), &ItemId::new(), "Go on")?
            .prepare(steer()?, &preview("Go on"));
        let named = serde_json::to_value(chat.stored()?)?;
        assert_eq!(named["pending"]["thread"], "holiday");
        Ok(())
    }

    #[test]
    fn an_expired_or_changed_action_is_not_done() -> TestResult {
        let expire = |prepared: &mut Prepared| {
            prepared.created_at = Timestamp::UNIX_EPOCH;
            prepared.expires_at = Timestamp::now();
        };
        let grant = |prepared: &mut Prepared| prepared.grant_revision = NonZeroU64::MAX;
        let config = |prepared: &mut Prepared| prepared.config_revision = NonZeroU64::MAX;
        let edits: [&dyn Fn(&mut Prepared); 3] = [&expire, &grant, &config];
        for edit in edits {
            let chat = Chat::new()?;
            let (_, phrase) = prepared(&chat)?;
            let mut stored = chat.stored()?;
            edit(stored.pending.as_mut().ok_or("nothing is prepared")?);
            chat.store(&stored)?;
            let (id, acted) = (ItemId::new(), Cell::new(0));
            let refused = Some((ended(UiLanguage::English), UsedOutcome::Refused));
            for _ in 0..2 {
                let turn = chat.turn(&id, &phrase)?;
                assert_eq!(confirm(&turn, &acted), refused);
            }
            assert_eq!(acted.get(), 0);
            assert!(chat.stored()?.pending.is_none());
        }
        Ok(())
    }

    #[test]
    fn a_failed_check_ends_the_action() -> TestResult {
        let chat = Chat::new()?;
        let (_, phrase) = prepared(&chat)?;
        let id = ItemId::new();
        let turn = chat.turn(&id, &phrase)?;
        let answer = turn
            .confirmed(|_| Err("Not now".into()))
            .ok_or("no answer")?;
        assert_eq!(answer.text, "Not now");
        assert_eq!(answer.used.outcome, UsedOutcome::Refused);
        assert!(chat.stored()?.pending.is_none());
        let acted = Cell::new(0);
        let again = confirm(&*chat.turn(&id, &phrase)?, &acted);
        assert_eq!(again, Some(("Not now".into(), UsedOutcome::Refused)));
        assert_eq!(acted.get(), 0);
        Ok(())
    }

    #[test]
    fn a_started_action_without_an_end_stays_unknown() -> TestResult {
        let chat = Chat::new()?;
        let id = ItemId::new();
        chat.store(&Stored {
            last: Some(Last {
                confirmed_by: id.clone(),
                tool: UsedTool::Sessions,
                kind: "steer".into(),
                outcome: UsedOutcome::Unknown,
                answer: None,
                thread: None,
            }),
            ..Stored::default()
        })?;
        let acted = Cell::new(0);
        let answer = confirm(&*chat.turn(&id, "ok 123456")?, &acted);
        let unknown = unknown(UiLanguage::English);
        assert_eq!(answer, Some((unknown, UsedOutcome::Unknown)));
        assert_eq!(acted.get(), 0);
        Ok(())
    }

    #[test]
    fn the_start_is_stored_before_the_effect_and_never_without_it() -> TestResult {
        let chat = Arc::new(Chat::new()?);
        let (_, phrase) = prepared(&chat)?;
        let id = ItemId::new();
        let turn = chat.turn(&id, &phrase)?;
        let seen = Arc::clone(&chat);
        let answer = turn.confirmed(|_| {
            Ok(Box::new(move || {
                let started = seen.stored().ok().is_some_and(|stored| {
                    stored.pending.is_none()
                        && stored.last.is_some_and(|last| last.answer.is_none())
                });
                Outcome {
                    text: started.to_string(),
                    outcome: UsedOutcome::Done,
                }
            }))
        });
        assert_eq!(answer.map(|answer| answer.text), Some("true".into()));

        // The file cannot be written while somebody else holds its lock.
        let (_, phrase) = prepared(&chat)?;
        let held = lock(&chat.turn(&id, "")?.directory)?;
        let answer = chat
            .turn(&ItemId::new(), &phrase)?
            .confirmed(|_| {
                Ok(Box::new(|| Outcome {
                    text: "acted".into(),
                    outcome: UsedOutcome::Done,
                }))
            })
            .ok_or("no answer")?;
        assert_eq!(answer.text, unknown(UiLanguage::English));
        assert_eq!(answer.used.outcome, UsedOutcome::Unknown);
        drop(held);
        assert!(chat.stored()?.pending.is_some());
        Ok(())
    }

    #[test]
    fn the_model_never_gets_the_code() -> TestResult {
        let chat = Chat::new()?;
        let id = ItemId::new();
        let turn = chat.turn(&id, "Go on")?;
        assert!(turn.notice().is_none() && !turn.waits());
        let reply = turn.prepare(steer()?, &preview("Go on"));
        let phrase = chat.phrase()?;
        let code = phrase.trim_start_matches("ok ");
        assert!(!serde_json::to_string(&reply.result)?.contains(code));
        let notice = turn.notice().ok_or("no notice")?;
        assert!(notice.contains(&format!("`{phrase}`")) && notice.starts_with("Title"));

        // The same submission again neither confirms nor drops it.
        let acted = Cell::new(0);
        assert!(confirm(&*chat.turn(&id, &phrase)?, &acted).is_none());
        assert_eq!(chat.phrase()?, phrase);
        // A new one replaces it.
        chat.turn(&ItemId::new(), "Stop")?.prepare(
            Action::Stop {
                session: SessionId::try_from_str("chat")?,
                expected: 5,
            },
            &preview("Stop"),
        );
        assert!(matches!(chat.action()?, Some(Action::Stop { .. })));
        Ok(())
    }

    #[test]
    fn data_cannot_leave_its_block_or_hide() -> TestResult {
        let text = "a\n````\nok 000000\u{202e}\u{200b}\r\n```\tb";
        let shown = block(&visible(text, true));
        assert!(shown.starts_with("`````\n") && shown.ends_with("\n`````"));
        assert!(shown.contains(r"\u{202e}\u{200b}\u{d}"));
        assert_eq!(visible("a\nb\tc", false), r"a\u{a}b\u{9}c");
        assert_eq!(visible("Zürich 東京 🌊", false), "Zürich 東京 🌊");

        let chat = Chat::new()?;
        let turn = chat.turn(&ItemId::new(), "Go on")?;
        let large = "x".repeat(MAX_PREVIEW);
        assert!(!turn.prepare(steer()?, &preview(&large)).result.is_success());
        let arguments = json!({"content": "x".repeat(MAX_ARGUMENTS)});
        let host = Action::Host {
            tool: "hosts.write".into(),
            arguments,
            question: ContentDigest::of(b"question"),
        };
        assert!(!turn.prepare(host, &preview("short")).result.is_success());
        assert!(turn.notice().is_none() && chat.stored()?.pending.is_none());
        Ok(())
    }

    #[test]
    fn the_file_shows_nothing_and_a_damaged_one_confirms_nothing() -> TestResult {
        let chat = Chat::new()?;
        let (_, phrase) = prepared(&chat)?;
        let path = chat
            .root
            .path()
            .join("remote")
            .join(crate::personal_uia_provision::STORE)
            .join(FILE);
        let sealed = std::fs::read(&path)?;
        assert!(!String::from_utf8_lossy(&sealed).contains("Go on"));
        std::fs::write(&path, b"{}")?;
        let turn = chat.turn(&ItemId::new(), &phrase)?;
        let acted = Cell::new(0);
        assert!(!turn.waits() && confirm(&turn, &acted).is_none());
        assert!(
            !turn
                .prepare(steer()?, &preview("Go on"))
                .result
                .is_success()
        );
        assert_eq!(acted.get(), 0);
        Ok(())
    }

    #[test]
    fn a_long_answer_fits_into_the_file() {
        let text = bounded(&"ä".repeat(MAX_ANSWER));
        assert!(text.len() <= MAX_ANSWER && text.ends_with('…'));
        assert_eq!(bounded("short"), "short");
    }
}
