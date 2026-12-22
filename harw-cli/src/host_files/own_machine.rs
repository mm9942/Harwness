//! This machine itself, for a message of an enrolled device.
//!
//! There is no network and no enrolment of this computer with itself. The same
//! sealed client talks to the publisher in this process, and each request is
//! answered with the right that the sending device has at that moment. The
//! session of the publisher used here can never allow writing.
//!
//! Nothing about the sender is stored. After a restart its unfinished copies
//! have no host any more and end that way.

#[cfg(feature = "onion-operator-command")]
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, Weak};

use harw_cloud_files::{HostCommandPort, HostPeer, OwnerCheck, Publisher};
#[cfg(feature = "onion-operator-command")]
use harw_node_listener::DeviceCommands;
use harw_protocol::cloud_files_v2::{
    FrameBody, HostRefusal, HostReply, HostRequest, MAX_FILE_FRAMES_IN_FLIGHT, SealedFileFrame,
};
use harw_protocol::e2ee::credential::MESSAGE_PUBLIC_KEY_BYTES;
use harw_sealed_files::client::{
    CarrierError, CarrierFuture, FrameCarrier, FrameLane, HostClient, HostError, KnownHost, Lane,
    TRANSFER_LANES,
};
use harw_sealed_files::keys::{Arrival, FileEnd, FileKeys, FileRoute};
use harw_sealed_files::visit::HostVisit;
use harw_tool_hosts::HostFail;
use harw_types::NodeId;
use tokio::sync::Semaphore;

use super::{Check, Client, Dial, Files, Host, Hub, WriteCommand, hex_fingerprint, lock, now_ms};

/// This machine as its gateway publishes it.
pub(crate) struct OwnMachine {
    pub(crate) node: NodeId,
    /// `node_key_fingerprint` of the own key.
    pub(crate) fingerprint: [u8; 32],
    pub(crate) name: String,
    /// Weak: a finishing upload notices by the other holders that the host is
    /// gone.
    pub(crate) publisher: Weak<Publisher>,
    /// The directory `cloud-files-v1` of the publisher.
    pub(crate) state_dir: PathBuf,
    pub(crate) owner_root: bool,
}

/// The device that sent the message. Every value comes from the authenticated
/// submission, never from its text.
pub(crate) struct Sender {
    pub(crate) peer: HostPeer,
    /// Whether the message and the enrolment of its device still count.
    pub(crate) current: Arc<dyn Fn() -> bool + Send + Sync>,
    pub(crate) owner: OwnerCheck,
    /// The commands that this device may run here. `None`: none at all. Made by
    /// [`own_commands`] for exactly `peer`, a new one for each message.
    pub(crate) commands: Option<Arc<dyn HostCommandPort>>,
}

/// The operator commands of the running gateway, by the directory of its hub.
#[cfg(feature = "onion-operator-command")]
static COMMANDS: Mutex<BTreeMap<PathBuf, DeviceCommands>> = Mutex::new(BTreeMap::new());

/// The gateway calls it after mounting its operator commands. `None` removes
/// those of an earlier one.
#[cfg(feature = "onion-operator-command")]
pub(crate) fn install_own_commands(home: &Path, commands: Option<DeviceCommands>) {
    let Ok(hub) = Hub::of(home) else {
        return;
    };
    let mut installed = lock(&COMMANDS);
    match commands {
        Some(commands) => installed.insert(hub.dir.clone(), commands),
        None => installed.remove(&hub.dir),
    };
}

/// What [`Sender::commands`] takes: the commands that the device behind `peer`
/// may run on this machine now, by its own enrolment and command grants. `peer`
/// comes from the authenticated message. `None` without operator commands, or
/// if the device is not enrolled exactly like this.
#[allow(dead_code)] // Called by the chat tools of the personal assistant.
pub(crate) async fn own_commands(home: &Path, peer: &HostPeer) -> Option<Arc<dyn HostCommandPort>> {
    #[cfg(feature = "onion-operator-command")]
    {
        let hub = Hub::of(home).ok()?;
        // The lock ends with this statement, before anything is awaited.
        let commands = lock(&COMMANDS).get(&hub.dir).cloned()?;
        commands.port(peer).await
    }
    #[cfg(not(feature = "onion-operator-command"))]
    {
        let _ = (home, peer);
        None
    }
}

/// Answers one opened request. `None`: the publisher is gone.
pub(super) type Answer = Arc<dyn Fn(HostRequest) -> Option<HostReply> + Send + Sync>;

/// Names a device in transfers, command records and lists without its values.
pub(super) fn sender_scope(peer: &HostPeer) -> String {
    let mut hasher = blake3::Hasher::new();
    hasher.update(peer.tenant.as_bytes());
    hasher.update(&[0]);
    hasher.update(peer.device.as_bytes());
    hasher.update(&[0]);
    hasher.update(&peer.end.fingerprint);
    hasher.finalize().to_hex().to_string()
}

