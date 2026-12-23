//! Supervise an actual Hub process across a live Client publisher change.
//! Only the parent owns the gateway, Chat client and disposable signing keys.
//! The observer proof client and the Hub listener are always opened in the
//! child, with an empty environment and no inherited application profile.

use super::*;
use harw_node_listener::{StreamIntake, rollover::RolloverAdmission};
use harw_onion::{OnionCandidatePublisher, OnionPublication};
use harw_protocol::{onion_rollover::Digest, session_wire::AttachAck};
use harw_session_remote::rollover::MountedRollover;

mod channel;
mod companion;
mod rotation;
mod visit;

use channel::{Hub, Launch, Selection};

pub(super) struct Run<'a> {
    pub(super) root: &'a Path,
    pub(super) onion: &'a FixtureOnion,
    pub(super) observer: &'a HubObserverScope,
    pub(super) owner: &'a NodeIdentity,
    pub(super) phone: &'a NodeIdentity,
    pub(super) process: &'a NodeIdentity,
    pub(super) scope: &'a RouteScope,
    pub(super) prior: &'a HandoverState,
    pub(super) prior_checkpoint: &'a HubObserverCheckpoint,
    pub(super) signed: &'a [u8],
    pub(super) history: &'a [u8],
    pub(super) remote: &'a Path,
    pub(super) observer_key: &'a PqdsaKeyPair,
    pub(super) client_key: &'a PqdsaKeyPair,
    pub(super) anchor: Digest,
    pub(super) routes: RolloverAdmissionOwner,
    pub(super) gate: RolloverAdmission,
    pub(super) inventory: &'a OnionServiceManager,
    pub(super) publication: OnionPublication,
    pub(super) publisher: &'a mut Option<OnionSupervisor>,
    pub(super) candidate: &'a mut Option<OnionCandidatePublisher>,
    pub(super) intake: StreamIntake,
    pub(super) client: Arc<MountedRollover>,
    pub(super) profile: &'a ConnectionProfile,
    pub(super) cancel: &'a ConnectCancellation,
    pub(super) session: &'a SessionId,
    pub(super) reporter: &'a OwnerPlacementLookupClient,
    pub(super) placement: &'a OwnerFence,
    pub(super) first: &'a AttachAck,
    pub(super) original: &'a RemotePort,
    pub(super) genesis: String,
}

impl Run<'_> {
    fn launch(&self, selection: Selection) -> Launch {
        Launch {
            selection,
            scope: self.scope.clone(),
            observer: self.observer.clone(),
            owner: self.owner.clone(),
            phone: self.phone.clone(),
            process: self.process.clone(),
            client_key: self.client_key.public_key().as_ref().to_vec(),
            observer_key: self.observer_key.public_key().as_ref().to_vec(),
            genesis: self.genesis.clone(),
            session: self.session.clone(),
        }
    }

    fn retained(&self, expected: Digest) -> bool {
        crate::owner_hub::observer_floor::HubObserverFloor::open_existing(
            &self.root.join("observer-runtime"),
            &self.root.join("observer-retention"),
            self.observer.clone(),
            self.observer_key.public_key().as_ref(),
            expected,
        )
        .is_ok()
    }

    async fn assert_chat(&self, chat: &RemotePort) -> TestResult {
        assert!(!chat.connection().route_retired() && !chat.connection().peer_revoked());
        let rows = tokio::time::timeout(RPC, chat.list()).await??;
        assert!(rows.iter().any(|row| row.session_id == *self.session
            && row.attached > 0
            && row.tenant == self.first.session.tenant));
        Ok(())
    }

    pub(super) async fn exercise(mut self) -> TestResult {
        let old = self.prior_checkpoint.commitment(self.observer)?;
        assert!(!self.retained(old));
        // Explicit provisioning must exit without creating a Status listener.
        let setup = Hub::launch(self.root, self.launch(Selection::Commission), old).await?;
        let setup_pid = setup.pid();
        setup.join().await?;
        assert!(self.retained(old));
        self.assert_chat(self.original).await?;

        let mut hub = Hub::launch(self.root, self.launch(Selection::Existing), old).await?;
        let first_pid = hub.pid();
        assert_ne!(setup_pid, first_pid);
        let outcome = self.before_cutover(&mut hub).await;
        hub.stop().await?;
        outcome?;
        assert!(self.retained(old));
        self.assert_chat(self.original).await?;

        let (next, _probe) = Box::pin(self.rotate()).await?;
        assert!(
            !self.retained(next),
            "the Client cannot advance the independent Hub floor"
        );
        assert!(self.retained(old));
        let chat = self
            .client
            .acquire_channel(
                ClientChannel::Session,
                b"fixture-open-chat",
                ConnectOptions::new("managed fixture Chat"),
                deadline(),
                self.cancel,
            )
            .await?;
        let port = RemotePort::from_rollover_session(chat, Arc::clone(&self.client));
        let (resumed, frames) = port
            .attach(AttachParams {
                session_id: self.session.clone(),
                from: Some(self.first.head),
                profile: Default::default(),
                tail_items: 1,
            })
            .await?;
        assert_eq!(resumed.host_epoch, self.first.host_epoch);
        assert_eq!(resumed.head, self.first.head);
        self.assert_chat(&port).await?;

        // The freshly launched Hub must independently prove generation three
        // before selecting it. No report or prepared proof lives in this process.
        let mut replacement =
            Hub::launch(self.root, self.launch(Selection::Existing), next).await?;
        assert_ne!(replacement.pid(), first_pid);
        let outcome = self.after_cutover(&mut replacement, &port).await;
        replacement.stop().await?;
        outcome?;
        self.assert_chat(&port).await?;
        assert!(self.retained(next));
        assert!(
            !self.retained(old),
            "prior observer checkpoint was reaccepted"
        );

        // A complete, correctly signed but old history must fail at the
        // retained floor even after a new process opens the same paths.
        replace(&self.root.join("signed-client-history.json"), self.history)?;
        replace(&self.root.join("observer-checkpoint.json"), self.signed)?;
        let refused = Hub::launch(self.root, self.launch(Selection::ExpectRollback), next).await?;
        refused.join().await?;
        assert!(self.retained(next));
        self.assert_chat(&port).await?;
        drop(frames);
        Ok(())
    }
}

fn replace(path: &Path, bytes: &[u8]) -> TestResult {
    harw_fsutil::write_atomic(path, bytes, harw_fsutil::AtomicWriteOptions::private())?;
    Ok(())
}
