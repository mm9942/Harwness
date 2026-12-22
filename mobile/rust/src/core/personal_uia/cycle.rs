//! Two explicit operations on one dedicated Assistant carrier. Only the
//! read-only activity selector can survive the foreground visit.

use std::sync::Arc;

use super::{
    MobileError, MobilePersonalUiaActivityReference, MobilePersonalUiaReceipt,
    MobilePersonalUiaVisit, unavailable,
};

#[cfg(feature = "onion")]
use super::{
    Duration, Instant, PersonalUiaCarrier, PersonalUiaLane, activity::ScopedActivity, recovery,
    refresh_personal_instance,
};
#[cfg(feature = "onion")]
use harw_protocol::uia::{
    AssistantCyclePreview, AssistantCycleStartState, AssistantHistoryMessage, AssistantHistoryRole,
    AssistantJobStatusRequest, AssistantOwnerWorkReference,
};
#[cfg(feature = "onion")]
use harw_session_remote::AssistantCycleStartConnection;
#[cfg(feature = "onion")]
use harw_types::{ContentDigest, ItemId, SessionId};
#[cfg(feature = "onion")]
use jiff::{SignedDuration, Timestamp};
#[cfg(feature = "onion")]
use std::sync::{
    Mutex, Weak,
    atomic::{AtomicBool, Ordering},
};

/// Safe review fields only. The caller must seal activity_document before
/// confirmation so a lost acknowledgement requires only a status lookup.
#[derive(uniffi::Record)]
pub struct MobilePersonalUiaCyclePreview {
    pub preview_id: String,
    pub activity: Arc<MobilePersonalUiaActivityReference>,
    pub activity_document: Vec<u8>,
    pub approval_digest: String,
    pub due_at: String,
    pub expires_at: String,
    pub valid_until: String,
    pub token_budget: u64,
    pub read_targets: u32,
    pub checks: u32,
}

#[derive(Clone, Copy, PartialEq, Eq, uniffi::Enum)]
pub enum MobilePersonalUiaCycleStartResult {
    Admitted,
    AlreadyAdmitted,
    OutcomeUnknown,
}

#[uniffi::export]
impl MobilePersonalUiaVisit {
    /// Local eligibility only. The dedicated preview connection negotiates
    /// its own feature and the host checks the live member and grants.
    pub fn can_preview_cycle(&self, receipt: Arc<MobilePersonalUiaReceipt>) -> bool {
        #[cfg(feature = "onion")]
        {
            self.reader.current()
                && self.reader.link.backend.host_epoch()
                    == self.reader.expected.coordinator.epoch.get()
                && self.reader.profile.profile == receipt.profile
                && self.reader.expected == receipt.expected
                && self.config_revision == receipt.config_revision
                && self.definition == receipt.definition
                && receipt.has_owner_work_reference()
                && self.cycle.lock().is_ok_and(|slot| slot.matches(&receipt))
        }
        #[cfg(not(feature = "onion"))]
        {
            let _ = receipt;
            false
        }
    }

    /// Reopen only an original, unspent in-process receipt after a new
    /// interactive history read. No old proof or preview migrates between visits.
    pub fn resume_cycle_request(
        &self,
        receipt: Arc<MobilePersonalUiaReceipt>,
        text: String,
    ) -> bool {
        #[cfg(feature = "onion")]
        {
            if !self.can_submit()
                || self.reader.link.backend.host_epoch()
                    != self.reader.expected.coordinator.epoch.get()
                || self.reader.profile.profile != receipt.profile
                || self.reader.expected != receipt.expected
                || self.config_revision != receipt.config_revision
                || self.definition != receipt.definition
            {
                return false;
            }
            let (Some(origin), Ok(binding), Ok(source)) = (
                &receipt.cycle,
                self.activity_binding(),
                receipt.handle.export_owner_work_reference(),
            ) else {
                return false;
            };
            if binding != origin.binding || source.text_digest != ContentDigest::of(text.as_bytes())
            {
                return false;
            }
            origin.resume(&self.cycle, &receipt, &source) && self.can_preview_cycle(receipt)
        }
        #[cfg(not(feature = "onion"))]
        {
            let _ = (receipt, text);
            false
        }
    }

