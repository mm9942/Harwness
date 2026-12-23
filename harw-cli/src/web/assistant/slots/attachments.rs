//! Files and images of a message. The browser hands over parts of a file. The
//! connected device checks and cleans the whole file before it uploads
//! anything. The browser only gets handles, never an upload or its digest.
//! Names and contents stay out of `Debug` and of every log.

use std::{
    collections::{HashMap, HashSet},
    path::Path,
    time::{Duration, Instant},
};

use harw_protocol::uia::{
    MAX_ASSISTANT_ATTACHMENT_BYTES, MAX_ASSISTANT_ATTACHMENT_TOTAL_BYTES, MAX_ASSISTANT_ATTACHMENTS,
};
use harw_tui::hosted::personal::slots::attachments::{LocalFile, LocalIssue, prepare};
use harwness_sdk::{
    AssistantAttachmentInfo, AssistantAttachmentRef, AssistantAttachmentRefusal,
    AssistantAttachmentSupport, AssistantHistoryAttachment, AssistantUpload, AssistantUploadFile,
    AssistantUploadStep, MAX_ASSISTANT_HISTORY_PAGE_MESSAGES, SdkError,
};
use serde::Deserialize;
use serde_json::{Value, json};
use zeroize::Zeroizing;

use super::super::{
    BrowserAccess, Capability, Client, Failure, PersonalUiaSelection, Result, Session, token,
};
use super::{Handled, Slot};

pub(super) const SLOT: Slot = Slot {
    available,
    needs_device: |_| false,
    run,
};

/// One part of a file. In base64 it fits the 64 KiB body of a request.
const MAX_PART: usize = 45_000;
/// One request uploads for about this long, so that the page shows progress.
const SLICE: Duration = Duration::from_secs(15);
/// The whole request, including a slow connection.
const UPLOAD_LIMIT: Duration = Duration::from_secs(60);
const OPEN_LIMIT: Duration = Duration::from_secs(60);
const DISCARD_LIMIT: Duration = Duration::from_secs(5);
/// Messages of one question for recorded files.
const MAX_MESSAGES: usize = 100;
/// Pages of the second conversation version read for one question.
const MAX_PAGES: usize = 8;

#[derive(Deserialize)]
#[serde(tag = "op", rename_all = "snake_case", deny_unknown_fields)]
enum Operation {
    Open {},
    Begin {
        name: String,
        bytes: u64,
    },
    Part {
        file: String,
        offset: u64,
        data: String,
    },
    Upload {
        file: String,
    },
    Remove {
        file: String,
    },
    Recorded {
        messages: Vec<String>,
    },
}

/// Files of the next message of this login. A changed selection drops them.
#[derive(Default)]
pub(in super::super) struct State {
    /// Whether the server has the files visit. `None` until it answered.
    offered: Option<bool>,
    /// The last visit allowed this device to send files.
    can_send: bool,
    files: Vec<Staged>,
    /// Files of the user messages that were read. A message that is missing
    /// here is unknown.
    recorded: HashMap<String, (u16, Vec<AssistantHistoryAttachment>)>,
}

struct Staged {
    handle: String,
    name: String,
    /// Received parts, wiped when the file is dropped or checked.
    bytes: Zeroizing<Vec<u8>>,
    /// Size the browser announced. Only this counts for the total.
    expected: u64,
    /// Set after the last part, when the content was checked and cleaned.
    file: Option<LocalFile>,
    held: Option<AssistantUpload>,
    confirmed: u64,
    ready: Option<AssistantAttachmentInfo>,
}

/// How one slice of an upload ended.
enum Slice {
    Receiving,
    Ready(AssistantAttachmentInfo),
    Refused(AssistantAttachmentRefusal),
    Unsupported,
}

fn available(session: &Session) -> bool {
    session
        .permissions
        .as_ref()
        .is_some_and(|grant| grant.capabilities.contains(&Capability::ReadConversation))
        && session.attachments.offered != Some(false)
}

fn unavailable() -> Value {
    json!({"status": "unavailable"})
}

