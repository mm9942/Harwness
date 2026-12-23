//! The further checks of a schedule the owner approved for them. Every check
//! only reads and stays silent. One that cannot be read is unknown and never
//! ends the run; something this computer does not have is absent.

use std::{
    fs::File,
    io::{self, ErrorKind, Read as _},
    net::{IpAddr, SocketAddr},
    os::unix::{ffi::OsStrExt as _, fs::MetadataExt as _},
    path::Path,
};

use harw_config::ResolvedConfig;
use harw_node_listener::DeviceRegistry;
use harw_ops::workbench::agenda::{
    ExpiryBucket, ExtendedHealth, HealthCheck, HealthReason, HealthRow, HealthState, SetupHealth,
    SetupScope,
};
use harw_session_host::uia_grants::UNTIL_REVOKED;
use harw_types::{ContentDigest, DeviceId, PermissionTier};
use jiff::Timestamp;

use crate::{
    admin::{enroll::client_locator_dir, membership::Registry},
    lifecycle::{GatewayObservation, gateway_observation},
    onion_identity::{public_locator, publication_fence::ClientPublicationFence},
    session_serve::SessionServeConfig,
    session_serve_remote::remote_state_dir_for_profile,
    setup_cmd::{
        journal::{Journal, Phase},
        local::{CHANGED, Site},
        plan_store,
    },
    update_cmd::{UpdateObservation, observe_update},
};

type Finding = (HealthState, HealthReason);

const UNREADABLE: Finding = (HealthState::Unknown, HealthReason::Unreadable);
const NOT_CONFIGURED: Finding = (HealthState::Absent, HealthReason::NotConfigured);
/// Of one table in `/proc/net`. A longer one is not judged.
const TABLE_BYTES: u64 = 4 * 1024 * 1024;
const DAY: i64 = 24 * 60 * 60;

/// [`super::scheduled_health`] with the further checks. Its errors still
/// suspend the schedule. `grant_end` is the end of the owner's own access and
/// `user_id` limits the device check to devices of the same person.
///
/// Asks the service manager and, only if the scope allows it, sends one
/// request. Never call it under a guard of the notebook.
pub(crate) fn extended_health(
    home: &Path,
    profile: &str,
    receipt: ContentDigest,
    scope: &SetupScope,
    grant_end: Timestamp,
    user_id: &str,
) -> Result<SetupHealth, String> {
    let mut health = super::scheduled_health(home, profile, receipt)?;
    let site = Site::open(home)?;
    if site.profile_name != profile {
        return Err(CHANGED.into());
    }
    let config = health
        .auth_file_private
        .then(|| resolve(&site).ok())
        .flatten();

    // The unit names the home as it was given, not its canonical form.
    let gateway = gateway(gateway_observation(home).ok());
    let found = config.as_ref().and_then(|config| {
        let runtime = std::env::var("XDG_RUNTIME_DIR").ok();
        endpoints(&site, config, runtime.as_deref())
    });
    let (update, latest_version) = update(observe_update(home, scope.online_update_check));
    let (access, expires_within) = expiry(
        access_ends(&site, user_id),
        grant_end,
        Timestamp::now().as_second(),
    );
    let configuration = if health.configuration_revision == scope.baseline {
        (HealthState::Pass, HealthReason::Unchanged)
    } else {
        (HealthState::Warn, HealthReason::Drifted)
    };
    let rows = HealthCheck::ALL
        .into_iter()
        .map(|check| {
            let (state, reason) = match check {
                HealthCheck::GatewayService => gateway,
                HealthCheck::LocalListener => listener(found.as_deref(), gateway.0),
                HealthCheck::Update => update,
                HealthCheck::AccessExpiry => access,
                HealthCheck::OnionIdentity => onion(&site, config.as_ref()),
                HealthCheck::Configuration => configuration,
                HealthCheck::SetupSteps => steps(&site),
            };
            HealthRow {
                check,
                state,
                reason,
            }
        })
        .collect();
    health.extended = Some(ExtendedHealth {
        rows,
        expires_within,
        latest_version,
    });
    health.observed_at = Timestamp::now();
    Ok(health)
}

fn resolve(site: &Site) -> Result<ResolvedConfig, String> {
    site.resolve(&site.document(&site.require_root()?)?)
}

