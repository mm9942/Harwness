//! Desktop DoD authority remains the existing authenticated pinned enrollment.

use std::sync::Arc;

use harw_tui::hosted::{DodFuture, HostedConnector, HostedDodSource};
use harwness_sdk::{
    ConnectionProfile, DodAnswerIntent, DodChoice, DodClient, DodPageCursor, DodQuestion,
    DodReceipt, DodRecovery, DodSnapshot,
};
use tokio::sync::OnceCell;

use super::{PinnedSource, Route};

mod assigned;
mod journal;
pub(crate) use assigned::AssignmentVisit;

pub(super) struct Source {
    pinned: Arc<PinnedSource>,
    profile: ConnectionProfile,
    client: OnceCell<DodClient>,
    binding: journal::Binding,
    previous_binding: Option<journal::Binding>,
}

impl Source {
    pub(super) async fn from_pinned(
        pinned: Arc<PinnedSource>,
    ) -> Result<Arc<dyn HostedDodSource>, String> {
        Ok(Arc::new(Self::open(pinned).await?))
    }

    async fn open(pinned: Arc<PinnedSource>) -> Result<Self, String> {
        let Route::Onion(locator) = &pinned.route else {
            return Err("DoD requires this worker's pinned Onion route.".into());
        };
        pinned.verify_caller().await.map_err(display)?;
        pinned.verify().map_err(display)?;
        let locator = locator.to_string();
        let profile = ConnectionProfile::from_json(
            &serde_json::json!({
                "version": 1,
                "label": &pinned.alias,
                "server_node_id": pinned.node(),
                "server_public_key_hex": &pinned.pin,
                "onion": &locator,
            })
            .to_string(),
        )
        .map_err(display)?;
        let binding = journal::Binding {
            alias: pinned.alias.clone(),
            node: pinned.node().to_owned(),
            pin: pinned.fingerprint.clone(),
            route: blake3::hash(locator.as_bytes()).to_hex().to_string(),
            caller: pinned.enrollment.caller.clone(),
        };
        let previous_binding = None;
        #[cfg(all(target_os = "linux", feature = "onion"))]
        let (binding, previous_binding) =
            if let Some(owner) = pinned.rollover().await.map_err(display)? {
                let current = journal::Binding {
                    route: owner.enrollment_digest().to_string(),
                    ..binding.clone()
                };
                (current, Some(binding))
            } else {
                (binding, previous_binding)
            };
        Ok(Self {
            pinned,
            profile,
            client: OnceCell::new(),
            binding,
            previous_binding,
        })
    }

    async fn verify(&self) -> Result<(), String> {
        self.pinned.verify_caller().await.map_err(display)?;
        self.pinned.verify().map_err(display)
    }

    async fn client(&self) -> Result<&DodClient, String> {
        self.client
            .get_or_try_init(|| async {
                #[cfg(all(target_os = "linux", feature = "onion"))]
                if let Some(owner) = self.pinned.rollover().await.map_err(display)? {
                    return DodClient::from_managed_rollover(self.profile.clone(), owner.clone())
                        .map_err(display);
                }
                let connector = self.pinned.enrollment.onion().await.map_err(display)?;
                Ok(DodClient::from_pinned_connector(
                    self.profile.clone(),
                    connector.clone(),
                ))
            })
            .await
    }

    fn journal(&self) -> Result<journal::Journal, String> {
        journal::Journal::open(&self.pinned.enrollment.profile_dir).map_err(display)
    }
}

impl HostedDodSource for Source {
    fn read(&self, after: Option<DodPageCursor>) -> DodFuture<'_, DodSnapshot> {
        Box::pin(async move {
            self.verify().await?;
            let result = self
                .client()
                .await?
                .read(after.as_ref())
                .await
                .map_err(display)?;
            self.verify().await?;
            Ok(result)
        })
    }

    fn prepare(
        &self,
        question: &DodQuestion,
        choice: DodChoice,
    ) -> Result<DodAnswerIntent, String> {
        self.pinned.verify().map_err(display)?;
        self.client
            .get()
            .ok_or("Read the current inbox before answering.")?
            .prepare_answer(question, choice)
            .map_err(display)
    }

    fn answer(&self, intent: DodAnswerIntent) -> DodFuture<'_, DodReceipt> {
        Box::pin(async move {
            self.verify().await?;
            let saved = intent.recovery().clone();
            let receipt = self
                .client()
                .await?
                .answer(intent, |recovery| async move {
                    // Check the trusted local route and caller again after the SDK
                    // validates the exact current question on the answer socket.
                    self.verify().await?;
                    self.journal()?.reserve(&self.binding, &recovery)
                })
                .await
                .map_err(display)?;
            self.verify().await?;
            self.journal()?.settled(&self.binding, &saved)?;
            Ok(receipt)
        })
    }

    fn saved(&self) -> DodFuture<'_, Vec<DodRecovery>> {
        Box::pin(async move {
            self.verify().await?;
            let journal = self.journal()?;
            let mut pending = journal.pending(&self.binding)?;
            if let Some(previous) = &self.previous_binding {
                pending.extend(journal.pending(previous)?);
            }
            Ok(pending)
        })
    }

    fn lookup(&self, request_id: String) -> DodFuture<'_, Option<DodReceipt>> {
        Box::pin(async move {
            self.verify().await?;
            let journal = self.journal()?;
            let (binding, saved) = match journal.exact(&self.binding, &request_id) {
                Ok(saved) => (&self.binding, saved),
                Err(error) => {
                    let previous = self.previous_binding.as_ref().ok_or(error)?;
                    (previous, journal.exact(previous, &request_id)?)
                }
            };
            drop(journal);
            let receipt = self.client().await?.lookup(&saved).await.map_err(display)?;
            self.verify().await?;
            if receipt.is_some() {
                self.journal()?.settled(binding, &saved)?;
            }
            Ok(receipt)
        })
    }

    fn retire(&self) {
        if let Some(client) = self.client.get() {
            client.retire();
        }
    }
}

fn display(error: impl std::fmt::Display) -> String {
    error.to_string()
}