fn refused(issue: LocalIssue) -> Value {
    let reason = match issue {
        LocalIssue::Unavailable => "unavailable",
        LocalIssue::Empty => "empty",
        LocalIssue::TooLarge => "too_large",
        LocalIssue::Unsupported => "unsupported",
        LocalIssue::Damaged => "damaged",
        LocalIssue::TooMany => "too_many",
        LocalIssue::TotalTooLarge => "total_too_large",
    };
    json!({"status": "refused", "reason": reason})
}

fn length(bytes: &[u8]) -> u64 {
    u64::try_from(bytes.len()).unwrap_or(u64::MAX)
}

impl Staged {
    fn view(&self) -> Value {
        json!({
            "file": self.handle,
            "name": self.file.as_ref().map_or(self.name.as_str(), LocalFile::name),
            "media": self.file.as_ref().map(LocalFile::media),
            "bytes": self.file.as_ref().map_or(self.expected, LocalFile::size),
            "offset": if self.file.is_some() { self.expected } else { length(&self.bytes) },
            "confirmed": self.confirmed,
            "ready": self.ready.is_some(),
        })
    }

    fn staged(&self) -> Value {
        let mut value = self.view();
        value["status"] = json!("staged");
        value
    }

    /// Grows like an ordinary vector, but wipes the buffer it leaves.
    fn append(&mut self, part: &[u8]) {
        let needed = self.bytes.len() + part.len();
        if needed > self.bytes.capacity() {
            let mut larger = Zeroizing::new(Vec::with_capacity(needed.max(2 * self.bytes.len())));
            larger.extend_from_slice(&self.bytes);
            self.bytes = larger;
        }
        self.bytes.extend_from_slice(part);
    }

    fn forget_upload(&mut self) {
        self.held = None;
        self.confirmed = 0;
        self.ready = None;
    }
}

impl State {
    fn position(&self, handle: &str) -> Option<usize> {
        self.files.iter().position(|file| file.handle == handle)
    }

    fn begin(&mut self, name: String, bytes: u64) -> Result<Value> {
        let issue = if bytes == 0 {
            Some(LocalIssue::Empty)
        } else if bytes > MAX_ASSISTANT_ATTACHMENT_BYTES {
            Some(LocalIssue::TooLarge)
        } else if self.files.len() >= MAX_ASSISTANT_ATTACHMENTS {
            Some(LocalIssue::TooMany)
        } else {
            let total = self
                .files
                .iter()
                .try_fold(bytes, |sum, file| sum.checked_add(file.expected));
            total
                .is_none_or(|total| total > MAX_ASSISTANT_ATTACHMENT_TOTAL_BYTES)
                .then_some(LocalIssue::TotalTooLarge)
        };
        if let Some(issue) = issue {
            return Ok(refused(issue));
        }
        // The announced size is a claim. Memory follows only the real parts.
        let file = Staged {
            handle: token()?,
            name,
            bytes: Zeroizing::default(),
            expected: bytes,
            file: None,
            held: None,
            confirmed: 0,
            ready: None,
        };
        let value = file.staged();
        self.files.push(file);
        Ok(value)
    }

    /// Takes the next part. The same part again changes nothing, because its
    /// answer may have been lost.
    fn part(&mut self, handle: &str, offset: u64, data: &str) -> Result<Value> {
        let at = self.position(handle).ok_or(Failure::Invalid)?;
        let part = data_encoding::BASE64
            .decode(data.as_bytes())
            .map(Zeroizing::new)
            .map_err(|_| Failure::Invalid)?;
        if part.is_empty() || part.len() > MAX_PART {
            return Err(Failure::Invalid);
        }
        let file = &mut self.files[at];
        if file.file.is_some() {
            return Ok(file.staged());
        }
        let known = length(&file.bytes);
        if offset != known {
            let repeated = usize::try_from(offset)
                .ok()
                .and_then(|start| file.bytes.get(start..start.checked_add(part.len())?))
                .is_some_and(|known| *known == **part);
            return if repeated {
                Ok(file.staged())
            } else {
                Err(Failure::Invalid)
            };
        }
        if file.expected - known < length(&part) {
            self.files.remove(at);
            return Ok(refused(LocalIssue::Unavailable));
        }
        file.append(&part);
        if length(&file.bytes) < file.expected {
            return Ok(file.staged());
        }
        match prepare(&file.name, std::mem::take(&mut file.bytes)) {
            Ok(checked) => {
                file.file = Some(checked);
                Ok(file.staged())
            }
            Err(issue) => {
                self.files.remove(at);
                Ok(refused(issue))
            }
        }
    }