fn gateway(observed: Option<GatewayObservation>) -> Finding {
    match observed {
        Some(GatewayObservation::Running) => (HealthState::Pass, HealthReason::Running),
        Some(GatewayObservation::Stopped) => (HealthState::Fail, HealthReason::Stopped),
        Some(GatewayObservation::Absent) => (HealthState::Absent, HealthReason::NotInstalled),
        Some(GatewayObservation::Foreign) => (HealthState::Unknown, HealthReason::ForeignService),
        None => UNREADABLE,
    }
}

/// One flag for each expected endpoint, or `None` if that cannot be told.
fn listener(found: Option<&[bool]>, gateway: HealthState) -> Finding {
    match found {
        None => UNREADABLE,
        Some([]) => NOT_CONFIGURED,
        Some(found) if found.iter().all(|found| *found) => {
            (HealthState::Pass, HealthReason::Listening)
        }
        // Without a gateway nobody has to listen.
        Some(_) => match gateway {
            HealthState::Absent => (HealthState::Absent, HealthReason::NotInstalled),
            HealthState::Unknown => UNREADABLE,
            HealthState::Pass | HealthState::Warn | HealthState::Fail => {
                (HealthState::Fail, HealthReason::NotListening)
            }
        },
    }
}

/// Looks both local endpoints up in the socket tables of the kernel. A
/// connection would reach the gateway as a client.
fn endpoints(site: &Site, config: &ResolvedConfig, runtime_dir: Option<&str>) -> Option<Vec<bool>> {
    let socket =
        SessionServeConfig::for_profile(&site.home, &site.home, &site.profile, None, runtime_dir)
            .socket;
    let remote = &config.harness.session_listener;
    let address = if remote.enabled && !remote.onion_only {
        let address = crate::session_listener::resolve_listen(remote).ok()?;
        // A port chosen at the start is written nowhere.
        if address.port() == 0 {
            return None;
        }
        Some(address)
    } else {
        None
    };
    listening(&socket, address)
}

fn listening(socket: &Path, address: Option<SocketAddr>) -> Option<Vec<bool>> {
    let mut found = Vec::new();
    // The session socket is optional and exists only once it was asked for.
    match socket.symlink_metadata() {
        Ok(file) => {
            let same = |path: &Path| {
                path == socket
                    || path.file_name() == socket.file_name()
                        && path.symlink_metadata().is_ok_and(|other| {
                            (other.dev(), other.ino()) == (file.dev(), file.ino())
                        })
            };
            let table = table("/proc/net/unix").ok()?;
            found.push(
                table
                    .split(|byte| *byte == b'\n')
                    .filter_map(unix_listener)
                    .any(same),
            );
        }
        Err(error) if error.kind() == ErrorKind::NotFound => {}
        Err(_) => return None,
    }
    if let Some(address) = address {
        let mut tables = table("/proc/net/tcp").ok()?;
        match table("/proc/net/tcp6") {
            Ok(more) => tables.extend(more),
            Err(error) if error.kind() == ErrorKind::NotFound => {}
            Err(_) => return None,
        }
        found.push(
            String::from_utf8_lossy(&tables)
                .lines()
                .filter_map(tcp_listener)
                .any(|bound| covers(bound, address)),
        );
    }
    Some(found)
}

fn table(path: &str) -> io::Result<Vec<u8>> {
    let mut bytes = Vec::new();
    File::open(path)?
        .take(TABLE_BYTES + 1)
        .read_to_end(&mut bytes)?;
    if bytes.len() as u64 > TABLE_BYTES {
        return Err(ErrorKind::InvalidData.into());
    }
    Ok(bytes)
}

/// The path of a listening socket in a line of `/proc/net/unix`.
fn unix_listener(line: &[u8]) -> Option<&Path> {
    let mut rest = line;
    let mut accepts = false;
    // Address, count, protocol, flags, type, state and inode. A socket
    // without a path ends with the inode.
    for field in 0..7 {
        rest = rest.trim_ascii_start();
        let end = rest.iter().position(|byte| *byte == b' ')?;
        if field == 3 {
            accepts = &rest[..end] == b"00010000";
        }
        rest = &rest[end..];
    }
    let path = rest.strip_prefix(b" ")?;
    accepts.then(|| Path::new(std::ffi::OsStr::from_bytes(path)))
}

