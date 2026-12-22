//! Push-only metadata events for the disposable Linux guest.
//!
//! The VM fixture owns a protected Unix `SOCK_SEQPACKET` listener. Connect
//! and authenticate it before confinement. Afterwards the only operation on
//! the connected descriptor is a nonblocking, single-record send. There is
//! no listener, command channel, retry queue or fallback destination here.
//! The installed filesystem probe remains disabled.
//!
//! See `push_only_guard.rs` for the source checks and `harw-sentinel::ipc`
//! for the existing JSON encoding of one SecurityEvent per packet.

use std::path::Path;

use harw_dod_signals::SecurityEvent;
#[cfg(target_os = "linux")]
use rustix::fd::OwnedFd;

use crate::error::ProbeError;

/// A sink takes one shaped event and reports only local transmission status.
pub trait EventSink: Send + Sync {
    fn send(&self, event: &SecurityEvent) -> Result<(), ProbeError>;
}

// Match the per-message buffer in harw-sentinel/src/ipc.rs. A Linux path
// may expand under JSON escaping. Fail before sending a partial packet.
const PACKET_BYTES: usize = 16_384;

fn encode_event<'a>(event: &SecurityEvent, packet: &'a mut [u8]) -> Result<&'a [u8], ProbeError> {
    let mut free = &mut *packet;
    serde_json::to_writer(&mut free, event).map_err(|_| ProbeError::MetadataUnavailable)?;
    let remaining = free.len();
    packet
        .get(..packet.len().saturating_sub(remaining))
        .ok_or(ProbeError::MetadataUnavailable)
}

#[cfg(target_os = "linux")]
struct SentinelSink {
    socket: OwnedFd,
}

const SOCKET_PATH: &str = "/run/harw/sentinel.sock";

fn fixed_path(socket: &Path) -> bool {
    // Path equality alone also admits aliases containing "//" or ".".
    socket.as_os_str() == std::ffi::OsStr::new(SOCKET_PATH)
}

fn trusted_directory(uid: u32, mode: u32) -> bool {
    uid == 0 && mode & 0o022 == 0
}

fn trusted_socket(uid: u32, gid: u32, mode: u32, links: u64) -> bool {
    uid == 0 && gid != 0 && mode & 0o7777 == 0o660 && links == 1
}

#[cfg(target_os = "linux")]
#[derive(PartialEq, Eq)]
struct Endpoint {
    run: (u64, u64),
    directory: (u64, u64),
    socket: (u64, u64, u32, i64, i64),
}

#[cfg(target_os = "linux")]
fn endpoint() -> Result<Endpoint, ProbeError> {
    use std::fs::symlink_metadata;
    use std::os::unix::fs::{FileTypeExt as _, MetadataExt as _};

    // Inspect each fixed component in order, never following the final
    // component of a lookup. An untrusted directory stops further traversal.
    let directory = |path| {
        let m = symlink_metadata(path).map_err(|_| ProbeError::MetadataUnavailable)?;
        if !m.is_dir() || !trusted_directory(m.uid(), m.mode()) {
            return Err(ProbeError::MetadataUnavailable);
        }
        Ok((m.dev(), m.ino()))
    };
    let run = directory("/run")?;
    let directory = directory("/run/harw")?;
    let m = symlink_metadata(SOCKET_PATH).map_err(|_| ProbeError::MetadataUnavailable)?;
    if !m.file_type().is_socket() || !trusted_socket(m.uid(), m.gid(), m.mode(), m.nlink()) {
        return Err(ProbeError::MetadataUnavailable);
    }
    Ok(Endpoint {
        run,
        directory,
        socket: (m.dev(), m.ino(), m.gid(), m.ctime(), m.ctime_nsec()),
    })
}

