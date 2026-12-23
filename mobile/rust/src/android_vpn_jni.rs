//! Android TUN descriptor ownership and control callbacks.
#![deny(unsafe_op_in_unsafe_fn)]

use std::collections::BTreeMap;
use std::io;
use std::net::IpAddr;
use std::os::fd::{AsRawFd, BorrowedFd, OwnedFd};
use std::path::PathBuf;
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::{Arc, Weak};
use std::sync::{LazyLock, Mutex};
use std::time::{Duration, Instant};

#[cfg(feature = "fleet-hub-publisher")]
use crate::fleet_hub_publisher::network as publisher_relays;
use crate::identity::ValidatedProfile;
use harw_node_transport::{ML_DSA_65_PUBLIC_KEY_LEN, node_key_fingerprint};
use harw_onion::{OnionClientConfig, OnionLocator, ProtectedOnionClient, RelaySocketProtector};
use harw_session_remote::ConnectCancellation;
use harw_types::NodeId;
use harw_vpn::vpn::{
    DnsLeases, DnsUpstream, FlowKey, PacketIo, Policy, RouteMode, Scope, TunnelEngine,
    dial_with_arti, run_tunnel,
};
use jni::objects::{Global, JByteArray, JObject, JString};
use jni::{EnvUnowned, JValue, JavaVM, Outcome, errors, jni_sig, jni_str};
use tokio::io::unix::AsyncFd;
use tokio::sync::oneshot;

const STARTING: i32 = 1;
const READY: i32 = 2;
const STOPPED: i32 = 3;
const TUN_FAILED: i32 = 4;
const TOR_RETRYING: i32 = 5;
const TOR_FAILED: i32 = 6;

static NEXT_ID: AtomicI64 = AtomicI64::new(1);
static ACTIVE: Mutex<Option<Active>> = Mutex::new(None);
static HUB: LazyLock<Mutex<HubState>> = LazyLock::new(|| Mutex::new(HubState::default()));

#[derive(Default)]
struct HubState {
    owner: Option<HubOwner>,
    lifetime: ConnectCancellation,
    epoch: i64,
}

impl HubState {
    fn retire_route(&mut self) {
        self.lifetime.cancel();
        if let Some(next) = self.epoch.checked_add(1) {
            self.epoch = next;
            self.lifetime = ConnectCancellation::new();
        }
    }

    fn claim(&mut self, token: i64, dns: DnsLeases) {
        self.retire_route();
        self.owner = Some(HubOwner {
            token,
            worker: None,
            target: None,
            client: Weak::new(),
            dns: Arc::new(Mutex::new(dns)),
        });
    }

    fn release(&mut self, token: i64) {
        if self
            .owner
            .as_ref()
            .is_some_and(|owner| owner.token == token)
        {
            self.retire_route();
            self.owner = None;
        }
    }

