use std::{num::NonZeroU64, path::Path, sync::Arc};

use harw_core::cancel::CancelToken;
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
use harw_runtime::{ModelSource, PersonalUiaComposer, SecretResolver};
use harw_session_host::{
    AssistantSubmitHorizon, HostConnection,
    uia_catalog::{PersonalUiaCatalog, PersonalUiaRecord},
};
use harw_types::ItemId;
use tokio::sync::Mutex;

use crate::{personal_uia_memory::RecallDirectory, personal_uia_recall::ProcessorRoutePolicy};

const HISTORY_BYTES: NonZeroU64 = NonZeroU64::new(16 * 1024 * 1024).unwrap();

// Capture the fixture's optional observer only while mounting this server.
// WebSocket upgrades run in new tasks and cannot inherit an outer HTTP scope.
#[cfg(test)]
type DispatchSlot = Arc<std::sync::Mutex<Option<Arc<dyn Fn() + Send + Sync>>>>;

#[cfg(test)]
tokio::task_local! {
    static TEST_DISPATCH: DispatchSlot;
}

#[cfg(test)]
impl super::MountedServices {
    pub(in crate::session_serve_remote) async fn with_test_dispatch<F: std::future::Future>(
        slot: DispatchSlot,
        mount: F,
    ) -> F::Output {
        TEST_DISPATCH.scope(slot, mount).await
    }
}

pub(super) struct Submission {
    #[cfg(test)]
    dispatch: Option<DispatchSlot>,
    composer: Mutex<PersonalUiaComposer>,
    catalog: Arc<PersonalUiaCatalog>,
    record: PersonalUiaRecord,
    recall_directory: RecallDirectory,
    processor: Arc<ProcessorRoutePolicy>,
    follow: Option<super::follow::RouteGuard>,
}

impl Submission {
    pub(super) fn ready(&self, revision: NonZeroU64) -> bool {
        self.record.is_active()
            && self.record.config_revision == revision
            && self
                .follow
                .as_ref()
                .is_none_or(|guard| guard.current(&self.record))
    }

    pub(super) fn current(&self, record: &PersonalUiaRecord) -> bool {
        &self.record == record && self.ready(record.config_revision)
    }

    pub(super) fn still_mounted(&self) -> bool {
        self.ready(self.record.config_revision)
            && self
                .catalog
                .read(&self.record.instance)
                .is_ok_and(|record| record.as_ref() == Some(&self.record))
    }

