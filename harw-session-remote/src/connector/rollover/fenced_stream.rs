use std::io;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};

use harw_onion::OnionStream;
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};

use crate::{ChannelLiveness, ConnectCancellation};

type Retirement = Pin<Box<dyn std::future::Future<Output = ()> + Send>>;

/// Close the underlying stream and release its lease even if I/O is idle.
pub(super) struct FencedStream<L> {
    io: Arc<Mutex<Option<LeasedIo<L>>>>,
    read_retired: Retirement,
    write_retired: Retirement,
    dropped: ConnectCancellation,
}

struct LeasedIo<L> {
    stream: OnionStream,
    _lease: L,
}

impl<L: Send + 'static> FencedStream<L> {
    pub(super) fn new(stream: OnionStream, lifetime: ChannelLiveness, lease: L) -> Self {
        let io = Arc::new(Mutex::new(Some(LeasedIo {
            stream,
            _lease: lease,
        })));
        let dropped = ConnectCancellation::new();
        tokio::spawn({
            let io = io.clone();
            let lifetime = lifetime.clone();
            let dropped = dropped.clone();
            async move {
                tokio::select! {
                    () = lifetime.retired() => { take_io(&io); }
                    () = dropped.cancelled() => {}
                }
            }
        });
        Self {
            io,
            read_retired: {
                let lifetime = lifetime.clone();
                Box::pin(async move { lifetime.retired().await })
            },
            write_retired: Box::pin(async move { lifetime.retired().await }),
            dropped,
        }
    }
}

fn poll_io<T, L>(
    io: &Mutex<Option<LeasedIo<L>>>,
    retired: &mut Retirement,
    context: &mut Context<'_>,
    poll: impl FnOnce(&mut OnionStream, &mut Context<'_>) -> Poll<io::Result<T>>,
) -> Poll<io::Result<T>> {
    let mut io = io.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    if io.is_some() && retired.as_mut().poll(context).is_ready() {
        io.take();
    }
    match io.as_mut() {
        Some(io) => poll(&mut io.stream, context),
        None => Poll::Ready(Err(io::Error::new(
            io::ErrorKind::ConnectionAborted,
            "managed Onion route retired",
        ))),
    }
}

fn take_io<L>(io: &Mutex<Option<LeasedIo<L>>>) {
    io.lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .take();
}

impl<L> Drop for FencedStream<L> {
    fn drop(&mut self) {
        self.dropped.cancel();
        take_io(&self.io);
    }
}

impl<L> AsyncRead for FencedStream<L> {
    fn poll_read(
        self: Pin<&mut Self>,
        context: &mut Context<'_>,
        output: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let this = self.get_mut();
        poll_io(&this.io, &mut this.read_retired, context, |io, context| {
            io.as_mut().poll_read(context, output)
        })
    }
}

impl<L> AsyncWrite for FencedStream<L> {
    fn poll_write(
        self: Pin<&mut Self>,
        context: &mut Context<'_>,
        input: &[u8],
    ) -> Poll<io::Result<usize>> {
        let this = self.get_mut();
        poll_io(&this.io, &mut this.write_retired, context, |io, context| {
            io.as_mut().poll_write(context, input)
        })
    }

    fn poll_flush(self: Pin<&mut Self>, context: &mut Context<'_>) -> Poll<io::Result<()>> {
        let this = self.get_mut();
        poll_io(&this.io, &mut this.write_retired, context, |io, context| {
            io.as_mut().poll_flush(context)
        })
    }

    fn poll_shutdown(self: Pin<&mut Self>, context: &mut Context<'_>) -> Poll<io::Result<()>> {
        let this = self.get_mut();
        match poll_io(&this.io, &mut this.write_retired, context, |io, context| {
            io.as_mut().poll_shutdown(context)
        }) {
            Poll::Ready(Err(error)) if error.kind() == io::ErrorKind::ConnectionAborted => {
                Poll::Ready(Ok(()))
            }
            result => result,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        ConnectCancellation, RemoteConnection,
        channel_manager::{CarrierFence, ChannelManager},
    };
    use std::time::Duration;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::time::{Instant, timeout_at};

    #[tokio::test]
    async fn carrier_retirement_closes_idle_dedicated_io() -> Result<(), Box<dyn std::error::Error>>
    {
        let manager = ChannelManager::<RemoteConnection>::default();
        let carrier = CarrierFence::default();
        let cancellation = ConnectCancellation::new();
        let deadline = Instant::now() + Duration::from_secs(3);
        let (lease, permit) = manager
            .reserve_dedicated(&carrier, &cancellation, deadline)
            .await?;
        drop(permit);
        let (transport, mut peer) = tokio::io::duplex(16);
        let mut transport = FencedStream::new(Box::pin(transport), lease.lifetime.clone(), lease);

        manager.retire_carrier(&carrier);

        let mut input = [0; 1];
        assert_eq!(timeout_at(deadline, peer.read(&mut input)).await??, 0);
        assert_eq!(
            transport.write_all(b"late").await.unwrap_err().kind(),
            io::ErrorKind::ConnectionAborted
        );
        Ok(())
    }

    #[tokio::test]
    async fn platform_optional_retirement_closes_dedicated_io_and_keeps_control_live()
    -> Result<(), Box<dyn std::error::Error>> {
        let manager = ChannelManager::<RemoteConnection>::default();
        let carrier = CarrierFence::default();
        let cancellation = ConnectCancellation::new();
        let deadline = Instant::now() + Duration::from_secs(3);
        let control = manager
            .network_liveness(manager.network_generation())
            .ok_or("missing control lifetime")?;
        let (lease, permit) = manager
            .reserve_dedicated(&carrier, &cancellation, deadline)
            .await?;
        drop(permit);
        let (transport, mut peer) = tokio::io::duplex(16);
        let mut transport = FencedStream::new(Box::pin(transport), lease.lifetime.clone(), lease);

        manager.retire_managed_optional_routes();

        let mut input = [0; 1];
        assert_eq!(timeout_at(deadline, peer.read(&mut input)).await??, 0);
        assert_eq!(
            transport.write_all(b"late").await.unwrap_err().kind(),
            io::ErrorKind::ConnectionAborted
        );
        assert!(!control.is_retired());
        assert!(!carrier.liveness().is_retired());
        let (next, _permit) = manager
            .reserve_dedicated(&carrier, &cancellation, deadline)
            .await?;
        assert!(!next.lifetime.is_retired());
        Ok(())
    }

    #[tokio::test]
    async fn network_advance_closes_unregistered_control_io()
    -> Result<(), Box<dyn std::error::Error>> {
        let manager = ChannelManager::<RemoteConnection>::default();
        let old = manager.network_generation();
        let lifetime = manager
            .network_liveness(old)
            .ok_or("missing network lifetime")?;
        let (client, mut peer) = tokio::io::duplex(16);
        let mut control = FencedStream::new(Box::pin(client), lifetime, ());
        control.write_all(b"first").await?;
        let mut input = [0; 5];
        peer.read_exact(&mut input).await?;
        assert_eq!(&input, b"first");

        let new = old
            .checked_add(1)
            .ok_or("missing next network generation")?;
        manager.advance_network(new)?;
        assert!(manager.network_liveness(old).is_none());
        assert!(
            !manager
                .network_liveness(new)
                .ok_or("missing new lifetime")?
                .is_retired()
        );
        assert_eq!(
            control.write_all(b"late").await.unwrap_err().kind(),
            io::ErrorKind::ConnectionAborted
        );
        assert_eq!(peer.read(&mut input).await?, 0);
        Ok(())
    }
}
