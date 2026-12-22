//! Read-only client for the installed Warden status socket.

use std::fs;
use std::io;
use std::os::fd::OwnedFd;
use std::os::unix::fs::{FileTypeExt as _, MetadataExt as _};
use std::time::Duration;

pub(super) use harw_dod_warden_proto::ReceiptResponse;
use harw_dod_warden_proto::{
    AuthorizationBody, FreezeReceipt, FreezeReceiptQuery, MAX_RECEIPT_MESSAGE_BYTES,
    TimedFreezeStatus,
};
use rustix::net::{
    AddressFamily, Protocol, RecvFlags, SendFlags, SocketAddrUnix, SocketFlags, SocketType,
    connect, recv, send, socket_with, sockopt,
};

const SOCKET: &str = "/run/harw/warden.sock";
const TIMEOUT: Duration = Duration::from_secs(1);

pub(super) struct WardenReceipts {
    pub(super) uid: u32,
}

impl WardenReceipts {
    pub(super) fn receipt(
        &self,
        body: AuthorizationBody,
    ) -> io::Result<ReceiptResponse<FreezeReceipt>> {
        self.exchange(FreezeReceiptQuery::new(body), FreezeReceipt::decode_reply)
    }

    pub(super) fn timed_status(
        &self,
        body: AuthorizationBody,
    ) -> io::Result<ReceiptResponse<TimedFreezeStatus>> {
        self.exchange(
            FreezeReceiptQuery::timed_status(body),
            TimedFreezeStatus::decode_reply,
        )
    }

    fn exchange<T>(
        &self,
        query: FreezeReceiptQuery,
        decode: impl FnOnce(&[u8]) -> io::Result<ReceiptResponse<T>>,
    ) -> io::Result<ReceiptResponse<T>> {
        if query.expected().is_none() {
            return Err(unavailable());
        }
        let packet = serde_json::to_vec(&query)?;
        if packet.len() > MAX_RECEIPT_MESSAGE_BYTES {
            return Err(unavailable());
        }
        let peer = self.connect()?;
        if send(&peer, &packet, SendFlags::NOSIGNAL | SendFlags::DONTWAIT)? != packet.len() {
            return Err(unavailable());
        }
        let mut response = [0; MAX_RECEIPT_MESSAGE_BYTES];
        let (copied, len) = recv(&peer, &mut response[..], RecvFlags::TRUNC)?;
        if copied == 0 || copied != len || len > response.len() {
            return Err(unavailable());
        }
        decode(&response[..copied])
    }

    fn connect(&self) -> io::Result<OwnedFd> {
        let parent = fs::symlink_metadata("/run/harw")?;
        let before = fs::symlink_metadata(SOCKET)?;
        if parent.uid() != 0
            || !parent.is_dir()
            || parent.mode() & 0o1002 != 0o1000
            || !before.file_type().is_socket()
            || before.uid() != self.uid
            || before.mode() & 0o7777 != 0o660
        {
            return Err(unavailable());
        }
        let fd = socket_with(
            AddressFamily::UNIX,
            SocketType::SEQPACKET,
            SocketFlags::CLOEXEC,
            None::<Protocol>,
        )?;
        sockopt::set_socket_timeout(&fd, sockopt::Timeout::Recv, Some(TIMEOUT))?;
        sockopt::set_socket_timeout(&fd, sockopt::Timeout::Send, Some(TIMEOUT))?;
        connect(&fd, &SocketAddrUnix::new(SOCKET)?)?;
        let peer = sockopt::socket_peercred(&fd)?;
        let after = fs::symlink_metadata(SOCKET)?;
        if peer.uid.as_raw() != 0
            || peer.pid.as_raw_pid() != 1
            || (
                before.dev(),
                before.ino(),
                before.ctime(),
                before.ctime_nsec(),
            ) != (after.dev(), after.ino(), after.ctime(), after.ctime_nsec())
        {
            return Err(unavailable());
        }
        Ok(fd)
    }
}

fn unavailable() -> io::Error {
    io::Error::other("installed Warden receipt source unavailable")
}
