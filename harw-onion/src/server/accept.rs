//! Bounded admission for Onion rendezvous circuits and byte streams.

use std::future::Future;
use std::sync::Arc;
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
use crate::OnionStream;

/// State shared by the accept loop and all circuit tasks.
pub(super) struct AcceptCtx<H> {
    pub(super) handler: H,
    pub(super) limits: AcceptLimits,
    pub(super) virtual_port: u16,
    pub(super) stream_slots: Arc<Semaphore>,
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
    H: Fn(OnionStream) -> F + Send + Sync + 'static,
    F: Future<Output = ()> + Send + 'static,
{
    let mut rend_requests = Box::pin(rend_requests);
    let circuit_slots = Arc::new(Semaphore::new(
        ctx.limits.max_circuits.min(Semaphore::MAX_PERMITS),
    ));
    let mut circuits = JoinSet::new();
    loop {
        tokio::select! {
            next = rend_requests.next() => {
                let Some(rend) = next else { break };
                match Arc::clone(&circuit_slots).try_acquire_owned() {
                    Ok(permit) => {
                        circuits.spawn(serve_circuit(rend, permit, Arc::clone(&ctx)));
                    }
                    Err(_) => {
                        debug!("onion circuit limit reached; rejecting rendezvous request");
                        let _ = rend.reject().await;
                    }
                }
            }
            Some(_) = circuits.join_next(), if !circuits.is_empty() => {}
        }
    }
    report(&health, OnionServiceStatus::AcceptLoopEnded);
    while circuits.join_next().await.is_some() {}
}

async fn serve_circuit<H, F>(
    rend: RendRequest,
    _circuit_permit: OwnedSemaphorePermit,
    ctx: Arc<AcceptCtx<H>>,
) where
    H: Fn(OnionStream) -> F + Send + Sync + 'static,
    F: Future<Output = ()> + Send + 'static,
{
    let rendezvous = tokio::time::timeout(ctx.limits.rendezvous_timeout, rend.accept()).await;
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
            next = requests.next() => {
                let Some(request) = next else { break };
                while handlers.try_join_next().is_some() {}
                if !admit_stream(&ctx, &mut handlers, request).await {
                    return;
                }
            }
            Some(_) = handlers.join_next(), if !handlers.is_empty() => {}
            () = tokio::time::sleep(ctx.limits.circuit_idle), if idle => {
                debug!("onion circuit idle; closing");
                return;
            }
        }
    }
    debug!("onion circuit closed by peer");
    while handlers.join_next().await.is_some() {}
}

/// Accepts one stream request or shuts the circuit down. Returns `false`
/// when the circuit was shut down.
async fn admit_stream<H, F>(
    ctx: &Arc<AcceptCtx<H>>,
    handlers: &mut JoinSet<()>,
    request: StreamRequest,
) -> bool
where
    H: Fn(OnionStream) -> F + Send + Sync + 'static,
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
}

impl AsyncRead for AcceptedIo {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        self.stream.as_mut().poll_read(cx, buf)
    }
}

impl AsyncWrite for AcceptedIo {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        self.stream.as_mut().poll_write(cx, buf)
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        self.stream.as_mut().poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        self.stream.as_mut().poll_shutdown(cx)
    }
}

async fn serve_stream<H, F>(ctx: Arc<AcceptCtx<H>>, io: OnionStream, slot: OwnedSemaphorePermit)
where
    H: Fn(OnionStream) -> F + Send + Sync + 'static,
    F: Future<Output = ()> + Send + 'static,
{
    let slot = Arc::new(slot);
    let (closed, wait_for_close) = oneshot::channel();
    let stream = Box::pin(AcceptedIo {
        stream: io,
        _closed: closed,
        _slot: Arc::clone(&slot),
    });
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
mod tests {
    use super::*;
    use std::time::Duration;

    type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

    async fn upgraded_socket()
    -> TestResult<(Arc<Semaphore>, tokio::task::JoinHandle<()>, OnionStream)> {
        let slots = Arc::new(Semaphore::new(1));
        let (send, mut recv) = tokio::sync::mpsc::channel(1);
        let ctx = Arc::new(AcceptCtx {
            handler: move |stream| {
                let send = send.clone();
                async move {
                    let _ = send.send(stream).await;
                }
            },
            limits: AcceptLimits::default(),
            virtual_port: 443,
            stream_slots: slots.clone(),
        });
        let (io, _peer) = tokio::io::duplex(64);
        let handler = tokio::spawn(serve_stream(
            ctx,
            Box::pin(io),
            slots.clone().try_acquire_owned()?,
        ));
        let socket = recv.recv().await.ok_or("upgrade failed")?;
        Ok((slots, handler, socket))
    }

    #[tokio::test]
    async fn upgraded_socket_owns_admission_until_last_half_drops() -> TestResult {
        let (slots, handler, socket) = upgraded_socket().await?;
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
        let (slots, handler, socket) = upgraded_socket().await?;
        handler.abort();
        assert!(handler.await.is_err_and(|error| error.is_cancelled()));
        assert_eq!(slots.available_permits(), 0);
        drop(socket);
        assert_eq!(slots.available_permits(), 1);
        Ok(())
    }
}