    /// What the message names on the server. `None` if one handle is unknown,
    /// repeated or not completely uploaded.
    pub(in super::super) fn file_references(
        &self,
        files: &[String],
    ) -> Option<Vec<AssistantAttachmentRef>> {
        let mut seen = HashSet::with_capacity(files.len());
        files
            .iter()
            .map(|handle| {
                if !seen.insert(handle.as_str()) {
                    return None;
                }
                let file = self.files.get(self.position(handle)?)?;
                file.ready.as_ref().map(AssistantAttachmentInfo::reference)
            })
            .collect()
    }

    /// Adopts the end of a message with `files`. They stay only while it is
    /// certain that the message was not accepted.
    pub(in super::super) fn settle_files(&mut self, files: &[String], reply: &mut Result<Value>) {
        if files.is_empty() {
            return;
        }
        let accepted = match reply {
            Ok(value) => match value["delivery"].as_str() {
                Some("attachment_refused") => {
                    self.refuse_files(files, value);
                    false
                }
                Some("completed" | "stopped" | "failed") => true,
                _ => false,
            },
            // Possibly dispatched. Another send could repeat the files.
            Err(Failure::Unknown | Failure::Denied) => true,
            Err(_) => false,
        };
        if accepted {
            self.files.retain(|file| !files.contains(&file.handle));
        }
    }

    /// The bytes stay for a new upload. The page learns its own handle
    /// instead of the one of the server.
    fn refuse_files(&mut self, files: &[String], reply: &mut Value) {
        let named = reply
            .as_object_mut()
            .and_then(|reply| reply.remove("attachment"))
            .filter(|id| !id.is_null());
        let is_named = |file: &Staged| {
            file.ready.as_ref().is_some_and(|ready| {
                named.is_some() && serde_json::to_value(ready.id).ok() == named
            })
        };
        let hit = self
            .files
            .iter()
            .position(|file| files.contains(&file.handle) && is_named(file));
        match hit {
            Some(at) => {
                self.files[at].forget_upload();
                reply["file"] = json!(self.files[at].handle);
            }
            None => self
                .files
                .iter_mut()
                .filter(|file| files.contains(&file.handle))
                .for_each(Staged::forget_upload),
        }
    }
}

impl Session {
    /// Takes over one part without any network step. `None` hands the request
    /// on to the ordinary way, which knows what is not allowed.
    pub(in super::super) fn stage_file(&mut self, operation: &Value) -> Option<Result<Value>> {
        // Nothing else has this shape, so other requests are not copied.
        if !matches!(operation["op"].as_str(), Some("begin" | "part")) {
            return None;
        }
        let grant = self.permissions.as_ref()?;
        if self.binding.context.is_some()
            || self.selected.is_none()
            || !self.attachments.can_send
            || !grant.capabilities.contains(&Capability::SendMessage)
            || self.grant_until.is_none_or(|until| until <= Instant::now())
        {
            return None;
        }
        Some(match Operation::deserialize(operation) {
            Ok(Operation::Begin { name, bytes }) => self.attachments.begin(name, bytes),
            Ok(Operation::Part { file, offset, data }) => {
                let data = Zeroizing::new(data);
                self.attachments.part(&file, offset, &data)
            }
            _ => Err(Failure::Invalid),
        })
    }
}

fn run<'a>(
    session: &'a mut Session,
    _: &'a Path,
    _: &'a BrowserAccess,
    operation: Value,
) -> Handled<'a> {
    Box::pin(async move {
        let operation: Operation =
            serde_json::from_value(operation).map_err(|_| Failure::Invalid)?;
        match operation {
            Operation::Open {} => open(session).await,
            // `stage_file` did not take it, so this device may not send files.
            Operation::Begin { .. } | Operation::Part { .. } => Ok(unavailable()),
            Operation::Upload { file } => upload(session, &file).await,
            Operation::Remove { file } => remove(session, &file).await,
            Operation::Recorded { messages } => recorded(session, messages).await,
        }
    })
}

