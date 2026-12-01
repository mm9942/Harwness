use std::io;
use std::pin::Pin;
use std::task::{Context, Poll};

use harw_onion::{OnionStream, rotation::LocatorGeneration};
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};

use super::*;
use crate::channel_manager::DedicatedChannel;
use crate::rollover::by_deadline;

impl ManagedOnionRollover {
    #[cfg(feature = "terminal")]
    pub(crate) async fn terminal(
        &self,
        deadline: Instant,
        cancellation: &ConnectCancellation,
    ) -> Result<crate::terminal::TerminalConnection> {
        by_deadline(deadline, cancellation, async {
            let Dialed {
                client,
                peer,
                generation,
                lifetime,
                _permit,
            } = self.dedicated(b"terminal", deadline, cancellation).await?;
            let connection =
                super::super::finish_terminal(client, peer, Some(generation), cancellation).await?;
            require_live(&lifetime)?;
            Ok(connection)
        })
        .await
    }

    #[cfg(feature = "operator-command")]
    pub(crate) async fn operator_command(
        &self,
        deadline: Instant,
        cancellation: &ConnectCancellation,
    ) -> Result<crate::operator_command::Connection> {
        by_deadline(deadline, cancellation, async {
            let Dialed {
                client,
                peer,
                generation,
                lifetime,
                _permit,
            } = self
                .dedicated(b"operator-command", deadline, cancellation)
                .await?;
            let connection =
                super::super::finish_operator_command(client, peer, Some(generation), cancellation)
                    .await?;
            require_live(&lifetime)?;
            Ok(connection)
        })
        .await
    }

    async fn dedicated<'a>(
        &'a self,
        purpose: &[u8],
        deadline: Instant,
        cancellation: &ConnectCancellation,
    ) -> Result<Dialed<'a>> {
        let enrollment = self.store.enrollment();
        require_pins(&self.connector, enrollment)?;
        let (snapshot, fence) = self.active_route()?;
        let (lease, permit) = self
            .connector
            .channels
            .reserve_dedicated(&fence, cancellation, deadline)
            .await?;
        let lifetime = lease.lifetime.clone();
        let mut label = b"harw:onion-rollover:dedicated:v1\0".to_vec();
        label.extend(enrollment.root_digest);
        label.extend(snapshot.active_record());
        label.extend(purpose);
        let isolation = IsolationScope::from_label(&label).map_err(|_| RolloverError::Invalid)?;
        let options = transport_options(&self.connector);
        let handshake = async {
            let stream = self
                .connector
                .client
                .dial_isolated(
                    snapshot.active().locator(),
                    isolation,
                    dial_budget(&self.connector)?,
                )
                .await
                .map_err(super::super::onion_failure)?;
            let stream = FencedStream::new(stream, lease);
            let client = NodeTransportClient::connect_over(
                stream,
                &self.connector.node.local,
                &enrollment.peer,
                self.connector.node.verifier.as_ref(),
                &options,
            )
            .await
            .map_err(super::super::node_failure)?;
            Ok::<_, RolloverError>(client)
        };
        let client = tokio::select! {
            biased;
            () = lifetime.retired() => return Err(RolloverError::Stale),
            result = by_deadline(deadline, cancellation, handshake) => result?,
        };
        require_pins(&self.connector, enrollment)?;
        Ok(Dialed {
            client,
            lifetime,
            _permit: permit,
            generation: snapshot.active().generation(),
            peer: SelectedPeer {
                node: &enrollment.peer,
                fingerprint: Some(enrollment.scope.transport_fingerprint),
            },
        })
    }
}

struct Dialed<'a> {
    client: NodeTransportClient,
    peer: SelectedPeer<'a>,
    generation: LocatorGeneration,
    lifetime: crate::ChannelLiveness,
    _permit: tokio::sync::OwnedSemaphorePermit,
}

fn require_live(lifetime: &crate::ChannelLiveness) -> Result<()> {
    if lifetime.is_retired() {
        return Err(RolloverError::Stale);
    }
    Ok(())
}

