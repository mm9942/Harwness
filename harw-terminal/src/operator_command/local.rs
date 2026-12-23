//! Credential-checked, non-PTY local protocol with a separate version marker.

use std::fs::File;
use std::io::{self, IoSlice, IoSliceMut, Read as _, Write as _};
use std::mem::MaybeUninit;
use std::os::fd::{AsFd as _, OwnedFd};
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::time::Duration;

use harw_job_core::ExitOutcome;
use harw_protocol::operator_command::{MAX_EXPRESSION_BYTES, valid_expression};
use rustix::fs::{FileType, OFlags, fcntl_getfl, fstat};
use rustix::net::{
    RecvAncillaryBuffer, RecvAncillaryMessage, RecvFlags, ReturnFlags, SendAncillaryBuffer,
    SendAncillaryMessage, SendFlags, recvmsg, sendmsg,
};

use crate::{ExecutionScope, local, state};

pub(crate) const MAGIC: &[u8; 3] = b"HC2";
pub(crate) const PROBE: u8 = b'P';
pub(crate) const PREPARE: u8 = b'Q';
/// Prepare one shell expression. The header is confirmed before the text follows.
pub(crate) const PREPARE_EXPRESSION: u8 = b'V';
pub(crate) const READY: u8 = b'Y';
pub(crate) const COMMIT: u8 = b'M';
pub(crate) const STARTED: u8 = b'S';
pub(crate) const RELEASE: u8 = b'L';
pub(crate) const STOP: u8 = b'X';
pub(crate) const RECOVER: u8 = b'R';
pub(crate) const PIPES: u8 = b'B';
const EXIT: u8 = b'E';
const DEADLINE_EXIT: u8 = b'D';
pub(crate) const MAX_RUNTIME: Duration = Duration::from_secs(30);

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum CompletionCause {
    Observed,
    TimedOut,
}

pub(crate) struct Completion {
    pub(crate) cause: CompletionCause,
    pub(crate) outcome: ExitOutcome,
}

pub(crate) fn send_completion(
    socket: &UnixStream,
    cause: CompletionCause,
    outcome: ExitOutcome,
) -> io::Result<()> {
    let marker = match cause {
        CompletionCause::Observed => EXIT,
        CompletionCause::TimedOut => DEADLINE_EXIT,
    };
    local::send_marked_outcome(socket, marker, outcome)
}

pub(crate) struct Prepared {
    pub(crate) id: String,
    socket: UnixStream,
}

fn connect(
    path: &Path,
    uid: u32,
    scope: ExecutionScope,
    op: u8,
    profile: &[u8; 32],
) -> io::Result<UnixStream> {
    let mut socket = local::connect(path, uid, scope)?;
    socket.write_all(MAGIC)?;
    socket.write_all(&[op])?;
    socket.write_all(profile)?;
    Ok(socket)
}

pub(crate) fn probe(
    path: &Path,
    uid: u32,
    scope: ExecutionScope,
    profile: &[u8; 32],
) -> io::Result<[u8; 32]> {
    let mut socket = connect(path, uid, scope, PROBE, profile)?;
    socket.set_read_timeout(Some(Duration::from_millis(250)))?;
    local::receive_ready(&mut socket)?;
    let mut custody = [0; 32];
    socket.read_exact(&mut custody)?;
    Ok(custody)
}

pub(crate) fn recovered(
    path: &Path,
    uid: u32,
    scope: ExecutionScope,
    profile: &[u8; 32],
    custody: &[u8; 32],
    id: &str,
) -> io::Result<()> {
    let mut socket = connect(path, uid, scope, RECOVER, profile)?;
    socket.set_read_timeout(Some(Duration::from_millis(250)))?;
    socket.write_all(custody)?;
    socket.write_all(id.as_bytes())?;
    local::receive_ready(&mut socket)
}

