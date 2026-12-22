//! Pinned presentation refresh for the explicitly selected personal assistant.

mod capabilities;
mod cooperation;
pub use cooperation::{AssistantCooperationView, ResultComparison};
mod dod_reader;
pub use dod_reader::DodReader;
mod endpoint;
mod session_context;
pub use endpoint::{
    ComparedEvent, Comparison, EndpointListing, EndpointVisit, Finding, RECOVERY_STILL_MS,
    RecoveryAction, RecoveryApproval, RecoveryImpact, RecoveryProposal, RecoveryTarget,
    RecoveryVerification, STILL_MS, SourceState, SourceView, merge_sources, propose_recovery,
    verify_recovery,
};
mod inbox;
mod learning;
mod lifecycle;
mod memory;
mod outreach;
mod permissions;
mod persona_revision;
mod planning;
mod recovery;
mod reviews;
mod scheduling;
mod settings;
mod setup;
mod workbench;

use std::sync::Arc;
use std::time::Duration;

use harw_node_transport::node_key_fingerprint;
use harw_session_remote::{
    AssistantPresentationConnection, ConnectCancellation, rollover::MountedRollover,
};

use crate::{
    AssistantActivityReference, AssistantActivityStatus, AssistantConversation,
    AssistantConversationV2, AssistantHistoryReader, AssistantInstanceRef,
    AssistantPresentationSnapshot, AssistantSubmitReceipt, AssistantSubmitStatus,
    AssistantWorkDriverReference, AssistantWorkDriverStatus, ConnectionProfile, DiscoveryPage,
    DiscoveryRequest, NodeContext, PersonalUiaSelection, PersonalUiaUpdate, RemoteCallErrorKind,
    RemoteConnectError, RemoteConnectErrorKind, SdkError,
};

/// Read-only presentation client for one reviewed Client Onion profile.
pub struct AssistantPresentationClient {
    context: NodeContext,
    profile: ConnectionProfile,
    managed: Option<Arc<MountedRollover>>,
}

impl AssistantPresentationClient {
    pub(crate) fn new(context: NodeContext, profile: ConnectionProfile) -> Self {
        Self {
            context,
            profile,
            managed: None,
        }
    }

    /// Require the signed Client Onion route for this client and its existing
    /// enrolled identity. A bound client keeps the same mounted owner.
    pub fn with_managed_rollover(mut self, owner: Arc<MountedRollover>) -> crate::Result<Self> {
        if !owner.matches_profile(&self.profile.0)
            || !owner.matches_recipient(self.context.rollover_identity())
            || self
                .managed
                .as_ref()
                .is_some_and(|selected| !Arc::ptr_eq(selected, &owner))
        {
            return Err(SdkError::from_rollover(crate::RolloverError::Scope));
        }
        self.managed = Some(owner);
        Ok(self)
    }

    /// Fetch one independently authorized page from the reviewed Client Onion
    /// profile. The caller chooses a row explicitly. This never updates a
    /// selection or falls back to another channel on older coordinators.
    pub async fn discover(&self, request: &DiscoveryRequest) -> crate::Result<DiscoveryPage> {
        let cancellation = ConnectCancellation::new();
        let _stop = cancellation.clone().drop_guard();
        let channel = self.connect_profile(&cancellation).await?;
        channel
            .discover(request, &cancellation)
            .await
            .map_err(|error| SdkError::RemoteCall(RemoteCallErrorKind::from_port(error)))
    }

    /// Fetch one exact owner-authorized selection from its pinned coordinator.
    /// The input must come from authorized discovery or exact owner enrollment.
    pub async fn presentation(
        &self,
        expected: &AssistantInstanceRef,
    ) -> crate::Result<AssistantPresentationSnapshot> {
        let cancellation = ConnectCancellation::new();
        let _stop = cancellation.clone().drop_guard();
        let channel = self.connect(expected, &cancellation).await?;
        if channel.coordinator_epoch() != expected.coordinator.epoch.get() {
            return Err(SdkError::RemoteCall(
                RemoteCallErrorKind::AssistantCoordinatorChanged,
            ));
        }
        channel
            .presentation(expected, &cancellation)
            .await
            .map_err(|error| SdkError::RemoteCall(RemoteCallErrorKind::from_port(error)))
    }

