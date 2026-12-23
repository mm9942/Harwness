//! Bounded admission for Onion rendezvous circuits and byte streams.

use std::future::Future;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::{
    io,
    pin::Pin,
    task::{Context, Poll},
};

use futures::{FutureExt, Stream, StreamExt};
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::sync::{OwnedSemaphorePermit, Semaphore, oneshot, watch};
use tokio::task::JoinSet;
use tor_cell::relaycell::msg::{Connected, End, EndReason};
use tor_hsservice::{RendRequest, StreamRequest};
use tor_proto::stream::IncomingStreamRequest;
use tracing::debug;

use super::AcceptLimits;
use super::health::{OnionServiceStatus, report};
use crate::{AcceptedOnionIngress, AcceptedOnionStream, OnionPublication, OnionStream};

/// State shared by the accept loop and all circuit tasks.
pub(super) struct AcceptCtx<H> {
    pub(super) publication: OnionPublication,
    pub(super) reservation: Option<Arc<super::manager::Reservation>>,
    pub(super) handler: H,
    pub(super) limits: AcceptLimits,
    pub(super) virtual_port: u16,
    pub(super) stream_slots: Arc<Semaphore>,
    pub(super) live_streams: Arc<AtomicUsize>,
}

/// Why a stream request cannot be admitted.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Refusal {
    /// BEGIN_DIR, RESOLVE or another non-BEGIN request.
    NotBegin,
    /// BEGIN to a port other than the virtual port.
    WrongPort,
    /// The circuit already carries `max_streams_per_circuit` live streams.
    CircuitFull,
}

impl Refusal {
    fn as_str(self) -> &'static str {
        match self {
            Self::NotBegin => "not a BEGIN request",
            Self::WrongPort => "wrong virtual port",
            Self::CircuitFull => "per-circuit stream limit reached",
        }
    }
}

/// Pure per-circuit admission rule. `begin_port` is `Some(port)` for a BEGIN
/// request and `None` for anything else.
pub(super) fn stream_verdict(
    begin_port: Option<u16>,
    virtual_port: u16,
    live_streams: usize,
    max_streams_per_circuit: u32,
) -> Result<(), Refusal> {
    let port = begin_port.ok_or(Refusal::NotBegin)?;
    if port != virtual_port {
        return Err(Refusal::WrongPort);
    }
    let max = usize::try_from(max_streams_per_circuit).unwrap_or(usize::MAX);
    if live_streams >= max {
        return Err(Refusal::CircuitFull);
    }
    Ok(())
}

pub(super) async fn accept_loop<S, H, F>(
    rend_requests: S,
    ctx: Arc<AcceptCtx<H>>,
    health: watch::Sender<OnionServiceStatus>,
) where
    S: Stream<Item = RendRequest> + Send + 'static,
    H: Fn(AcceptedOnionStream) -> F + Send + Sync + 'static,
    F: Future<Output = ()> + Send + 'static,
{
    let mut rend_requests = Box::pin(rend_requests);
    let mut circuits = JoinSet::new();
    loop {
        tokio::select! {
            biased;
            () = ctx.publication.retired() => break,
            Some(_) = circuits.join_next(), if !circuits.is_empty() => {}
            next = rend_requests.next() => {
                let Some(rend) = next else { break };
                if circuit_capacity(&mut circuits, ctx.limits.max_circuits) {
                    circuits.spawn(serve_circuit(rend, Arc::clone(&ctx)));
                } else {
                    debug!("onion circuit limit reached; rejecting rendezvous request");
                    tokio::select! {
                        biased;
                        () = ctx.publication.retired() => break,
                        _ = rend.reject() => {}
                    }
                }
            }
        }
    }
    report(&health, OnionServiceStatus::AcceptLoopEnded);
    while circuits.join_next().await.is_some() {}
}

fn circuit_capacity(circuits: &mut JoinSet<()>, limit: usize) -> bool {
    // A task remains charged to the circuit limit until its record is joined.
    while circuits.try_join_next().is_some() {}
    circuits.len() < limit
}