    pub async fn cycle_start_preview(
        &self,
        receipt: Arc<MobilePersonalUiaReceipt>,
    ) -> Result<MobilePersonalUiaCyclePreview, MobileError> {
        #[cfg(feature = "onion")]
        {
            self.preview_cycle(receipt).await
        }
        #[cfg(not(feature = "onion"))]
        {
            let _ = receipt;
            Err(unavailable())
        }
    }

    pub fn discard_cycle_start_preview(&self, preview_id: String) {
        #[cfg(feature = "onion")]
        if let Ok(mut slot) = self.cycle.lock() {
            slot.discard(&preview_id);
        }
        #[cfg(not(feature = "onion"))]
        let _ = preview_id;
    }

    /// Consume the selected preview once. There is no reconnect or retry.
    pub async fn cycle_start_confirm(
        &self,
        preview_id: String,
    ) -> Result<MobilePersonalUiaCycleStartResult, MobileError> {
        #[cfg(feature = "onion")]
        {
            self.confirm_cycle(preview_id).await
        }
        #[cfg(not(feature = "onion"))]
        {
            let _ = preview_id;
            Err(unavailable())
        }
    }

    /// Restore a platform-sealed local selector on the already reverified
    /// visit. This operation never restores the ability to admit a cycle.
    pub fn restore_cycle_activity(
        &self,
        activity_document: Vec<u8>,
    ) -> Result<Arc<MobilePersonalUiaActivityReference>, MobileError> {
        #[cfg(feature = "onion")]
        {
            if !self.reader.current()
                || self.reader.link.backend.host_epoch()
                    != self.reader.expected.coordinator.epoch.get()
            {
                return Err(MobileError::Disconnected);
            }
            let binding = self.activity_binding()?;
            let request = ActivityDocument::decode(
                &activity_document,
                binding,
                &self.reader.expected,
                self.config_revision,
            )?;
            Ok(self.cycle_activity(request, binding))
        }
        #[cfg(not(feature = "onion"))]
        {
            let _ = activity_document;
            Err(unavailable())
        }
    }
}

#[cfg(feature = "onion")]
pub(super) struct Pending {
    channel: PersonalUiaCarrier<AssistantCycleStartConnection>,
    preview: AssistantCyclePreview,
    expiry: Expiry,
    _timer: tokio_util::task::AbortOnDropHandle<()>,
}

/// One original in-memory receipt per visit. Reopening after the Android
/// document picker requires a fresh, writable page with the exact last pair.
#[cfg(feature = "onion")]
pub(super) struct Slot<R = MobilePersonalUiaReceipt, P = Pending> {
    latest: Weak<R>,
    held: Option<(String, P)>,
    recent: Option<(ItemId, ItemId, ContentDigest)>,
    spent: Option<Arc<AtomicBool>>,
    retired: bool,
}

#[cfg(feature = "onion")]
impl<R, P> Default for Slot<R, P> {
    fn default() -> Self {
        Self {
            latest: Weak::new(),
            held: None,
            recent: None,
            spent: None,
            retired: false,
        }
    }
}

#[cfg(feature = "onion")]
impl<R, P> Slot<R, P> {
    pub(super) fn replace(&mut self, receipt: &Arc<R>) {
        self.held = None;
        self.recent = None;
        self.spent = None;
        self.latest = Arc::downgrade(receipt);
    }

    pub(super) fn matches(&self, receipt: &R) -> bool {
        !self.retired
            && self
                .spent
                .as_ref()
                .is_none_or(|flag| !flag.load(Ordering::Acquire))
            && self
                .latest
                .upgrade()
                .is_some_and(|latest| std::ptr::eq(latest.as_ref(), receipt))
    }

    fn publish(&mut self, receipt: &R, id: String, pending: P) -> Result<(), MobileError> {
        if self.held.is_some() || !self.matches(receipt) {
            return Err(unavailable());
        }
        self.held = Some((id, pending));
        Ok(())
    }

