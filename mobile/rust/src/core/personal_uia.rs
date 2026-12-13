//! Foreground reads for one selected personal UIA over its authenticated Onion lane.

use std::sync::Arc;

use crate::{MobileCore, MobileError, ServerProfile};

#[cfg(feature = "onion")]
use std::{future::Future, num::{NonZeroU16, NonZeroU64}, sync::Mutex, time::Duration};
#[cfg(feature = "onion")]
use harw_node_transport::LocalNode;
#[cfg(feature = "onion")]
use harw_protocol::uia::{
    AssistantAvailability, AssistantHistoryMessage, AssistantHistoryRole, AssistantInstanceRef,
    AssistantSubmitOutcome, MAX_ASSISTANT_HISTORY_PAGE_MESSAGES,
};
#[cfg(feature = "onion")]
use harw_session_remote::{
    AssistantConversationConnection, AssistantHistoryConnection, AssistantHistoryCursor,
    AssistantSubmitIntent, AssistantSubmitReceiptHandle, AssistantSubmitStatus, ConnectCancellation,
};
#[cfg(feature = "onion")]
use tokio::{runtime::Handle, time::Instant};
#[cfg(feature = "onion")]
use super::{Link, Shared, ValidatedProfile, route::OptionalOnionRoute};

#[derive(Clone, Copy, PartialEq, Eq, uniffi::Enum)]
pub enum MobilePersonalUiaAvailability {
    Available,
    Connecting,
    Offline,
}

#[derive(Clone, PartialEq, Eq, uniffi::Record)]
pub struct MobilePersonalUiaPresentation {
    pub display_name: String,
    pub availability: MobilePersonalUiaAvailability,
}

#[derive(Clone, Copy, PartialEq, Eq, uniffi::Enum)]
pub enum MobilePersonalUiaMessageRole {
    User,
    Assistant,
}

#[derive(uniffi::Record)]
pub struct MobilePersonalUiaMessage {
    pub role: MobilePersonalUiaMessageRole,
    pub text: String,
    pub truncated: bool,
}

#[derive(uniffi::Record)]
pub struct MobilePersonalUiaHistoryPage {
    pub messages: Vec<MobilePersonalUiaMessage>,
    pub has_older: bool,
}

#[derive(uniffi::Record)]
pub struct MobilePersonalUiaConversationPage {
    pub history: MobilePersonalUiaHistoryPage,
    pub can_submit: bool,
}

#[derive(Clone, Copy, PartialEq, Eq, uniffi::Enum)]
pub enum MobilePersonalUiaSubmitResult {
    Confirmed,
    RefreshRequired,
}

#[derive(Clone, Copy, PartialEq, Eq, uniffi::Enum)]
pub enum MobilePersonalUiaReceiptStatus {
    Unknown,
    UserCommitted,
    Completed,
}

/// In-memory receipt of one explicit submit. The exact source and request ID stay in Rust.
#[derive(uniffi::Object)]
pub struct MobilePersonalUiaReceipt {
    #[cfg(feature = "onion")]
    profile: ServerProfile,
    #[cfg(feature = "onion")]
    expected: AssistantInstanceRef,
    #[cfg(feature = "onion")]
    config_revision: NonZeroU64,
    #[cfg(feature = "onion")]
    handle: AssistantSubmitReceiptHandle,
}

#[uniffi::export]
impl MobilePersonalUiaReceipt {
    pub fn is_recoverable(&self) -> bool {
        #[cfg(feature = "onion")]
        { self.handle.is_recoverable() }
        #[cfg(not(feature = "onion"))]
        { false }
    }

    pub fn purge(&self) {
        #[cfg(feature = "onion")]
        self.handle.purge();
    }
}

#[derive(uniffi::Object)]
pub struct MobilePersonalUiaPendingSend {
    receipt: Arc<MobilePersonalUiaReceipt>,
    #[cfg(feature = "onion")]
    reader: Arc<PersonalUiaReader>,
    #[cfg(feature = "onion")]
    send: Mutex<Option<(ConversationLane, AssistantSubmitIntent)>>,
}

