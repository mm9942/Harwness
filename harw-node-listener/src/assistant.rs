//! Present and read one exact personal UIA through an authenticated carrier.

use std::{collections::VecDeque, sync::{Arc, Mutex}};

use harw_protocol::{
    PortError, PortFuture,
    uia::{
        AssistantHistoryMessage, AssistantHistoryPage, AssistantHistoryRequest, AssistantHistoryRole,
        AssistantHistoryToken, AssistantInstanceId, AssistantPresentationSnapshot,
    },
};
use harw_session_host::{
    AssistantHistoryCursor, AssistantHistoryRequest as HostHistoryRequest,
    AssistantHistoryRole as HostHistoryRole, HostConnection, HostError, SessionHost,
};
use harw_session_ws::dispatch::AssistantPresentationPort;
use harw_types::ContentDigest;

const MAX_HISTORY_CURSORS: usize = 2;

pub(super) struct Reader {
    connection: Arc<HostConnection>,
    host: Arc<SessionHost>,
    cursors: Mutex<VecDeque<(AssistantHistoryToken, AssistantHistoryCursor)>>,
}

impl Reader {
    pub(super) fn new(connection: Arc<HostConnection>, host: Arc<SessionHost>) -> Self {
        Self {
            connection,
            host,
            cursors: Mutex::new(VecDeque::with_capacity(MAX_HISTORY_CURSORS)),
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

    fn history(&self, request: AssistantHistoryRequest) -> PortFuture<'_, AssistantHistoryPage> {
        Box::pin(async move {
            let before = request.before.map(|token| self.resolve_cursor(token)).transpose()?;
            let mut page = self.connection.read_persistent_uia_history(HostHistoryRequest {
                instance_id: request.instance_id,
                config_revision: request.config_revision,
                before,
                limit: request.limit,
            }).await.map_err(read_error)?;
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
            };
            response.validate().map_err(|_| PortError::Protocol("invalid Assistant history page".into()))?;
            self.connection.revalidate_persistent_uia_history(&page).await.map_err(read_error)?;
            Ok(response)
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
