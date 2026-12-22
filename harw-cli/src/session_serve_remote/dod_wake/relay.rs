//! The only outbound handoff from the gateway is to a fixed local systemd
//! socket. This module has no HTTP client, FCM credential or DoD event input.

use std::{
    io::{Read, Write},
    net::Shutdown,
    os::unix::{
        fs::{FileTypeExt as _, MetadataExt as _},
        net::UnixStream,
    },
    time::{Duration, Instant},
};

use harw_protocol::PortError;
use rustix::net::{self, AddressFamily, SocketAddrUnix, SocketFlags, SocketType};
use serde::Serialize;
use zeroize::Zeroizing;

const RUN: &str = "/run/harw-dod-relay";
const PATH: &str = "/run/harw-dod-relay/wake.sock";
const MAX_FRAME: usize = 4608;
const TTL: i64 = 25;
const TIMEOUT: Duration = Duration::from_secs(12);

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Outcome {
    Accepted,
    Invalid,
    Unavailable,
}

#[derive(Serialize)]
struct Envelope<'a> {
    version: u8,
    token: &'a str,
    hint: &'a str,
    expires_unix: i64,
}

pub(super) struct Handoff {
    socket: UnixStream,
    hint: String,
}

fn unavailable() -> PortError {
    PortError::Busy("DoD wake relay unavailable".into())
}

pub(super) fn configured() -> bool {
    ["/run", RUN].into_iter().all(|dir| {
        std::fs::symlink_metadata(dir)
            .is_ok_and(|m| m.file_type().is_dir() && m.uid() == 0 && m.mode() & 0o022 == 0)
    }) && std::fs::symlink_metadata(PATH).is_ok_and(|m| {
        m.file_type().is_socket() && m.uid() == 0 && m.nlink() == 1 && m.mode() & 0o7777 == 0o660
    })
}

impl Handoff {
    /// Connect without waiting for space in the queue. An overloaded or
    /// absent relay cannot delay policy changes or the durable inbox.
    pub(super) fn connect() -> Result<Self, PortError> {
        if !configured() {
            return Err(unavailable());
        }
        let addr = SocketAddrUnix::new(PATH).map_err(|_| unavailable())?;
        let fd = net::socket_with(
            AddressFamily::UNIX,
            SocketType::STREAM,
            SocketFlags::CLOEXEC | SocketFlags::NONBLOCK,
            None,
        )
        .map_err(|_| unavailable())?;
        net::connect(&fd, &addr).map_err(|_| unavailable())?;
        let peer = net::sockopt::socket_peercred(&fd).map_err(|_| unavailable())?;
        if peer.uid.as_raw() != 0 || peer.pid.as_raw_pid() != 1 || !configured() {
            return Err(unavailable());
        }
        let mut random = [0; 32];
        getrandom::fill(&mut random).map_err(|_| unavailable())?;
        let hint = data_encoding::HEXLOWER.encode(&random);
        Ok(Self {
            socket: fd.into(),
            hint,
        })
    }

    /// The caller holds the grant, policy and current registration. Use
    /// exactly one nonblocking write. A partial frame has no newline and can
    /// never be forwarded. Wait for the response only after releasing locks.
    pub(super) fn submit(
        &mut self,
        token: &str,
        registration_expiry: i64,
    ) -> Result<(), PortError> {
        let now = jiff::Timestamp::now().as_second();
        let expires_unix = registration_expiry.min(now.saturating_add(TTL));
        if now <= 0 || expires_unix <= now || !harw_protocol::dod::WakeRequest::valid_token(token) {
            return Err(PortError::Revoked);
        }
        // Leave no reallocated token-bearing Vec behind on growth.
        let mut frame = Zeroizing::new(Vec::with_capacity(MAX_FRAME));
        serde_json::to_writer(
            &mut *frame,
            &Envelope {
                version: 1,
                token,
                hint: &self.hint,
                expires_unix,
            },
        )
        .map_err(|_| unavailable())?;
        frame.push(b'\n');
        if frame.len() > MAX_FRAME
            || self.socket.write(&frame).map_err(|_| unavailable())? != frame.len()
        {
            return Err(unavailable());
        }
        self.socket
            .shutdown(Shutdown::Write)
            .map_err(|_| unavailable())
    }

    pub(super) fn finish(mut self) -> Outcome {
        self.reply().unwrap_or(Outcome::Unavailable)
    }

    fn reply(&mut self) -> Option<Outcome> {
        let deadline = Instant::now().checked_add(TIMEOUT)?;
        self.socket.set_nonblocking(false).ok()?;
        let mut bytes = [0; 13];
        let mut used = 0;
        while used < bytes.len() {
            let left = deadline.checked_duration_since(Instant::now())?;
            self.socket.set_read_timeout(Some(left)).ok()?;
            let n = self.socket.read(&mut bytes[used..]).ok()?;
            if n == 0 {
                return match &bytes[..used] {
                    b"accepted\n" => Some(Outcome::Accepted),
                    b"invalid\n" => Some(Outcome::Invalid),
                    _ => None,
                };
            }
            used += n;
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io;

    fn fixture() -> io::Result<(Handoff, UnixStream)> {
        let (socket, other) = UnixStream::pair()?;
        socket.set_nonblocking(true)?;
        Ok((
            Handoff {
                socket,
                hint: "a1".repeat(32),
            },
            other,
        ))
    }

    #[test]
    fn only_a_short_opaque_envelope_is_released_and_the_socket_is_closed_for_writes()
    -> Result<(), Box<dyn std::error::Error>> {
        let (mut client, mut relay) = fixture()?;
        let expiry = jiff::Timestamp::now().as_second() + 8;
        let token = "b_:-".repeat(1024);
        client.submit(&token, expiry)?;
        let mut request = Vec::new();
        relay.read_to_end(&mut request)?;
        assert!(request.len() < MAX_FRAME && request.ends_with(b"\n"));
        let envelope = serde_json::from_slice::<serde_json::Value>(&request)?;
        assert!(
            envelope
                == serde_json::json!({
                    "version":1, "token":token, "expires_unix":expiry, "hint":"a1".repeat(32)
                })
        );
        relay.write_all(b"accepted\n")?;
        relay.shutdown(Shutdown::Write)?;
        assert!(client.finish() == Outcome::Accepted);
        Ok(())
    }

    #[test]
    fn only_exact_unregistration_reply_retires_a_token() -> io::Result<()> {
        for (frame, permanent) in [
            ("invalid\n", true),
            ("invalid\naccepted\n", false),
            ("invalid", false),
            ("unavailable\n", false),
            ("", false),
        ] {
            let (client, mut relay) = fixture()?;
            relay.write_all(frame.as_bytes())?;
            relay.shutdown(Shutdown::Write)?;
            assert!((client.finish() == Outcome::Invalid) == permanent);
        }
        Ok(())
    }

    #[test]
    fn expiry_and_malformed_tokens_cannot_release_a_partial_frame() -> io::Result<()> {
        let (mut client, mut relay) = fixture()?;
        let now = jiff::Timestamp::now().as_second();
        assert!(client.submit(&"a".repeat(32), now).is_err());
        assert!(client.submit(&"\n".repeat(32), now + 8).is_err());
        drop(client);
        assert_eq!(relay.read(&mut [0; 8])?, 0);
        Ok(())
    }
}