#[uniffi::export]
impl MobilePersonalUiaPendingSend {
    pub fn receipt(&self) -> Arc<MobilePersonalUiaReceipt> {
        Arc::clone(&self.receipt)
    }

    /// Discard transient message text if no submit has taken it yet.
    pub fn discard_before_dispatch(&self) -> bool {
        #[cfg(feature = "onion")]
        { self.send.lock().is_ok_and(|mut pending| pending.take().is_some()) }
        #[cfg(not(feature = "onion"))]
        { false }
    }

    pub async fn submit(&self) -> Result<MobilePersonalUiaSubmitResult, MobileError> {
        #[cfg(feature = "onion")]
        {
            let (mut lane, intent) = self.send.lock().map_err(|_| unavailable())?
                .take().ok_or_else(unavailable)?;
            // Allow the existing single foreground attempt to resolve its receipt.
            self.reader.run_with_budget(Duration::from_secs(4 * 60 + 5), move |_, _, cancellation| async move {
                Ok(match lane.connection.submit_prepared(intent, &cancellation).await {
                    Ok(AssistantSubmitOutcome::Completed { .. }) => MobilePersonalUiaSubmitResult::Confirmed,
                    _ => MobilePersonalUiaSubmitResult::RefreshRequired,
                })
            }).await
        }
        #[cfg(not(feature = "onion"))]
        Err(unavailable())
    }
}

/// One verified foreground selection. Its reference and opaque history
/// continuation stay in Rust for the lifetime of the authenticated visit.
#[derive(uniffi::Object)]
pub struct MobilePersonalUiaVisit {
    #[cfg(feature = "onion")]
    reader: Arc<PersonalUiaReader>,
    #[cfg(feature = "onion")]
    presentation: MobilePersonalUiaPresentation,
    #[cfg(feature = "onion")]
    config_revision: NonZeroU64,
    #[cfg(feature = "onion")]
    history: Arc<Mutex<Option<HistoryLane>>>,
    #[cfg(feature = "onion")]
    conversation: Arc<Mutex<Option<ConversationLane>>>,
}

#[cfg(feature = "onion")]
struct HistoryLane {
    connection: AssistantHistoryConnection,
    before: AssistantHistoryCursor,
}

#[cfg(feature = "onion")]
struct ConversationLane {
    connection: AssistantConversationConnection,
    before: Option<AssistantHistoryCursor>,
    newest: bool,
}

#[cfg(feature = "onion")]
struct PersonalUiaReader {
    shared: Arc<Shared>,
    link: Arc<Link>,
    profile: ValidatedProfile,
    route: OptionalOnionRoute,
    local: LocalNode,
    expected: AssistantInstanceRef,
    runtime: Handle,
    stop: ConnectCancellation,
}

#[cfg(any(test, feature = "onion"))]
const MAX_SELECTION_BYTES: usize = 4096;

#[uniffi::export]
impl MobileCore {
    /// A one-shot presentation read for callers that do not need a history visit.
    pub async fn read_personal_uia_presentation(
        &self,
        expected_profile: ServerProfile,
        selection: Vec<u8>,
    ) -> Result<MobilePersonalUiaPresentation, MobileError> {
        self.open_personal_uia_visit(expected_profile, selection).await?
            .presentation().ok_or(MobileError::Disconnected)
    }