/// The address of a listening socket in a line of `/proc/net/tcp` or `tcp6`.
fn tcp_listener(line: &str) -> Option<SocketAddr> {
    let mut fields = line.split_ascii_whitespace();
    let (ip, port) = fields.nth(1)?.split_once(':')?;
    if fields.nth(1)? != "0A" {
        return None;
    }
    // The kernel prints each word of the address in the byte order of the host.
    let word = |at: usize| {
        let word = u32::from_str_radix(ip.get(at..at + 8)?, 16).ok()?;
        Some(word.to_ne_bytes())
    };
    let ip = match ip.len() {
        8 => IpAddr::from(word(0)?),
        32 => {
            let mut bytes = [0; 16];
            for (index, part) in bytes.chunks_exact_mut(4).enumerate() {
                part.copy_from_slice(&word(index * 8)?);
            }
            IpAddr::from(bytes)
        }
        _ => return None,
    };
    Some(SocketAddr::new(ip, u16::from_str_radix(port, 16).ok()?))
}

/// Whether a socket at `bound` serves `expected`, also through a wildcard.
fn covers(bound: SocketAddr, expected: SocketAddr) -> bool {
    let (ip, expected_ip) = (bound.ip().to_canonical(), expected.ip().to_canonical());
    bound.port() == expected.port()
        && (ip == expected_ip || ip.is_unspecified() && (ip.is_ipv6() || expected_ip.is_ipv4()))
}

fn update(observed: UpdateObservation) -> (Finding, Option<String>) {
    let finding = match observed {
        UpdateObservation::Available(version) if ExtendedHealth::valid_version(&version) => {
            return (
                (HealthState::Warn, HealthReason::UpdateAvailable),
                Some(version),
            );
        }
        UpdateObservation::Available(_) | UpdateObservation::Unreadable => UNREADABLE,
        UpdateObservation::Current => (HealthState::Pass, HealthReason::UpToDate),
        UpdateObservation::Dismissed => (HealthState::Pass, HealthReason::UpdateDismissed),
        UpdateObservation::NotChecked => (HealthState::Unknown, HealthReason::NotChecked),
        UpdateObservation::Stale => (HealthState::Unknown, HealthReason::Stale),
        UpdateObservation::OtherChannel => (HealthState::Unknown, HealthReason::OtherChannel),
        UpdateObservation::Failed => (HealthState::Unknown, HealthReason::CheckFailed),
    };
    (finding, None)
}

/// The stored role ends of the devices of `user_id` that still have access.
fn access_ends(site: &Site, user_id: &str) -> Option<Vec<i64>> {
    let dir = remote_state_dir_for_profile(&site.home, &site.profile_name).ok()?;
    if !present(&dir)? {
        return Some(Vec::new());
    }
    let roles = DeviceRegistry::new(&dir);
    // With damaged ends the registry scan below would log a warning per run.
    roles.role_end(&DeviceId::from_str("unused")).ok()?;
    let mut ends = Vec::new();
    for row in Registry::open(dir).ok()?.access_members().ok()? {
        let own = row
            .member
            .as_ref()
            .is_some_and(|member| member.user_id == user_id);
        // The role of an owner never ends, whatever is stored for it.
        if own && !row.ended && row.record.tier != PermissionTier::Owner {
            ends.extend(roles.role_end(&row.record.device).ok()?);
        }
    }
    Some(ends)
}

/// `None` if the path cannot be examined.
fn present(path: &Path) -> Option<bool> {
    match path.symlink_metadata() {
        Ok(_) => Some(true),
        Err(error) if error.kind() == ErrorKind::NotFound => Some(false),
        Err(_) => None,
    }
}

fn expiry(
    ends: Option<Vec<i64>>,
    grant_end: Timestamp,
    now: i64,
) -> (Finding, Option<ExpiryBucket>) {
    let Some(ends) = ends else {
        return (UNREADABLE, None);
    };
    let own = (grant_end != UNTIL_REVOKED).then(|| grant_end.as_second());
    let Some(end) = ends.into_iter().chain(own).min() else {
        return ((HealthState::Pass, HealthReason::NoExpiry), None);
    };
    let left = end.saturating_sub(now);
    let bucket = if left <= DAY {
        ExpiryBucket::Day1
    } else if left <= 7 * DAY {
        ExpiryBucket::Days7
    } else if left <= 30 * DAY {
        ExpiryBucket::Days30
    } else {
        return ((HealthState::Pass, HealthReason::NotSoon), None);
    };
    ((HealthState::Warn, HealthReason::ExpiresSoon), Some(bucket))
}

