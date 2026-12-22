use std::{num::NonZeroU64, path::Path, sync::Arc};

use harw_core::{
    CoreError, CoreResult, ModelError, TurnOutcome, cancel::CancelToken,
    turn_loop::PersonalTurnPurpose,
};
use harw_local_host::{
    build_personal_uia_composer,
    personal_uia::{
        PersonalForegroundDisclosure, PersonalForegroundMessage, PersonalForegroundOutcome,
        compose_personal_turn,
    },
};
use harw_protocol::{
    PortError,
    uia::{AssistantInstanceRef, AssistantProviderError},
};
use harw_runtime::{ModelSource, PersonalUiaComposer, SecretResolver};
use harw_session_host::{
    AssistantAdmission, AssistantSubmitHorizon, HostConnection,
    uia_catalog::{PersonalUiaCatalog, PersonalUiaRecord},
};
use harw_types::ItemId;
use tokio::sync::Mutex;

use super::live::{self, TurnEnd};
use crate::{personal_uia_memory::RecallDirectory, personal_uia_recall::ProcessorRoutePolicy};

const HISTORY_BYTES: NonZeroU64 = NonZeroU64::new(64 * 1024 * 1024).unwrap();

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
    pub(super) catalog: Arc<PersonalUiaCatalog>,
    pub(super) record: PersonalUiaRecord,
    pub(super) recall_directory: RecallDirectory,
    pub(super) processor: Arc<ProcessorRoutePolicy>,
    pub(super) dod_watch: Option<harw_runtime::dod_watch::DodOwnerHandle>,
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

    /// Whether the owner's policy lets a message teach a preference.
    fn captures_memory(&self) -> bool {
        crate::personal_uia_policy::current(&self.catalog, &self.record).captures_memory()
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
        dod_watch: Option<harw_runtime::dod_watch::DodOwnerHandle>,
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
            dod_watch,
            follow,
        }))
    }
}

/// One message with the choices of its submit version.
pub(super) struct Message {
    pub(super) request_id: String,
    pub(super) text: String,
    pub(super) config_revision: NonZeroU64,
    pub(super) purpose: PersonalTurnPurpose,
    /// Whether the message may teach a preference and start follow-ups.
    pub(super) learn: bool,
}