    /// Manually verify the status of an earlier attempt with the original authenticated source.
    pub async fn read_personal_uia_receipt(
        &self,
        expected_profile: ServerProfile,
        receipt: Arc<MobilePersonalUiaReceipt>,
    ) -> Result<MobilePersonalUiaReceiptStatus, MobileError> {
        #[cfg(feature = "onion")]
        {
            if receipt.profile != expected_profile || !receipt.is_recoverable() {
                return Err(unavailable());
            }
            let reader = self.personal_uia_reader(expected_profile, receipt.expected.clone())
                .inspect_err(|error| {
                    if matches!(error, MobileError::InvalidProfile { .. } | MobileError::Revoked) {
                        receipt.purge();
                    }
                })?;
            reader.run(move |reader, deadline, cancellation| async move {
                let connection = reader.shared.dialer.connect_assistant_submit_status(
                    &reader.route, &reader.profile, &reader.local, deadline, &cancellation,
                ).await.map_err(|_| unavailable())?;
                if !reader.current() {
                    return Err(MobileError::Disconnected);
                }
                let status = connection.lookup_receipt(
                    &reader.expected, receipt.config_revision, &receipt.handle, &cancellation,
                ).await.map_err(|_| unavailable())?;
                Ok(match status {
                    AssistantSubmitStatus::Unknown => MobilePersonalUiaReceiptStatus::Unknown,
                    AssistantSubmitStatus::UserCommitted { .. } => MobilePersonalUiaReceiptStatus::UserCommitted,
                    AssistantSubmitStatus::Completed { .. } => MobilePersonalUiaReceiptStatus::Completed,
                })
            }).await
        }
        #[cfg(not(feature = "onion"))]
        {
            let _ = (expected_profile, receipt);
            Err(unavailable())
        }
    }

    /// Check the exact requested selection over its own read-only transport.
    pub async fn open_personal_uia_visit(
        &self,
        expected_profile: ServerProfile,
        selection: Vec<u8>,
    ) -> Result<Arc<MobilePersonalUiaVisit>, MobileError> {
        #[cfg(feature = "onion")]
        {
            let expected = parse_selection(&selection)?;
            let reader = self.personal_uia_reader(expected_profile, expected)?;
            let snapshot = reader.run(|reader, deadline, cancellation| async move {
                let connection = reader.shared.dialer.connect_assistant_presentation(
                    &reader.route, &reader.profile, &reader.local, deadline, &cancellation,
                ).await.map_err(|_| unavailable())?;
                if !reader.current() {
                    return Err(MobileError::Disconnected);
                }
                let snapshot = connection.presentation(&reader.expected, &cancellation)
                    .await.map_err(|_| unavailable())?;
                if snapshot.instance != reader.expected {
                    return Err(unavailable());
                }
                Ok(snapshot)
            }).await?;
            let availability = match snapshot.availability {
                AssistantAvailability::Available => MobilePersonalUiaAvailability::Available,
                AssistantAvailability::Connecting => MobilePersonalUiaAvailability::Connecting,
                AssistantAvailability::Offline => MobilePersonalUiaAvailability::Offline,
            };
            Ok(Arc::new(MobilePersonalUiaVisit {
                reader,
                presentation: MobilePersonalUiaPresentation { display_name: snapshot.display_name, availability },
                config_revision: snapshot.config_revision,
                history: Arc::default(),
                conversation: Arc::default(),
            }))
        }
        #[cfg(not(feature = "onion"))]
        {
            let _ = (expected_profile, selection);
            Err(unavailable())
        }
    }
}

#[cfg(feature = "onion")]
impl MobileCore {
    fn personal_uia_reader(
        &self,
        expected_profile: ServerProfile,
        expected: AssistantInstanceRef,
    ) -> Result<Arc<PersonalUiaReader>, MobileError> {
        let (link, profile) = {
            let state = self.shared.state();
            let link = state.active()?;
            let profile = state.profile.as_ref().filter(|profile| profile.profile == expected_profile)
                .ok_or(MobileError::Disconnected)?;
            if state.route != Some(crate::ConnectionRoute::Onion) || profile.onion.is_none() {
                return Err(unavailable());
            }
            (link, profile.clone())
        };
        let fingerprint = super::route::profile_key(&profile).map_err(|_| unavailable())?;
        if expected.coordinator.node != profile.expected_node
            || expected.coordinator.key_fingerprint != fingerprint
            || expected.coordinator.epoch.get() != link.backend.host_epoch()
        {
            return Err(MobileError::InvalidProfile {
                detail: "Personal UIA selection does not match the current pinned server".into(),
            });
        }
        let route = self.shared.dialer.auxiliary_onion_route(&profile).map_err(|_| unavailable())?;
        let stop = link.stop.child_token();
        let runtime = self.runtime.as_ref().ok_or_else(unavailable)?.handle().clone();
        Ok(Arc::new(PersonalUiaReader {
            shared: Arc::clone(&self.shared), link, profile, route,
            local: self.local.clone(), expected, runtime, stop,
        }))
    }
}

