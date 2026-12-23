//! A second enrolled phone of the same Owner. Its own grant allows history
//! and activity, but neither a submission nor a delegation.

use harw_types::ItemId;

use super::*;

pub(super) const PHONE_ID: &str = "cycle-observer";

pub(super) struct Observer {
    client: sdk::AssistantPresentationClient,
    selection: sdk::PersonalUiaSelection,
    grants: PersonalUiaGrantStore,
    device: DeviceId,
    revision: NonZeroU64,
}

pub(super) struct Watch<'a> {
    observer: &'a Observer,
    activity: sdk::AssistantActivityReference,
    pub(super) document: Vec<u8>,
    user: ItemId,
    reply: ItemId,
}

impl Observer {
    // History cursors are local to a single SDK visit. Reconcile a fresh,
    // independently paginated view with A's receipt and complete projection.
    pub(super) async fn read_pair(
        &self,
        expected: &[sdk::AssistantHistoryMessage],
        previous: Option<&sdk::AssistantHistoryCursor>,
    ) -> TestResult<sdk::AssistantHistoryCursor> {
        let history = self.client.open_history(&self.selection).await?;
        if let Some(cursor) = previous {
            assert!(matches!(
                history.page(Some(cursor), NonZeroU16::MIN).await,
                Err(sdk::SdkError::RemoteCall(
                    sdk::RemoteCallErrorKind::AuthorityDenied
                ))
            ));
        }
        let latest = history.page(None, NonZeroU16::MIN).await?;
        let cursor = latest.next.ok_or("B did not receive a page cursor")?;
        let older = history.page(Some(&cursor), NonZeroU16::MIN).await?;
        assert!(older.next.is_none());
        assert_eq!((older.messages.len(), latest.messages.len()), (1, 1));
        let mut rows = older.messages;
        rows.extend(latest.messages);
        assert!(rows.as_slice() == expected);
        Ok(cursor)
    }

    pub(super) async fn open(
        root: &Path,
        owner: &Owner<'_>,
        phone: &TestNode,
        server: &sdk::ConnectionProfile,
    ) -> TestResult<Self> {
        let device = DeviceId::try_from_str(PHONE_ID)?;
        let target = Target::open(owner.home, &device, Some(owner.instance.as_str())).await?;
        let revision = target.apply_fixture_grant(
            Timestamp::now().checked_add(SignedDuration::from_secs(3600))?,
            &[
                AssistantCapability::Discover,
                AssistantCapability::ReadConversation,
                AssistantCapability::ObserveActivity,
            ],
        )?;
        let client = phone_client(root, server, phone, "observer")?;
        let discovery = client.discover(&DiscoveryRequest::default()).await?;
        let [entry] = discovery.entries.as_slice() else {
            return Err("observer did not discover exactly one personal assistant".into());
        };
        assert!(entry.instance.key == target.record().instance);
        assert_eq!(entry.config_revision, target.record().config_revision);
        let mut selection = sdk::PersonalUiaSelection::default();
        selection.select(client.presentation(&entry.instance).await?)?;
        let grants = PersonalUiaGrantStore::from_directory(
            open_private(&target.instance_dir().join("grants"))?,
            entry.instance.clone(),
            Arc::new(Registry::open(target.remote_dir().to_owned())?),
        )?;
        Ok(Self {
            client,
            selection,
            grants,
            device,
            revision,
        })
    }

    pub(super) async fn refuse_preview(
        &self,
        origin: &sdk::PersonalUiaSelection,
        receipt: &sdk::AssistantSubmitReceipt,
    ) -> TestResult {
        // A foreign selection fails locally. Even presented with the original
        // selection, this client authenticates as the second phone at HELLO.
        assert!(matches!(
            self.client.preview_cycle(&self.selection, receipt).await,
            Err(sdk::SdkError::RemoteCall(
                sdk::RemoteCallErrorKind::AuthorityDenied
            ))
        ));
        assert!(matches!(
            self.client.preview_cycle(origin, receipt).await,
            Err(sdk::SdkError::RemoteConnect(error))
                if error.stage() == sdk::RemoteConnectStage::SessionHello
                    && error.kind() == sdk::RemoteConnectErrorKind::AuthorityDenied
        ));
        assert!(receipt.has_owner_work_reference());
        Ok(())
    }