/// Compares the public address files only. No key file is opened.
fn onion(site: &Site, config: Option<&ResolvedConfig>) -> Finding {
    let Some(config) = config else {
        return UNREADABLE;
    };
    let listener = &config.harness.session_listener;
    if !(listener.enabled && listener.onion) || config.infrastructure.is_none() {
        return NOT_CONFIGURED;
    }
    let Ok(remote) = remote_state_dir_for_profile(&site.home, &site.profile_name) else {
        return UNREADABLE;
    };
    match present(&remote) {
        Some(true) => match ClientPublicationFence::retained(&remote) {
            Ok(Some(_)) => return (HealthState::Pass, HealthReason::Managed),
            Ok(None) => {}
            Err(_) => return UNREADABLE,
        },
        Some(false) => {}
        None => return UNREADABLE,
    }
    let Ok(dir) = client_locator_dir(&site.home, config) else {
        return UNREADABLE;
    };
    match public_locator(&dir) {
        Ok(Some(_)) => (HealthState::Pass, HealthReason::Ready),
        Ok(None) => NOT_CONFIGURED,
        Err(_) if dir.read_dir().is_ok() => (HealthState::Warn, HealthReason::Incomplete),
        Err(_) => UNREADABLE,
    }
}

/// Only what the receipts of the active plan say. No step is probed again.
fn steps(site: &Site) -> Finding {
    let plan = match plan_store::read(site) {
        Ok(Some(plan)) if !plan.cancelled => plan,
        Ok(_) => return (HealthState::Absent, HealthReason::NoPlan),
        Err(_) => return UNREADABLE,
    };
    let Ok(Some(journal)) = Journal::observe(site, plan.id) else {
        return UNREADABLE;
    };
    worst(
        plan.receipts
            .iter()
            .filter(|(step, _)| !plan.skipped.contains(step))
            .map(|(_, id)| step(&journal, *id)),
    )
}

fn step(journal: &Journal<'_>, id: ContentDigest) -> Finding {
    let read = || journal.phase(id).ok().flatten();
    let mut phase = read();
    let mut busy = false;
    if phase == Some(Phase::Admitted) {
        match journal.busy() {
            Ok(true) => busy = true,
            // The step may have ended between the two reads.
            Ok(false) => phase = read(),
            Err(_) => phase = None,
        }
    }
    receipt(phase, busy)
}

fn receipt(phase: Option<Phase>, busy: bool) -> Finding {
    match phase {
        Some(Phase::Verified) => (HealthState::Pass, HealthReason::Settled),
        Some(Phase::Blocked) => (HealthState::Fail, HealthReason::StepFailed),
        Some(Phase::Admitted) if busy => (HealthState::Pass, HealthReason::StepRunning),
        Some(Phase::Admitted) => (HealthState::Warn, HealthReason::StepUncertain),
        None => UNREADABLE,
    }
}

fn worst(steps: impl Iterator<Item = Finding>) -> Finding {
    steps
        .max_by_key(|(state, reason)| match state {
            HealthState::Fail => 4,
            HealthState::Warn => 3,
            HealthState::Unknown => 2,
            HealthState::Pass | HealthState::Absent => {
                u8::from(*reason == HealthReason::StepRunning)
            }
        })
        .unwrap_or((HealthState::Pass, HealthReason::Settled))
}

#[cfg(test)]
mod tests {
    use std::{
        fs,
        net::{Ipv4Addr, Ipv6Addr, TcpListener},
        os::unix::net::UnixListener,
        path::PathBuf,
    };

    use clap::Parser as _;
    use serde_json::Value;

    use super::*;
    use crate::{
        cli::{Cli, Command},
        setup_cmd::flow::run,
    };

    type TestResult<T = ()> = Result<T, Box<dyn std::error::Error + Send + Sync>>;

    async fn setup(home: &Path, argv: &[&str]) -> TestResult<Value> {
        let cli = Cli::try_parse_from([&["harw", "setup"][..], argv].concat())?;
        let Some(Command::Setup { action }) = cli.command else {
            return Err("unexpected command".into());
        };
        Ok(run(home, action).await?)
    }