    async fn connect(
        &self,
        expected: &AssistantInstanceRef,
        cancellation: &ConnectCancellation,
    ) -> crate::Result<AssistantPresentationConnection> {
        self.validate_target(expected)?;
        self.connect_profile(cancellation).await
    }

    async fn connect_profile(
        &self,
        cancellation: &ConnectCancellation,
    ) -> crate::Result<AssistantPresentationConnection> {
        match &self.managed {
            Some(owner) => {
                let deadline = tokio::time::Instant::now() + Duration::from_secs(240);
                Box::pin(owner.connect_assistant_presentation(deadline, cancellation))
                    .await
                    .map_err(SdkError::from_rollover)
            }
            None => {
                let connector = self.context.onion_connector().await?;
                Box::pin(connector.connect_assistant_presentation(&self.profile.0, cancellation))
                    .await
                    .map_err(RemoteConnectError::from_remote)
            }
        }
    }

    fn validate_target(&self, expected: &AssistantInstanceRef) -> crate::Result<()> {
        expected
            .validate()
            .map_err(|_| SdkError::invalid("assistant", "invalid selected Assistant reference"))?;
        if expected.coordinator.node.as_str() != self.profile.node_id()
            || node_key_fingerprint(self.profile.public_key())
                != Some(expected.coordinator.key_fingerprint)
        {
            return Err(SdkError::RemoteCall(RemoteCallErrorKind::AuthorityDenied));
        }
        Ok(())
    }