/// A failure of this optional function neither ends the login nor closes the
/// conversation. A withdrawn grant still does.
async fn optional(session: &mut Session, error: Failure) -> Result<Value> {
    if matches!(error, Failure::Denied | Failure::Unsupported) {
        session.refresh_permissions().await?;
    }
    Ok(unavailable())
}

/// Asks the server which model would receive the files. What it does not
/// report stays unknown.
async fn open(session: &mut Session) -> Result<Value> {
    let asked = tokio::time::timeout(OPEN_LIMIT, ask(&session.client, &session.selection));
    let answer = match asked.await {
        Ok(Ok(answer)) => answer,
        Ok(Err(error)) => return optional(session, error.into()).await,
        Err(_) => return Ok(unavailable()),
    };
    session.attachments.offered = Some(answer.is_some());
    let Some((may_send, known)) = answer else {
        session.attachments.can_send = false;
        return Ok(json!({"status": "unsupported"}));
    };
    let can_send = may_send
        && session
            .permissions
            .as_ref()
            .is_some_and(|grant| grant.capabilities.contains(&Capability::SendMessage));
    session.attachments.can_send = can_send;
    let (images, documents) = known.as_ref().map_or(
        (
            AssistantAttachmentSupport::Unknown,
            AssistantAttachmentSupport::Unknown,
        ),
        |reply| (reply.images, reply.documents),
    );
    let route = known.and_then(|reply| reply.route);
    let files: Vec<Value> = session.attachments.files.iter().map(Staged::view).collect();
    Ok(json!({
        "status": "open", "host": session.binding.alias, "can_send": can_send,
        "provider": route.as_ref().map(|route| route.provider.as_str()),
        "model": route.as_ref().map(|route| route.model.as_str()),
        "images": images, "documents": documents,
        "limits": {
            "files": MAX_ASSISTANT_ATTACHMENTS, "file_bytes": MAX_ASSISTANT_ATTACHMENT_BYTES,
            "total_bytes": MAX_ASSISTANT_ATTACHMENT_TOTAL_BYTES,
        },
        "files": files,
    }))
}

type Answer = (
    bool,
    Option<harwness_sdk::AssistantAttachmentCapabilityReply>,
);

async fn ask(
    client: &Client,
    selection: &PersonalUiaSelection,
) -> std::result::Result<Option<Answer>, SdkError> {
    let Some(files) = client.open_files(selection).await? else {
        return Ok(None);
    };
    let known = if files.can_ask() {
        files.capability().await.ok()
    } else {
        None
    };
    Ok(Some((files.can_send(), known)))
}

/// Uploads one slice of one checked file. A lost connection keeps what the
/// server confirmed, and the next slice continues there.
async fn upload(session: &mut Session, handle: &str) -> Result<Value> {
    let Some(at) = session.attachments.position(handle) else {
        return Ok(unavailable());
    };
    let staged = &session.attachments.files[at];
    if staged.ready.is_some() {
        return Ok(json!({"status": "ready"}));
    }
    let file = staged.file.clone().ok_or(Failure::Invalid)?;
    // Both keep their last confirmed state if the time limit ends the visit.
    let mut held = staged.held.clone();
    let mut confirmed = staged.confirmed;
    let sent = tokio::time::timeout(
        UPLOAD_LIMIT,
        transfer(
            &session.client,
            &session.selection,
            &file,
            &mut held,
            &mut confirmed,
        ),
    )
    .await;
    let staged = &mut session.attachments.files[at];
    staged.held = held;
    staged.confirmed = confirmed;
    match sent {
        Ok(Ok(Slice::Ready(info))) => {
            staged.held = None;
            staged.confirmed = file.size();
            staged.ready = Some(info);
            Ok(json!({"status": "ready"}))
        }
        Ok(Ok(Slice::Refused(reason))) => {
            staged.forget_upload();
            Ok(json!({"status": "refused", "reason": reason}))
        }
        Ok(Ok(Slice::Unsupported)) => {
            session.attachments.can_send = false;
            optional(session, Failure::Unsupported).await
        }
        Ok(Ok(Slice::Receiving)) | Err(_) => {
            Ok(json!({"status": "receiving", "confirmed": confirmed}))
        }
        Ok(Err(error)) => match Failure::from(error) {
            Failure::Offline | Failure::Busy => {
                Ok(json!({"status": "receiving", "confirmed": confirmed}))
            }
            error => optional(session, error).await,
        },
    }
}