impl Files {
    pub(super) fn of_sender(hub: Arc<Hub>, sender: Sender) -> Self {
        let machine = lock(&hub.own).clone();
        Self {
            hub,
            scope: sender_scope(&sender.peer),
            own: machine.map(|machine| Arc::new(own_host(&machine, sender))),
        }
    }
}

fn own_host(machine: &OwnMachine, sender: Sender) -> Host {
    let Sender {
        peer,
        current,
        owner,
        commands,
    } = sender;
    let runs = commands.is_some();
    let (publisher, asked) = (machine.publisher.clone(), peer.clone());
    // One session per request, so that no session keeps the publisher.
    let answer: Answer = Arc::new(move |request| {
        let publisher = publisher.upgrade()?;
        let session = publisher.host_session(asked.clone(), Arc::clone(&owner));
        if let Some(commands) = &commands {
            session.bind_commands(Arc::clone(commands));
        }
        Some(session.handle(request))
    });
    let end = FileEnd {
        node: machine.node.clone(),
        fingerprint: machine.fingerprint,
    };
    let publisher = machine.publisher.clone();
    let mut host = answered_host(end, machine.name.clone(), &peer, current, answer);
    host.commands = runs;
    host.present = Arc::new(move || publisher.strong_count() > 0);
    host.writing.state_dir = Some(machine.state_dir.to_string_lossy().into_owned());
    host.writing.owner_root = machine.owner_root;
    host
}

/// A host in this process. `answer` decides with the right of `peer`.
pub(super) fn answered_host(
    end: FileEnd,
    name: String,
    peer: &HostPeer,
    current: Check,
    answer: Answer,
) -> Host {
    let id = end.node.as_str().to_owned();
    let (tenant, client) = (peer.tenant.clone(), peer.end.clone());
    let writing = WriteCommand {
        state_dir: None,
        source: id.clone(),
        owner_root: false,
        tenant: {
            let tenant = tenant.clone();
            Box::new(move || Some(tenant.clone()))
        },
        device: Some(peer.device.clone()),
        fingerprint: hex_fingerprint(peer.end.fingerprint),
    };
    let route = FileRoute {
        host: end,
        client,
        tenant: Some(tenant),
    };
    let check = Arc::clone(&current);
    let dial: Dial = Box::new(move || {
        let client = own_client(route.clone(), Arc::clone(&current), Arc::clone(&answer));
        Box::pin(async move { client })
    });
    let mut host = Host::new(
        id,
        name,
        check,
        // The device is known; only its right to be here has ended.
        HostError::Revoked,
        writing,
        dial,
    );
    host.key = format!("{}#{}", host.id, sender_scope(peer));
    host
}

fn own_client(route: FileRoute, current: Check, answer: Answer) -> Result<Client, HostFail> {
    let keys = || {
        FileKeys::generate()
            .map(Arc::new)
            .map_err(|_| HostFail::from(HostError::Offline))
    };
    let carrier = Arc::new(OwnCarrier {
        keys: keys()?,
        route: route.clone(),
        current,
        answer,
        places: Arc::new(Semaphore::new(MAX_FILE_FRAMES_IN_FLIGHT)),
    });
    let known = KnownHost {
        route,
        issuer: None,
    };
    let places = Arc::clone(&carrier.places);
    let client = HostClient::new(carrier, keys()?, known);
    Ok(Client::new(Arc::new(client), move || places.close()))
}

/// Connections to this process itself.
struct OwnCarrier {
    /// Fresh for each client, like those of the other end.
    keys: Arc<FileKeys>,
    route: FileRoute,
    current: Check,
    answer: Answer,
    /// Closed when the client is retired.
    places: Arc<Semaphore>,
}

impl FrameCarrier for OwnCarrier {
    fn lane(&self, lane: Lane) -> CarrierFuture<'_, Arc<dyn FrameLane>> {
        Box::pin(async move {
            if self.places.is_closed() {
                return Err(CarrierError::Offline);
            }
            if matches!(lane, Lane::Transfer(number) if number >= TRANSFER_LANES) {
                return Err(CarrierError::LaneRefused);
            }
            let visit = HostVisit::new(Arc::clone(&self.keys), self.route.clone(), None)
                .map_err(|_| CarrierError::Unsupported)?;
            let lane: Arc<dyn FrameLane> = Arc::new(OwnLane {
                end: self.route.host.clone(),
                places: Arc::clone(&self.places),
                desk: Arc::new(Desk {
                    client: self.route.client.clone(),
                    visit: Mutex::new(visit),
                    current: Arc::clone(&self.current),
                    answer: Arc::clone(&self.answer),
                }),
            });
            Ok(lane)
        })
    }

    /// Nothing is learned from the own process.
    fn learned(&self, _tenant: &str, _issuer: &[u8; MESSAGE_PUBLIC_KEY_BYTES]) {}

    fn retire(&self) {
        self.places.close();
    }
}