    fn text(result: &Value, field: &str) -> TestResult<String> {
        Ok(result[field].as_str().ok_or("missing field")?.to_owned())
    }

    /// A home as the setup leaves it, with the receipt of its bootstrap.
    async fn bootstrapped(home: &Path) -> TestResult<ContentDigest> {
        let plan = setup(home, &["plan", "--step", "bootstrap"]).await?;
        let token = text(&plan, "confirm")?;
        let resume = ["resume", "--step", "bootstrap", "--confirm", token.as_str()];
        assert_eq!(setup(home, &resume).await?["state"], "verified");
        Ok(text(&plan, "receipt_id")?.parse()?)
    }

    #[test]
    fn a_missing_service_is_no_finding_and_silence_is_no_stop() {
        use GatewayObservation as Seen;
        for (observed, state) in [
            (Some(Seen::Running), HealthState::Pass),
            (Some(Seen::Stopped), HealthState::Fail),
            (Some(Seen::Absent), HealthState::Absent),
            (Some(Seen::Foreign), HealthState::Unknown),
            (None, HealthState::Unknown),
        ] {
            assert_eq!(gateway(observed).0, state);
        }
    }

    #[test]
    fn a_missing_endpoint_fails_only_with_an_installed_gateway() {
        use HealthState::{Absent, Fail, Pass, Unknown, Warn};
        let cases: [(Option<&[bool]>, HealthState, HealthState); 8] = [
            (None, Pass, Unknown),
            (Some(&[]), Fail, Absent),
            (Some(&[true, true]), Unknown, Pass),
            (Some(&[true, false]), Pass, Fail),
            (Some(&[false]), Warn, Fail),
            (Some(&[false]), Fail, Fail),
            (Some(&[false]), Absent, Absent),
            (Some(&[false]), Unknown, Unknown),
        ];
        for (found, gateway, state) in cases {
            assert_eq!(listener(found, gateway).0, state);
        }
    }

    #[test]
    fn the_unix_table_yields_listening_paths_only() {
        let path = |line: &str| unix_listener(line.as_bytes()).map(Path::to_owned);
        for (line, expected) in [
            (
                "000000005b0e7909: 00000002 00000000 00010000 0001 01 11162 /run/a b/session.sock",
                Some("/run/a b/session.sock"),
            ),
            (
                "0000000015a74d6a: 00000002 00000000 00010000 0001 01  8289 /run/session.sock",
                Some("/run/session.sock"),
            ),
            (
                "0000000015a74d6a: 00000003 00000000 00000000 0001 03  8289 /run/session.sock",
                None,
            ),
            (
                "000000000c6c7681: 00000002 00000000 00010000 0001 01  6741",
                None,
            ),
            (
                "Num       RefCount Protocol Flags    Type St Inode Path",
                None,
            ),
            ("", None),
        ] {
            assert_eq!(path(line), expected.map(PathBuf::from), "{line}");
        }
    }

    // One line as the kernel of this host would print it.
    fn line(address: SocketAddr, state: &str) -> String {
        let words = |bytes: &[u8]| {
            bytes
                .chunks_exact(4)
                .map(|part| {
                    let word = u32::from_ne_bytes([part[0], part[1], part[2], part[3]]);
                    format!("{word:08X}")
                })
                .collect::<String>()
        };
        let ip = match address.ip() {
            IpAddr::V4(ip) => words(&ip.octets()),
            IpAddr::V6(ip) => words(&ip.octets()),
        };
        let port = address.port();
        format!("   0: {ip}:{port:04X} 00000000:0000 {state} 00000000:00000000 00:00000000")
    }