async fn transfer(
    client: &Client,
    selection: &PersonalUiaSelection,
    file: &LocalFile,
    held: &mut Option<AssistantUpload>,
    confirmed: &mut u64,
) -> std::result::Result<Slice, SdkError> {
    let Some(files) = client.open_files(selection).await? else {
        return Ok(Slice::Unsupported);
    };
    if !files.can_send() {
        return Ok(Slice::Unsupported);
    }
    let content = AssistantUploadFile {
        name: file.name(),
        media: file.media(),
        bytes: file.bytes(),
    };
    let started = Instant::now();
    let mut resumed = held.is_some();
    let mut step = match held.as_mut() {
        Some(upload) => files.status(upload).await?,
        None => files.begin(content).await?,
    };
    loop {
        step = match step {
            AssistantUploadStep::Receiving(upload) => {
                *confirmed = upload.offset();
                let upload = held.insert(upload);
                if *confirmed == file.size() {
                    files.finish(upload).await?
                } else if started.elapsed() >= SLICE {
                    return Ok(Slice::Receiving);
                } else {
                    files.advance(upload, file.bytes()).await?
                }
            }
            AssistantUploadStep::Ready { attachment, .. } => return Ok(Slice::Ready(attachment)),
            // The server restarted or let the upload expire. No message used
            // it, so it may begin once more.
            AssistantUploadStep::Refused(
                AssistantAttachmentRefusal::Unavailable | AssistantAttachmentRefusal::Expired,
            ) if resumed => {
                resumed = false;
                *held = None;
                *confirmed = 0;
                files.begin(content).await?
            }
            AssistantUploadStep::Refused(reason) => return Ok(Slice::Refused(reason)),
            AssistantUploadStep::Discarded => {
                return Ok(Slice::Refused(AssistantAttachmentRefusal::Unavailable));
            }
        };
    }
}

/// The file is gone here at once. On the server it is best effort, because an
/// unused upload expires anyway.
async fn remove(session: &mut Session, handle: &str) -> Result<Value> {
    if let Some(at) = session.attachments.position(handle) {
        let file = session.attachments.files.remove(at);
        if let Some(ready) = file.ready {
            let discard = async {
                if let Ok(Some(files)) = session.client.open_files(&session.selection).await {
                    let _ = files.discard(ready.id).await;
                }
            };
            let _ = tokio::time::timeout(DISCARD_LIMIT, discard).await;
        }
    }
    Ok(json!({"status": "removed"}))
}

/// Files of messages on display. An id that no page contains is left out, so
/// that unknown never reads as none.
async fn recorded(session: &mut Session, messages: Vec<String>) -> Result<Value> {
    if messages.is_empty() || messages.len() > MAX_MESSAGES {
        return Err(Failure::Invalid);
    }
    let mut wanted: HashSet<&str> = messages
        .iter()
        .map(String::as_str)
        .filter(|id| !session.attachments.recorded.contains_key(*id))
        .collect();
    if !wanted.is_empty() {
        let read = read_recorded(&session.client, &session.selection, &mut wanted);
        match tokio::time::timeout(OPEN_LIMIT, read).await {
            Ok(Ok(found)) => session.attachments.recorded.extend(found),
            Ok(Err(error)) => return optional(session, error.into()).await,
            Err(_) => return Ok(unavailable()),
        }
    }
    let rows: Vec<Value> = messages
        .iter()
        .filter_map(|id| {
            let (count, files) = session.attachments.recorded.get(id)?;
            let files: Vec<Value> = files
                .iter()
                .map(|file| {
                    json!({
                        "name": file.attachment.name, "media": file.attachment.media,
                        "bytes": file.attachment.bytes, "missing": file.missing,
                    })
                })
                .collect();
            Some(json!({"id": id, "count": count, "files": files}))
        })
        .collect();
    Ok(json!({"status": "recorded", "messages": rows}))
}