impl Submission {
    /// Compose the one running turn of this conversation. The caller has
    /// admitted the sender. After an error the outcome is uncertain, so the
    /// message must never be submitted again.
    pub(super) async fn compose(
        &self,
        connection: Arc<HostConnection>,
        admission: AssistantAdmission,
        horizon: AssistantSubmitHorizon,
        turn: live::Turn,
        message: Message,
        cancel: CancelToken,
    ) -> Result<TurnEnd, PortError> {
        // `turn` stays a parameter: an early return releases the composer
        // before the next message can start.
        let Message {
            request_id,
            text,
            config_revision,
            purpose,
            learn,
        } = message;
        if self.follow.is_some() && !self.ready(config_revision) {
            let end = if cancel.is_cancelled() {
                TurnEnd::Stopped { user_message: None }
            } else {
                TurnEnd::RefreshRequired
            };
            turn.finish(end.clone());
            return Ok(end);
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
        if binding.instance != *admission.instance() || binding.config_revision != config_revision {
            return Err(PortError::Revoked);
        }
        let message = PersonalForegroundMessage {
            expected_head,
            purpose,
            client_message_id: ItemId::try_from_str(request_id)
                .map_err(|_| PortError::Protocol("invalid personal UIA message ID".into()))?,
            text,
        };
        // An unreadable policy captures nothing, and the turn goes on.
        let preference = (learn && self.captures_memory())
            .then(|| {
                crate::personal_uia_persona::learning::Signal::parse(
                    &message.text,
                    &message.client_message_id,
                )
            })
            .flatten();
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
        let directory = self.recall_directory.clone();
        let record = self.record.clone();
        let snapshot = tokio::task::spawn_blocking(move || directory.current_persona(&record).ok())
            .await
            .ok()
            .flatten();
        // An unreadable Persona leaves an ordinary turn neutral and nameless,
        // because the owner may have changed the name. Replace the name on
        // every submission so that no earlier one remains.
        let name = snapshot
            .as_ref()
            .and_then(|snapshot| composer.display_name(&snapshot.fields))
            .map(str::to_owned);
        composer.name_next_turn(name.as_deref());
        let turn_persona = snapshot.and_then(|snapshot| {
            crate::personal_uia_recall::TurnPersona::read(&composer, message.purpose, snapshot)
        });
        let standing = crate::personal_uia_recall::for_standing(
            &self.recall_directory,
            &self.record,
            &composer,
            &connection,
            &admission,
            &message,
        );
        let sections = super::turn::prepare(self, &composer, &connection, &admission, &message);
        let follow_ups = if learn {
            super::turn::listen(self, &message)
        } else {
            Vec::new()
        };
        // End all borrows of the non-Sync composer before blocking I/O.
        let recall = match recall {
            Some(input) => {
                let processor = Arc::clone(&self.processor);
                Some(
                    tokio::task::spawn_blocking(move || input.open(processor))
                        .await
                        .map_err(|_| PortError::Denied("personal recall unavailable".into()))??,
                )
            }
            None => None,
        };
        // Only an explicit directive requires the Persona. Without one, a
        // missing standing approval leaves the turn neutral.
        let directed = persona.is_some();
        let persona = match turn_persona {
            Some(current) => {
                let processor = Arc::clone(&self.processor);
                tokio::task::spawn_blocking(move || {
                    crate::personal_uia_recall::approved_persona(
                        persona, standing, current, processor,
                    )
                })
                .await
                .ok()
                .flatten()
            }
            None => None,
        };
        if directed && persona.is_none() {
            return Err(PortError::Denied(
                "personal persona disclosure unavailable".into(),
            ));
        }
        let data = super::turn::open(sections).await?;
        // Stopped during preparation: nothing was sent or stored.
        if cancel.is_cancelled() {
            drop(composer);
            let end = TurnEnd::Stopped { user_message: None };
            turn.finish(end.clone());
            return Ok(end);
        }
        composer.stream_next_turn(Some(turn.opener()));
        // The user's message is durable before the model call. A stop keeps
        // it in the transcript and only leaves out the reply.
        //
        // Keep the full turn loop out of the nested task-local admission
        // futures. Poll it on this task so every dispatch check still runs.
        let reply = Box::pin(compose_personal_turn(
            &mut composer,
            Arc::clone(&connection),
            horizon,
            message,
            HISTORY_BYTES,
            cancel.clone(),
            PersonalForegroundDisclosure {
                recall,
                persona,
                data,
            },
        ));
        #[cfg(test)]
        let reply = async {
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
                    reply,
                )
                .await
            } else {
                reply.await
            }
        };
        let outcome = if let Some(guard) = self.follow.clone() {
            let processor = Arc::clone(&self.processor);
            let record = self.record.clone();
            harw_provider_http::ExactRequestAdmission::with_scope(
                move || {
                    processor
                        .load()
                        .is_ok_and(|config| guard.matches(&record, &config))
                },
                reply,
            )
            .await
        } else {
            reply.await
        };
        let catalog = Arc::clone(&self.catalog);
        let instance = admission.instance().clone();
        let current = tokio::task::spawn_blocking(move || catalog.read_for_coordinator(&instance))
            .await
            .map_err(|_| {
                PortError::Transport("personal UIA config could not be verified".into())
            })??;
        if current.as_ref() != Some(&self.record) {
            return Err(PortError::Revoked);
        }
        connection.revalidate_persistent_uia(&admission).await?;
        let end = match outcome {
            // A stored reply that is withheld here, or stored without its
            // receipt, must not confirm a stop. The client reloads the history.
            PersonalForegroundOutcome::Completed(receipt) if self.ready(config_revision) => {
                TurnEnd::Committed {
                    user_message: receipt.user_message,
                    assistant_message: receipt.assistant_message,
                }
            }
            PersonalForegroundOutcome::Completed(_) | PersonalForegroundOutcome::Uncertain(_) => {
                TurnEnd::RefreshRequired
            }
            PersonalForegroundOutcome::Unanswered { user_message, end } => unanswered(
                self.record
                    .model_route
                    .as_ref()
                    .map(|route| route.provider.as_str()),
                user_message,
                end,
                cancel.is_cancelled(),
            ),
        };
        drop(composer);
        // From here on readers see the end and the next message can start.
        turn.finish(end.clone());
        if let TurnEnd::Committed {
            user_message,
            assistant_message,
        } = &end
            && (preference.is_some() || !follow_ups.is_empty())
        {
            let committed = super::turn::Committed {
                home: self.processor.spec().home.clone(),
                admission: admission.clone(),
                config_revision,
                user_message: user_message.clone(),
                assistant_message: assistant_message.clone(),
            };
            if let Some(preference) = preference {
                preference
                    .after_commit(
                        committed.home.clone(),
                        committed.admission.clone(),
                        committed.config_revision,
                        committed.user_message.clone(),
                        committed.assistant_message.clone(),
                    )
                    .await;
            }
            super::turn::after_commit(follow_ups, committed).await;
            connection.revalidate_persistent_uia(&admission).await?;
        }
        Ok(end)
    }
}