    fn discard(&mut self, id: &str) {
        if self.held.as_ref().is_some_and(|(current, _)| current == id) {
            self.held = None;
        }
    }

    fn consume(&mut self, id: &str) -> Result<(Arc<R>, P), MobileError> {
        if !self.held.as_ref().is_some_and(|(current, _)| current == id) {
            return Err(unavailable());
        }
        let (_, held) = self.held.take().ok_or_else(unavailable)?;
        if let Some(spent) = self.spent.take()
            && spent.swap(true, Ordering::AcqRel)
        {
            return Err(unavailable());
        }
        let receipt = std::mem::take(&mut self.latest)
            .upgrade()
            .ok_or_else(unavailable)?;
        Ok((receipt, held))
    }
}

// Own the exact attempt before the reader checks its foreground lane. A busy
// or retired reader may drop the closure without ever polling the operation.
// In that case the proof must not remain callable on a later visit to the lane.
#[cfg(feature = "onion")]
struct Confirmation<R, P> {
    state: Arc<Mutex<Slot<R, P>>>,
    id: Option<String>,
}

#[cfg(feature = "onion")]
impl<R, P> Confirmation<R, P> {
    fn new(state: &Arc<Mutex<Slot<R, P>>>, id: String) -> Self {
        Self {
            state: Arc::clone(state),
            id: Some(id),
        }
    }

    fn consume(mut self) -> Result<(Arc<R>, P), MobileError> {
        let id = self.id.take().ok_or_else(unavailable)?;
        let mut slot = self.state.lock().map_err(|_| unavailable())?;
        slot.consume(&id)
    }
}

#[cfg(feature = "onion")]
impl<R, P> Drop for Confirmation<R, P> {
    fn drop(&mut self) {
        if let Some(id) = self.id.as_deref()
            && let Ok(mut slot) = self.state.lock()
        {
            // consume checks the ID before touching a newer receipt or preview.
            drop(slot.consume(id));
        }
    }
}

// This owner is created only during prepare_submit. A restored lookup can
// never acquire it, and stopping a visit destroys its proof immediately.
#[cfg(feature = "onion")]
pub(super) struct Origin<R = MobilePersonalUiaReceipt, P = Pending> {
    binding: ContentDigest,
    current: Mutex<Weak<Mutex<Slot<R, P>>>>,
    spent: Arc<AtomicBool>,
}

#[cfg(feature = "onion")]
impl<R, P> Origin<R, P> {
    pub(super) fn new(binding: ContentDigest, slot: &Arc<Mutex<Slot<R, P>>>) -> Self {
        Self {
            binding,
            current: Mutex::new(Arc::downgrade(slot)),
            spent: Arc::new(AtomicBool::new(false)),
        }
    }

    fn resume(
        &self,
        next: &Arc<Mutex<Slot<R, P>>>,
        receipt: &Arc<R>,
        source: &AssistantOwnerWorkReference,
    ) -> bool {
        let Ok(mut current) = self.current.lock() else {
            return false;
        };
        if let Some(previous) = current.upgrade()
            && !Arc::ptr_eq(&previous, next)
            && !previous.try_lock().is_ok_and(|slot| slot.retired)
        {
            return false;
        }
        let Ok(mut slot) = next.try_lock() else {
            return false;
        };
        if self.spent.load(Ordering::Acquire)
            || slot.retired
            || slot.held.is_some()
            || slot
                .latest
                .upgrade()
                .is_some_and(|other| !Arc::ptr_eq(&other, receipt))
            || !slot.recent.as_ref().is_some_and(|(user, answer, text)| {
                *user == source.user_message
                    && *answer == source.assistant_message
                    && *text == source.text_digest
            })
        {
            return false;
        }
        slot.replace(receipt);
        slot.spent = Some(Arc::clone(&self.spent));
        *current = Arc::downgrade(next);
        true
    }

    pub(super) fn purge(&self, receipt: &R) {
        if let Ok(current) = self.current.lock() {
            if let Some(slot) = current.upgrade()
                && let Ok(mut slot) = slot.lock()
                && slot.matches(receipt)
            {
                *slot = Slot::default();
            }
            self.spent.store(true, Ordering::Release);
        }
    }
}