type Recorded = Vec<(String, (u16, Vec<AssistantHistoryAttachment>))>;

async fn read_recorded(
    client: &Client,
    selection: &PersonalUiaSelection,
    wanted: &mut HashSet<&str>,
) -> std::result::Result<Recorded, SdkError> {
    let size = std::num::NonZeroU16::new(MAX_ASSISTANT_HISTORY_PAGE_MESSAGES)
        .unwrap_or(std::num::NonZeroU16::MIN);
    let mut visit = client.open_conversation_v2(selection).await?;
    let mut found = Vec::new();
    let mut before = None;
    for _ in 0..MAX_PAGES {
        let page = visit.page(None, before.as_ref(), size).await?;
        for message in page.messages {
            if wanted.remove(message.id.as_str()) {
                let id = message.id.as_str().to_owned();
                found.push((id, (message.attachment_count, message.attachments)));
            }
        }
        before = page.next;
        if wanted.is_empty() || before.is_none() {
            break;
        }
    }
    Ok(found)
}

#[cfg(test)]
mod tests {
    use super::*;

    type TestResult = std::result::Result<(), Box<dyn std::error::Error>>;

    fn ok(value: Result<Value>) -> std::result::Result<Value, String> {
        value.map_err(|error| error.state().to_owned())
    }

    fn encoded(bytes: &[u8]) -> String {
        data_encoding::BASE64.encode(bytes)
    }

    fn begin(state: &mut State, bytes: u64) -> std::result::Result<String, String> {
        let value = ok(state.begin("private/note.txt".into(), bytes))?;
        let handle = value["file"].as_str().ok_or("staged")?;
        Ok(handle.to_owned())
    }

    fn info(id: &str) -> serde_json::Result<AssistantAttachmentInfo> {
        serde_json::from_value(json!({
            "id": id.repeat(32), "name": "note.txt", "media": "text",
            "bytes": 6, "digest": "d4".repeat(32),
        }))
    }

    /// Two uploaded files of one message.
    fn uploaded() -> std::result::Result<(State, Vec<String>), Box<dyn std::error::Error>> {
        let mut state = State::default();
        let mut handles = Vec::new();
        for id in ["a1", "b2"] {
            let handle = begin(&mut state, 6)?;
            ok(state.part(&handle, 0, &encoded(b"abcdef")))?;
            let at = state.position(&handle).ok_or("position")?;
            state.files[at].ready = Some(info(id)?);
            handles.push(handle);
        }
        Ok((state, handles))
    }

    #[test]
    fn parts_build_one_checked_file_in_order() -> TestResult {
        let mut state = State::default();
        let file = begin(&mut state, 6)?;
        let first = ok(state.part(&file, 0, &encoded(b"abc")))?;
        assert_eq!(
            (&first["offset"], &first["media"]),
            (&json!(3), &Value::Null)
        );
        // The answer was lost and the page sends the same part again.
        let again = ok(state.part(&file, 0, &encoded(b"abc")))?;
        assert_eq!(again["offset"], 3);
        assert!(state.part(&file, 0, &encoded(b"xyz")).is_err());
        assert!(state.part(&file, 4, &encoded(b"def")).is_err());
        assert!(state.part("other", 3, &encoded(b"def")).is_err());
        assert!(state.part(&file, 3, "no base64").is_err());

        let last = ok(state.part(&file, 3, &encoded(b"def")))?;
        assert_eq!(last["name"], "note.txt");
        assert_eq!(last["media"], "text");
        assert_eq!(last["bytes"], 6);
        assert_eq!(last["ready"], false);
        let checked = state.files[0].file.as_ref().ok_or("checked")?;
        assert_eq!(checked.bytes(), b"abcdef");
        assert!(state.files[0].bytes.is_empty());
        Ok(())
    }

    #[test]
    fn a_file_that_does_not_fit_or_is_unknown_leaves_nothing() -> TestResult {
        let mut state = State::default();
        let file = begin(&mut state, 2)?;
        let more = ok(state.part(&file, 0, &encoded(b"abc")))?;
        assert_eq!(more, json!({"status": "refused", "reason": "unavailable"}));
        assert!(state.files.is_empty());

        let file = begin(&mut state, 3)?;
        let unknown = ok(state.part(&file, 0, &encoded(b"\0\0\0")))?;
        assert_eq!(unknown["reason"], "unsupported");
        assert!(state.files.is_empty());

        let long = encoded(&vec![b'a'; MAX_PART + 1]);
        let file = begin(&mut state, 100_000)?;
        assert!(state.part(&file, 0, &long).is_err());
        Ok(())
    }

