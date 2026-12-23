//! Private credential-checked gateway/launcher protocol.

use std::fs::File;
use std::io::{self, IoSlice, IoSliceMut, Read as _, Write as _};
use std::mem::MaybeUninit;
use std::os::fd::{AsFd as _, OwnedFd};
use std::os::unix::fs::{FileTypeExt as _, MetadataExt as _};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::time::Duration;

use harw_job_core::ExitOutcome;
use harw_protocol::terminal::{
    MAX_TERMINAL_DIRECTORY_BYTES, TerminalErrorCode as Refusal, TerminalSize, validate_directory,
};
use harw_types::ContentDigest;
use rustix::net::{
    RecvAncillaryBuffer, RecvAncillaryMessage, RecvFlags, ReturnFlags, SendAncillaryBuffer,
    SendAncillaryMessage, SendFlags, recvmsg, sendmsg,
};

use crate::{ExecutionScope, state};

pub(crate) const PROBE: u8 = b'P';
pub(crate) const PREPARE: u8 = b'T';
/// Prepare in a start folder. The header is confirmed before the path follows.
pub(crate) const PREPARE_IN: u8 = b'I';
pub(crate) const PREPARED: u8 = b'W';
pub(crate) const DIRECTORY_REFUSED: u8 = b'D';
pub(crate) const COMMIT: u8 = b'M';
pub(crate) const RELEASE: u8 = b'L';
pub(crate) const CANCEL: u8 = b'X';
pub(crate) const STARTED: u8 = b'S';
pub(crate) const RECOVER: u8 = b'R';
pub(crate) const ACTIVITY: u8 = b'A';
pub(crate) const CLOSE: u8 = b'C';
pub(crate) const READY: u8 = b'Y';
pub(crate) const FAILED: u8 = b'F';
pub(crate) const EXIT: u8 = b'E';
pub(crate) type LauncherIdentity = [u8; 32];
pub(crate) const OPEN_TIMEOUT: Duration = Duration::from_secs(3);

pub(crate) fn peer_uid(socket: &UnixStream) -> io::Result<u32> {
    Ok(rustix::net::sockopt::socket_peercred(socket)?.uid.as_raw())
}

pub(crate) fn check_owner_socket_path(path: &Path) -> io::Result<()> {
    let parent = path
        .parent()
        .ok_or_else(|| io::Error::other("missing owner launcher socket parent"))?;
    state::root_private_dir(parent)?;
    Ok(())
}

pub(crate) fn connect(path: &Path, uid: u32, scope: ExecutionScope) -> io::Result<UnixStream> {
    use rustix::net::{
        AddressFamily, SocketAddrUnix, SocketFlags, SocketType, connect, socket_with,
    };
    let gateway_uid = rustix::process::geteuid().as_raw();
    if !scope.permits_uid_pair(gateway_uid, uid) {
        return Err(io::Error::other("terminal launcher peer account mismatch"));
    }
    if scope == ExecutionScope::OwnerHost {
        check_owner_socket_path(path)?;
        let metadata = path.symlink_metadata()?;
        if !metadata.file_type().is_socket() || metadata.uid() != 0 || metadata.mode() & 0o077 != 0
        {
            return Err(io::Error::other("owner launcher socket must be private"));
        }
    }
    let fd = socket_with(
        AddressFamily::UNIX,
        SocketType::STREAM,
        SocketFlags::CLOEXEC | SocketFlags::NONBLOCK,
        None,
    )?;
    connect(&fd, &SocketAddrUnix::new(path)?)?;
    let socket = UnixStream::from(fd);
    socket.set_nonblocking(false)?;
    if peer_uid(&socket)? != uid {
        return Err(io::Error::other("terminal launcher peer account mismatch"));
    }
    socket.set_read_timeout(Some(OPEN_TIMEOUT))?;
    socket.set_write_timeout(Some(OPEN_TIMEOUT))?;
    Ok(socket)
}

pub(crate) fn probe_opcode(scope: ExecutionScope) -> u8 {
    match scope {
        ExecutionScope::Isolated => PROBE,
        ExecutionScope::OwnerHost => b'O',
    }
}