    /// Open a separate history connection for the already selected instance.
    /// Each page is independently authorized by the coordinator. The reader
    /// borrows the selection without changing its presentation or revision.
    pub async fn open_history<'selection>(
        &self,
        selection: &'selection PersonalUiaSelection,
    ) -> crate::Result<AssistantHistoryReader<'selection>> {
        let selected = selection
            .presentation()
            .ok_or_else(|| SdkError::invalid("assistant", "no selected Assistant"))?;
        let (channel, stop) = self.history_channel(selected).await?;
        Ok(AssistantHistoryReader::new(channel, selected, stop))
    }

    /// Retain the same authorized read channel across short browser requests.
    /// Each subsequent call must present the original, still live selection.
    ///
    /// # Errors
    /// Requires an authenticated history visit for this coordinator epoch.
    pub async fn open_history_visit(
        &self,
        selection: &PersonalUiaSelection,
    ) -> crate::Result<crate::AssistantHistoryVisit> {
        let selected = selection
            .presentation()
            .ok_or_else(|| SdkError::invalid("assistant", "no selected Assistant"))?;
        let (channel, stop) = self.history_channel(selected).await?;
        Ok(crate::AssistantHistoryVisit::new(
            channel, selection, selected, stop,
        ))
    }

    async fn history_channel(
        &self,
        selected: &AssistantPresentationSnapshot,
    ) -> crate::Result<(
        harw_session_remote::AssistantHistoryConnection,
        ConnectCancellation,
    )> {
        self.validate_target(&selected.instance)?;
        let cancellation = ConnectCancellation::new();
        let stop = cancellation.clone().drop_guard();
        let channel = match &self.managed {
            Some(owner) => {
                let deadline = tokio::time::Instant::now() + Duration::from_secs(240);
                Box::pin(owner.connect_assistant_history(deadline, &cancellation))
                    .await
                    .map_err(SdkError::from_rollover)?
            }
            None => {
                let connector = self.context.onion_connector().await?;
                Box::pin(connector.connect_assistant_history(&self.profile.0, &cancellation))
                    .await
                    .map_err(RemoteConnectError::from_remote)?
            }
        };
        if channel.coordinator_epoch() != selected.instance.coordinator.epoch.get() {
            return Err(SdkError::RemoteCall(
                RemoteCallErrorKind::AssistantCoordinatorChanged,
            ));
        }
        Ok((channel, stop.disarm()))
    }

    /// Explicitly open a conversation that also negotiates turn submission.
    /// Read the newest history on this same visit before making a single send.
    pub async fn open_conversation<'selection>(
        &self,
        selection: &'selection PersonalUiaSelection,
    ) -> crate::Result<AssistantConversation<'selection>> {
        let selected = selection
            .presentation()
            .ok_or_else(|| SdkError::invalid("assistant", "no selected Assistant"))?;
        self.validate_target(&selected.instance)?;
        let cancellation = ConnectCancellation::new();
        let stop = cancellation.clone().drop_guard();
        let channel = match &self.managed {
            Some(owner) => {
                let deadline = tokio::time::Instant::now() + Duration::from_secs(240);
                Box::pin(owner.connect_assistant_conversation(deadline, &cancellation))
                    .await
                    .map_err(SdkError::from_rollover)?
            }
            None => {
                let connector = self.context.onion_connector().await?;
                Box::pin(connector.connect_assistant_conversation(&self.profile.0, &cancellation))
                    .await
                    .map_err(RemoteConnectError::from_remote)?
            }
        };
        if channel.coordinator_epoch() != selected.instance.coordinator.epoch.get() {
            return Err(SdkError::RemoteCall(
                RemoteCallErrorKind::AssistantCoordinatorChanged,
            ));
        }
        Ok(AssistantConversation::new(
            channel,
            selected,
            selection.receipt_selection(),
            stop.disarm(),
        ))
    }

    /// Open the second conversation version: one selected thread, purposes, a
    /// restriction, the queue choice and files. A server without it refuses the
    /// visit. This never falls back to `open_conversation` on its own, because
    /// the first version cannot keep these choices.
    ///
    /// # Errors
    /// Refuses older servers, stale epochs and foreign selections.
    pub async fn open_conversation_v2<'selection>(
        &self,
        selection: &'selection PersonalUiaSelection,
    ) -> crate::Result<AssistantConversationV2<'selection>> {
        let selected = selection
            .presentation()
            .ok_or_else(|| SdkError::invalid("assistant", "no selected Assistant"))?;
        self.validate_target(&selected.instance)?;
        let cancellation = ConnectCancellation::new();
        let stop = cancellation.clone().drop_guard();
        let channel = match &self.managed {
            Some(owner) => {
                let deadline = tokio::time::Instant::now() + Duration::from_secs(240);
                Box::pin(owner.connect_assistant_conversation_v2(deadline, &cancellation))
                    .await
                    .map_err(SdkError::from_rollover)?
            }
            None => {
                let connector = self.context.onion_connector().await?;
                Box::pin(
                    connector.connect_assistant_conversation_v2(&self.profile.0, &cancellation),
                )
                .await
                .map_err(RemoteConnectError::from_remote)?
            }
        };
        if channel.coordinator_epoch() != selected.instance.coordinator.epoch.get() {
            return Err(SdkError::RemoteCall(
                RemoteCallErrorKind::AssistantCoordinatorChanged,
            ));
        }
        Ok(AssistantConversationV2::new(
            channel,
            selected,
            selection.receipt_selection(),
            stop.disarm(),
        ))
    }

    /// Open the live view of a reply that is being written, with stop and queue.
    /// `None` means this server offers no live view to this device. The present
    /// submit path keeps working then.
    ///
    /// # Errors
    /// Refuses stale epochs, foreign selections and any other connection failure.
    pub async fn open_live_turn<'selection>(
        &self,
        selection: &'selection PersonalUiaSelection,
        thread: Option<&harw_types::ThreadId>,
    ) -> crate::Result<Option<crate::LiveTurn<'selection>>> {
        use harw_session_remote::{AssistantLiveConnection, rollover::RolloverError};

        let selected = selection
            .presentation()
            .ok_or_else(|| SdkError::invalid("assistant", "no selected Assistant"))?;
        self.validate_target(&selected.instance)?;
        let cancellation = ConnectCancellation::new();
        let stop = cancellation.clone().drop_guard();
        let channel = match &self.managed {
            Some(owner) => {
                let deadline = tokio::time::Instant::now() + Duration::from_secs(240);
                match Box::pin(owner.connect_assistant_live(deadline, &cancellation)).await {
                    Ok(channel) => channel,
                    Err(RolloverError::Connect(failure))
                        if AssistantLiveConnection::is_unavailable(&failure) =>
                    {
                        return Ok(None);
                    }
                    Err(failure) => return Err(SdkError::from_rollover(failure)),
                }
            }
            None => {
                let connector = self.context.onion_connector().await?;
                match Box::pin(connector.connect_assistant_live(&self.profile.0, &cancellation))
                    .await
                {
                    Ok(channel) => channel,
                    Err(failure) if AssistantLiveConnection::is_unavailable(&failure) => {
                        return Ok(None);
                    }
                    Err(failure) => return Err(RemoteConnectError::from_remote(failure).into()),
                }
            }
        };
        if channel.coordinator_epoch() != selected.instance.coordinator.epoch.get() {
            return Err(SdkError::RemoteCall(
                RemoteCallErrorKind::AssistantCoordinatorChanged,
            ));
        }
        Ok(Some(crate::LiveTurn::new(
            channel,
            selected,
            thread.cloned(),
            stop.disarm(),
        )))
    }

    /// Open the files of the selected conversation. `None` means this server
    /// offers no files to this device. Text messages keep working then.
    ///
    /// # Errors
    /// Refuses stale epochs, foreign selections and any other connection failure.
    pub async fn open_files<'selection>(
        &self,
        selection: &'selection PersonalUiaSelection,
    ) -> crate::Result<Option<crate::AssistantFiles<'selection>>> {
        use harw_session_remote::{AssistantAttachmentConnection, rollover::RolloverError};

        let selected = selection
            .presentation()
            .ok_or_else(|| SdkError::invalid("assistant", "no selected Assistant"))?;
        self.validate_target(&selected.instance)?;
        let cancellation = ConnectCancellation::new();
        let stop = cancellation.clone().drop_guard();
        let channel = match &self.managed {
            Some(owner) => {
                let deadline = tokio::time::Instant::now() + Duration::from_secs(240);
                match Box::pin(owner.connect_assistant_attachments(deadline, &cancellation)).await {
                    Ok(channel) => channel,
                    Err(RolloverError::Connect(failure))
                        if AssistantAttachmentConnection::is_unavailable(&failure) =>
                    {
                        return Ok(None);
                    }
                    Err(failure) => return Err(SdkError::from_rollover(failure)),
                }
            }
            None => {
                let connector = self.context.onion_connector().await?;
                match Box::pin(
                    connector.connect_assistant_attachments(&self.profile.0, &cancellation),
                )
                .await
                {
                    Ok(channel) => channel,
                    Err(failure) if AssistantAttachmentConnection::is_unavailable(&failure) => {
                        return Ok(None);
                    }
                    Err(failure) => return Err(RemoteConnectError::from_remote(failure).into()),
                }
            }
        };
        if channel.coordinator_epoch() != selected.instance.coordinator.epoch.get() {
            return Err(SdkError::RemoteCall(
                RemoteCallErrorKind::AssistantCoordinatorChanged,
            ));
        }
        Ok(Some(crate::AssistantFiles::new(
            channel,
            selected,
            stop.disarm(),
        )))
    }

    /// Fetch one owner-reviewed cycle offer for an original completed receipt
    /// on the current selection. This opens a dedicated Assistant visit and
    /// requests a preview only. A server without this feature is unavailable.
    ///
    /// # Errors
    /// Rejects unconfirmed or recovered receipts, changed selections, wrong
    /// device or coordinator pins, and offers for another source.
    pub async fn preview_cycle(
        &self,
        selection: &PersonalUiaSelection,
        receipt: &AssistantSubmitReceipt,
    ) -> crate::Result<crate::AssistantCycleConfirmation> {
        let source = crate::assistant_cycle_start::selected_source(selection, receipt)?;
        self.validate_target(&source.instance)?;
        let cancellation = ConnectCancellation::new();
        let stop = cancellation.clone().drop_guard();
        let channel = match &self.managed {
            Some(owner) => {
                let deadline = tokio::time::Instant::now() + Duration::from_secs(240);
                Box::pin(owner.connect_assistant_cycle_start(deadline, &cancellation))
                    .await
                    .map_err(SdkError::from_rollover)?
            }
            None => {
                let connector = self.context.onion_connector().await?;
                Box::pin(connector.connect_assistant_cycle_start(&self.profile.0, &cancellation))
                    .await
                    .map_err(RemoteConnectError::from_remote)?
            }
        };
        if channel.coordinator_epoch() != source.instance.coordinator.epoch.get() {
            return Err(SdkError::RemoteCall(
                RemoteCallErrorKind::AssistantCoordinatorChanged,
            ));
        }
        let preview = channel
            .preview(
                &source.instance,
                source.config_revision,
                receipt.remote(),
                &cancellation,
            )
            .await
            .map_err(|error| SdkError::RemoteCall(RemoteCallErrorKind::from_port(error)))?;
        crate::AssistantCycleConfirmation::new(channel, preview, receipt.clone(), stop.disarm())
    }

    /// Look up the retained request after an ambiguous reply, on a fresh
    /// read-only visit to the same selected and enrolled coordinator.
    pub async fn lookup_submit_receipt(
        &self,
        selection: &PersonalUiaSelection,
        receipt: &AssistantSubmitReceipt,
    ) -> crate::Result<AssistantSubmitStatus> {
        let denied = || SdkError::RemoteCall(RemoteCallErrorKind::AuthorityDenied);
        if !selection.receipt_selection().contains(receipt) {
            receipt.purge();
            return Err(denied());
        }
        if !receipt.is_recoverable() {
            return Err(denied());
        }
        let selected = selection.presentation().ok_or_else(denied)?;
        if let Err(error) = self.validate_target(&selected.instance) {
            receipt.purge();
            return Err(error);
        }
        let cancellation = ConnectCancellation::new();
        let _stop = cancellation.clone().drop_guard();
        let result = match &self.managed {
            Some(owner) => {
                let deadline = tokio::time::Instant::now() + Duration::from_secs(240);
                Box::pin(owner.connect_assistant_submit_status(deadline, &cancellation))
                    .await
                    .map_err(SdkError::from_rollover)
            }
            None => {
                let connector = self.context.onion_connector().await?;
                Box::pin(connector.connect_assistant_submit_status(&self.profile.0, &cancellation))
                    .await
                    .map_err(RemoteConnectError::from_remote)
            }
        };
        let channel = match result {
            Ok(channel) => channel,
            Err(error) => {
                if loses_selection(&error) {
                    receipt.purge();
                }
                return Err(error);
            }
        };
        channel
            .lookup_receipt(
                &selected.instance,
                selected.config_revision,
                receipt.remote(),
                &cancellation,
            )
            .await
            .map_err(|error| SdkError::RemoteCall(RemoteCallErrorKind::from_port(error)))
    }

    /// Read one explicitly selected background-work occurrence over a fresh
    /// activity-only Client Onion carrier. The selected enrolled device must
    /// have its own ObserveActivity grant. No presentation, history, Session
    /// or Owner Status Hub method is used as an alternative.
    ///
    /// The request reads existing state once. It neither creates work nor
    /// changes its execution or approval state. Authority refusals retire the
    /// activity reference without withdrawing the other selection capabilities.
    ///
    /// # Errors
    /// Refuses stale selections, changed coordinator epochs, unavailable
    /// activity negotiation, unauthorized devices and inconsistent replies.
    pub async fn read_activity(
        &self,
        selection: &PersonalUiaSelection,
        reference: &AssistantActivityReference,
    ) -> crate::Result<AssistantActivityStatus> {
        let request = reference.request(selection)?;
        let cancellation = ConnectCancellation::new();
        let _stop = cancellation.clone().drop_guard();
        let reply = async {
            self.validate_target(&request.instance)?;
            let channel = match &self.managed {
                Some(owner) => {
                    let deadline = tokio::time::Instant::now() + Duration::from_secs(240);
                    Box::pin(owner.connect_assistant_activity(deadline, &cancellation))
                        .await
                        .map_err(SdkError::from_rollover)?
                }
                None => {
                    let connector = self.context.onion_connector().await?;
                    Box::pin(connector.connect_assistant_activity(&self.profile.0, &cancellation))
                        .await
                        .map_err(RemoteConnectError::from_remote)?
                }
            };
            reference.check_epoch(channel.coordinator_epoch())?;
            channel
                .job_status(request, &cancellation)
                .await
                .map_err(|error| SdkError::RemoteCall(RemoteCallErrorKind::from_port(error)))
        }
        .await;
        match reply {
            Ok(reply) => reference.observe(reply),
            Err(error) => {
                if loses_selection(&error) {
                    reference.retire();
                }
                Err(error)
            }
        }
    }

    /// Resume a retained cycle after explicitly calling
    /// [`Self::reauthorize_same_coordinator`] on the original selection.
    /// This changes only the coordinator epoch. A fresh ObserveActivity read
    /// must confirm continuity with the last result before replacing the
    /// reference. Subsequent reads use [`Self::read_activity`].
    ///
    /// After a client restart, start with the saved authenticated snapshot
    /// and import the [`crate::AssistantCycleConfirmation::export_activity`]
    /// document under its original epoch before reauthorization. The restored
    /// reference has no previous observations. Always require the fresh read.
    /// A configuration change invalidates the reference even if the new
    /// presentation was applied successfully.
    ///
    /// # Errors
    /// Rejects a new selection, changed configuration, stale epoch, authority
    /// refusal or inconsistent reply. A transport interruption leaves the
    /// reference available for another explicit attempt.
    pub async fn resume_activity(
        &self,
        selection: &PersonalUiaSelection,
        reference: &mut AssistantActivityReference,
    ) -> crate::Result<AssistantActivityStatus> {
        let candidate = reference.reselected(selection)?;
        let status = self.read_activity(selection, &candidate).await?;
        *reference = candidate;
        Ok(status)
    }

    /// Observe one approved WorkDriver job on its own read-only visit.
    /// This operation cannot claim, restart, publish or cancel work.
    ///
    /// # Errors
    /// Refuses incompatible peers, a stale selection or epoch, a missing
    /// ObserveActivity grant, and inconsistent or regressing job state.
    pub async fn read_work_driver(
        &self,
        selection: &PersonalUiaSelection,
        reference: &AssistantWorkDriverReference,
    ) -> crate::Result<AssistantWorkDriverStatus> {
        let request = reference.request(selection)?;
        let cancellation = ConnectCancellation::new();
        let _stop = cancellation.clone().drop_guard();
        let reply = async {
            self.validate_target(&request.instance)?;
            let channel = match &self.managed {
                Some(owner) => {
                    let deadline = tokio::time::Instant::now() + Duration::from_secs(240);
                    Box::pin(owner.connect_assistant_work_driver(deadline, &cancellation))
                        .await
                        .map_err(SdkError::from_rollover)?
                }
                None => {
                    let connector = self.context.onion_connector().await?;
                    Box::pin(
                        connector.connect_assistant_work_driver(&self.profile.0, &cancellation),
                    )
                    .await
                    .map_err(RemoteConnectError::from_remote)?
                }
            };
            reference.check_epoch(channel.coordinator_epoch())?;
            channel
                .work_driver_status(request, &cancellation)
                .await
                .map_err(|error| SdkError::RemoteCall(RemoteCallErrorKind::from_port(error)))
        }
        .await;
        match reply {
            Ok(reply) => reference.observe(reply),
            Err(error) => {
                if loses_selection(&error) {
                    reference.retire();
                }
                Err(error)
            }
        }
    }

    /// Resume the exact retained WorkDriver admission after
    /// [`Self::reauthorize_same_coordinator`] on the original selection.
    /// The new read requires its own ObserveActivity grant and preserves
    /// the last accepted job revision, attempt and terminal-state checks.
    ///
    /// # Errors
    /// Refuses a replaced selection, a changed configuration or admission,
    /// a stale epoch, lost authorization and inconsistent job progress.
    pub async fn resume_work_driver(
        &self,
        selection: &PersonalUiaSelection,
        reference: &mut AssistantWorkDriverReference,
    ) -> crate::Result<AssistantWorkDriverStatus> {
        let candidate = reference.reselected(selection)?;
        let status = self.read_work_driver(selection, &candidate).await?;
        *reference = candidate;
        Ok(status)
    }

    /// Refresh the current selection and apply its existing revision rules.
    /// An authorization refusal invalidates the previously selected view.
    pub async fn refresh_selection(
        &self,
        selection: &mut PersonalUiaSelection,
    ) -> crate::Result<PersonalUiaUpdate> {
        let Some(expected) = selection.selected_ref().cloned() else {
            return Ok(PersonalUiaUpdate::Unselected);
        };
        let Some(ticket) = selection.begin_refresh() else {
            return Ok(PersonalUiaUpdate::Superseded);
        };
        match self.presentation(&expected).await {
            Ok(snapshot) => selection
                .refresh(ticket, snapshot)
                .map_err(|_| SdkError::RemoteCall(RemoteCallErrorKind::Protocol)),
            Err(error) => {
                if loses_selection(&error) {
                    selection.clear();
                }
                Err(error)
            }
        }
    }

    /// Reauthorize the selected instance on its same pinned coordinator after
    /// an epoch advance. A move to another coordinator requires rediscovery.
    pub async fn reauthorize_same_coordinator(
        &self,
        selection: &mut PersonalUiaSelection,
    ) -> crate::Result<PersonalUiaUpdate> {
        self.reauthorize_selection(selection, None).await
    }

    /// Explicitly recover one attempted, unconfirmed submit after a restart.
    /// Call this before replacing the original selection. The same pinned
    /// coordinator must reauthorize the unchanged instance and configuration
    /// on the same device and route at a strictly newer epoch.
    ///
    /// Applying the new selection invalidates old handles and their clones.
    /// This one is replaced with a status-only handle before the separate
    /// read. It can never authorize work export. If the read is interrupted,
    /// use [`Self::lookup_submit_receipt`] with the updated handle. Unknown
    /// remains inconclusive. This operation never submits a message.
    ///
    /// # Errors
    /// Refuses unattempted, confirmed, foreign or withdrawn handles, changed
    /// scope, unsupported historical lookup and missing reader authorization.
    pub async fn recover_submit_after_restart(
        &self,
        selection: &mut PersonalUiaSelection,
        receipt: &mut AssistantSubmitReceipt,
    ) -> crate::Result<AssistantSubmitStatus> {
        if !selection.receipt_selection().contains(receipt)
            || !receipt.is_recoverable()
            || receipt.has_owner_work_reference()
        {
            return Err(SdkError::RemoteCall(RemoteCallErrorKind::AuthorityDenied));
        }
        let update = self
            .reauthorize_selection(selection, Some(&mut *receipt))
            .await?;
        if update != PersonalUiaUpdate::Applied {
            return Err(SdkError::RemoteCall(RemoteCallErrorKind::AuthorityDenied));
        }
        self.lookup_submit_receipt(selection, receipt).await
    }

    async fn reauthorize_selection(
        &self,
        selection: &mut PersonalUiaSelection,
        pending: Option<&mut AssistantSubmitReceipt>,
    ) -> crate::Result<PersonalUiaUpdate> {
        let Some(previous) = selection.selected_ref().cloned() else {
            return Ok(PersonalUiaUpdate::Unselected);
        };
        let Some(ticket) = selection.begin_refresh() else {
            return Ok(PersonalUiaUpdate::Superseded);
        };
        let cancellation = ConnectCancellation::new();
        let _stop = cancellation.clone().drop_guard();
        let result = async {
            let channel = self.connect(&previous, &cancellation).await?;
            if channel.coordinator_epoch() <= previous.coordinator.epoch.get() {
                return Err(SdkError::RemoteCall(
                    RemoteCallErrorKind::AssistantCoordinatorChanged,
                ));
            }
            let remote = |error| SdkError::RemoteCall(RemoteCallErrorKind::from_port(error));
            let snapshot = channel
                .reauthorize_same_coordinator(&previous, &cancellation)
                .await
                .map_err(remote)?;
            let rebound = if let Some(saved) = pending.as_deref() {
                // Both conversions check the exact authenticated device and
                // route. No checkpoint leaves this synchronous handover.
                let scope = channel.receipt_recovery_scope().map_err(remote)?;
                let revision = snapshot.config_revision;
                let bytes = saved
                    .remote()
                    .encode_recovery_checkpoint(&previous, revision, scope.binding_digest())
                    .map_err(remote)?;
                let handle = scope
                    .restore_after_reselection(&snapshot.instance, revision, &bytes)
                    .map_err(remote)?;
                if !saved.is_recoverable() {
                    return Err(SdkError::RemoteCall(RemoteCallErrorKind::AuthorityDenied));
                }
                Some(handle)
            } else {
                None
            };
            Ok((snapshot, rebound))
        }
        .await;
        match result {
            Ok((snapshot, rebound)) => {
                let update = selection
                    .apply_reauthorization(ticket, snapshot)
                    .map_err(|_| SdkError::RemoteCall(RemoteCallErrorKind::Protocol))?;
                if update == PersonalUiaUpdate::Applied
                    && let (Some(saved), Some(handle)) = (pending, rebound)
                {
                    *saved = selection
                        .receipt_selection()
                        .track(handle)
                        .map_err(|_| SdkError::RemoteCall(RemoteCallErrorKind::AuthorityDenied))?;
                }
                Ok(update)
            }
            Err(error) => {
                if loses_selection(&error) {
                    selection.clear();
                }
                Err(error)
            }
        }
    }
}

fn loses_selection(error: &SdkError) -> bool {
    match error {
        SdkError::RemoteCall(kind) => matches!(
            kind,
            RemoteCallErrorKind::AuthorityDenied
                | RemoteCallErrorKind::AuthorityRevoked
                | RemoteCallErrorKind::NotFound
        ),
        SdkError::RemoteConnect(failure)
        | SdkError::Rollover(crate::RolloverFailure::Connect(failure)) => matches!(
            failure.kind(),
            RemoteConnectErrorKind::AuthorityDenied
                | RemoteConnectErrorKind::AuthorityRevoked
                | RemoteConnectErrorKind::PinMismatch
        ),
        SdkError::Rollover(crate::RolloverFailure::Scope) => true,
        _ => false,
    }
}