    #[test]
    fn the_tcp_table_yields_listening_addresses_and_wildcards() {
        let port = 9035;
        let at = |ip: IpAddr| SocketAddr::new(ip, port);
        let v4 = at(Ipv4Addr::LOCALHOST.into());
        let v6 = at(Ipv6Addr::LOCALHOST.into());
        let mapped = at(Ipv4Addr::LOCALHOST.to_ipv6_mapped().into());
        let any_v4 = at(Ipv4Addr::UNSPECIFIED.into());
        let any_v6 = at(Ipv6Addr::UNSPECIFIED.into());
        for address in [v4, v6, mapped, any_v4, any_v6] {
            assert_eq!(tcp_listener(&line(address, "0A")), Some(address));
            assert_eq!(tcp_listener(&line(address, "01")), None);
        }
        for damaged in ["", "  sl  local_address rem_address   st", "0: 7F:1 0:0 0A"] {
            assert_eq!(tcp_listener(damaged), None);
        }
        for (bound, expected, covered) in [
            (v4, v4, true),
            (mapped, v4, true),
            (any_v4, v4, true),
            (any_v6, v4, true),
            (any_v6, v6, true),
            (any_v4, v6, false),
            (v6, v4, false),
            (v4, any_v4, false),
            (SocketAddr::new(v4.ip(), port + 1), v4, false),
        ] {
            assert_eq!(covers(bound, expected), covered, "{bound} {expected}");
        }
    }

    #[test]
    fn endpoints_are_found_without_a_connection() -> TestResult {
        let temp = tempfile::tempdir()?;
        let path = temp.path().join("session.sock");
        let tcp = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
        let address = tcp.local_addr()?;
        assert_eq!(listening(&path, None), Some(vec![]));
        let unix = UnixListener::bind(&path)?;
        unix.set_nonblocking(true)?;
        tcp.set_nonblocking(true)?;
        assert_eq!(listening(&path, Some(address)), Some(vec![true, true]));
        // Another spelling of the directory names the same socket.
        let alias = temp.path().join("alias");
        std::os::unix::fs::symlink(temp.path(), &alias)?;
        assert_eq!(
            listening(&alias.join("session.sock"), None),
            Some(vec![true])
        );
        assert!(unix.accept().is_err() && tcp.accept().is_err());
        // A crash leaves the file of the socket behind.
        drop(unix);
        assert_eq!(listening(&path, None), Some(vec![false]));
        Ok(())
    }

    #[test]
    fn only_a_clean_newer_version_is_an_update() {
        use UpdateObservation as Seen;
        assert_eq!(
            update(Seen::Available("9.9.9-beta.1".into())),
            (
                (HealthState::Warn, HealthReason::UpdateAvailable),
                Some("9.9.9-beta.1".to_owned())
            )
        );
        for (observed, finding) in [
            (Seen::Available("9.9.9 /home".into()), UNREADABLE),
            (Seen::Unreadable, UNREADABLE),
            (Seen::Current, (HealthState::Pass, HealthReason::UpToDate)),
            (
                Seen::Dismissed,
                (HealthState::Pass, HealthReason::UpdateDismissed),
            ),
            (
                Seen::NotChecked,
                (HealthState::Unknown, HealthReason::NotChecked),
            ),
            (Seen::Stale, (HealthState::Unknown, HealthReason::Stale)),
            (
                Seen::OtherChannel,
                (HealthState::Unknown, HealthReason::OtherChannel),
            ),
            (
                Seen::Failed,
                (HealthState::Unknown, HealthReason::CheckFailed),
            ),
        ] {
            assert_eq!(update(observed), (finding, None));
        }
    }

    #[test]
    fn the_nearest_end_decides_and_a_border_belongs_to_the_nearer_range() -> TestResult {
        let now = 1_790_000_000;
        for (left, bucket) in [
            (-1, Some(ExpiryBucket::Day1)),
            (DAY, Some(ExpiryBucket::Day1)),
            (DAY + 1, Some(ExpiryBucket::Days7)),
            (7 * DAY, Some(ExpiryBucket::Days7)),
            (7 * DAY + 1, Some(ExpiryBucket::Days30)),
            (30 * DAY, Some(ExpiryBucket::Days30)),
            (30 * DAY + 1, None),
        ] {
            let grant = Timestamp::from_second(now + left)?;
            let (finding, found) = expiry(Some(vec![now + 90 * DAY]), grant, now);
            assert_eq!(found, bucket);
            assert_eq!(finding.0 == HealthState::Warn, bucket.is_some());
            // The same for a device while the owner's access has no end.
            let device = expiry(Some(vec![now + left]), UNTIL_REVOKED, now);
            assert_eq!(device, (finding, found));
        }
        assert_eq!(
            expiry(Some(Vec::new()), UNTIL_REVOKED, now),
            ((HealthState::Pass, HealthReason::NoExpiry), None)
        );
        assert_eq!(expiry(None, UNTIL_REVOKED, now), (UNREADABLE, None));
        Ok(())
    }