/// Name the end of a turn that certainly stored no reply. Everything that is
/// not the provider's own answer stays inconclusive.
fn unanswered(
    provider: Option<&str>,
    user_message: Option<ItemId>,
    end: CoreResult<TurnOutcome>,
    cancelled: bool,
) -> TurnEnd {
    let (status, retry_after_secs, message) = match end {
        Ok(TurnOutcome::Cancelled { .. }) | Err(CoreError::Model(ModelError::Cancelled))
            if cancelled =>
        {
            return TurnEnd::Stopped { user_message };
        }
        Ok(TurnOutcome::Refused { detail }) => (None, None, detail),
        Ok(_) => (None, None, None),
        Err(CoreError::Model(error)) => provider_answer(error),
        Err(_) => return TurnEnd::RefreshRequired,
    };
    provider
        .and_then(|provider| {
            AssistantProviderError::new(
                provider.to_owned(),
                status,
                retry_after_secs,
                message.as_deref(),
            )
            .ok()
        })
        .map_or(TurnEnd::RefreshRequired, |error| TurnEnd::Failed {
            user_message,
            error,
        })
}

/// Status, retry time and text the provider itself gave. Credential, timeout,
/// transport and local errors keep their text on this host.
fn provider_answer(error: ModelError) -> (Option<u16>, Option<u64>, Option<String>) {
    match error {
        ModelError::RateLimited {
            retry_after_secs,
            message,
        } => (Some(429), Some(retry_after_secs), Some(message)),
        ModelError::Transient {
            status: Some(status),
            retry_after_secs,
            message,
        } => (Some(status), retry_after_secs, Some(message)),
        ModelError::QuotaExceeded { message }
        | ModelError::ContextLength { message }
        | ModelError::RequestFailed(message) => (None, None, Some(message)),
        ModelError::Refusal { detail } => (None, None, detail),
        _ => (None, None, None),
    }
}

#[cfg(test)]
mod tests {
    use harw_core::cancel::CancelReason;

    use super::*;

    fn failed(error: ModelError) -> Option<AssistantProviderError> {
        match unanswered(
            Some("fixture"),
            Some(ItemId::from_str("user-1")),
            Err(CoreError::Model(error)),
            false,
        ) {
            TurnEnd::Failed {
                user_message: Some(_),
                error,
            } => Some(error),
            _ => None,
        }
    }

    #[test]
    fn a_provider_answer_is_named_without_private_text() {
        let text = || "limit reached".to_owned();
        let limited = failed(ModelError::RateLimited {
            retry_after_secs: 0,
            message: text(),
        });
        assert!(limited.is_some_and(|error| {
            error.provider == "fixture"
                && error.status == Some(429)
                && error.retry_after_secs == Some(0)
                && error.message.as_deref() == Some("limit reached")
        }));
        let overloaded = failed(ModelError::Transient {
            status: Some(529),
            retry_after_secs: None,
            message: text(),
        });
        assert!(overloaded.is_some_and(|error| {
            error.status == Some(529) && error.retry_after_secs.is_none() && error.message.is_some()
        }));
        for private in [
            ModelError::Auth { message: text() },
            ModelError::Timeout { message: text() },
            ModelError::Truncated { message: text() },
            ModelError::Transient {
                status: None,
                retry_after_secs: None,
                message: text(),
            },
            ModelError::EmptyResponse,
        ] {
            assert!(failed(private).is_some_and(|error| {
                error.status.is_none()
                    && error.retry_after_secs.is_none()
                    && error.message.is_none()
            }));
        }
    }

    #[test]
    fn only_a_requested_stop_is_confirmed_and_other_errors_stay_uncertain() {
        let stop = || {
            Ok(TurnOutcome::Cancelled {
                reason: CancelReason::User,
            })
        };
        let model = || Err(CoreError::Model(ModelError::Cancelled));
        for end in [stop(), model()] {
            assert!(matches!(
                unanswered(Some("fixture"), None, end, true),
                TurnEnd::Stopped { user_message: None }
            ));
        }
        for end in [stop(), model(), Ok(TurnOutcome::Truncated)] {
            assert!(matches!(
                unanswered(Some("fixture"), None, end, false),
                TurnEnd::Failed { .. }
            ));
        }
        for cancelled in [false, true] {
            let local = Err(CoreError::TurnRejected("fixture".into()));
            assert!(matches!(
                unanswered(Some("fixture"), None, local, cancelled),
                TurnEnd::RefreshRequired
            ));
        }
        assert!(matches!(
            unanswered(None, None, Ok(TurnOutcome::Truncated), false),
            TurnEnd::RefreshRequired
        ));
    }
}