pub(crate) fn probe(path: &Path, uid: u32, scope: ExecutionScope) -> io::Result<LauncherIdentity> {
    let mut socket = connect(path, uid, scope)?;
    socket.set_read_timeout(Some(Duration::from_millis(250)))?;
    socket.write_all(&[probe_opcode(scope)])?;
    receive_ready(&mut socket)?;
    let mut authority = [0; 32];
    socket.read_exact(&mut authority)?;
    Ok(authority)
}

pub(crate) fn recovery_complete(
    path: &Path,
    uid: u32,
    scope: ExecutionScope,
    authority: &LauncherIdentity,
    id: &str,
) -> io::Result<()> {
    let mut socket = connect(path, uid, scope)?;
    socket.set_read_timeout(Some(Duration::from_millis(250)))?;
    socket.write_all(&[RECOVER])?;
    socket.write_all(authority)?;
    socket.write_all(id.as_bytes())?;
    receive_ready(&mut socket)
}

pub(crate) fn activity_file(
    path: &Path,
    uid: u32,
    scope: ExecutionScope,
    authority: &LauncherIdentity,
    id: &str,
) -> io::Result<(File, Option<ContentDigest>)> {
    let mut socket = connect(path, uid, scope)?;
    socket.set_read_timeout(Some(Duration::from_millis(250)))?;
    let mut request = Vec::with_capacity(65);
    request.push(ACTIVITY);
    request.extend_from_slice(authority);
    request.extend_from_slice(id.as_bytes());
    socket.write_all(&request)?;
    receive_activity(&socket, id)
}

pub(crate) fn receive_ready(socket: &mut UnixStream) -> io::Result<()> {
    let mut marker = [0];
    socket.read_exact(&mut marker)?;
    if marker != [READY] {
        return Err(io::Error::other("terminal launcher unavailable"));
    }
    Ok(())
}

pub(crate) struct Lease {
    pub(crate) master: File,
    /// Ephemeral evidence from the activity handoff. Dropped with the lease.
    pub(crate) observation: Option<ContentDigest>,
    socket: UnixStream,
    exit: [u8; 6],
    exit_read: usize,
    closing: bool,
}

/// A stopped, uncommitted lease. Dropping this socket cancels it.
pub(crate) struct PreparedLease {
    pub(crate) id: String,
    socket: UnixStream,
}

pub(crate) struct StagedLease {
    master: OwnedFd,
    socket: UnixStream,
}

impl PreparedLease {
    pub(crate) fn prepare(
        path: &Path,
        uid: u32,
        scope: ExecutionScope,
        authority: &LauncherIdentity,
        size: TerminalSize,
    ) -> io::Result<Self> {
        let mut socket = connect(path, uid, scope)?;
        let mut request = Vec::with_capacity(37);
        request.push(PREPARE);
        request.extend_from_slice(authority);
        request.extend_from_slice(&size.rows.to_be_bytes());
        request.extend_from_slice(&size.cols.to_be_bytes());
        socket.write_all(&request)?;
        let (marker, id) = receive_prepared(&mut socket)?;
        if marker != PREPARED || !crate::state::valid_id(&id) {
            return Err(io::Error::other(
                "terminal launcher did not prepare a lease",
            ));
        }
        Ok(Self { id, socket })
    }

    /// Prepare a lease that starts in `directory`. Every failure happens
    /// before COMMIT. Only the two definite answers of a launcher are reported
    /// as such, everything else stays unavailable.
    pub(crate) fn prepare_in(
        path: &Path,
        uid: u32,
        scope: ExecutionScope,
        authority: &LauncherIdentity,
        size: TerminalSize,
        directory: &str,
    ) -> Result<Self, Refusal> {
        let socket = connect(path, uid, scope).map_err(|_| Refusal::Unavailable)?;
        Self::request_in(socket, authority, size, directory)
    }