impl Prepared {
    pub(crate) fn open(
        path: &Path,
        uid: u32,
        scope: ExecutionScope,
        profile: &[u8; 32],
        custody: &[u8; 32],
    ) -> io::Result<Self> {
        let mut socket = connect(path, uid, scope, PREPARE, profile)?;
        socket.write_all(custody)?;
        Self::confirmed(socket)
    }

    pub(crate) fn open_expression(
        path: &Path,
        uid: u32,
        scope: ExecutionScope,
        profile: &[u8; 32],
        custody: &[u8; 32],
        expression: &str,
    ) -> io::Result<Self> {
        let mut socket = connect(path, uid, scope, PREPARE_EXPRESSION, profile)?;
        socket.write_all(custody)?;
        local::receive_ready(&mut socket)?;
        send_expression(&socket, expression)?;
        Self::confirmed(socket)
    }

    fn confirmed(mut socket: UnixStream) -> io::Result<Self> {
        let (_, id) = local::receive_prepared(&mut socket)?;
        if !state::valid_id(&id) {
            return Err(io::Error::other("invalid operator command lease ID"));
        }
        Ok(Self { id, socket })
    }

    pub(crate) fn stage_exec(&self) -> io::Result<()> {
        send_decision(&self.socket, COMMIT)
    }

    pub(crate) fn abort(self) -> io::Result<()> {
        abort(self.socket)
    }

    pub(crate) fn staged(self) -> io::Result<Staged> {
        let (stdout, stderr) = receive_pipes(&self.socket)?;
        Ok(Staged {
            socket: self.socket,
            stdout,
            stderr,
        })
    }
}

fn send_expression(mut socket: &UnixStream, expression: &str) -> io::Result<()> {
    let length = u16::try_from(expression.len())
        .map_err(|_| io::Error::other("invalid shell expression length"))?;
    socket.write_all(&length.to_be_bytes())?;
    socket.write_all(expression.as_bytes())
}

/// Read the length-prefixed text of PREPARE_EXPRESSION. The launcher checks it
/// again and does not rely on the gateway. No error contains the text.
pub(crate) fn receive_expression(mut socket: &UnixStream) -> io::Result<String> {
    let mut length = [0; 2];
    socket.read_exact(&mut length)?;
    let length = usize::from(u16::from_be_bytes(length));
    if length == 0 || length > MAX_EXPRESSION_BYTES {
        return Err(io::Error::other("invalid shell expression length"));
    }
    let mut bytes = vec![0; length];
    socket.read_exact(&mut bytes)?;
    String::from_utf8(bytes)
        .ok()
        .filter(|expression| valid_expression(expression))
        .ok_or_else(|| io::Error::other("invalid shell expression"))
}

/// The verified exec image is paused before its first instruction.
pub(crate) struct Staged {
    socket: UnixStream,
    stdout: File,
    stderr: File,
}

impl Staged {
    pub(crate) fn release(&self) -> io::Result<()> {
        send_decision(&self.socket, RELEASE)
    }

    pub(crate) fn abort(self) -> io::Result<()> {
        abort(self.socket)
    }

    pub(crate) fn started(mut self) -> io::Result<Lease> {
        let mut marker = [0];
        self.socket.read_exact(&mut marker)?;
        if marker != [STARTED] {
            return Err(io::Error::other("operator command start outcome unknown"));
        }
        self.socket.set_nonblocking(true)?;
        Ok(Lease {
            socket: self.socket,
            stdout: self.stdout,
            stderr: self.stderr,
            status: [0; 6],
            received: 0,
        })
    }
}

fn send_decision(socket: &UnixStream, decision: u8) -> io::Result<()> {
    let written = rustix::net::send(
        socket,
        &[decision],
        SendFlags::DONTWAIT | SendFlags::NOSIGNAL,
    )?;
    if written != 1 {
        return Err(io::Error::other(
            "operator command launch decision was not accepted",
        ));
    }
    Ok(())
}

fn abort(mut socket: UnixStream) -> io::Result<()> {
    socket.write_all(&[STOP])?;
    local::receive_ready(&mut socket)
}