async fn serve_circuit<H, F>(rend: RendRequest, ctx: Arc<AcceptCtx<H>>)
where
    H: Fn(AcceptedOnionStream) -> F + Send + Sync + 'static,
    F: Future<Output = ()> + Send + 'static,
{
    let rendezvous = tokio::select! {
        biased;
        () = ctx.publication.retired() => return,
        result = tokio::time::timeout(ctx.limits.rendezvous_timeout, rend.accept()) => result,
    };
    let mut requests = match rendezvous {
        Ok(Ok(requests)) => requests,
        Ok(Err(e)) => {
            debug!(error = %e, "onion rendezvous failed");
            return;
        }
        Err(_) => {
            debug!("onion rendezvous timed out");
            return;
        }
    };
    debug!("onion circuit established");
    // `requests` keeps the circuit open; returning drops it (and aborts the
    // circuit's handlers via `handlers`).
    let mut handlers = JoinSet::new();
    loop {
        let idle = handlers.is_empty();
        tokio::select! {
            biased;
            () = ctx.publication.retired() => break,
            next = requests.next() => {
                let Some(request) = next else { break };
                while handlers.try_join_next().is_some() {}
                let keep_circuit = tokio::select! {
                    biased;
                    () = ctx.publication.retired() => false,
                    result = admit_stream(&ctx, &mut handlers, request) => result,
                };
                if !keep_circuit {
                    break;
                }
            }
            Some(_) = handlers.join_next(), if !handlers.is_empty() => {}
            () = tokio::time::sleep(ctx.limits.circuit_idle), if idle => {
                debug!("onion circuit idle; closing");
                return;
            }
        }
    }
    if ctx.publication.is_live() {
        while !handlers.is_empty() {
            tokio::select! {
                () = ctx.publication.retired() => break,
                _ = handlers.join_next() => {}
            }
        }
    }
    handlers.shutdown().await;
}

/// Accepts one stream request or shuts the circuit down. Returns `false`
/// when the circuit was shut down.
async fn admit_stream<H, F>(
    ctx: &Arc<AcceptCtx<H>>,
    handlers: &mut JoinSet<()>,
    request: StreamRequest,
) -> bool
where
    H: Fn(AcceptedOnionStream) -> F + Send + Sync + 'static,
    F: Future<Output = ()> + Send + 'static,
{
    let begin_port = match request.request() {
        IncomingStreamRequest::Begin(begin) => Some(begin.port()),
        _ => None,
    };
    let decision = stream_verdict(
        begin_port,
        ctx.virtual_port,
        handlers.len(),
        ctx.limits.max_streams_per_circuit,
    );
    if let Err(reason @ (Refusal::NotBegin | Refusal::WrongPort)) = decision {
        debug!(reason = reason.as_str(), "closing onion circuit");
        let _ = request.shutdown_circuit();
        return false;
    }
    let permit = decision
        .ok()
        .and_then(|()| Arc::clone(&ctx.stream_slots).try_acquire_owned().ok());
    let Some(permit) = permit else {
        debug!("rejecting excess Onion stream");
        let _ = request
            .reject(End::new_with_reason(EndReason::RESOURCELIMIT))
            .await;
        return true;
    };

    match request.accept(Connected::new_empty()).await {
        Ok(data_stream) => {
            let stream: OnionStream = Box::pin(data_stream);
            handlers.spawn(serve_stream(Arc::clone(ctx), stream, permit));
            debug!("onion stream accepted");
        }
        Err(e) => debug!(error = %e, "onion stream accept failed"),
    }
    true
}

// A handler can transfer ownership to another task (HTTP 101 does this).
// Keep the circuit's request receiver and admission slot alive until the
// upgraded socket, including any split read/write halves, is actually gone.
struct AcceptedIo {
    stream: OnionStream,
    _closed: oneshot::Sender<()>,
    _slot: Arc<OwnedSemaphorePermit>,
    _reservation: Option<Arc<super::manager::Reservation>>,
    _live_stream: LiveStream,
    publication: OnionPublication,
    read_retired: Retirement,
    write_retired: Retirement,
}

struct LiveStream(Arc<AtomicUsize>);

impl LiveStream {
    fn new(count: Arc<AtomicUsize>) -> Self {
        count.fetch_add(1, Ordering::Relaxed);
        Self(count)
    }
}

impl Drop for LiveStream {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::Relaxed);
    }
}

type Retirement = Pin<Box<dyn Future<Output = ()> + Send>>;

fn retirement(publication: OnionPublication) -> Retirement {
    Box::pin(async move { publication.retired().await })
}

fn retired_io() -> io::Error {
    io::Error::new(
        io::ErrorKind::ConnectionAborted,
        "Onion publication retired",
    )
}