    fn request_in(
        mut socket: UnixStream,
        authority: &LauncherIdentity,
        size: TerminalSize,
        directory: &str,
    ) -> Result<Self, Refusal> {
        let unavailable = |_| Refusal::Unavailable;
        let length = u16::try_from(directory.len()).map_err(|_| Refusal::Invalid)?;
        // An older launcher reads exactly this header and answers FAILED. Any
        // further bytes would stay unread there and could reset the connection
        // before that answer arrives.
        let mut header = Vec::with_capacity(33);
        header.push(PREPARE_IN);
        header.extend_from_slice(authority);
        socket.write_all(&header).map_err(unavailable)?;
        match receive_marker(&mut socket).map_err(unavailable)? {
            READY => {}
            FAILED => return Err(Refusal::UpdateRequired),
            _ => return Err(Refusal::Unavailable),
        }
        let mut request = Vec::with_capacity(6 + directory.len());
        request.extend_from_slice(&size.rows.to_be_bytes());
        request.extend_from_slice(&size.cols.to_be_bytes());
        request.extend_from_slice(&length.to_be_bytes());
        request.extend_from_slice(directory.as_bytes());
        socket.write_all(&request).map_err(unavailable)?;
        match receive_marker(&mut socket).map_err(unavailable)? {
            PREPARED => {}
            DIRECTORY_REFUSED => return Err(Refusal::DirectoryUnavailable),
            _ => return Err(Refusal::Unavailable),
        }
        let id = receive_id(&mut socket).map_err(unavailable)?;
        if !state::valid_id(&id) {
            return Err(Refusal::Unavailable);
        }
        Ok(Self { id, socket })
    }

    /// Write only the commit byte, at the caller's live authority decision.
    pub(crate) fn commit(&self) -> io::Result<()> {
        send_decision(&self.socket, COMMIT)
    }

    pub(crate) fn cancel(mut self) {
        let _ = self.socket.write_all(&[CANCEL]);
    }

    pub(crate) fn staged(self) -> io::Result<StagedLease> {
        let master = receive_pty(&self.socket)?;
        Ok(StagedLease {
            master,
            socket: self.socket,
        })
    }
}

impl StagedLease {
    pub(crate) fn release(&self) -> io::Result<()> {
        send_decision(&self.socket, RELEASE)
    }

    pub(crate) fn started(mut self) -> io::Result<Lease> {
        let mut marker = [0];
        self.socket.read_exact(&mut marker)?;
        if marker != [STARTED] {
            return Err(io::Error::other(
                "terminal launcher could not release the exec image",
            ));
        }
        self.socket.set_nonblocking(true)?;
        Ok(Lease {
            master: self.master.into(),
            observation: None,
            socket: self.socket,
            exit: [0; 6],
            exit_read: 0,
            closing: false,
        })
    }
}

fn send_decision(socket: &UnixStream, decision: u8) -> io::Result<()> {
    let count = rustix::net::send(
        socket,
        &[decision],
        SendFlags::DONTWAIT | SendFlags::NOSIGNAL,
    )?;
    if count == 1 {
        Ok(())
    } else {
        Err(io::Error::other("terminal decision byte was not accepted"))
    }
}

pub(crate) fn receive_prepared(socket: &mut UnixStream) -> io::Result<(u8, String)> {
    let marker = receive_marker(socket)?;
    if marker != PREPARED {
        return Err(io::Error::other("terminal launcher refused prepare"));
    }
    Ok((marker, receive_id(socket)?))
}

fn receive_marker(socket: &mut UnixStream) -> io::Result<u8> {
    let mut marker = [0];
    socket.read_exact(&mut marker)?;
    Ok(marker[0])
}

fn receive_id(socket: &mut UnixStream) -> io::Result<String> {
    let mut id = [0; 32];
    socket.read_exact(&mut id)?;
    String::from_utf8(id.to_vec()).map_err(io::Error::other)
}

/// Read the length-prefixed start folder of PREPARE_IN. The launcher checks its
/// spelling again and does not rely on the gateway.
pub(crate) fn receive_directory(mut socket: &UnixStream) -> io::Result<PathBuf> {
    let mut length = [0; 2];
    socket.read_exact(&mut length)?;
    let length = usize::from(u16::from_be_bytes(length));
    if length == 0 || length > MAX_TERMINAL_DIRECTORY_BYTES {
        return Err(io::Error::other("invalid terminal start folder length"));
    }
    let mut bytes = vec![0; length];
    socket.read_exact(&mut bytes)?;
    let directory = std::str::from_utf8(&bytes).map_err(io::Error::other)?;
    Ok(validate_directory(directory)
        .map_err(io::Error::other)?
        .into())
}

pub(crate) fn send_prepared(mut socket: &UnixStream, id: &str) -> io::Result<()> {
    socket.write_all(&[PREPARED])?;
    socket.write_all(id.as_bytes())
}

