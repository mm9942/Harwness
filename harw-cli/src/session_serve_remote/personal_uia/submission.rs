use std::{num::NonZeroU64, path::Path, sync::Arc};

use harw_core::{cancel::CancelToken, turn_loop::PersonalTurnPurpose};
use harw_local_host::{
    build_personal_uia_composer,
    personal_uia::{
        PersonalForegroundDisclosure, PersonalForegroundMessage,
        compose_personal_message_with_horizon_and_disclosure,
    },
};
use harw_node_listener::PersonalUiaSubmitPort;
use harw_protocol::{
    PortError, PortFuture,
    uia::{
        AssistantCapability, AssistantInstanceRef, AssistantSubmitOutcome, AssistantSubmitRequest,
    },
};
use harw_runtime::{EntryKind, ModelSource, PersonalUiaComposer, SecretResolver};
use harw_session_host::{
    AssistantSubmitHorizon, HostConnection,
    uia_catalog::{PersonalUiaCatalog, PersonalUiaRecord},
};
use harw_types::{IngressSurface, ItemId, PermissionTier, Principal, PrincipalKind};
use tokio::sync::Mutex;

use crate::personal_uia_memory::RecallDirectory;

const HISTORY_BYTES: NonZeroU64 = NonZeroU64::new(16 * 1024 * 1024).unwrap();

pub(super) struct Submission {
    composer: Mutex<PersonalUiaComposer>,
    catalog: Arc<PersonalUiaCatalog>,
    record: PersonalUiaRecord,
    recall_directory: RecallDirectory,
}

impl Submission {
    pub(super) fn open(
        home: &Path,
        profile: &Path,
        config: &harw_config::ResolvedConfig,
        catalog: Arc<PersonalUiaCatalog>,
        instance: &AssistantInstanceRef,
        record: &PersonalUiaRecord,
        recall_directory: RecallDirectory,
    ) -> Result<Option<Self>, String> {
        let Some(route) = &record.model_route else {
            return Ok(None);
        };
        let resolver =
            crate::secret_store::open_personal_uia_secret_resolver(home, config, &route.provider)?
                .map(|resolver| Arc::new(resolver) as Arc<dyn SecretResolver + Send + Sync>);
        let principal = Principal::trusted_ingress(
            PrincipalKind::Operation,
            "personal-uia-coordinator",
            IngressSurface::Gateway,
            PermissionTier::Observer,
        );
        let mut spec =
            crate::runtime_entry::runtime_spec(EntryKind::OneShot, home, profile, principal);
        // The instance pins its installed definition independently of the CLI binary.
        spec.embedded = None;
        let composer =
            build_personal_uia_composer(instance, record, spec, ModelSource::Configured, resolver)
                .map_err(|error| error.to_string())?;
        Ok(Some(Self {
            composer: Mutex::new(composer),
            catalog,
            record: record.clone(),
            recall_directory,
        }))
    }
}

impl PersonalUiaSubmitPort for Submission {
    fn submit(
        &self,
        connection: Arc<HostConnection>,
        horizon: AssistantSubmitHorizon,
        request: AssistantSubmitRequest,
    ) -> PortFuture<'_, AssistantSubmitOutcome> {
        Box::pin(async move {
            let admission = connection
                .admit_persistent_uia(request.instance_id, AssistantCapability::SendMessage)
                .await?;
            let expected_head = connection
                .resolve_persistent_uia_submit_horizon(&horizon)
                .await?;
            let mut composer = self
                .composer
                .try_lock()
                .map_err(|_| PortError::Busy("personal UIA already composing".into()))?;
            let binding = composer.binding();
            if binding.instance != *admission.instance()
                || binding.config_revision != request.config_revision
            {
                return Err(PortError::Revoked);
            }
            let message = PersonalForegroundMessage {
                expected_head,
                purpose: PersonalTurnPurpose::Converse,
                client_message_id: ItemId::try_from_str(request.request_id)
                    .map_err(|_| PortError::Protocol("invalid personal UIA message ID".into()))?,
                text: request.text,
            };
            let recall = crate::personal_uia_recall::for_message(
                &self.recall_directory,
                &self.record,
                &composer,
                &connection,
                &admission,
                &message,
            )?;
            let persona = crate::personal_uia_recall::for_persona(
                &self.recall_directory,
                &self.record,
                &composer,
                &connection,
                &admission,
                &message,
            )?;
            // End all borrows of the non-Sync composer before blocking I/O.
            let recall = match recall {
                Some(input) => Some(
                    tokio::task::spawn_blocking(move || input.open())
                        .await
                        .map_err(|_| PortError::Denied("personal recall unavailable".into()))??,
                ),
                None => None,
            };
            let persona = match persona {
                Some(input) => Some(tokio::task::spawn_blocking(move || input.open_persona())
                    .await.map_err(|_| PortError::Denied("personal persona disclosure unavailable".into()))??),
                None => None,
            };
            let result = compose_personal_message_with_horizon_and_disclosure(
                &mut composer,
                Arc::clone(&connection),
                horizon,
                message,
                HISTORY_BYTES,
                CancelToken::new(),
                PersonalForegroundDisclosure { recall, persona },
            )
            .await;
            let catalog = Arc::clone(&self.catalog);
            let instance = admission.instance().clone();
            let current =
                tokio::task::spawn_blocking(move || catalog.read_for_coordinator(&instance))
                    .await
                    .map_err(|_| {
                        PortError::Transport("personal UIA config could not be verified".into())
                    })??;
            if current.as_ref() != Some(&self.record) {
                return Err(PortError::Revoked);
            }
            connection.revalidate_persistent_uia(&admission).await?;
            Ok(match result {
                Ok(Some(receipt)) => AssistantSubmitOutcome::Completed {
                    user_message: receipt.user_message,
                    assistant_message: receipt.assistant_message,
                },
                _ => AssistantSubmitOutcome::RefreshRequired,
            })
        })
    }
}