#[cfg(feature = "onion")]
impl<R, P> Slot<R, P> {
    pub(super) fn retire(&mut self) {
        *self = Self {
            retired: true,
            ..Self::default()
        };
    }
}

#[cfg(feature = "onion")]
impl Slot {
    pub(super) fn attach_original(&mut self, receipt: &Arc<MobilePersonalUiaReceipt>) {
        self.replace(receipt);
        self.spent = receipt
            .cycle
            .as_ref()
            .map(|origin| Arc::clone(&origin.spent));
    }

    pub(super) fn observe_page(
        &mut self,
        older: bool,
        writable: bool,
        messages: &[AssistantHistoryMessage],
    ) {
        if self.retired {
            return;
        }
        let keep = !older
            && self.latest.upgrade().is_some_and(|receipt| {
                receipt
                    .handle
                    .export_owner_work_reference()
                    .is_ok_and(|source| latest_pair(messages, &source))
            });
        if !keep {
            *self = Self::default();
        }
        self.recent = recent_pair(!older && writable, messages);
    }
}

#[cfg(feature = "onion")]
fn recent_pair(
    current: bool,
    messages: &[AssistantHistoryMessage],
) -> Option<(ItemId, ItemId, ContentDigest)> {
    let [.., user, answer] = messages else {
        return None;
    };
    (current
        && !user.truncated
        && user.role == AssistantHistoryRole::User
        && answer.role == AssistantHistoryRole::Assistant)
        .then(|| {
            (
                user.id.clone(),
                answer.id.clone(),
                ContentDigest::of(user.text.as_bytes()),
            )
        })
}

#[cfg(feature = "onion")]
fn latest_pair(messages: &[AssistantHistoryMessage], source: &AssistantOwnerWorkReference) -> bool {
    recent_pair(true, messages).is_some_and(|(user, answer, text)| {
        user == source.user_message
            && answer == source.assistant_message
            && text == source.text_digest
    })
}

#[cfg(feature = "onion")]
struct Expiry {
    wall: Timestamp,
    monotonic: Instant,
}

#[cfg(feature = "onion")]
impl Expiry {
    fn new(sent: Timestamp, start: Instant, expires_at: Timestamp) -> Result<Self, MobileError> {
        // Count the server's 120 seconds conservatively from our own request.
        let wall = sent
            .checked_add(SignedDuration::from_secs(120))
            .map_err(|_| unavailable())?
            .min(expires_at);
        let millis = u64::try_from(wall.as_millisecond().saturating_sub(sent.as_millisecond()))
            .map_err(|_| unavailable())?;
        if millis == 0 {
            return Err(unavailable());
        }
        Ok(Self {
            wall,
            monotonic: start + Duration::from_millis(millis),
        })
    }

    fn live(&self, wall: Timestamp, monotonic: Instant) -> bool {
        wall < self.wall && monotonic < self.monotonic
    }
}

/// Metadata for the existing activity reader. This binding detects a selector
/// attached to the wrong restored selection. Android protects its integrity.
#[cfg(feature = "onion")]
#[derive(serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct ActivityDocument {
    version: u8,
    binding: ContentDigest,
    request: AssistantJobStatusRequest,
}

#[cfg(feature = "onion")]
impl ActivityDocument {
    const MAX_BYTES: usize = 8192;

    fn encode(
        binding: ContentDigest,
        request: &AssistantJobStatusRequest,
    ) -> Result<Vec<u8>, MobileError> {
        Self::validate_request(request)?;
        let document = Self {
            version: 1,
            binding,
            request: request.clone(),
        };
        let bytes = serde_json::to_vec(&document).map_err(|_| unavailable())?;
        if bytes.len() > Self::MAX_BYTES {
            return Err(unavailable());
        }
        Ok(bytes)
    }