impl Lease {
    /// The launcher sends nothing between STARTED and the exit receipt.
    /// Leave all bytes for the normal nonblocking outcome reader.
    pub(crate) fn awaiting_exit(&self) -> bool {
        let mut byte = [0];
        !self.closing
            && self.exit_read == 0
            && matches!(
                rustix::net::recv(
                    &self.socket,
                    &mut byte,
                    RecvFlags::DONTWAIT | RecvFlags::PEEK
                ),
                Err(rustix::io::Errno::AGAIN)
            )
    }

    #[cfg(test)]
    pub(crate) fn output_fixture() -> io::Result<(Self, UnixStream, UnixStream)> {
        let (master, shell) = UnixStream::pair()?;
        master.set_nonblocking(true)?;
        let (socket, launcher) = UnixStream::pair()?;
        socket.set_nonblocking(true)?;
        let fd: OwnedFd = master.into();
        Ok((
            Self {
                master: fd.into(),
                observation: None,
                socket,
                exit: [0; 6],
                exit_read: 0,
                closing: false,
            },
            shell,
            launcher,
        ))
    }

    pub(crate) fn close(&mut self) -> io::Result<()> {
        if !self.closing {
            self.socket.write_all(&[CLOSE])?;
            self.closing = true;
        }
        Ok(())
    }

    pub(crate) fn outcome(&mut self) -> io::Result<Option<ExitOutcome>> {
        match self.socket.read(&mut self.exit[self.exit_read..]) {
            Ok(0) => Err(io::Error::other("terminal launcher disconnected")),
            Ok(count) => {
                self.exit_read += count;
                if self.exit[0] != EXIT {
                    return Err(io::Error::other("terminal launcher failed cleanup"));
                }
                if self.exit_read < self.exit.len() {
                    return Ok(None);
                }
                let code =
                    i32::from_be_bytes([self.exit[2], self.exit[3], self.exit[4], self.exit[5]]);
                let outcome = match self.exit[1] {
                    0 => ExitOutcome::Exited(code),
                    1 => ExitOutcome::Signaled {
                        signal: code,
                        core_dumped: false,
                    },
                    _ => ExitOutcome::Unknown,
                };
                Ok(Some(outcome))
            }
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted
                ) =>
            {
                Ok(None)
            }
            Err(error) => Err(error),
        }
    }
}

pub(crate) fn send_outcome(socket: &UnixStream, outcome: ExitOutcome) -> io::Result<()> {
    send_marked_outcome(socket, EXIT, outcome)
}

pub(crate) fn send_marked_outcome(
    mut socket: &UnixStream,
    marker: u8,
    outcome: ExitOutcome,
) -> io::Result<()> {
    let (kind, code) = match outcome {
        ExitOutcome::Exited(code) => (0, code),
        ExitOutcome::Signaled { signal, .. } => (1, signal),
        _ => (2, 0),
    };
    let mut response = [marker, kind, 0, 0, 0, 0];
    response[2..].copy_from_slice(&code.to_be_bytes());
    socket.write_all(&response)
}

/// The one-shot ACTIVITY response keeps its original READY byte and FD.
/// A new gateway accepts an older launcher's single byte. An old gateway
/// reads just that byte and closes the dedicated connection. Never wait for
/// a second read if the optional lease-bound metadata was truncated.
pub(crate) fn send_activity(
    socket: &UnixStream,
    descriptor: &OwnedFd,
    id: &str,
    observation: Option<ContentDigest>,
) -> io::Result<()> {
    let Some(digest) = observation else {
        return send_descriptor(socket, descriptor);
    };
    let extra = format!("CG1{id}{digest}");
    send_descriptor_with(socket, descriptor, extra.as_bytes())
}

fn receive_activity(socket: &UnixStream, id: &str) -> io::Result<(File, Option<ContentDigest>)> {
    // Include a sentinel byte so an overlong response is never accepted.
    let mut extra = [0; 3 + 32 + 64 + 1];
    let (fd, count) = receive_descriptor_with(socket, &mut extra)?;
    let observation = extra[..count]
        .strip_prefix(b"CG1")
        .and_then(|bytes| bytes.strip_prefix(id.as_bytes()))
        .and_then(|bytes| std::str::from_utf8(bytes).ok())
        .and_then(|digest| digest.parse::<ContentDigest>().ok());
    Ok((File::from(fd), observation))
}

