//! Present and read one exact personal UIA through an authenticated carrier.

use std::{collections::VecDeque, sync::{Arc, Mutex}};

use harw_protocol::{
    PortError, PortFuture,
    uia::{
        AssistantCapability,
        AssistantHistoryMessage, AssistantHistoryPage, AssistantHistoryRequest, AssistantHistoryRole,
        AssistantHistoryToken, AssistantInstanceId, AssistantPresentationSnapshot,
        AssistantSubmitOutcome, AssistantSubmitRequest,
    },
};
use harw_session_host::{
    AssistantHistoryCursor, AssistantHistoryRequest as HostHistoryRequest,
    AssistantHistoryRole as HostHistoryRole, HostConnection, HostError, SessionHost,
};
use harw_session_ws::dispatch::AssistantPresentationPort;
use harw_types::ContentDigest;

use crate::assistant_submission::{Mount, SubmitProofSlot};

const MAX_HISTORY_CURSORS: usize = 2;

pub(super) struct Reader {
    connection: Arc<HostConnection>,
    host: Arc<SessionHost>,
    cursors: Mutex<VecDeque<(AssistantHistoryToken, AssistantHistoryCursor)>>,
    submission: Option<Mount>,
    submit_proof: SubmitProofSlot,
}

impl Reader {
    pub(super) fn new(
        connection: Arc<HostConnection>,
        host: Arc<SessionHost>,
        submission: Option<Mount>,
    ) -> Self {
        Self {
            connection,
            host,
            cursors: Mutex::new(VecDeque::with_capacity(MAX_HISTORY_CURSORS)),
            submission,
            submit_proof: SubmitProofSlot::default(),
        }
    }

    fn resolve_cursor(&self, token: AssistantHistoryToken) -> Result<AssistantHistoryCursor, PortError> {
        self.cursors
            .lock()
            .map_err(|_| unavailable())?
            .iter()
            .find_map(|(id, cursor)| (*id == token).then(|| cursor.clone()))
            .ok_or(PortError::Revoked)
    }

    fn retain_cursor(
        &self,
        token: AssistantHistoryToken,
        cursor: AssistantHistoryCursor,
    ) -> Result<(), PortError> {
        let mut cursors = self.cursors.lock().map_err(|_| unavailable())?;
        if cursors.iter().any(|(current, _)| *current == token) {
            return Err(unavailable());
        }
        // Keep the immediate predecessor so one lost read reply can be retried.
        if cursors.len() == MAX_HISTORY_CURSORS {
            cursors.pop_front();
        }
        cursors.push_back((token, cursor));
        Ok(())
    }
}

impl AssistantPresentationPort for Reader {
    fn presentation(
        &self,
        instance: AssistantInstanceId,
    ) -> PortFuture<'_, AssistantPresentationSnapshot> {
        Box::pin(async move {
            self.connection.read_persistent_uia_presentation(instance).await.map_err(read_error)
        })
    }

    fn history_available(&self) -> bool {
        self.host.persistent_uia_history_available()
    }

    fn history(
        &self,
        request: AssistantHistoryRequest,
        include_submit_proof: bool,
    ) -> PortFuture<'_, AssistantHistoryPage> {
        Box::pin(async move {
            let newest = request.before.is_none();
            let before = request.before.map(|token| self.resolve_cursor(token)).transpose()?;
            let mut page = self.connection.read_persistent_uia_history(HostHistoryRequest {
                instance_id: request.instance_id,
                config_revision: request.config_revision,
                before,
                limit: request.limit,
            }).await.map_err(read_error)?;
            if newest {
                self.submit_proof.invalidate();
            }
            let submit_proof = if newest && include_submit_proof && self.submit_available()
                && let Ok(admitted) = self.connection.admit_persistent_uia(
                    page.instance.key.instance_id.clone(), AssistantCapability::SendMessage,
                ).await
                && admitted.instance() == &page.instance
            {
                self.submit_proof.issue(page.instance.clone(), page.config_revision, page.submit_horizon()).ok()
            } else {
                None
            };
            let messages = std::mem::take(&mut page.messages).into_iter().map(|message| {
                AssistantHistoryMessage {
                    id: message.id,
                    role: match message.role {
                        HostHistoryRole::User => AssistantHistoryRole::User,
                        HostHistoryRole::Assistant => AssistantHistoryRole::Assistant,
                    },
                    text: message.text,
                    truncated: message.truncated,
                }
            }).collect();
            let next = if let Some(cursor) = page.next.take() {
                let mut nonce = [0; 32];
                getrandom::fill(&mut nonce).map_err(|_| unavailable())?;
                let token = AssistantHistoryToken::from_opaque_digest(ContentDigest::of(&nonce));
                self.retain_cursor(token, cursor)?;
                Some(token)
            } else {
                None
            };
            let response = AssistantHistoryPage {
                instance: page.instance.clone(),
                config_revision: page.config_revision,
                messages,
                next,
                submit_proof,
            };
            response.validate().map_err(|_| PortError::Protocol("invalid Assistant history page".into()))?;
            self.connection.revalidate_persistent_uia_history(&page).await.map_err(read_error)?;
            Ok(response)
        })
    }

    fn submit_available(&self) -> bool {
        self.history_available()
            && self.submission.as_ref().is_some_and(|mount| mount.carrier.get().is_some())
    }

    fn submit(&self, request: AssistantSubmitRequest) -> PortFuture<'_, AssistantSubmitOutcome> {
        Box::pin(async move {
            let mount = self.submission.as_ref().filter(|_| self.submit_available())
                .ok_or(PortError::Revoked)?;
            let horizon = self.submit_proof.consume(&request)?;
            // After consumption even an error can represent a partial durable
            // outcome. This path never invokes the composer a second time.
            Ok(mount.port.submit(self.connection.clone(), horizon, request).await
                .unwrap_or(AssistantSubmitOutcome::RefreshRequired))
        })
    }
}

fn read_error(error: HostError) -> PortError {
    match error {
        HostError::NotFound | HostError::Denied(_) => PortError::NotFound,
        HostError::Revoked => PortError::Revoked,
        HostError::Busy(_) => PortError::Busy("Assistant read is busy".into()),
        _ => unavailable(),
    }
}

fn unavailable() -> PortError {
    PortError::Transport("Assistant read unavailable".into())
}
