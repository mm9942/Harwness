//! Bound the wait of each ready lane under a continuously readable peer.
//! The caller polls retirement and hard deadlines before any of these lanes.

use super::{Finished, Outbound};
use futures_util::StreamExt as _;
use std::{future::poll_fn, task::Poll};
use tokio::{
    io::{AsyncRead, AsyncWrite},
    sync::mpsc,
    time::Interval,
};
use tokio_tungstenite::{
    WebSocketStream,
    tungstenite::{Error, Message},
};

pub(super) enum Ready {
    Inbound(Option<Result<Message, Error>>),
    Reply(Option<Finished>),
    Frame(Option<Outbound>),
    Ping,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Lane {
    Inbound,
    Reply,
    Frame,
    Ping,
}

const LANES: [Lane; 4] = [Lane::Inbound, Lane::Reply, Lane::Frame, Lane::Ping];

#[derive(Default)]
pub(super) struct Arbitration {
    start: usize,
}

impl Arbitration {
    fn choose<T>(&mut self, mut poll: impl FnMut(Lane) -> Poll<T>) -> Poll<T> {
        for offset in 0..LANES.len() {
            let index = (self.start + offset) % LANES.len();
            if let Poll::Ready(value) = poll(LANES[index]) {
                self.start = (index + 1) % LANES.len();
                return Poll::Ready(value);
            }
        }
        Poll::Pending
    }

    pub(super) async fn next<S: AsyncRead + AsyncWrite + Unpin>(
        &mut self,
        ws: &mut WebSocketStream<S>,
        replies: &mut mpsc::Receiver<Finished>,
        frames: &mut mpsc::Receiver<Outbound>,
        ping: &mut Interval,
    ) -> Ready {
        poll_fn(|cx| {
            self.choose(|lane| match lane {
                Lane::Inbound => ws.poll_next_unpin(cx).map(Ready::Inbound),
                Lane::Reply => replies.poll_recv(cx).map(Ready::Reply),
                Lane::Frame => frames.poll_recv(cx).map(Ready::Frame),
                Lane::Ping => ping.poll_tick(cx).map(|_| Ready::Ping),
            })
        })
        .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn bounded_progress_even_under_hot_input_and_replies() {
        let mut order = Arbitration::default();
        for _ in 0..128 {
            for lane in LANES {
                assert_eq!(order.choose(Poll::Ready), Poll::Ready(lane));
            }
        }
        for _ in 0..32 {
            for lane in [Lane::Inbound, Lane::Reply] {
                assert_eq!(
                    order.choose(|lane| match lane {
                        Lane::Inbound | Lane::Reply => Poll::Ready(lane),
                        _ => Poll::Pending,
                    }),
                    Poll::Ready(lane)
                );
            }
        }
        // A lane becoming ready after many skipped polls gets the next turn.
        assert_eq!(order.choose::<Lane>(|_| Poll::Pending), Poll::Pending);
        assert_eq!(order.choose(Poll::Ready), Poll::Ready(Lane::Frame));
    }
}
