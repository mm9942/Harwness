//! Byte-stream retirement for an exact logical Onion route.

use std::{
    future::Future,
    io,
    pin::Pin,
    task::{Context, Poll},
};

use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio_util::sync::{CancellationToken, WaitForCancellationFutureOwned};

use crate::OnionStream;

/// Close this stream's read and write halves when the caller's route retires.
#[must_use]
pub fn scope_onion_stream(io: OnionStream, lifetime: &CancellationToken) -> OnionStream {
    Box::pin(ScopedOnionStream::new(io, lifetime))
}

// Read and write may have different wakers after the transport splits the
// stream. Each direction registers independently with the same retirement.
struct ScopedOnionStream {
    io: OnionStream,
    lifetime: CancellationToken,
    read_retired: Pin<Box<WaitForCancellationFutureOwned>>,
    write_retired: Pin<Box<WaitForCancellationFutureOwned>>,
}

impl ScopedOnionStream {
    fn new(io: OnionStream, lifetime: &CancellationToken) -> Self {
        Self {
            io,
            lifetime: lifetime.clone(),
            read_retired: Box::pin(lifetime.clone().cancelled_owned()),
            write_retired: Box::pin(lifetime.clone().cancelled_owned()),
        }
    }

    fn check(
        lifetime: &CancellationToken,
        retired: Pin<&mut WaitForCancellationFutureOwned>,
        cx: &mut Context<'_>,
    ) -> io::Result<()> {
        if lifetime.is_cancelled() || retired.poll(cx).is_ready() {
            return Err(io::ErrorKind::NotConnected.into());
        }
        Ok(())
    }
}

impl AsyncRead for ScopedOnionStream {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bytes: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let this = self.get_mut();
        Self::check(&this.lifetime, this.read_retired.as_mut(), cx)?;
        this.io.as_mut().poll_read(cx, bytes)
    }
}

impl AsyncWrite for ScopedOnionStream {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bytes: &[u8],
    ) -> Poll<io::Result<usize>> {
        let this = self.get_mut();
        Self::check(&this.lifetime, this.write_retired.as_mut(), cx)?;
        this.io.as_mut().poll_write(cx, bytes)
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        let this = self.get_mut();
        Self::check(&this.lifetime, this.write_retired.as_mut(), cx)?;
        this.io.as_mut().poll_flush(cx)
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        let this = self.get_mut();
        Self::check(&this.lifetime, this.write_retired.as_mut(), cx)?;
        this.io.as_mut().poll_shutdown(cx)
    }
}