    pub(super) fn destination_current(&self) -> bool {
        self.follow.as_ref().is_none_or(|guard| {
            self.processor
                .load()
                .is_ok_and(|config| guard.matches(&self.record, &config))
        })
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn open(
        home: &Path,
        profile: &Path,
        config: &harw_config::ResolvedConfig,
        catalog: Arc<PersonalUiaCatalog>,
        instance: &AssistantInstanceRef,
        record: &PersonalUiaRecord,
        recall_directory: RecallDirectory,
        follow: Option<super::follow::RouteGuard>,
    ) -> Result<Option<Self>, String> {
        if !record.is_active() || record.profile_policy.is_some() != follow.is_some() {
            return Err("Personal UIA profile binding is unavailable".into());
        }
        let Some(route) = &record.model_route else {
            return Ok(None);
        };
        let resolver =
            crate::secret_store::open_personal_uia_secret_resolver(home, config, &route.provider)?
                .map(|resolver| Arc::new(resolver) as Arc<dyn SecretResolver + Send + Sync>);
        let processor = Arc::new(
            ProcessorRoutePolicy::new(home, profile)
                .map_err(|_| "Personal UIA processor profile is unavailable")?,
        );
        let composer = build_personal_uia_composer(
            instance,
            record,
            processor.spec().clone(),
            ModelSource::Configured,
            resolver,
        )
        .map_err(|error| error.to_string())?;
        if follow.is_some() {
            let approved = harw_runtime::personal_recall::processor_route_for_config(
                config,
                &route.provider,
                &route.model,
                record.config_revision,
            )
            .map_err(|_| "Personal UIA profile destination is unavailable")?;
            if composer.recall_processor_route() != Some(approved.as_str()) {
                return Err("Personal UIA profile destination changed during setup".into());
            }
        }
        Ok(Some(Self {
            #[cfg(test)]
            dispatch: TEST_DISPATCH.try_with(Arc::clone).ok(),
            composer: Mutex::new(composer),
            catalog,
            record: record.clone(),
            recall_directory,
            processor,
            follow,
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
            if self.follow.is_some() && !self.ready(request.config_revision) {
                return Ok(AssistantSubmitOutcome::RefreshRequired);
            }
            let horizon = if let Some(guard) = self.follow.clone() {
                horizon.restrict(move || guard.inputs_current())
            } else {
                horizon
            };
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
            let purpose = crate::personal_uia_persona::checked_purpose(&request.text)
                .ok_or_else(|| PortError::Protocol("invalid personal UIA purpose".into()))?;
            let message = PersonalForegroundMessage {
                expected_head,
                purpose,
                client_message_id: ItemId::try_from_str(request.request_id)
                    .map_err(|_| PortError::Protocol("invalid personal UIA message ID".into()))?,
                text: request.text,
            };
            let preference = crate::personal_uia_persona::learning::Signal::parse(
                &message.text,
                &message.client_message_id,
            );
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
                Some(input) => {
                    let processor = Arc::clone(&self.processor);
                    Some(
                        tokio::task::spawn_blocking(move || input.open(processor))
                            .await
                            .map_err(|_| {
                                PortError::Denied("personal recall unavailable".into())
                            })??,
                    )
                }
                None => None,
            };
            let persona = match persona {
                Some(input) => {
                    let processor = Arc::clone(&self.processor);
                    Some(
                        tokio::task::spawn_blocking(move || input.open_persona(processor))
                            .await
                            .map_err(|_| {
                                PortError::Denied("personal persona disclosure unavailable".into())
                            })??,
                    )
                }
                None => None,
            };
            // Keep the full turn loop out of the nested task-local admission
            // futures. Poll it on this task so every dispatch check still runs.
            let turn = Box::pin(compose_personal_message_with_horizon_and_disclosure(
                &mut composer,
                Arc::clone(&connection),
                horizon,
                message,
                HISTORY_BYTES,
                CancelToken::new(),
                PersonalForegroundDisclosure { recall, persona },
            ));
            #[cfg(test)]
            let turn = async {
                let probe = self
                    .dispatch
                    .as_ref()
                    .and_then(|slot| slot.lock().ok()?.take());
                if let Some(probe) = probe {
                    harw_provider_http::ExactRequestAdmission::with_scope(
                        move || {
                            probe();
                            true // Only the inner production checks can refuse the send.
                        },
                        turn,
                    )
                    .await
                } else {
                    turn.await
                }
            };
            let result = if let Some(guard) = self.follow.clone() {
                let processor = Arc::clone(&self.processor);
                let record = self.record.clone();
                harw_provider_http::ExactRequestAdmission::with_scope(
                    move || {
                        processor
                            .load()
                            .is_ok_and(|config| guard.matches(&record, &config))
                    },
                    turn,
                )
                .await
            } else {
                turn.await
            };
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
            if !self.ready(request.config_revision) {
                return Ok(AssistantSubmitOutcome::RefreshRequired);
            }
            drop(composer);
            Ok(match result {
                Ok(Some(receipt)) => {
                    if let Some(preference) = preference {
                        preference
                            .after_commit(
                                self.processor.spec().home.clone(),
                                admission.clone(),
                                request.config_revision,
                                receipt.user_message.clone(),
                                receipt.assistant_message.clone(),
                            )
                            .await;
                        connection.revalidate_persistent_uia(&admission).await?;
                    }
                    AssistantSubmitOutcome::Completed {
                        user_message: receipt.user_message,
                        assistant_message: receipt.assistant_message,
                    }
                }
                _ => AssistantSubmitOutcome::RefreshRequired,
            })
        })
    }
}