    #[test]
    fn the_worst_step_decides() {
        let failed = receipt(Some(Phase::Blocked), false);
        let uncertain = receipt(Some(Phase::Admitted), false);
        let running = receipt(Some(Phase::Admitted), true);
        let settled = receipt(Some(Phase::Verified), false);
        let unknown = receipt(None, false);
        assert_eq!(failed.0, HealthState::Fail);
        assert_eq!(uncertain.0, HealthState::Warn);
        assert_eq!(running.0, HealthState::Pass);
        let order = [failed, uncertain, unknown, running, settled];
        for start in 0..order.len() {
            assert_eq!(worst(order[start..].iter().copied()), order[start]);
            assert_eq!(worst(order[start..].iter().rev().copied()), order[start]);
        }
        assert_eq!(worst(std::iter::empty()), settled);
    }

    #[tokio::test]
    async fn a_fresh_home_has_no_finding_and_names_nothing() -> TestResult {
        let temp = tempfile::tempdir()?;
        let home = temp.path().join("private-path-marker");
        let receipt = bootstrapped(&home).await?;
        let site = Site::open(&home)?;
        let basic = super::super::scheduled_health(&home, &site.profile_name, receipt)?;
        assert!(basic.extended.is_none());
        let scope = SetupScope {
            baseline: basic.configuration_revision,
            online_update_check: false,
        };
        let observe = || {
            extended_health(
                &home,
                &site.profile_name,
                receipt,
                &scope,
                UNTIL_REVOKED,
                "private-user-marker",
            )
        };
        let health = observe()?;
        let extended = health.extended.as_ref().ok_or("extended checks")?;
        assert!(extended.valid());
        // The gateway row describes the machine that runs this test.
        for (check, state, reason) in [
            (
                HealthCheck::Update,
                HealthState::Unknown,
                HealthReason::NotChecked,
            ),
            (
                HealthCheck::AccessExpiry,
                HealthState::Pass,
                HealthReason::NoExpiry,
            ),
            (
                HealthCheck::OnionIdentity,
                HealthState::Absent,
                HealthReason::NotConfigured,
            ),
            (
                HealthCheck::Configuration,
                HealthState::Pass,
                HealthReason::Unchanged,
            ),
            (
                HealthCheck::SetupSteps,
                HealthState::Absent,
                HealthReason::NoPlan,
            ),
        ] {
            assert_eq!(
                extended.row(check),
                Some(HealthRow {
                    check,
                    state,
                    reason
                })
            );
        }
        let config = resolve(&site)?;
        assert_eq!(endpoints(&site, &config, None), Some(Vec::new()));
        let stored = serde_json::to_string(&health)?;
        for private in ["marker", "/", "127.0.0.1", site.profile_name.as_str()] {
            assert!(!stored.contains(private), "{private}");
        }
        assert!(!home.join("version.json").exists());

        // A plan without a receipt has nothing to settle, and drift stays a
        // difference from the approved configuration.
        setup(&home, &["start", "--topology", "this-computer"]).await?;
        let file = site.profile.join("config.toml");
        let mut document = fs::read_to_string(&file)?;
        document.push_str("\n# changed\n");
        fs::write(&file, document)?;
        for _ in 0..2 {
            let health = observe()?;
            let extended = health.extended.as_ref().ok_or("extended checks")?;
            let reason = |check| extended.row(check).map(|row| row.reason);
            assert_eq!(reason(HealthCheck::SetupSteps), Some(HealthReason::Settled));
            assert_eq!(
                reason(HealthCheck::Configuration),
                Some(HealthReason::Drifted)
            );
        }
        // An unreadable check is unknown and does not end the run.
        fs::write(home.join("version.json"), "{}")?;
        fs::write(&file, "invalid = [")?;
        let health = observe()?;
        let extended = health.extended.as_ref().ok_or("extended checks")?;
        for check in [
            HealthCheck::LocalListener,
            HealthCheck::Update,
            HealthCheck::OnionIdentity,
        ] {
            assert_eq!(
                extended.row(check).map(|row| (row.state, row.reason)),
                Some(UNREADABLE)
            );
        }
        Ok(())
    }
}