    fn client(
        &self,
        target: &ChatTarget,
    ) -> Result<Option<Arc<ProtectedOnionClient>>, &'static str> {
        let Some(owner) = self.owner.as_ref() else {
            return Ok(None);
        };
        if owner.target.as_ref() != Some(target) || self.lifetime.is_cancelled() {
            return Err("VPN does not own this hub route");
        }
        owner
            .client
            .upgrade()
            .map(Some)
            .ok_or("VPN Tor is not ready")
    }

    fn chat_epoch(&self, token: i64, worker: i64) -> Option<i64> {
        self.owner
            .as_ref()
            .filter(|owner| owner.token == token && owner.worker == Some(worker))
            .filter(|_| self.epoch > 0 && self.epoch < i64::MAX && !self.lifetime.is_cancelled())
            .map(|_| self.epoch)
    }

    fn retarget(
        &mut self,
        token: i64,
        worker: i64,
        epoch: i64,
        target: Option<ChatTarget>,
    ) -> bool {
        if self.chat_epoch(token, worker) != Some(epoch) {
            return false;
        }
        self.retire_route();
        if let Some(owner) = self.owner.as_mut() {
            owner.target = target;
        }
        true
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
struct ChatTarget {
    onion: OnionLocator,
    node: NodeId,
    fingerprint: [u8; 32],
}

impl ChatTarget {
    fn parse(onion: &str, node: &str, key_hex: &str) -> Option<Self> {
        if key_hex.len() != 2 * ML_DSA_65_PUBLIC_KEY_LEN {
            return None;
        }
        let address: OnionLocator = onion.parse().ok()?;
        if address.to_string() != onion {
            return None;
        }
        Some(Self {
            onion: address,
            node: NodeId::try_from_str(node).ok()?,
            fingerprint: node_key_fingerprint(&hex::decode(key_hex).ok()?)?,
        })
    }
}

fn parse_optional_chat_target(onion: &str, node: &str, key: &str) -> Option<Option<ChatTarget>> {
    if onion.is_empty() && node.is_empty() && key.is_empty() {
        Some(None)
    } else {
        ChatTarget::parse(onion, node, key).map(Some)
    }
}

pub(crate) struct HubRoute {
    pub(crate) lifetime: ConnectCancellation,
    pub(crate) client: Option<Arc<ProtectedOnionClient>>,
}

/// Take exact ownership lifetime and route selection from one gate snapshot.
pub(crate) fn hub_route(profile: &ValidatedProfile) -> Result<HubRoute, &'static str> {
    let hub = HUB.lock().map_err(|_| "VPN route is unavailable")?;
    if hub.owner.is_none() {
        return Ok(HubRoute {
            lifetime: hub.lifetime.clone(),
            client: None,
        });
    }
    let target = ChatTarget::parse(
        profile
            .profile
            .onion
            .as_deref()
            .ok_or("VPN needs an Onion locator")?,
        profile.expected_node.as_str(),
        &profile.profile.server_public_key_hex,
    )
    .ok_or("VPN cannot validate the session profile pin")?;
    Ok(HubRoute {
        lifetime: hub.lifetime.clone(),
        client: hub.client(&target)?,
    })
}

struct HubOwner {
    token: i64,
    worker: Option<i64>,
    target: Option<ChatTarget>,
    client: Weak<ProtectedOnionClient>,
    dns: Arc<Mutex<DnsLeases>>,
}

pub(crate) fn hub_is_held() -> bool {
    HUB.lock().map_or(true, |hub| hub.owner.is_some())
}