#[uniffi::export]
impl MobilePersonalUiaVisit {
    /// Local presentation held only for the current foreground visit.
    pub fn presentation(&self) -> Option<MobilePersonalUiaPresentation> {
        #[cfg(feature = "onion")]
        if self.reader.current() {
            return Some(self.presentation.clone());
        }
        None
    }

    /// Read one bounded page. Older pages use only the continuation stored on
    /// this exact history connection. A failed page never replays elsewhere.
    pub async fn history(&self, older: bool) -> Result<MobilePersonalUiaHistoryPage, MobileError> {
        #[cfg(feature = "onion")]
        {
            let history = Arc::clone(&self.history);
            let conversation = Arc::clone(&self.conversation);
            let revision = self.config_revision;
            self.reader.run(move |reader, deadline, cancellation| async move {
                drop(conversation.lock().map_err(|_| unavailable())?.take());
                let previous = history.lock().map_err(|_| unavailable())?.take();
                let (connection, before) = if older {
                    let lane = previous.ok_or_else(unavailable)?;
                    (lane.connection, Some(lane.before))
                } else {
                    // Restarting from the newest page invalidates the old cursor.
                    drop(previous);
                    let connection = reader.shared.dialer.connect_assistant_history(
                        &reader.route, &reader.profile, &reader.local, deadline, &cancellation,
                    ).await.map_err(|_| unavailable())?;
                    (connection, None)
                };
                if !reader.current() {
                    return Err(MobileError::Disconnected);
                }
                let limit = NonZeroU16::new(MAX_ASSISTANT_HISTORY_PAGE_MESSAGES).ok_or_else(unavailable)?;
                let page = connection.history(
                    &reader.expected, revision, before.as_ref(), limit, &cancellation,
                ).await.map_err(|_| unavailable())?;
                let has_older = page.next.is_some();
                {
                    let mut state = history.lock().map_err(|_| unavailable())?;
                    if !reader.current() || cancellation.is_cancelled() {
                        return Err(MobileError::Disconnected);
                    }
                    *state = page.next.map(|before| HistoryLane { connection, before });
                }
                Ok(history_page(page.messages, has_older))
            }).await
        }
        #[cfg(not(feature = "onion"))]
        {
            let _ = older;
            Err(unavailable())
        }
    }

    /// Opt in to history plus submission on a separate negotiated carrier.
    /// Moving to an older page leaves no usable composer proof locally.
    pub async fn conversation(&self, older: bool) -> Result<MobilePersonalUiaConversationPage, MobileError> {
        #[cfg(feature = "onion")]
        {
            let history = Arc::clone(&self.history);
            let conversation = Arc::clone(&self.conversation);
            let revision = self.config_revision;
            self.reader.run(move |reader, deadline, cancellation| async move {
                drop(history.lock().map_err(|_| unavailable())?.take());
                let previous = conversation.lock().map_err(|_| unavailable())?.take();
                let (mut connection, before) = if older {
                    let lane = previous.ok_or_else(unavailable)?;
                    let before = lane.before.ok_or_else(unavailable)?;
                    (lane.connection, Some(before))
                } else {
                    // A fresh user read can recover a retired send carrier. It never submits.
                    drop(previous);
                    let connection = reader.shared.dialer.connect_assistant_conversation(
                        &reader.route, &reader.profile, &reader.local, deadline, &cancellation,
                    ).await.map_err(|_| unavailable())?;
                    (connection, None)
                };
                if !reader.current() {
                    return Err(MobileError::Disconnected);
                }
                let limit = NonZeroU16::new(MAX_ASSISTANT_HISTORY_PAGE_MESSAGES).ok_or_else(unavailable)?;
                let page = connection.history(
                    &reader.expected, revision, before.as_ref(), limit, &cancellation,
                ).await.map_err(|_| unavailable())?;
                let has_older = page.history.next.is_some();
                let can_submit = !older && page.can_submit && connection.can_submit();
                {
                    let mut state = conversation.lock().map_err(|_| unavailable())?;
                    if !reader.current() || cancellation.is_cancelled() {
                        return Err(MobileError::Disconnected);
                    }
                    if has_older || can_submit {
                        *state = Some(ConversationLane {
                            connection, before: page.history.next, newest: !older,
                        });
                    }
                }
                Ok(MobilePersonalUiaConversationPage {
                    history: history_page(page.history.messages, has_older), can_submit,
                })
            }).await
        }
        #[cfg(not(feature = "onion"))]
        {
            let _ = older;
            Err(unavailable())
        }
    }

