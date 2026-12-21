//! The queue belongs to the socket, so replacing an attachment cannot
//! allocate a fresh budget while old frames are still waiting for the writer.
use super::{CloseReason, Outbound, WsLimits};
use crate::codec::{encode_frame, project_background_result};
use harw_protocol::{FrameSource, SessionFrame};
use harw_types::SessionId;
use std::sync::Arc;
use tokio::{
    sync::{Semaphore, mpsc},
    task::JoinHandle,
};

const MAX_FRAMES: usize = 512;
const MAX_QUEUED_BYTES: usize = 8 * 1024 * 1024;

#[derive(Clone)]
pub(super) struct FrameQueue {
    sender: mpsc::Sender<Outbound>,
    bytes: Arc<Semaphore>,
    frame_limit: u32,
    per_attachment: usize,
}

impl FrameQueue {
    pub(super) fn new(limits: &WsLimits) -> (Self, mpsc::Receiver<Outbound>) {
        let per_attachment = limits.attachment_buffer.clamp(1, MAX_FRAMES);
        let capacity = per_attachment
            .saturating_mul(limits.max_attachments.max(1))
            .min(MAX_FRAMES);
        let (sender, receiver) = mpsc::channel(capacity);
        let frame_limit = limits.max_message_bytes.min(MAX_QUEUED_BYTES);
        let queue = Self {
            sender,
            bytes: Arc::new(Semaphore::new(
                capacity.saturating_mul(frame_limit).min(MAX_QUEUED_BYTES),
            )),
            frame_limit: u32::try_from(frame_limit).unwrap_or_default(),
            per_attachment,
        };
        (queue, receiver)
    }

    pub(super) fn spawn(
        &self,
        session: SessionId,
        epoch: u64,
        mut source: Box<dyn FrameSource>,
        background_results: bool,
    ) -> JoinHandle<()> {
        let queue = self.clone();
        let slots = Arc::new(Semaphore::new(self.per_attachment));
        tokio::spawn(async move {
            while let Ok(slot) = slots.clone().acquire_owned().await {
                let Ok(Some(mut envelope)) = source.next().await else {
                    break;
                };
                // Hold a queue slot and reserve one maximum frame before
                // serializing. Retain the actual byte count until the socket
                // write completes, even after the writer dequeues the frame.
                let Ok(place) = queue.sender.reserve().await else {
                    break;
                };
                let Ok(mut reservation) = queue
                    .bytes
                    .clone()
                    .acquire_many_owned(queue.frame_limit)
                    .await
                else {
                    break;
                };
                let terminal = match &envelope.frame {
                    SessionFrame::Revoked => Some(CloseReason::Revoked),
                    SessionFrame::HostDraining { .. } => Some(CloseReason::Draining),
                    _ => None,
                };
                project_background_result(&mut envelope, background_results);
                let message = encode_frame(&envelope)
                    .map_err(|_| CloseReason::Internal)
                    .and_then(|message| {
                        if message.len() > reservation.num_permits() {
                            Err(CloseReason::MessageTooBig)
                        } else {
                            Ok(message)
                        }
                    });
                // A failed encoding travels in sequence. A replaced source
                // cannot close its successor's connection with a stale error.
                let bytes = message
                    .as_ref()
                    .ok()
                    .and_then(|m| reservation.split(m.len()));
                let finished = message.is_err() || terminal.is_some();
                place.send(Outbound {
                    session: session.clone(),
                    epoch,
                    message,
                    terminal,
                    _slot: slot,
                    _bytes: bytes,
                });
                if finished {
                    break;
                }
            }
        })
    }

    #[cfg(test)]
    pub(super) fn free_bytes(&self) -> usize {
        self.bytes.available_permits()
    }
}