pub(crate) fn send_descriptor(socket: &UnixStream, descriptor: &OwnedFd) -> io::Result<()> {
    send_descriptor_with(socket, descriptor, &[])
}

fn send_descriptor_with(socket: &UnixStream, descriptor: &OwnedFd, extra: &[u8]) -> io::Result<()> {
    let mut storage = [MaybeUninit::uninit(); rustix::cmsg_space!(ScmRights(1))];
    let mut ancillary = SendAncillaryBuffer::new(&mut storage);
    let descriptors = [descriptor.as_fd()];
    if !ancillary.push(SendAncillaryMessage::ScmRights(&descriptors))
        || sendmsg(
            socket,
            &[IoSlice::new(&[READY]), IoSlice::new(extra)],
            &mut ancillary,
            SendFlags::NOSIGNAL,
        )? != 1 + extra.len()
    {
        return Err(io::Error::other("could not hand off terminal descriptor"));
    }
    Ok(())
}

fn receive_descriptor(socket: &UnixStream) -> io::Result<OwnedFd> {
    receive_descriptor_with(socket, &mut []).map(|(fd, _)| fd)
}

fn receive_descriptor_with(socket: &UnixStream, extra: &mut [u8]) -> io::Result<(OwnedFd, usize)> {
    let mut storage = [MaybeUninit::uninit(); rustix::cmsg_space!(ScmRights(1))];
    let mut ancillary = RecvAncillaryBuffer::new(&mut storage);
    let mut marker = [0];
    let result = recvmsg(
        socket,
        &mut [IoSliceMut::new(&mut marker), IoSliceMut::new(extra)],
        &mut ancillary,
        RecvFlags::CMSG_CLOEXEC,
    )?;
    if result.bytes == 0 || marker != [READY] || result.flags.contains(ReturnFlags::CTRUNC) {
        return Err(io::Error::other("terminal launcher refused descriptor"));
    }
    let mut messages = ancillary.drain();
    let Some(RecvAncillaryMessage::ScmRights(mut fds)) = messages.next() else {
        return Err(io::Error::other("missing terminal descriptor"));
    };
    let Some(fd) = fds.next() else {
        return Err(io::Error::other("empty terminal descriptor handoff"));
    };
    if fds.next().is_some() || messages.next().is_some() {
        return Err(io::Error::other("unexpected terminal descriptor count"));
    }
    Ok((fd, result.bytes - 1))
}

fn receive_pty(socket: &UnixStream) -> io::Result<OwnedFd> {
    let fd = receive_descriptor(socket)?;
    if rustix::pty::ptsname(&fd, Vec::new()).is_err()
        || !rustix::termios::isatty(&fd)
        || !rustix::fs::fcntl_getfl(&fd)?.contains(rustix::fs::OFlags::NONBLOCK)
    {
        return Err(io::Error::other(
            "terminal master did not have expected PTY flags",
        ));
    }
    Ok(fd)
}

#[cfg(test)]
#[test]
fn activity_observation_is_optional_and_bound_to_the_requested_lease() -> io::Result<()> {
    let id = "0123456789abcdef0123456789abcdef";
    let other = "abcdef0123456789abcdef0123456789";
    let digest = ContentDigest::of(b"synthetic terminal observation");
    let (a, b) = UnixStream::pair()?;
    let (fd, _peer) = UnixStream::pair()?;
    let fd: OwnedFd = fd.into();
    send_descriptor(&a, &fd)?;
    assert_eq!(receive_activity(&b, id)?.1, None);
    send_activity(&a, &fd, id, Some(digest))?;
    assert_eq!(receive_activity(&b, id)?.1, Some(digest));
    send_activity(&a, &fd, id, Some(digest))?;
    assert_eq!(receive_activity(&b, other)?.1, None);
    send_descriptor_with(&a, &fd, format!("CG1{id}short").as_bytes())?;
    assert_eq!(receive_activity(&b, id)?.1, None);
    send_activity(&a, &fd, id, Some(digest))?;
    // The pre-extension reader takes just READY and the original descriptor.
    let _legacy = receive_descriptor(&b)?;
    Ok(())
}