    fn validate_request(request: &AssistantJobStatusRequest) -> Result<(), MobileError> {
        request.validate().map_err(|_| unavailable())?;
        if serde_json::to_vec(request)
            .map_err(|_| unavailable())?
            .len()
            > super::MAX_SELECTION_BYTES
        {
            return Err(unavailable());
        }
        Ok(())
    }

    fn decode(
        bytes: &[u8],
        binding: ContentDigest,
        current: &super::AssistantInstanceRef,
        revision: super::NonZeroU64,
    ) -> Result<AssistantJobStatusRequest, MobileError> {
        if bytes.is_empty() || bytes.len() > Self::MAX_BYTES {
            return Err(unavailable());
        }
        let Self {
            version,
            binding: saved,
            mut request,
        } = serde_json::from_slice(bytes).map_err(|_| unavailable())?;
        Self::validate_request(&request)?;
        if version != 1
            || saved != binding
            || request.config_revision != revision
            || refresh_personal_instance(&request.instance, current.coordinator.epoch.get())?
                != *current
        {
            return Err(unavailable());
        }
        request.instance = current.clone();
        Ok(request)
    }
}

#[cfg(feature = "onion")]
impl MobilePersonalUiaVisit {
    pub(super) fn activity_binding(&self) -> Result<ContentDigest, MobileError> {
        let bytes = serde_json::to_vec(&(
            "harw.mobile.cycle-activity/v1",
            recovery::profile_digest(&self.reader.profile.profile)?,
            recovery::device_digest(&self.reader.local),
            self.recovery_scope.binding_digest(),
            &self.definition,
        ))
        .map_err(|_| unavailable())?;
        Ok(ContentDigest::of(&bytes))
    }

    fn cycle_activity(
        &self,
        request: AssistantJobStatusRequest,
        binding: ContentDigest,
    ) -> Arc<MobilePersonalUiaActivityReference> {
        Arc::new(MobilePersonalUiaActivityReference {
            profile: self.reader.profile.profile.clone(),
            activity: ScopedActivity::prepared_cycle(request, binding),
        })
    }

    async fn preview_cycle(
        &self,
        receipt: Arc<MobilePersonalUiaReceipt>,
    ) -> Result<MobilePersonalUiaCyclePreview, MobileError> {
        if !self.can_preview_cycle(Arc::clone(&receipt)) {
            return Err(unavailable());
        }
        let revision = self.config_revision;
        let source = Arc::clone(&receipt);
        let state = Arc::clone(&self.cycle);
        // Keep the operation permit until the local UI has taken delivery.
        // Cancellation drops the unpublished connection and proof together.
        let ((channel, preview, expiry), _slot) = self
            .reader
            .run_exclusive(
                PersonalUiaLane::Conversation,
                Duration::from_secs(45),
                move |reader, deadline, cancellation| async move {
                    {
                        let mut slot = state.lock().map_err(|_| unavailable())?;
                        if !slot.matches(&source) {
                            return Err(unavailable());
                        }
                        slot.held = None;
                    }
                    let channel = reader
                        .carrier(reader.shared.dialer.connect_assistant_cycle_start(
                            &reader.route,
                            &reader.profile,
                            &reader.local,
                            deadline,
                            &cancellation,
                        ))
                        .await?;
                    if !reader.current()
                        || channel.coordinator_epoch() != reader.expected.coordinator.epoch.get()
                    {
                        return Err(unavailable());
                    }
                    let start = Instant::now();
                    let sent = Timestamp::now();
                    let preview = channel
                        .preview(&reader.expected, revision, &source.handle, &cancellation)
                        .await
                        .map_err(|_| unavailable())?;
                    let original = source
                        .handle
                        .export_owner_work_reference()
                        .map_err(|_| unavailable())?;
                    preview
                        .offer
                        .validate_for(&original)
                        .map_err(|_| unavailable())?;
                    let expiry = Expiry::new(sent, start, preview.offer.expires_at)?;
                    Ok((channel, preview, expiry))
                },
            )
            .await?;

        let offer = &preview.offer;
        let id = SessionId::new().as_str().to_owned();
        let binding = self.activity_binding()?;
        let projection = MobilePersonalUiaCyclePreview {
            preview_id: id.clone(),
            activity: self.cycle_activity(offer.activity.clone(), binding),
            activity_document: ActivityDocument::encode(binding, &offer.activity)?,
            approval_digest: offer.approval_digest.to_string(),
            due_at: offer.due_at.to_string(),
            expires_at: offer.expires_at.to_string(),
            valid_until: expiry.wall.to_string(),
            token_budget: offer.token_budget.get(),
            read_targets: offer.read_targets.get(),
            checks: offer.checks.get(),
        };
        let mut slot = self.cycle.lock().map_err(|_| unavailable())?;
        if !self.reader.current()
            || self.reader.link.backend.host_epoch() != self.reader.expected.coordinator.epoch.get()
            || !receipt.has_owner_work_reference()
            || !expiry.live(Timestamp::now(), Instant::now())
        {
            return Err(unavailable());
        }
        let watch = Arc::downgrade(&self.cycle);
        let timer_id = id.clone();
        let deadline = expiry.monotonic;
        let route = self.reader.route.lifetime.clone();
        let stop = self.reader.stop.clone();
        let timer = self.reader.runtime.spawn(async move {
            tokio::select! {
                () = tokio::time::sleep_until(deadline) => {},
                () = stop.cancelled() => {},
                () = route.retired() => {},
            }
            if let Some(state) = watch.upgrade()
                && let Ok(mut guard) = state.lock()
            {
                guard.discard(&timer_id);
            }
        });
        slot.publish(
            &receipt,
            id,
            Pending {
                channel,
                preview,
                expiry,
                _timer: tokio_util::task::AbortOnDropHandle::new(timer),
            },
        )?;
        Ok(projection)
    }