/// Keep the scoped lease through TLS, HTTP upgrade and every application byte.
/// The route owner also closes the underlying stream while application I/O is idle.
struct FencedStream {
    io: Arc<Mutex<Option<DedicatedIo>>>,
    retired: Pin<Box<dyn std::future::Future<Output = ()> + Send>>,
    dropped: ConnectCancellation,
}

struct DedicatedIo {
    stream: OnionStream,
    _lease: DedicatedChannel<RemoteConnection>,
}

impl FencedStream {
    fn new(stream: OnionStream, lease: DedicatedChannel<RemoteConnection>) -> Self {
        let lifetime = lease.lifetime.clone();
        let io = Arc::new(Mutex::new(Some(DedicatedIo {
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
            retired: Box::pin(async move { lifetime.retired().await }),
            dropped,
        }
    }

    fn poll_io<T>(
        &mut self,
        context: &mut Context<'_>,
        poll: impl FnOnce(&mut OnionStream, &mut Context<'_>) -> Poll<io::Result<T>>,
    ) -> Poll<io::Result<T>> {
        let mut io = self
            .io
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if io.is_some() && self.retired.as_mut().poll(context).is_ready() {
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
}

fn take_io(io: &Mutex<Option<DedicatedIo>>) {
    io.lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .take();
}

impl Drop for FencedStream {
    fn drop(&mut self) {
        self.dropped.cancel();
        take_io(&self.io);
    }
}

impl AsyncRead for FencedStream {
    fn poll_read(
        mut self: Pin<&mut Self>,
        context: &mut Context<'_>,
        output: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        self.poll_io(context, |io, context| {
            io.as_mut().poll_read(context, output)
        })
    }
}

impl AsyncWrite for FencedStream {
    fn poll_write(
        mut self: Pin<&mut Self>,
        context: &mut Context<'_>,
        input: &[u8],
    ) -> Poll<io::Result<usize>> {
        self.poll_io(context, |io, context| {
            io.as_mut().poll_write(context, input)
        })
    }

    fn poll_flush(mut self: Pin<&mut Self>, context: &mut Context<'_>) -> Poll<io::Result<()>> {
        self.poll_io(context, |io, context| io.as_mut().poll_flush(context))
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, context: &mut Context<'_>) -> Poll<io::Result<()>> {
        match self.poll_io(context, |io, context| io.as_mut().poll_shutdown(context)) {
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
    use crate::channel_manager::ChannelManager;
    use std::time::Duration;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    #[tokio::test]
    async fn managed_dedicated_retirement_closes_held_transport()
    -> std::result::Result<(), Box<dyn std::error::Error>> {
        let manager = ChannelManager::<RemoteConnection>::default();
        let scoped = CarrierFence::default();
        let deadline = Instant::now() + Duration::from_secs(3);
        let cancellation = ConnectCancellation::new();
        let (lease, permit) = manager
            .reserve_dedicated(&scoped, &cancellation, deadline)
            .await?;
        drop(permit);
        let (client, mut peer) = tokio::io::duplex(16);
        let mut transport = FencedStream::new(Box::pin(client), lease);
        transport.write_all(b"first").await?;
        let mut input = [0; 5];
        peer.read_exact(&mut input).await?;
        assert_eq!(&input, b"first");

        let (read, ()) = tokio::join!(transport.read_exact(&mut input), async {
            manager.retire_carrier(&scoped);
        },);
        assert_eq!(read.unwrap_err().kind(), io::ErrorKind::ConnectionAborted);
        assert_eq!(
            transport.write_all(b"late").await.unwrap_err().kind(),
            io::ErrorKind::ConnectionAborted
        );
        assert_eq!(peer.read(&mut input).await?, 0);

        let idle_scope = CarrierFence::default();
        let (idle_lease, permit) = manager
            .reserve_dedicated(&idle_scope, &cancellation, deadline)
            .await?;
        drop(permit);
        let (idle, mut peer) = tokio::io::duplex(16);
        let _idle = FencedStream::new(Box::pin(idle), idle_lease);
        manager.retire_carrier(&idle_scope);
        assert_eq!(
            tokio::time::timeout_at(deadline, peer.read(&mut input)).await??,
            0
        );
        Ok(())
    }
}
