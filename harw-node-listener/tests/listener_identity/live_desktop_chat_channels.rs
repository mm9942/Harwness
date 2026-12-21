//! Hold independent application visits on one real managed Client route.
//! The Chat, DoD action and Files authorities are intentionally disjoint.

use super::*;
use harw_protocol::{ClientCaps, PortError, session_wire::features};
use tokio::time::{Instant, timeout};

#[path = "live_desktop_chat_channels/dod.rs"]
mod dod;
#[path = "live_desktop_chat_channels/files.rs"]
mod files;

async fn acquire(
    owner: &Arc<MountedRollover>,
    cancel: &ConnectCancellation,
    channel: ClientChannel,
) -> TestResult<RemotePort> {
    let (purpose, caps, features) = match channel {
        ClientChannel::Files => ("fixture-files", ClientCaps::NONE, &[features::CLOUD_FILES_V1][..]),
        ClientChannel::Dod => ("fixture-dod", ClientCaps::OBSERVE, &[features::DOD_READ_V1, features::DOD_INBOX_V1][..]),
        ClientChannel::DodAction => ("fixture-decision", ClientCaps::OBSERVE, channel.domain_features()),
        _ => return Err("unrelated fixture domain".into()),
    };
    let mut options = ConnectOptions::new(purpose);
    options.requested_caps = Some(caps);
    options.features = features.iter().map(|name| (*name).to_owned()).collect();
    let connection = owner.acquire_channel(
        channel, purpose.as_bytes(), options, Instant::now() + NETWORK, cancel,
    ).await?;
    assert_eq!(connection.hello_ack().granted, caps);
    assert!(features.iter().all(|feature| {
        connection.hello_ack().features.iter().any(|actual| actual == feature)
    }));
    Ok(RemotePort::from_rollover(connection, owner.clone()))
}

pub(super) struct Installed {
    files: files::Folder,
    dod: dod::Journal,
}

impl Installed {
    pub(super) fn mount(
        host: &SessionHost, root: &Path, node: &NodeId, member: &VerifiedUserMembership,
    ) -> TestResult<Self> {
        Ok(Self {
            files: files::Folder::mount(host, root, node, member)?,
            dod: dod::Journal::mount(host, root, member)?,
        })
    }

    pub(super) async fn prepare(self, owner: &Arc<MountedRollover>, cancel: &ConnectCancellation) -> TestResult<Ready> {
        // Warm independent carriers before consuming the approval's lifetime.
        let (files, read, decision) = tokio::try_join!(
            acquire(owner, cancel, ClientChannel::Files),
            acquire(owner, cancel, ClientChannel::Dod),
            acquire(owner, cancel, ClientChannel::DodAction),
        )?;
        assert!(!std::ptr::eq(read.connection(), decision.connection()));
        assert!(!std::ptr::eq(read.connection(), files.connection()));
        let files = timeout(RPC, self.files.open(files)).await??;
        Ok(Ready { files, read, decision, dod: self.dod })
    }
}

pub(super) struct Ready {
    files: files::Download,
    read: RemotePort,
    decision: RemotePort,
    dod: dod::Journal,
}

impl Ready {
    pub(super) async fn parked(self, chat: &RemotePort, id: &SessionId) -> TestResult<Pending> {
        let Self { files, read, decision, dod } = self;
        assert!(!std::ptr::eq(chat.connection(), decision.connection()));
        let (files, dod, ()) = timeout(RPC, async {
            tokio::try_join!(
                files.take_prefix(),
                dod.lose_reply(read, decision),
                async {
                    let visits = chat.list().await?;
                    assert!(visits.iter().any(|row| row.session_id == *id &&
                        row.state == harw_protocol::HostedState::WaitingForApproval));
                    Ok::<_, Box<dyn std::error::Error + Send + Sync>>(())
                },
            )
        }).await??;
        assert!(!chat.connection().route_retired() && !chat.connection().peer_revoked());
        Ok(Pending { files, dod })
    }
}

pub(super) struct Pending {
    files: files::Prefix,
    dod: dod::Pending,
}

impl Pending {
    pub(super) async fn recover(
        self, owner: &Arc<MountedRollover>, cancel: &ConnectCancellation, chat: &RemotePort,
    ) -> TestResult {
        let Self { files, dod } = self;
        tokio::try_join!(
            files.renew(owner, cancel),
            dod.reconcile(owner, cancel),
            async {
                assert!(!timeout(RPC, chat.list()).await??.is_empty());
                Ok::<_, Box<dyn std::error::Error + Send + Sync>>(())
            },
        )?;
        assert!(!chat.connection().route_retired() && !chat.connection().peer_revoked());
        Ok(())
    }
}