    async fn confirm_cycle(
        &self,
        id: String,
    ) -> Result<MobilePersonalUiaCycleStartResult, MobileError> {
        use MobilePersonalUiaCycleStartResult as ResultState;

        let confirmation = Confirmation::new(&self.cycle, id);
        let attempted = Arc::new(AtomicBool::new(false));
        let dispatched = Arc::clone(&attempted);
        let result = self
            .reader
            .run(move |reader, _, cancellation| async move {
                let (receipt, pending) = confirmation.consume()?;
                let Pending {
                    channel,
                    preview,
                    expiry,
                    _timer,
                } = pending;
                let source = receipt
                    .handle
                    .export_owner_work_reference()
                    .map_err(|_| unavailable())?;
                preview
                    .offer
                    .validate_for(&source)
                    .map_err(|_| unavailable())?;
                if !reader.current()
                    || reader.link.backend.host_epoch() != reader.expected.coordinator.epoch.get()
                    || channel.coordinator_epoch() != reader.expected.coordinator.epoch.get()
                    || cancellation.is_cancelled()
                    || !expiry.live(Timestamp::now(), Instant::now())
                {
                    return Err(unavailable());
                }
                // Retain the device permit through the consuming RPC. Never
                // acquire a replacement transport, even on a lost response.
                let PersonalUiaCarrier { connection, _slot } = channel;
                dispatched.store(true, Ordering::Release);
                let reply = connection
                    .confirm(&preview, &cancellation)
                    .await
                    .map_err(|_| unavailable())?;
                reply.validate_for(&preview).map_err(|_| unavailable())?;
                Ok(match reply.state {
                    AssistantCycleStartState::Admitted => ResultState::Admitted,
                    AssistantCycleStartState::AlreadyAdmitted => ResultState::AlreadyAdmitted,
                })
            })
            .await;
        confirmation_result(attempted.load(Ordering::Acquire), result)
    }
}

#[cfg(feature = "onion")]
fn confirmation_result(
    attempted: bool,
    result: Result<MobilePersonalUiaCycleStartResult, MobileError>,
) -> Result<MobilePersonalUiaCycleStartResult, MobileError> {
    match result {
        Err(_) if attempted => Ok(MobilePersonalUiaCycleStartResult::OutcomeUnknown),
        other => other,
    }
}

#[cfg(all(test, feature = "onion"))]
mod tests;