    pub(super) fn watch(
        &self,
        document: Vec<u8>,
        user: ItemId,
        reply: ItemId,
    ) -> TestResult<Watch<'_>> {
        Ok(Watch {
            observer: self,
            activity: self.selection.import_activity(&document)?,
            document,
            user,
            reply,
        })
    }
}

impl Watch<'_> {
    pub(super) async fn refuse_receipt(
        &self,
        origin: &sdk::PersonalUiaSelection,
        receipt: &sdk::AssistantSubmitReceipt,
    ) -> TestResult {
        // Borrow the matching selection so the SDK actually authenticates
        // the second phone. Its receipt source differs, so no query goes out.
        if !receipt.is_recoverable() || !receipt.has_owner_work_reference() {
            return Err("receipt was already retired before observer lookup".into());
        }
        let lookup = self
            .observer
            .client
            .lookup_submit_receipt(origin, receipt)
            .await;
        if !matches!(
            lookup,
            Err(sdk::SdkError::RemoteCall(
                sdk::RemoteCallErrorKind::AuthorityDenied
            ))
        ) {
            return Err("observer receipt lookup did not report authority denial".into());
        }
        if receipt.is_recoverable() || receipt.export_owner_work_reference().is_ok() {
            return Err("foreign receipt remained usable".into());
        }
        Ok(())
    }

    async fn conversation(&self) -> TestResult {
        let phone = self.observer;
        let mut chat = phone.client.open_conversation(&phone.selection).await?;
        let newest = chat.page(None, NonZeroU16::MIN).await?;
        if newest.can_submit
            || chat.can_submit()
            || !matches!(
                chat.prepare_submit(OBJECTIVE),
                Err(sdk::AssistantSubmissionError::HistoryRequired)
            )
        {
            return Err("observer conversation did not enforce read-only access".into());
        }
        let [reply] = newest.history.messages.as_slice() else {
            return Err("observer missing the original reply".into());
        };
        if reply.id != self.reply
            || reply.role != AssistantHistoryRole::Assistant
            || reply.text != MODEL_REPLY
        {
            return Err("observer received a different reply".into());
        }
        let cursor = newest
            .history
            .next
            .ok_or("observer missing the older page")?;
        let older = chat.page(Some(&cursor), NonZeroU16::MIN).await?;
        let [question] = older.history.messages.as_slice() else {
            return Err("observer missing the original question".into());
        };
        if older.can_submit
            || older.history.next.is_some()
            || question.id != self.user
            || question.role != AssistantHistoryRole::User
            || question.text != OBJECTIVE
        {
            return Err("observer received an unexpected older page".into());
        }
        Ok(())
    }

    async fn status(&self) -> TestResult<sdk::AssistantActivityStatus> {
        let phone = self.observer;
        Ok(phone
            .client
            .read_activity(&phone.selection, &self.activity)
            .await?)
    }

    pub(super) async fn running(&self) -> TestResult<sdk::AssistantActivityStatus> {
        // A device has two Assistant slots. Allow the receipt visit to
        // close while the two phones read their activity in parallel.
        let status = self.status().await?;
        self.conversation().await?;
        Ok(status)
    }

    pub(super) async fn finish_and_revoke(&self) -> TestResult<sdk::AssistantActivityStatus> {
        let terminal = self.status().await?;
        assert_eq!(terminal.state, sdk::AssistantActivityState::Completed);
        let phone = self.observer;
        let history = phone.client.open_history(&phone.selection).await?;
        let newest = history.page(None, NonZeroU16::MIN).await?;
        let [reply] = newest.messages.as_slice() else {
            return Err("observer lost the original reply after completion".into());
        };
        assert_eq!(reply.id, self.reply);
        assert_eq!(reply.text, MODEL_REPLY);
        let cursor = newest.next.ok_or("missing live observer cursor")?;
        assert!(phone.grants.revoke(&phone.device, phone.revision)? > phone.revision);
        // Neither the already-open cursor nor the previously valid activity
        // reference can authorize a read after revoking this device's grant.
        use sdk::RemoteCallErrorKind::{AuthorityRevoked, NotFound};
        assert!(matches!(
            history.page(Some(&cursor), NonZeroU16::MIN).await,
            Err(sdk::SdkError::RemoteCall(AuthorityRevoked | NotFound))
        ));
        drop(history);
        assert!(matches!(
            phone
                .client
                .read_activity(&phone.selection, &self.activity)
                .await,
            Err(sdk::SdkError::RemoteCall(AuthorityRevoked | NotFound))
        ));
        Ok(terminal)
    }
}