/// Authenticate the root-run guest fixture without sending a probe packet.
///
/// A full listen queue, an unavailable peer identity or an endpoint change
/// during setup fails closed. No payload is sent until all checks succeed.
#[cfg(target_os = "linux")]
pub(crate) fn metadata_sink(socket: &Path) -> Result<Box<dyn EventSink>, ProbeError> {
    use rustix::net::{self, AddressFamily, SocketAddrUnix, SocketFlags, SocketType};

    if !fixed_path(socket) {
        return Err(ProbeError::MetadataUnavailable);
    }
    let before = endpoint()?;
    let address = SocketAddrUnix::new(SOCKET_PATH).map_err(|_| ProbeError::MetadataUnavailable)?;
    let socket = net::socket_with(
        AddressFamily::UNIX,
        SocketType::SEQPACKET,
        SocketFlags::CLOEXEC | SocketFlags::NONBLOCK,
        None,
    )
    .map_err(|_| ProbeError::MetadataUnavailable)?;
    net::connect(&socket, &address).map_err(|_| ProbeError::MetadataUnavailable)?;
    let peer =
        net::sockopt::socket_peercred(&socket).map_err(|_| ProbeError::MetadataUnavailable)?;
    if peer.uid.as_raw() != 0 || peer.pid.as_raw_pid() <= 0 || endpoint()? != before {
        return Err(ProbeError::MetadataUnavailable);
    }
    Ok(Box::new(SentinelSink { socket }))
}

#[cfg(target_os = "linux")]
impl EventSink for SentinelSink {
    fn send(&self, event: &SecurityEvent) -> Result<(), ProbeError> {
        use rustix::net::SendFlags;

        let mut packet = [0; PACKET_BYTES];
        let bytes = encode_event(event, &mut packet)?;
        let flags = SendFlags::DONTWAIT | SendFlags::NOSIGNAL;
        let sent = rustix::net::send(&self.socket, bytes, flags)
            .map_err(|_| ProbeError::MetadataUnavailable)?;
        if sent != bytes.len() {
            return Err(ProbeError::MetadataUnavailable);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use harw_dod_signals::{EventKind, SecurityEvent};
    use harw_types::SensorId;

    use super::{PACKET_BYTES, encode_event};
    use crate::test_support::{TestResult, ctx};

    fn sample_event() -> SecurityEvent {
        SecurityEvent {
            sensor: SensorId::from_str("fsmon-0"),
            observed_at: jiff::Timestamp::UNIX_EPOCH,
            actor: None,
            kind: EventKind::FileWrite {
                path: "/srv/data/report.csv".to_owned(),
            },
        }
    }

    #[test]
    fn test_encode_event_round_trips_through_serde_json() -> TestResult {
        let event = sample_event();
        let mut packet = [0; PACKET_BYTES];
        let bytes = encode_event(&event, &mut packet).map_err(ctx("SecurityEvent serializes"))?;
        let decoded: SecurityEvent =
            serde_json::from_slice(bytes).map_err(ctx("round-trips through the wire format"))?;
        assert_eq!(decoded, event);
        Ok(())
    }

    #[test]
    fn test_encode_event_produces_valid_utf8_json() -> TestResult {
        let mut packet = [0; PACKET_BYTES];
        let bytes =
            encode_event(&sample_event(), &mut packet).map_err(ctx("SecurityEvent serializes"))?;
        let text = std::str::from_utf8(bytes).map_err(ctx("wire format is valid UTF-8"))?;
        assert!(text.contains("file-write"));
        Ok(())
    }

    #[test]
    fn oversized_event_never_produces_a_truncated_packet() {
        let mut event = sample_event();
        event.kind = EventKind::FileWrite {
            path: "x".repeat(PACKET_BYTES),
        };
        assert!(encode_event(&event, &mut [0; PACKET_BYTES]).is_err());
    }

    #[test]
    fn metadata_destination_has_one_literal_spelling() {
        use std::path::Path;

        assert!(super::fixed_path(Path::new("/run/harw/sentinel.sock")));
        for other in [
            "run/harw/sentinel.sock",
            "/run//harw/sentinel.sock",
            "/run/harw/./sentinel.sock",
            "/run/harw/sentinel.sock/",
            "/tmp/harw/sentinel.sock",
            "/run/harw/warden.sock",
        ] {
            assert!(!super::fixed_path(Path::new(other)));
        }
    }

    #[test]
    fn metadata_destination_requires_a_protected_directory_and_private_socket() {
        use super::{trusted_directory, trusted_socket};

        assert!(trusted_directory(0, 0o755));
        assert!(!trusted_directory(10, 0o755));
        assert!(!trusted_directory(0, 0o775));
        assert!(!trusted_directory(0, 0o757));
        assert!(trusted_socket(0, 21, 0o660, 1));
        assert!(!trusted_socket(1, 21, 0o660, 1));
        assert!(!trusted_socket(0, 0, 0o660, 1));
        assert!(!trusted_socket(0, 21, 0o666, 1));
        assert!(!trusted_socket(0, 21, 0o1660, 1));
        assert!(!trusted_socket(0, 21, 0o660, 2));
    }
}