    /// Local liveness and submit proof; actual authority is rechecked by the coordinator.
    pub fn can_submit(&self) -> bool {
        #[cfg(feature = "onion")]
        {
            self.reader.current() && self.conversation.lock().is_ok_and(|state| {
                state.as_ref().is_some_and(|lane| lane.newest && lane.connection.can_submit())
            })
        }
        #[cfg(not(feature = "onion"))]
        false
    }

    /// Prepare one message and its opaque receipt before starting network I/O.
    pub fn prepare_submit(&self, text: String) -> Result<Arc<MobilePersonalUiaPendingSend>, MobileError> {
        #[cfg(feature = "onion")]
        {
            if !self.reader.current() {
                return Err(MobileError::Disconnected);
            }
            let mut conversation = self.conversation.lock().map_err(|_| unavailable())?;
            let lane = conversation.as_ref().filter(|lane| lane.newest).ok_or_else(unavailable)?;
            let intent = lane.connection.prepare_submit(&self.reader.expected, self.config_revision, &text)
                .map_err(|_| unavailable())?;
            Ok(Arc::new(MobilePersonalUiaPendingSend {
                receipt: Arc::new(MobilePersonalUiaReceipt {
                    profile: self.reader.profile.profile.clone(),
                    expected: self.reader.expected.clone(),
                    config_revision: self.config_revision,
                    handle: intent.receipt_handle(),
                }),
                reader: Arc::clone(&self.reader),
                send: Mutex::new(conversation.take().map(|lane| (lane, intent))),
            }))
        }
        #[cfg(not(feature = "onion"))]
        {
            let _ = text;
            Err(unavailable())
        }
    }

    /// Retire the foreground visit, dropping any idle continuation immediately.
    pub fn retire(&self) {
        #[cfg(feature = "onion")]
        {
            self.reader.stop.cancel();
            if let Ok(mut history) = self.history.lock() {
                *history = None;
            }
            if let Ok(mut conversation) = self.conversation.lock() {
                *conversation = None;
            }
        }
    }
}

impl Drop for MobilePersonalUiaVisit {
    fn drop(&mut self) {
        self.retire();
    }
}

#[cfg(feature = "onion")]
impl PersonalUiaReader {
    fn current(&self) -> bool {
        let state = self.shared.state();
        !self.stop.is_cancelled()
            && !self.route.lifetime.is_retired()
            && state.phase == crate::ConnectionPhase::Connected
            && state.same_link(&self.link)
            && state.route == Some(crate::ConnectionRoute::Onion)
            && state.profile.as_ref().is_some_and(|active| active.profile == self.profile.profile)
    }

    async fn run<T, F, Work>(self: &Arc<Self>, operation: F) -> Result<T, MobileError>
    where
        T: Send + 'static,
        F: FnOnce(Arc<Self>, Instant, ConnectCancellation) -> Work + Send + 'static,
        Work: Future<Output = Result<T, MobileError>> + Send + 'static,
    {
        self.run_with_budget(Duration::from_secs(45), operation).await
    }