pub(crate) fn hub_progress() -> Option<harw_onion::BootstrapProgress> {
    HUB.lock()
        .ok()?
        .owner
        .as_ref()?
        .client
        .upgrade()
        .map(|client| client.progress())
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_dev_harw_mobile_HarwVpnService_nativeSetHubGate(
    _caller: EnvUnowned<'_>,
    _service: JObject<'_>,
    token: i64,
    enabled: jni::sys::jboolean,
    namespace: i32,
) -> jni::sys::jboolean {
    let Ok(mut hub) = HUB.lock() else {
        return false;
    };
    if enabled {
        let Some(dns) = u8::try_from(namespace)
            .ok()
            .and_then(DnsLeases::in_namespace)
        else {
            return false;
        };
        hub.claim(token, dns);
        #[cfg(feature = "fleet-hub-publisher")]
        publisher_relays::claim_vpn(token);
    } else {
        hub.release(token);
        #[cfg(feature = "fleet-hub-publisher")]
        publisher_relays::release_vpn(token);
    }
    true
}

fn attach_hub(
    token: i64,
    id: i64,
    target: Option<ChatTarget>,
    client: &Arc<ProtectedOnionClient>,
) -> bool {
    let Ok(active) = ACTIVE.lock() else {
        return false;
    };
    if !active
        .as_ref()
        .is_some_and(|worker| worker.id == id && worker.hub_token == token && worker.stop.is_some())
    {
        return false;
    }

    let Ok(mut hub) = HUB.lock() else {
        return false;
    };
    if !hub.owner.as_ref().is_some_and(|owner| owner.token == token) {
        return false;
    }
    hub.retire_route();
    if let Some(owner) = hub.owner.as_mut() {
        owner.worker = Some(id);
        owner.target = target;
        owner.client = Arc::downgrade(client);
    }
    true
}

fn detach_hub(token: i64, id: i64) {
    if let Ok(mut hub) = HUB.lock()
        && hub
            .owner
            .as_ref()
            .is_some_and(|owner| owner.token == token && owner.worker == Some(id))
    {
        hub.retire_route();
        if let Some(owner) = hub.owner.as_mut() {
            owner.worker = None;
            owner.target = None;
            owner.client = Weak::new();
        }
    }
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_dev_harw_mobile_HarwVpnService_nativeChatRouteEpoch(
    _caller: EnvUnowned<'_>,
    _service: JObject<'_>,
    token: i64,
    worker: i64,
) -> i64 {
    HUB.lock()
        .ok()
        .and_then(|hub| hub.chat_epoch(token, worker))
        .unwrap_or(0)
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_dev_harw_mobile_HarwVpnService_nativeRetargetChat<'local>(
    mut caller: EnvUnowned<'local>,
    _service: JObject<'local>,
    token: i64,
    worker: i64,
    epoch: i64,
    onion: JString<'local>,
    node: JString<'local>,
    public_key: JString<'local>,
) -> jni::sys::jboolean {
    let result = caller.with_env(|env| -> errors::Result<bool> {
        let target = parse_optional_chat_target(
            &onion.try_to_string(env)?,
            &node.try_to_string(env)?,
            &public_key.try_to_string(env)?,
        );
        let Some(target) = target else {
            return Ok(false);
        };
        let Ok(active) = ACTIVE.lock() else {
            return Ok(false);
        };
        if !active.as_ref().is_some_and(|active| {
            active.id == worker && active.hub_token == token && active.stop.is_some()
        }) {
            return Ok(false);
        }
        Ok(HUB
            .lock()
            .is_ok_and(|mut hub| hub.retarget(token, worker, epoch, target)))
    });
    matches!(result.into_outcome(), Outcome::Ok(true))
}

struct Active {
    id: i64,
    stop: Option<oneshot::Sender<()>>,
    hub_token: i64,
}

struct Callbacks {
    vm: JavaVM,
    peer: Global<JObject<'static>>,
    id: i64,
}

impl Callbacks {
    fn status(&self, code: i32) {
        let _: errors::Result<()> = self.vm.attach_current_thread_for_scope(|env| {
            env.call_method(
                &self.peer,
                jni_str!("onNativeState"),
                jni_sig!("(JI)V"),
                &[JValue::Long(self.id), JValue::Int(code)],
            )?;
            Ok(())
        });
    }

    fn owner(&self, flow: FlowKey) -> Option<u32> {
        let result: errors::Result<i32> = self.vm.attach_current_thread_for_scope(|env| {
            let source = address_bytes(flow.source.ip());
            let destination = address_bytes(flow.destination.ip());
            let source = env.byte_array_from_slice(source.as_slice())?;
            let destination = env.byte_array_from_slice(destination.as_slice())?;
            env.call_method(
                &self.peer,
                jni_str!("connectionOwnerUid"),
                jni_sig!("([BI[BI)I"),
                &[
                    JValue::Object(source.as_ref()),
                    JValue::Int(i32::from(flow.source.port())),
                    JValue::Object(destination.as_ref()),
                    JValue::Int(i32::from(flow.destination.port())),
                ],
            )?
            .i()
        });
        result.ok().and_then(|uid| uid.try_into().ok())
    }
}

impl RelaySocketProtector for Callbacks {
    fn protect(&self, socket: BorrowedFd<'_>) -> io::Result<()> {
        let result: errors::Result<bool> = self.vm.attach_current_thread_for_scope(|env| {
            env.call_method(
                &self.peer,
                jni_str!("protectRelaySocket"),
                jni_sig!("(I)Z"),
                &[JValue::Int(socket.as_raw_fd())],
            )?
            .z()
        });
        if matches!(result, Ok(true)) {
            Ok(())
        } else {
            Err(io::ErrorKind::PermissionDenied.into())
        }
    }
}

#[cfg(feature = "fleet-hub-publisher")]
struct PublisherRelayProtector(Arc<Callbacks>);

#[cfg(feature = "fleet-hub-publisher")]
impl RelaySocketProtector for PublisherRelayProtector {
    fn protect(&self, socket: BorrowedFd<'_>) -> io::Result<()> {
        let callbacks = &self.0;
        let result: errors::Result<bool> = callbacks.vm.attach_current_thread_for_scope(|env| {
            env.call_method(
                &callbacks.peer,
                jni_str!("protectRoleRelaySocket"),
                jni_sig!("(IJ)Z"),
                &[JValue::Int(socket.as_raw_fd()), JValue::Long(callbacks.id)],
            )?
            .z()
        });
        if matches!(result, Ok(true)) {
            Ok(())
        } else {
            Err(io::ErrorKind::PermissionDenied.into())
        }
    }
}

fn address_bytes(ip: IpAddr) -> Vec<u8> {
    match ip {
        IpAddr::V4(ip) => ip.octets().to_vec(),
        IpAddr::V6(ip) => ip.octets().to_vec(),
    }
}

struct Tun(AsyncFd<OwnedFd>);

impl Tun {
    fn new(fd: OwnedFd) -> io::Result<Self> {
        let flags = rustix::fs::fcntl_getfl(&fd)?;
        rustix::fs::fcntl_setfl(&fd, flags | rustix::fs::OFlags::NONBLOCK)?;
        // SAFETY: AsyncFd takes exclusive ownership of this duplicate. Its raw
        // descriptor remains open and unchanged until AsyncFd is dropped.
        unsafe { AsyncFd::register(fd) }
            .map(Self)
            .map_err(|error| error.into_parts().1)
    }
}

impl PacketIo for Tun {
    async fn read_packet(&mut self, bytes: &mut [u8]) -> io::Result<usize> {
        loop {
            let mut ready = self.0.readable().await?;
            if let Ok(result) = ready
                .try_io(|fd| rustix::io::read(fd.get_ref(), &mut *bytes).map_err(io::Error::from))
            {
                return result;
            }
        }
    }

    async fn write_packet(&mut self, bytes: &[u8]) -> io::Result<()> {
        loop {
            let mut ready = self.0.writable().await?;
            if let Ok(result) =
                ready.try_io(|fd| rustix::io::write(fd.get_ref(), bytes).map_err(io::Error::from))
            {
                return match result? {
                    written if written == bytes.len() => Ok(()),
                    _ => Err(io::ErrorKind::WriteZero.into()),
                };
            }
        }
    }
}

fn parse_policy(mode: i32, bytes: &[u8]) -> Option<Policy> {
    if bytes.len() > 4096 * 5 || !bytes.len().is_multiple_of(5) {
        return None;
    }
    let scope = match mode {
        0 => Scope::SelectedApps,
        1 => Scope::DeviceWide(RouteMode::OnionOnly),
        2 => Scope::DeviceWide(RouteMode::InternetAndOnion),
        _ => return None,
    };
    let mut rules = BTreeMap::new();
    for entry in bytes.chunks_exact(5) {
        let uid = u32::from_be_bytes(entry[..4].try_into().ok()?);
        let rule = match entry[4] {
            1 => RouteMode::OnionOnly,
            2 => RouteMode::InternetAndOnion,
            _ => return None,
        };
        if rules.insert(uid, rule).is_some() {
            return None;
        }
    }
    Some(Policy::new(scope, rules))
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_dev_harw_mobile_HarwVpnService_nativeStartWithDns<'local>(
    mut caller: EnvUnowned<'local>,
    service: JObject<'local>,
    descriptor: i32,
    directory: JString<'local>,
    mode: i32,
    rules: JByteArray<'local>,
    seed: i64,
    hub_token: i64,
    locator: JString<'local>,
    node: JString<'local>,
    public_key: JString<'local>,
    dns_endpoint: JString<'local>,
) -> i64 {
    let result = caller.with_env(|env| -> errors::Result<i64> {
        if descriptor < 0 || rules.len(env)? > 4096 * 5 {
            return Ok(0);
        }
        let rules = env.convert_byte_array(rules)?;
        let Some(policy) = parse_policy(mode, &rules) else {
            return Ok(0);
        };
        let directory = PathBuf::from(directory.try_to_string(env)?);
        let Some(target) = parse_optional_chat_target(
            &locator.try_to_string(env)?,
            &node.try_to_string(env)?,
            &public_key.try_to_string(env)?,
        ) else {
            return Ok(0);
        };
        let Ok(upstream) = DnsUpstream::parse(&dns_endpoint.try_to_string(env)?) else {
            return Ok(0);
        };
        let vm = env.get_java_vm()?;
        let peer = env.new_global_ref(service)?;
        // SAFETY: the private service method borrows an open ParcelFileDescriptor
        // for this call. Duplicate it before returning and never close its copy.
        let borrowed = unsafe { BorrowedFd::borrow_raw(descriptor) };
        let Ok(fd) = rustix::io::fcntl_dupfd_cloexec(borrowed, 0) else {
            return Ok(0);
        };
        let Ok(mut active) = ACTIVE.lock() else {
            return Ok(0);
        };
        if active.is_some() {
            return Ok(0);
        }
        let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
        let (stop, stopped) = oneshot::channel();
        let callbacks = Arc::new(Callbacks { vm, peer, id });
        #[cfg(feature = "fleet-hub-publisher")]
        let publisher_protector = Arc::new(PublisherRelayProtector(callbacks.clone()));
        *active = Some(Active {
            id,
            stop: Some(stop),
            hub_token,
        });

        let launched = std::thread::Builder::new()
            .name("harw-vpn".into())
            .spawn(move || {
                let status = match tokio::runtime::Builder::new_multi_thread()
                    .worker_threads(2)
                    .enable_all()
                    .build()
                {
                    Ok(runtime) => runtime.block_on(run(
                        fd,
                        directory,
                        policy,
                        seed as u64,
                        stopped,
                        callbacks.clone(),
                        hub_token,
                        target,
                        upstream,
                    )),
                    Err(_) => TUN_FAILED,
                };
                detach_hub(hub_token, id);
                if let Ok(mut active) = ACTIVE.lock() {
                    #[cfg(feature = "fleet-hub-publisher")]
                    publisher_relays::stop_vpn(hub_token, id);
                    *active = None;
                }
                callbacks.status(status);
            });
        if launched.is_err() {
            *active = None;
            return Ok(0);
        }
        #[cfg(feature = "fleet-hub-publisher")]
        publisher_relays::set_vpn(hub_token, id, publisher_protector);
        Ok(id)
    });
    match result.into_outcome() {
        Outcome::Ok(id) => id,
        _ => 0,
    }
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_dev_harw_mobile_HarwVpnService_nativeStop(
    _caller: EnvUnowned<'_>,
    _service: JObject<'_>,
    id: i64,
) {
    if let Ok(mut active) = ACTIVE.lock()
        && let Some(active) = active.as_mut().filter(|active| active.id == id)
        && let Some(stop) = active.stop.take()
    {
        #[cfg(feature = "fleet-hub-publisher")]
        publisher_relays::stop_vpn(active.hub_token, id);
        detach_hub(active.hub_token, id);
        let _ = stop.send(());
    }
}

async fn run(
    fd: OwnedFd,
    directory: PathBuf,
    policy: Policy,
    seed: u64,
    stopped: oneshot::Receiver<()>,
    callbacks: Arc<Callbacks>,
    hub_token: i64,
    target: Option<ChatTarget>,
    upstream: Option<DnsUpstream>,
) -> i32 {
    let Ok(tun) = Tun::new(fd) else {
        return TUN_FAILED;
    };
    let config = OnionClientConfig::new(directory.join("state"), directory.join("cache"));
    let Ok(client) = ProtectedOnionClient::new(&config, callbacks.clone()) else {
        return TOR_FAILED;
    };
    let client = Arc::new(client);
    callbacks.status(STARTING);
    let boot_client = client.clone();
    let boot_callbacks = callbacks.clone();
    let bootstrap = async move {
        let mut retry = Duration::from_secs(1);
        loop {
            if boot_client.bootstrap().await.is_ok() {
                if !attach_hub(hub_token, boot_callbacks.id, target, &boot_client) {
                    return TOR_FAILED;
                }
                boot_callbacks.status(READY);
                return std::future::pending().await;
            }
            boot_callbacks.status(TOR_RETRYING);
            tokio::time::sleep(retry).await;
            retry = (retry * 2).min(Duration::from_secs(30));
        }
    };
    let dns = HUB.lock().ok().and_then(|hub| {
        hub.owner
            .as_ref()
            .filter(|owner| owner.token == hub_token)
            .map(|owner| owner.dns.clone())
    });
    let Some(dns) = dns else {
        return TOR_FAILED;
    };
    let engine = TunnelEngine::with_dns(policy, Instant::now(), seed, dns);
    let upstream = upstream.map(Arc::new);
    let tunnel = run_tunnel(
        tun,
        engine,
        |flow| callbacks.owner(flow),
        move |destination, timeout| {
            let client = client.clone();
            let upstream = upstream.clone();
            async move { dial_with_arti(&client, upstream.as_deref(), destination, timeout).await }
        },
        async {
            let _ = stopped.await;
        },
    );
    tokio::select! {
        status = bootstrap => status,
        result = tunnel => match result {
            Ok(()) => STOPPED,
            Err(_) => TUN_FAILED,
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use harw_session_remote::ChannelLiveness;

    fn target(node: &str, key: u8) -> Result<ChatTarget, &'static str> {
        let onion = "2gzyxa5ihm7nsggfxnu52rck2vv4rvmdlkiu3zzui5du4xyclen53wid.onion:443"
            .parse()
            .map_err(|_| "fixture locator")?;
        Ok(ChatTarget {
            onion,
            node: NodeId::try_from_str(node).map_err(|_| "fixture node")?,
            fingerprint: [key; 32],
        })
    }

    #[test]
    fn exact_gate_changes_retire_old_optional_routes_without_main_link() -> Result<(), &'static str>
    {
        let mut hub = HubState::default();
        let target = target("worker", 1)?;
        assert!(hub.client(&target)?.is_none());
        let ordinary = ChannelLiveness::new(ConnectCancellation::new(), Some(hub.lifetime.clone()));
        hub.claim(
            1,
            DnsLeases::in_namespace(1).ok_or("fixture DNS ownership")?,
        );
        assert!(ordinary.is_retired());
        assert!(hub.client(&target).is_err());
        let first = hub.lifetime.clone();

        hub.claim(
            2,
            DnsLeases::in_namespace(2).ok_or("fixture DNS ownership")?,
        );
        assert!(first.is_cancelled());
        let replacement = hub.lifetime.clone();
        hub.release(1);
        assert!(!replacement.is_cancelled());
        assert!(hub.client(&target).is_err());
        hub.release(2);
        assert!(replacement.is_cancelled());
        assert!(hub.client(&target)?.is_none());
        assert!(ordinary.is_retired());
        Ok(())
    }

    #[test]
    fn chat_retarget_requires_current_vpn_owner_worker_and_epoch() -> Result<(), &'static str> {
        let mut hub = HubState::default();
        let first = target("worker", 1)?;
        let next = target("worker", 2)?;
        hub.claim(
            1,
            DnsLeases::in_namespace(1).ok_or("fixture DNS ownership")?,
        );
        let owner = hub.owner.as_mut().ok_or("fixture owner")?;
        owner.worker = Some(8);
        owner.target = Some(first.clone());
        let dns = Arc::clone(&owner.dns);
        let epoch = hub.chat_epoch(1, 8).ok_or("fixture route")?;
        let old_scope = hub.lifetime.clone();
        assert!(!hub.retarget(2, 8, epoch, Some(next.clone())));
        assert!(!hub.retarget(1, 9, epoch, Some(next.clone())));
        assert!(!old_scope.is_cancelled());
        assert!(hub.retarget(1, 8, epoch, Some(next.clone())));
        assert!(old_scope.is_cancelled());
        assert!(!hub.retarget(1, 8, epoch, Some(first.clone())));
        assert!(matches!(
            hub.client(&first),
            Err("VPN does not own this hub route")
        ));
        assert!(matches!(hub.client(&next), Err("VPN Tor is not ready")));
        let version = hub.chat_epoch(1, 8).ok_or("new route")?;
        let owner = hub.owner.as_ref().ok_or("retained owner")?;
        assert_eq!(owner.target.as_ref(), Some(&next));
        assert!(Arc::ptr_eq(&owner.dns, &dns));

        hub.claim(
            2,
            DnsLeases::in_namespace(2).ok_or("fixture restarted policy")?,
        );
        assert!(!hub.retarget(1, 8, version, Some(next)));
        assert!(
            hub.owner
                .as_ref()
                .is_some_and(|owner| owner.target.is_none())
        );
        Ok(())
    }
}