    #[test]
    fn announced_sizes_are_bounded_and_never_reserved() -> TestResult {
        let mut state = State::default();
        for (bytes, reason) in [
            (0, "empty"),
            (MAX_ASSISTANT_ATTACHMENT_BYTES + 1, "too_large"),
        ] {
            assert_eq!(ok(state.begin("a".into(), bytes))?["reason"], reason);
        }
        for _ in 0..8 {
            begin(&mut state, MAX_ASSISTANT_ATTACHMENT_BYTES)?;
        }
        assert!(state.files.iter().all(|file| file.bytes.capacity() == 0));
        assert_eq!(ok(state.begin("a".into(), 1))?["reason"], "total_too_large");

        let mut state = State::default();
        for _ in 0..MAX_ASSISTANT_ATTACHMENTS {
            begin(&mut state, 1)?;
        }
        assert_eq!(ok(state.begin("a".into(), 1))?["reason"], "too_many");
        Ok(())
    }

    #[test]
    fn a_message_names_only_complete_uploads_once() -> TestResult {
        let (mut state, files) = uploaded()?;
        let named = state.file_references(&files).ok_or("references")?;
        assert!(named == [info("a1")?.reference(), info("b2")?.reference()]);
        assert!(
            state
                .file_references(&[])
                .is_some_and(|files| files.is_empty())
        );
        let twice = [files[0].clone(), files[0].clone()];
        assert!(state.file_references(&twice).is_none());
        assert!(state.file_references(&["other".into()]).is_none());
        state.files[1].ready = None;
        assert!(state.file_references(&files).is_none());
        Ok(())
    }

    #[test]
    fn files_stay_only_after_a_certain_refusal() -> TestResult {
        for (delivery, kept) in [
            ("completed", 0),
            ("stopped", 0),
            ("failed", 0),
            ("withdrawn_message", 2),
            ("queue_full", 2),
            ("facts_changed", 2),
            ("attachments_unsupported", 2),
        ] {
            let (mut state, files) = uploaded()?;
            state.settle_files(&files, &mut Ok(json!({"delivery": delivery})));
            assert_eq!(state.files.len(), kept, "{delivery}");
        }
        for (error, kept) in [
            (Failure::Unknown, 0),
            (Failure::Denied, 0),
            (Failure::Refresh, 2),
            (Failure::Offline, 2),
            (Failure::Invalid, 2),
        ] {
            let (mut state, files) = uploaded()?;
            state.settle_files(&files, &mut Err(error));
            assert_eq!(state.files.len(), kept, "{error:?}");
        }
        // A message without files says nothing about them.
        let (mut state, _) = uploaded()?;
        state.settle_files(&[], &mut Ok(json!({"delivery": "completed"})));
        assert_eq!(state.files.len(), 2);
        Ok(())
    }

    #[test]
    fn a_refused_file_is_named_by_the_handle_of_the_page() -> TestResult {
        let (mut state, files) = uploaded()?;
        let mut reply = Ok(json!({
            "delivery": "attachment_refused", "reason": "expired", "attachment": "b2".repeat(32),
        }));
        state.settle_files(&files, &mut reply);
        let reply = ok(reply)?;
        assert_eq!(reply["file"], json!(files[1]));
        assert!(reply.get("attachment").is_none());
        assert!(state.files[0].ready.is_some() && state.files[1].ready.is_none());
        assert!(state.files.iter().all(|file| file.file.is_some()));

        // Without a name every file of the message needs a new upload.
        let (mut state, files) = uploaded()?;
        let mut reply = Ok(json!({"delivery": "attachment_refused", "reason": "expired"}));
        state.settle_files(&files, &mut reply);
        assert!(state.files.iter().all(|file| file.ready.is_none()));
        assert!(ok(reply)?.get("file").is_none());
        Ok(())
    }
}