struct OwnLane {
    end: FileEnd,
    places: Arc<Semaphore>,
    desk: Arc<Desk>,
}

impl FrameLane for OwnLane {
    fn peer(&self) -> Option<FileEnd> {
        Some(self.end.clone())
    }

    fn frame(&self, frame: SealedFileFrame) -> CarrierFuture<'_, SealedFileFrame> {
        Box::pin(async move {
            // Nothing was started without a place.
            let place =
                Arc::clone(&self.places)
                    .try_acquire_owned()
                    .map_err(|error| match error {
                        tokio::sync::TryAcquireError::NoPermits => CarrierError::Busy,
                        tokio::sync::TryAcquireError::Closed => CarrierError::Offline,
                    })?;
            let desk = Arc::clone(&self.desk);
            let answer = tokio::task::spawn_blocking(move || {
                // Free again when the work has really ended.
                let _place = place;
                desk.frame(&frame)
            });
            answer.await.map_err(|_| CarrierError::Offline)?
        })
    }

    /// A lane holds nothing that outlives it.
    fn retire(&self) {}
}

/// The host end of one lane, as `harw-cloud-files` has it for a connection.
struct Desk {
    client: FileEnd,
    /// Never held while a request runs.
    visit: Mutex<HostVisit>,
    current: Check,
    answer: Answer,
}

impl Desk {
    /// Blocks. After an error the outcome is unknown.
    fn frame(&self, frame: &SealedFileFrame) -> Result<SealedFileFrame, CarrierError> {
        let answer = match self.opened(frame) {
            Some(answer) => answer?,
            None => FrameBody::Refused,
        };
        answer
            .into_frame()
            .or_else(|_| FrameBody::Refused.into_frame())
            .map_err(|_| CarrierError::Offline)
    }

    /// `None`: the uniform refusal without a reason.
    fn opened(&self, frame: &SealedFileFrame) -> Option<Result<FrameBody, CarrierError>> {
        match FrameBody::from_frame(frame).ok()? {
            FrameBody::Hello(hello) => {
                let arrival = Arrival::Direct {
                    node: &self.client.node,
                    fingerprint: &self.client.fingerprint,
                };
                let context = lock(&self.visit).hello(&hello, arrival, now_ms()).ok()?;
                Some(Ok(FrameBody::Context(context)))
            }
            FrameBody::Open(open) => {
                let opened = lock(&self.visit).open(&open, now_ms(), || (self.current)());
                Some(Ok(FrameBody::Record(opened.ok()?)))
            }
            FrameBody::Record(record) => self.record(&record),
            FrameBody::Context(_) | FrameBody::Refused => None,
        }
    }

    fn record(&self, record: &[u8]) -> Option<Result<FrameBody, CarrierError>> {
        let opened = lock(&self.visit).open_record(record, now_ms());
        let (number, clear) = opened.ok()?;
        let request = HostRequest::decode(&clear);
        drop(clear);
        let reply: HostReply = match request {
            // Certainly not done, so the refusal can be named.
            Ok(_) if !(self.current)() => HostRefusal::Revoked.into(),
            // Only a person at a device may do this, never a program.
            Ok(HostRequest::AllowWriting { .. }) => HostRefusal::NotWritable.into(),
            Ok(request) => {
                let Some(reply) = (self.answer)(request) else {
                    return Some(Err(CarrierError::Offline));
                };
                // It may have had its effect.
                if !(self.current)() {
                    return Some(Err(CarrierError::Offline));
                }
                reply
            }
            Err(_) => HostRefusal::Unsupported.into(),
        };
        let mut clear = reply
            .encode()
            .or_else(|_| HostReply::from(HostRefusal::TooLarge).encode())
            .ok()?;
        let sealed = lock(&self.visit).seal_record(number, &clear, now_ms());
        // Wiped (best effort), as at the other hosts.
        clear.fill(0);
        let _ = std::hint::black_box(clear.as_slice());
        Some(Ok(FrameBody::Record(sealed.ok()?)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn without_a_gateway_with_commands_there_is_no_port()
    -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        let home = tempfile::tempdir()?;
        let peer = HostPeer {
            tenant: "home".to_owned(),
            device: "phone".to_owned(),
            end: FileEnd {
                node: NodeId::try_from_str("phone")?,
                fingerprint: [7; 32],
            },
        };
        assert!(own_commands(home.path(), &peer).await.is_none());
        #[cfg(feature = "onion-operator-command")]
        {
            install_own_commands(home.path(), None);
            assert!(own_commands(home.path(), &peer).await.is_none());
        }
        Ok(())
    }
}