#[cfg(test)]
mod start_folder_tests {
    use super::*;

    const AUTHORITY: LauncherIdentity = [7; 32];
    const SIZE: TerminalSize = TerminalSize { rows: 24, cols: 80 };
    const ID: &str = "0123456789abcdef0123456789abcdef";

    /// Ask a scripted launcher. `None` means that it closes before an answer.
    /// It returns the folder it was sent, if the exchange came that far.
    fn ask(
        first: Option<u8>,
        then: &'static [u8],
    ) -> io::Result<(Result<String, Refusal>, Option<PathBuf>)> {
        let (gateway, mut launcher) = UnixStream::pair()?;
        for socket in [&gateway, &launcher] {
            socket.set_read_timeout(Some(OPEN_TIMEOUT))?;
        }
        let served = std::thread::spawn(move || -> io::Result<Option<PathBuf>> {
            let mut header = [0; 33];
            launcher.read_exact(&mut header)?;
            assert_eq!(header[0], PREPARE_IN);
            assert_eq!(header[1..], AUTHORITY);
            let Some(first) = first else {
                return Ok(None);
            };
            launcher.write_all(&[first])?;
            if first != READY {
                // Nothing may follow the header without READY.
                let mut rest = Vec::new();
                launcher.read_to_end(&mut rest)?;
                assert!(rest.is_empty());
                return Ok(None);
            }
            let mut dimensions = [0; 4];
            launcher.read_exact(&mut dimensions)?;
            assert_eq!(dimensions, [0, 24, 0, 80]);
            let directory = receive_directory(&launcher)?;
            launcher.write_all(then)?;
            Ok(Some(directory))
        });
        let answer = PreparedLease::request_in(gateway, &AUTHORITY, SIZE, "/srv/project")
            .map(|lease| lease.id);
        Ok((answer, served.join().expect("scripted launcher")?))
    }

    #[test]
    fn an_older_launcher_asks_for_an_update_and_never_sees_the_folder() -> io::Result<()> {
        assert_eq!(
            ask(Some(FAILED), &[])?,
            (Err(Refusal::UpdateRequired), None)
        );
        Ok(())
    }

    #[test]
    fn only_a_definite_folder_refusal_is_reported_as_one() -> io::Result<()> {
        let cases: [(Option<u8>, &'static [u8], Refusal); 6] = [
            (None, &[], Refusal::Unavailable),
            (Some(PREPARED), &[], Refusal::Unavailable),
            (
                Some(READY),
                &[DIRECTORY_REFUSED],
                Refusal::DirectoryUnavailable,
            ),
            (Some(READY), &[FAILED], Refusal::Unavailable),
            (Some(READY), &[], Refusal::Unavailable),
            (
                Some(READY),
                b"WNOT-A-LAUNCHER-ASSIGNED-LEASE-ID",
                Refusal::Unavailable,
            ),
        ];
        for (first, then, expected) in cases {
            assert_eq!(ask(first, then)?.0, Err(expected));
        }
        Ok(())
    }

    #[test]
    fn a_prepared_folder_lease_returns_the_launcher_id() -> io::Result<()> {
        assert_eq!(
            ask(Some(READY), b"W0123456789abcdef0123456789abcdef")?,
            (Ok(ID.into()), Some("/srv/project".into()))
        );
        Ok(())
    }

    #[test]
    fn the_launcher_checks_the_folder_spelling_itself() -> io::Result<()> {
        let receive = |bytes: &[u8]| -> io::Result<io::Result<PathBuf>> {
            let (mut gateway, launcher) = UnixStream::pair()?;
            let length = u16::try_from(bytes.len()).map_err(io::Error::other)?;
            gateway.write_all(&length.to_be_bytes())?;
            gateway.write_all(bytes)?;
            drop(gateway);
            Ok(receive_directory(&launcher))
        };
        let longest = format!("/{}", "a".repeat(MAX_TERMINAL_DIRECTORY_BYTES - 1));
        assert_eq!(receive(longest.as_bytes())??, Path::new(&longest));
        let oversized = format!("{longest}a");
        for refused in [
            &b""[..],
            oversized.as_bytes(),
            b"/srv/\xff",
            b"/srv/../etc",
            b"srv",
        ] {
            assert!(receive(refused)?.is_err());
        }
        Ok(())
    }
}