impl AsyncRead for AcceptedIo {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        if !self.publication.is_live() || self.read_retired.as_mut().poll(cx).is_ready() {
            return Poll::Ready(Err(retired_io()));
        }
        self.stream.as_mut().poll_read(cx, buf)
    }
}

impl AsyncWrite for AcceptedIo {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        if !self.publication.is_live() || self.write_retired.as_mut().poll(cx).is_ready() {
            return Poll::Ready(Err(retired_io()));
        }
        self.stream.as_mut().poll_write(cx, buf)
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        if !self.publication.is_live() || self.write_retired.as_mut().poll(cx).is_ready() {
            return Poll::Ready(Err(retired_io()));
        }
        self.stream.as_mut().poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        self.stream.as_mut().poll_shutdown(cx)
    }
}

async fn serve_stream<H, F>(ctx: Arc<AcceptCtx<H>>, io: OnionStream, slot: OwnedSemaphorePermit)
where
    H: Fn(AcceptedOnionStream) -> F + Send + Sync + 'static,
    F: Future<Output = ()> + Send + 'static,
{
    let slot = Arc::new(slot);
    let (closed, wait_for_close) = oneshot::channel();
    let stream = Box::pin(AcceptedIo {
        stream: io,
        _closed: closed,
        _slot: Arc::clone(&slot),
        _reservation: ctx.reservation.clone(),
        _live_stream: LiveStream::new(ctx.live_streams.clone()),
        publication: ctx.publication.clone(),
        read_retired: retirement(ctx.publication.clone()),
        write_retired: retirement(ctx.publication.clone()),
    });
    let stream = AcceptedOnionStream(stream, AcceptedOnionIngress(ctx.publication.clone()));
    // Keep the per-circuit task alive if a handler unwinds after handing off
    // the socket. Propagate the original panic when the socket has closed.
    let handler = std::panic::AssertUnwindSafe(async move { (ctx.handler)(stream).await });
    let result = handler.catch_unwind().await;
    let _ = wait_for_close.await;
    if let Err(panic) = result {
        std::panic::resume_unwind(panic);
    }
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;
    use std::time::Duration;

    type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

    type AcceptedFixture = (
        crate::publication::PublicationOwner,
        Arc<Semaphore>,
        tokio::task::JoinHandle<()>,
        AcceptedOnionStream,
    );

    async fn upgraded_socket() -> TestResult<AcceptedFixture> {
        upgraded_scoped_socket(
            crate::OnionPlane::Internal,
            #[cfg(all(unix, feature = "protected-service"))]
            None,
        )
        .await
    }

    async fn upgraded_scoped_socket(
        plane: crate::OnionPlane,
        #[cfg(all(unix, feature = "protected-service"))] scope: Option<
            tokio_util::sync::CancellationToken,
        >,
    ) -> TestResult<AcceptedFixture> {
        let (owner, publication) = crate::publication::PublicationOwner::new_scoped(
            crate::OnionServiceId::new("internal-test")?,
            plane,
            "2gzyxa5ihm7nsggfxnu52rck2vv4rvmdlkiu3zzui5du4xyclen53wid.onion:443".parse()?,
            crate::rotation::LocatorGeneration::FIRST,
            None,
            #[cfg(all(unix, feature = "protected-service"))]
            scope,
        )?;
        let limits = AcceptLimits {
            max_streams: 1,
            ..AcceptLimits::default()
        };
        upgraded_publication_socket(owner, publication, limits, None).await
    }

    pub(in crate::server) async fn upgraded_publication_socket(
        owner: crate::publication::PublicationOwner,
        publication: OnionPublication,
        limits: AcceptLimits,
        reservation: Option<Arc<super::super::manager::Reservation>>,
    ) -> TestResult<AcceptedFixture> {
        let slots = super::super::stream_slots(limits, reservation.as_deref());
        let (send, mut recv) = tokio::sync::mpsc::channel(1);
        let ctx = Arc::new(AcceptCtx {
            virtual_port: publication.locator().port(),
            publication,
            reservation,
            handler: move |stream| {
                let send = send.clone();
                async move {
                    let _ = send.send(stream).await;
                }
            },
            limits,
            stream_slots: slots.clone(),
            live_streams: Arc::new(AtomicUsize::new(0)),
        });
        let (io, _peer) = tokio::io::duplex(64);
        let handler = tokio::spawn(serve_stream(
            ctx,
            Box::pin(io),
            slots.clone().try_acquire_owned()?,
        ));
        let socket = recv.recv().await.ok_or("upgrade failed")?;
        Ok((owner, slots, handler, socket))
    }

    #[tokio::test]
    async fn ready_circuit_records_are_reaped_before_the_next_available_inlet() -> TestResult {
        let mut circuits = JoinSet::new();
        for _ in 0..8 {
            let (finished, completed) = oneshot::channel();
            circuits.spawn(async move {
                let _ = finished.send(());
            });
            completed.await?;
            assert_eq!(circuits.len(), 1);
            assert!(circuit_capacity(&mut circuits, 1));
            assert!(circuits.is_empty());
        }

        circuits.spawn(std::future::pending());
        assert!(!circuit_capacity(&mut circuits, 1));
        circuits.shutdown().await;
        Ok(())
    }

    #[tokio::test]
    async fn upgraded_socket_owns_admission_until_last_half_drops() -> TestResult {
        let (_owner, slots, handler, socket) = upgraded_socket().await?;
        let (socket, _) = socket.into_parts();
        let (read, write) = tokio::io::split(socket);
        drop(read);
        assert_eq!(slots.available_permits(), 0);
        assert!(!handler.is_finished());
        drop(write);
        tokio::time::timeout(Duration::from_secs(2), handler).await??;
        assert_eq!(slots.available_permits(), 1);
        Ok(())
    }

    #[tokio::test]
    async fn upgraded_socket_owns_admission_after_monitor_aborts() -> TestResult {
        let (_owner, slots, handler, socket) = upgraded_socket().await?;
        let (socket, _) = socket.into_parts();
        handler.abort();
        assert!(handler.await.is_err_and(|error| error.is_cancelled()));
        assert_eq!(slots.available_permits(), 0);
        drop(socket);
        assert_eq!(slots.available_permits(), 1);
        Ok(())
    }
    #[tokio::test]
    async fn accepted_publication_retires_upgraded_io_without_releasing_its_permit_early()
    -> TestResult {
        use tokio::io::AsyncWriteExt as _;

        let (owner, slots, handler, accepted) = upgraded_socket().await?;
        let (mut socket, ingress) = accepted.into_parts();
        assert_eq!(ingress.publication().service_id().as_str(), "internal-test");
        assert_eq!(ingress.publication().plane(), crate::OnionPlane::Internal);
        assert!(!ingress.is_client());
        assert!(ingress.publication().is_live());
        owner.retire();
        assert!(!ingress.publication().is_live());
        assert_eq!(
            socket.write_u8(1).await.unwrap_err().kind(),
            io::ErrorKind::ConnectionAborted
        );
        assert_eq!(slots.available_permits(), 0);
        drop(socket);
        handler.await?;
        assert_eq!(slots.available_permits(), 1);
        Ok(())
    }
    #[cfg(all(unix, feature = "protected-service"))]
    #[tokio::test]
    async fn protected_network_retirement_closes_ingress_and_leaves_sibling_publication_alive()
    -> TestResult {
        use tokio::io::AsyncWriteExt as _;
        use tokio_util::sync::CancellationToken;

        let network = CancellationToken::new();
        let scoped = network.child_token();
        let sibling_scope = network.child_token();
        let (_owner, slots, handler, accepted) =
            upgraded_scoped_socket(crate::OnionPlane::Client, Some(scoped.clone())).await?;
        let (_sibling_owner, _, sibling_handler, sibling) =
            upgraded_scoped_socket(crate::OnionPlane::Client, Some(sibling_scope)).await?;
        let (mut socket, ingress) = accepted.into_parts();
        let (sibling_socket, sibling_ingress) = sibling.into_parts();
        assert!(ingress.is_client());
        scoped.cancel();
        assert!(!ingress.is_client());
        assert_eq!(
            socket.write_u8(1).await.unwrap_err().kind(),
            io::ErrorKind::ConnectionAborted
        );
        assert_eq!(slots.available_permits(), 0);
        assert!(sibling_ingress.is_client());
        assert!(!network.is_cancelled());

        network.cancel();
        assert!(!sibling_ingress.is_client());
        drop(socket);
        drop(sibling_socket);
        handler.await?;
        sibling_handler.await?;
        Ok(())
    }
}