pub(crate) struct Lease {
    socket: UnixStream,
    pub(crate) stdout: File,
    pub(crate) stderr: File,
    status: [u8; 6],
    received: usize,
}

impl Lease {
    #[cfg(test)]
    pub(super) fn completion_fixture() -> io::Result<(Self, UnixStream)> {
        let (socket, peer) = UnixStream::pair()?;
        socket.set_nonblocking(true)?;
        let (stdout, stdout_writer) = io::pipe()?;
        let (stderr, stderr_writer) = io::pipe()?;
        drop((stdout_writer, stderr_writer));
        Ok((
            Self {
                socket,
                stdout: OwnedFd::from(stdout).into(),
                stderr: OwnedFd::from(stderr).into(),
                status: [0; 6],
                received: 0,
            },
            peer,
        ))
    }

    pub(crate) fn stop(&self) -> io::Result<()> {
        match rustix::net::send(
            &self.socket,
            &[STOP],
            SendFlags::DONTWAIT | SendFlags::NOSIGNAL,
        ) {
            Ok(1) => Ok(()),
            // Closing the write direction is also a stop at the launcher.
            _ => self.socket.shutdown(std::net::Shutdown::Write),
        }
    }

    pub(crate) fn outcome(&mut self) -> io::Result<Option<Completion>> {
        match self.socket.read(&mut self.status[self.received..]) {
            Ok(0) => Err(io::Error::other("operator command cleanup outcome unknown")),
            Ok(size) => {
                self.received += size;
                let cause = match self.status[0] {
                    EXIT => CompletionCause::Observed,
                    DEADLINE_EXIT => CompletionCause::TimedOut,
                    _ => {
                        return Err(io::Error::other(
                            "operator command launcher refused cleanup",
                        ));
                    }
                };
                if self.received < self.status.len() {
                    return Ok(None);
                }
                let code =
                    i32::from_be_bytes(self.status[2..].try_into().map_err(io::Error::other)?);
                let outcome = match self.status[1] {
                    0 => ExitOutcome::Exited(code),
                    1 => ExitOutcome::Signaled {
                        signal: code,
                        core_dumped: false,
                    },
                    _ => {
                        return Err(io::Error::other(
                            "operator command launcher cannot identify the outcome",
                        ));
                    }
                };
                Ok(Some(Completion { cause, outcome }))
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

pub(crate) fn send_pipes(
    socket: &UnixStream,
    stdout: &OwnedFd,
    stderr: &OwnedFd,
) -> io::Result<()> {
    let mut storage = [MaybeUninit::uninit(); rustix::cmsg_space!(ScmRights(2))];
    let mut ancillary = SendAncillaryBuffer::new(&mut storage);
    let descriptors = [stdout.as_fd(), stderr.as_fd()];
    if !ancillary.push(SendAncillaryMessage::ScmRights(&descriptors))
        || sendmsg(
            socket,
            &[IoSlice::new(&[PIPES])],
            &mut ancillary,
            SendFlags::NOSIGNAL,
        )? != 1
    {
        return Err(io::Error::other("operator command pipe handoff failed"));
    }
    Ok(())
}

fn receive_pipes(socket: &UnixStream) -> io::Result<(File, File)> {
    let mut storage = [MaybeUninit::uninit(); rustix::cmsg_space!(ScmRights(2))];
    let mut ancillary = RecvAncillaryBuffer::new(&mut storage);
    let mut marker = [0];
    let answer = recvmsg(
        socket,
        &mut [IoSliceMut::new(&mut marker)],
        &mut ancillary,
        RecvFlags::CMSG_CLOEXEC,
    )?;
    if answer.bytes != 1 || marker != [PIPES] || answer.flags.contains(ReturnFlags::CTRUNC) {
        return Err(io::Error::other("invalid operator command pipe handoff"));
    }
    let mut messages = ancillary.drain();
    let invalid = || io::Error::other("invalid operator command pipe descriptors");
    let Some(RecvAncillaryMessage::ScmRights(mut fds)) = messages.next() else {
        return Err(invalid());
    };
    let stdout = fds.next().ok_or_else(invalid)?;
    let stderr = fds.next().ok_or_else(invalid)?;
    if fds.next().is_some() || messages.next().is_some() {
        return Err(invalid());
    }
    let stdout_meta = fstat(&stdout)?;
    let stderr_meta = fstat(&stderr)?;
    for (fd, meta) in [(&stdout, &stdout_meta), (&stderr, &stderr_meta)] {
        let flags = fcntl_getfl(fd)?;
        if FileType::from_raw_mode(meta.st_mode) != FileType::Fifo
            || !flags.contains(OFlags::NONBLOCK)
            || (flags & OFlags::ACCMODE) != OFlags::RDONLY
        {
            return Err(invalid());
        }
    }
    if (stdout_meta.st_dev, stdout_meta.st_ino) == (stderr_meta.st_dev, stderr_meta.st_ino) {
        return Err(invalid());
    }
    Ok((stdout.into(), stderr.into()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use rustix::fs::fcntl_setfl;

    #[test]
    fn expression_handoff_keeps_the_exact_text_and_refuses_an_invalid_one() -> io::Result<()> {
        let (sender, receiver) = UnixStream::pair()?;
        let text = "printf '%s\\n' \"a b\";\n\tid | wc -c ";
        send_expression(&sender, text)?;
        assert_eq!(receive_expression(&receiver)?, text);
        for refused in ["-x id", "a\0b", "a\rb", " "] {
            send_expression(&sender, refused)?;
            let error = receive_expression(&receiver).expect_err("refused text");
            assert_eq!(error.to_string(), "invalid shell expression");
        }
        (&sender).write_all(&(MAX_EXPRESSION_BYTES as u16 + 1).to_be_bytes())?;
        assert!(receive_expression(&receiver).is_err());
        Ok(())
    }

    #[test]
    fn timed_out_exit_keeps_the_launcher_reason_and_process_signal() -> io::Result<()> {
        let (sender, receiver) = UnixStream::pair()?;
        let (stdout, _out_writer) = io::pipe()?;
        let (stderr, _err_writer) = io::pipe()?;
        let mut lease = Lease {
            socket: receiver,
            stdout: OwnedFd::from(stdout).into(),
            stderr: OwnedFd::from(stderr).into(),
            status: [0; 6],
            received: 0,
        };
        let signal = ExitOutcome::Signaled {
            signal: 9,
            core_dumped: false,
        };
        send_completion(&sender, CompletionCause::TimedOut, signal.clone())?;
        let completion = lease.outcome()?.expect("complete six-byte exit frame");
        assert_eq!(completion.cause, CompletionCause::TimedOut);
        assert_eq!(completion.outcome, signal);
        Ok(())
    }

    #[test]
    fn descriptor_handoff_preserves_separate_streams_and_refuses_aliases() -> io::Result<()> {
        let (sender, receiver) = UnixStream::pair()?;
        let (stdout, mut out_writer) = io::pipe()?;
        let (stderr, mut err_writer) = io::pipe()?;
        let stdout = OwnedFd::from(stdout);
        let stderr = OwnedFd::from(stderr);
        for read in [&stdout, &stderr] {
            fcntl_setfl(read, fcntl_getfl(read)? | OFlags::NONBLOCK)?;
        }
        send_pipes(&sender, &stdout, &stderr)?;
        let (mut out, mut err) = receive_pipes(&receiver)?;
        out_writer.write_all(b"out")?;
        err_writer.write_all(b"err")?;
        let mut block = [0; 3];
        out.read_exact(&mut block)?;
        assert_eq!(&block, b"out");
        err.read_exact(&mut block)?;
        assert_eq!(&block, b"err");
        send_pipes(&sender, &stdout, &stdout)?;
        assert!(receive_pipes(&receiver).is_err());
        Ok(())
    }
}
