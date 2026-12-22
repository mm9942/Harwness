//! Explicit owner-shared handoff. No local paths, command lines or credentials
//! cross the bridge. A missing handoff and a handoff without checks differ.
use super::{MobilePersonalUiaSettingsStatus as Status, MobilePersonalUiaVisit};

#[derive(uniffi::Record)]
pub struct MobilePersonalUiaSetup {
    pub status: Status,
    pub grant_revision: Option<u64>,
    pub valid_for_millis: u64,
    pub checked_at: Option<String>,
    pub expires_at: Option<String>,
    pub handed_off_at: Option<String>,
    pub health: Option<MobilePersonalUiaSetupHealth>,
    pub proposal: Option<MobilePersonalUiaSetupProposal>,
}

/// A comparison for a local operator. The enclosing view expires at the
/// earlier of the grant and proposal deadlines. There is no apply handle.
#[derive(uniffi::Record)]
pub struct MobilePersonalUiaSetupProposal {
    pub definition_id: String,
    pub config_revision: u64,
    pub review_key: String,
    pub replaces_selection: bool,
    pub personal_context_on_next_start: bool,
}

#[derive(uniffi::Record)]
pub struct MobilePersonalUiaSetupHealth {
    pub observed_at: String,
    pub local_configuration_valid: bool,
    pub auth_file_private: bool,
    pub local_storage_ready: bool,
    pub configured_model_available: bool,
    pub configured_uia_installed: bool,
}

#[uniffi::export]
impl MobilePersonalUiaVisit {
    pub async fn setup(&self) -> MobilePersonalUiaSetup {
        #[cfg(feature = "onion")]
        let status = match self
            .exchange_setup(
                harw_protocol::uia::AssistantSetupRequest {
                    instance: self.reader.expected.clone(),
                    definition: self.definition.clone(),
                    config_revision: self.config_revision,
                    // The single-use setup transport omits the field unless
                    // this exact connection acknowledged the extension.
                    include_proposal: true,
                },
                false,
            )
            .await
        {
            Err(status) => status,
            Ok(reply) => {
                let proposal =
                    reply
                        .handoff
                        .as_ref()
                        .and_then(|item| item.proposal)
                        .map(|proposal| {
                            let harw_protocol::uia::AssistantSetupProposal::SelectUia {
                                replaces_selection,
                                personal_context_on_next_start,
                                ..
                            } = proposal;
                            MobilePersonalUiaSetupProposal {
                                definition_id: reply.definition.id.clone(),
                                config_revision: reply.config_revision.get(),
                                review_key: proposal.review_key(),
                                replaces_selection,
                                personal_context_on_next_start,
                            }
                        });
                return MobilePersonalUiaSetup {
                    status: Status::Ready,
                    proposal,
                    grant_revision: Some(reply.grant_revision.get()),
                    valid_for_millis: super::valid_interval(reply.checked_at, reply.expires_at),
                    checked_at: Some(reply.checked_at.to_string()),
                    expires_at: Some(reply.expires_at.to_string()),
                    handed_off_at: reply
                        .handoff
                        .as_ref()
                        .map(|item| item.handed_off_at.to_string()),
                    health: reply.handoff.and_then(|item| item.health).map(|value| {
                        MobilePersonalUiaSetupHealth {
                            observed_at: value.observed_at.to_string(),
                            local_configuration_valid: value.local_configuration_valid,
                            auth_file_private: value.auth_file_private,
                            local_storage_ready: value.local_storage_ready,
                            configured_model_available: value.configured_model_available,
                            configured_uia_installed: value.configured_uia_installed,
                        }
                    }),
                };
            }
        };
        #[cfg(not(feature = "onion"))]
        let status = Status::Unsupported;
        MobilePersonalUiaSetup {
            status,
            grant_revision: None,
            valid_for_millis: 0,
            checked_at: None,
            expires_at: None,
            handed_off_at: None,
            health: None,
            proposal: None,
        }
    }
}