    async fn run_with_budget<T, F, Work>(self: &Arc<Self>, budget: Duration, operation: F) -> Result<T, MobileError>
    where
        T: Send + 'static,
        F: FnOnce(Arc<Self>, Instant, ConnectCancellation) -> Work + Send + 'static,
        Work: Future<Output = Result<T, MobileError>> + Send + 'static,
    {
        if !self.current() {
            return Err(MobileError::Disconnected);
        }
        let slot = Arc::clone(self.shared.personal_uia_reader.get_or_init(|| {
            Arc::new(tokio::sync::Semaphore::new(1))
        })).try_acquire_owned().map_err(|_| MobileError::Busy {
            detail: "A personal UIA read is already running".into(),
        })?;
        let reader = Arc::clone(self);
        let task = self.runtime.spawn(async move {
            let _slot = slot;
            let deadline = Instant::now() + budget;
            let cancellation = reader.stop.child_token();
            let _cancel_on_drop = cancellation.clone().drop_guard();
            let result = tokio::select! {
                biased;
                () = cancellation.cancelled() => return Err(MobileError::Disconnected),
                () = reader.route.lifetime.retired() => return Err(MobileError::Disconnected),
                () = tokio::time::sleep_until(deadline) => return Err(unavailable()),
                result = operation(Arc::clone(&reader), deadline, cancellation.clone()) => result,
            }?;
            if !reader.current() {
                return Err(MobileError::Disconnected);
            }
            Ok(result)
        });
        tokio_util::task::AbortOnDropHandle::new(task).await.map_err(|_| unavailable())?
    }
}

#[cfg(feature = "onion")]
fn history_page(messages: Vec<AssistantHistoryMessage>, has_older: bool) -> MobilePersonalUiaHistoryPage {
    let messages = messages.into_iter().map(|message| MobilePersonalUiaMessage {
        role: match message.role {
            AssistantHistoryRole::User => MobilePersonalUiaMessageRole::User,
            AssistantHistoryRole::Assistant => MobilePersonalUiaMessageRole::Assistant,
        },
        text: message.text,
        truncated: message.truncated,
    }).collect();
    MobilePersonalUiaHistoryPage { messages, has_older }
}

#[cfg(any(test, feature = "onion"))]
fn parse_selection(bytes: &[u8]) -> Result<harw_protocol::uia::AssistantInstanceRef, MobileError> {
    let invalid = || MobileError::InvalidProfile {
        detail: "Invalid personal UIA selection document".into(),
    };
    if bytes.is_empty() || bytes.len() > MAX_SELECTION_BYTES {
        return Err(invalid());
    }
    let selection: harw_protocol::uia::AssistantInstanceRef =
        serde_json::from_slice(bytes).map_err(|_| invalid())?;
    selection.validate().map_err(|_| invalid())?;
    Ok(selection)
}

fn unavailable() -> MobileError {
    MobileError::Denied { detail: "Personal UIA read unavailable".into() }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn personal_selection_accepts_exact_reference_only() -> Result<(), Box<dyn std::error::Error>> {
        let mut wire = serde_json::json!({
            "key": { "scope": {
                "issuer": "issuer", "issuer_key_fingerprint": vec![1; 32],
                "tenant": "tenant", "user_id": "owner"
            }, "instance_id": "personal-uia" },
            "coordinator": { "node": "coordinator", "key_fingerprint": vec![2; 32], "epoch": 1 }
        });
        let parsed = parse_selection(&serde_json::to_vec(&wire)?)?;
        assert_eq!(parsed.key.instance_id.as_str(), "personal-uia");
        assert!(parse_selection(&vec![b' '; MAX_SELECTION_BYTES + 1]).is_err());
        wire["display_name"] = serde_json::Value::String("unverified".into());
        assert!(parse_selection(&serde_json::to_vec(&wire)?).is_err());
        wire.as_object_mut().ok_or("test selection must be a JSON object")?.remove("display_name");
        wire["coordinator"]["key_fingerprint"] = serde_json::to_value(vec![0; 32])?;
        assert!(parse_selection(&serde_json::to_vec(&wire)?).is_err());
        Ok(())
    }
}
