//! The owner side of a planned terminal renewal. It opens and checks the
//! successor while the old connection is still in service. It never detaches,
//! attaches or sends input; [`TerminalConnection::hand_over`] does the move.

use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use harw_node_transport::UpgradedIo;
use harw_protocol::terminal::{
    TerminalHandle, TerminalProfileInfo, TerminalSnapshot, TerminalState, TerminalVersion,
};
use harw_types::NodeId;
use tokio::io::{AsyncRead, AsyncWrite};

use super::{TerminalConnection, TerminalEvent};
use crate::channel_manager::renewal::Renewal;

/// Bound for one dial with its checks, as for a managed terminal connect.
const ATTEMPT_TIMEOUT: Duration = Duration::from_secs(240);

type Attempt<S> = Pin<Box<dyn Future<Output = Option<TerminalConnection<S>>> + Send>>;
type Dial<S> = Box<dyn FnMut() -> Attempt<S> + Send>;

/// The attachment a successor must be able to continue.
#[derive(Clone)]
pub(super) struct Writer {
    pub(super) node: NodeId,
    pub(super) version: TerminalVersion,
    pub(super) max_block_bytes: u32,
    pub(super) profile: TerminalProfileInfo,
    pub(super) handle: TerminalHandle,
    pub(super) request_id: String,
}

impl Writer {
    /// Whether the snapshot belongs to the same opened terminal, in any generation.
    pub(super) fn opened(&self, snapshot: &TerminalSnapshot) -> bool {
        self.handle.id == snapshot.handle.id
            && self.profile.id == snapshot.profile
            && self.request_id == snapshot.open_request_id
    }
}

/// Prepares the successor of one attached terminal connection, see
/// [`TerminalConnection::renew_with`]. It stays valid across handovers.
pub struct TerminalRenewal<S = UpgradedIo> {
    dial: Dial<S>,
    /// Budget of the connection that is in service now.
    pub(super) budget: Arc<Renewal>,
    pub(super) writer: Writer,
    attempt: Option<Attempt<S>>,
    /// The checked successor, waiting for its handover.
    pub(super) next: Option<TerminalConnection<S>>,
}

impl<S: AsyncRead + AsyncWrite + Unpin + Send + 'static> TerminalRenewal<S> {
    pub(super) fn new<F, Fut, E>(mut dial: F, budget: Arc<Renewal>, writer: Writer) -> Self
    where
        F: FnMut() -> Fut + Send + 'static,
        Fut: Future<Output = Result<TerminalConnection<S>, E>> + Send + 'static,
        E: 'static,
    {
        Self {
            dial: Box::new(move || -> Attempt<S> {
                let connecting = dial();
                Box::pin(async move { connecting.await.ok() })
            }),
            budget,
            writer,
            attempt: None,
            next: None,
        }
    }

    /// Resolves once a successor is ready for
    /// [`TerminalConnection::hand_over`], and stays pending while one waits.
    /// Run it next to `next_event`, because the host drops a connection that is
    /// not read. A failed attempt backs off and leaves the old connection in
    /// service. Cancel-safe: all progress is kept in this value.
    pub async fn prepare(&mut self) {
        if self.next.is_some() {
            return std::future::pending().await;
        }
        loop {
            if self.attempt.is_none() {
                tokio::select! {
                    biased;
                    // Polling this also latches the time-based soft limit. At
                    // the hard limit the connection ends itself.
                    () = self.budget.expired() => std::future::pending::<()>().await,
                    () = self.budget.wait() => {}
                }
            }
            let attempt = self
                .attempt
                .get_or_insert_with(|| start((self.dial)(), self.writer.clone()));
            let next = attempt.as_mut().await;
            self.attempt = None;
            if next.is_some() {
                self.next = next;
                return;
            }
            tracing::debug!("terminal connection renewal failed; keeping the old one");
            self.budget.failed();
        }
    }

    /// Whether a checked successor waits for its handover.
    #[must_use]
    pub fn is_prepared(&self) -> bool {
        self.next.is_some()
    }
}

fn start<S>(connecting: Attempt<S>, writer: Writer) -> Attempt<S>
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    Box::pin(async move {
        tokio::time::timeout(ATTEMPT_TIMEOUT, async {
            preflight(connecting.await?, &writer).await
        })
        .await
        .ok()
        .flatten()
    })
}

/// Accepts only a fresh connection to the same node that speaks the same or a
/// newer version, offers the same profile and account and sees the running
/// terminal in its current generation.
async fn preflight<S>(
    mut next: TerminalConnection<S>,
    writer: &Writer,
) -> Option<TerminalConnection<S>>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let fits = next.socket.is_some()
        && next.attached.is_none()
        && next.pending.is_empty()
        && next.authenticated_node == writer.node
        && next.version.at_least(writer.version)
        && next.limits.max_block_bytes >= writer.max_block_bytes
        && next.profiles.contains(&writer.profile);
    if !fits {
        return None;
    }
    next.begin_status(&writer.handle).await.ok()?;
    let event = next.next_event().await.ok()?;
    let current = matches!(&event, TerminalEvent::Status(session)
        if session.handle == writer.handle
            && session.state == TerminalState::Attached
            && writer.opened(session));
    current.then_some(next)
}
