//! Hand over at most one bounded frame while the authorized source snapshot
//! is still held. Neither TCP flow control nor a disconnected reader can
//! keep the source's blocking worker indefinitely.

use std::{
    pin::Pin,
    sync::mpsc,
    task::{Context, Poll},
    time::{Duration, Instant},
};

use bytes::Bytes;
use harw_node_transport::{BoxError, NodeBody};
use http_body_util::BodyExt as _;
use hyper::body::{Body, Frame};
use tokio::sync::oneshot;

const HANDOFF: Duration = Duration::from_secs(2);

type Current = Box<dyn FnOnce() -> bool + Send + Sync>;

struct Guarded {
    item: Option<(Bytes, Current)>,
}

impl Body for Guarded {
    type Data = Bytes;
    type Error = BoxError;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        _: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Bytes>, BoxError>>> {
        let Some((bytes, admit)) = self.item.take() else {
            return Poll::Ready(None);
        };
        let frame = Frame::data(bytes);
        if !admit() {
            return Poll::Ready(Some(Err("memory response no longer authorized".into())));
        }
        Poll::Ready(Some(Ok(frame)))
    }

    fn is_end_stream(&self) -> bool {
        self.item.is_none()
    }
}

pub(super) fn publish(
    data: Vec<u8>,
    current: impl FnOnce() -> bool + Send + Sync + 'static,
    ready: oneshot::Sender<NodeBody>,
) -> bool {
    handoff(data, current, ready, HANDOFF)
}

fn handoff(
    data: Vec<u8>,
    current: impl FnOnce() -> bool + Send + Sync + 'static,
    ready: oneshot::Sender<NodeBody>,
    limit: Duration,
) -> bool {
    let (release, held) = mpsc::channel();
    let deadline = Instant::now() + limit;
    // The receive end is scoped to the source's ordered callback. A frame
    // that outlives that callback fails even if the transport stays live.
    let admit = move || current() && Instant::now() < deadline && release.send(()).is_ok();
    let body = Guarded {
        item: Some((Bytes::from(data), Box::new(admit))),
    }
    .boxed();
    ready.send(body).is_ok() && held.recv_timeout(limit).is_ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    };

    type TestResult = Result<(), Box<dyn std::error::Error + Send + Sync>>;

    #[tokio::test]
    async fn cancellation_recheck_and_timeout_suppress_already_prepared_bytes() -> TestResult {
        let live = Arc::new(AtomicBool::new(true));
        let check = live.clone();
        let (ready, received) = oneshot::channel();
        let guarded = tokio::task::spawn_blocking(move || {
            publish(vec![42], move || check.load(Ordering::Acquire), ready)
        });
        let body = received.await?;
        live.store(false, Ordering::Release);
        assert!(body.collect().await.is_err());
        assert!(!guarded.await?);

        let (ready, received) = oneshot::channel();
        let guarded =
            tokio::task::spawn_blocking(move || handoff(vec![42], || true, ready, Duration::ZERO));
        let body = received.await?;
        assert!(!guarded.await?);
        assert!(body.collect().await.is_err());

        let (ready, received) = oneshot::channel();
        let guarded = tokio::task::spawn_blocking(move || publish(vec![42], || true, ready));
        drop(received.await?);
        assert!(!guarded.await?);
        Ok(())
    }

    #[tokio::test]
    async fn writer_holds_authority_until_the_single_frame_is_taken() -> TestResult {
        let (ready, received) = oneshot::channel();
        let guarded = tokio::task::spawn_blocking(move || publish(vec![42], || true, ready));
        let mut body = received.await?;
        assert!(!guarded.is_finished());
        let frame = body.frame().await.ok_or("missing response")??;
        assert_eq!(
            frame.into_data().map_err(|_| "missing data")?.as_ref(),
            &[42]
        );
        assert!(guarded.await?);
        assert!(body.frame().await.is_none());
        Ok(())
    }
}
