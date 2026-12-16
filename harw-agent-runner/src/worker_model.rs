//! An attempt-local text model adapter for the authenticated worker protocol.

use std::{
    io,
    sync::{Arc, Mutex, PoisonError},
};

use harw_core::{
    ModelError, ModelFuture, ModelProvider, ModelRequest,
    child_backend::{ChildIo, ChildModelExport, ChildRunSpec},
    model::RequestIdentity,
};
use harw_runtime::deployment::{
    worker_ipc::WorkerIpcOperation,
    worker_provider::{WorkerModelMeter, WorkerPrompt, WorkerTextReply},
};
use harw_types::cancel::{CancelReason, CancelToken};
use tokio::sync::{mpsc, oneshot};

use crate::child_protocol::ChildToParent;

fn unavailable() -> ModelError {
    ModelError::RequestFailed("mounted worker model request unavailable".into())
}

#[derive(Default)]
struct Requests {
    number: u32,
    retired: bool,
    pending: Option<oneshot::Sender<WorkerTextReply>>,
}

/// The child end of the broker's text-only model offer.
pub(crate) struct WorkerModelClient {
    outbound: mpsc::WeakUnboundedSender<ChildToParent>,
    attempt: CancelToken,
    requests: Mutex<Requests>,
}

impl WorkerModelClient {
    pub(crate) fn new(
        outbound: mpsc::UnboundedSender<ChildToParent>,
        attempt: CancelToken,
    ) -> Self {
        Self {
            outbound: outbound.downgrade(),
            attempt,
            requests: Mutex::new(Requests::default()),
        }
    }

    pub(crate) fn reply(&self, number: u32, reply: WorkerTextReply) -> io::Result<()> {
        let mut state = self.requests.lock().unwrap_or_else(PoisonError::into_inner);
        if state.retired || state.number != number {
            return Err(io::Error::other("unexpected worker model reply"));
        }
        let pending = state
            .pending
            .take()
            .ok_or_else(|| io::Error::other("unsolicited worker model reply"))?;
        pending
            .send(reply)
            .map_err(|_| io::Error::other("worker model caller ended"))
    }
}

struct Pending<'a> {
    client: &'a WorkerModelClient,
    number: u32,
}

impl Drop for Pending<'_> {
    fn drop(&mut self) {
        let mut state = self
            .client
            .requests
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if state.number == self.number && state.pending.take().is_some() {
            state.retired = true;
            if let Some(outbound) = self.client.outbound.upgrade() {
                let _ = outbound.send(ChildToParent::ModelCancel {
                    number: self.number,
                });
            }
        }
    }
}

impl ModelProvider for WorkerModelClient {
    fn respond<'a>(&'a self, request: ModelRequest) -> ModelFuture<'a> {
        Box::pin(async move {
            let prompt = WorkerPrompt::from_request(&request)
                .map_err(|error| ModelError::RequestFailed(error.to_string()))?;
            let cancel = request.cancel.unwrap_or_default();
            if cancel.is_cancelled() || self.attempt.is_cancelled() {
                return Err(ModelError::Cancelled);
            }
            let (response, receive) = oneshot::channel();
            let pending = {
                let mut state = self.requests.lock().unwrap_or_else(PoisonError::into_inner);
                if state.retired || state.pending.is_some() {
                    return Err(unavailable());
                }
                state.number = state.number.checked_add(1).ok_or_else(unavailable)?;
                state.pending = Some(response);
                Pending {
                    client: self,
                    number: state.number,
                }
            };
            self.outbound
                .upgrade()
                .ok_or_else(unavailable)?
                .send(ChildToParent::ModelRequest {
                    number: pending.number,
                    prompt,
                })
                .map_err(|_| unavailable())?;
            let reply = tokio::select! {
                biased;
                () = self.attempt.cancelled() => return Err(ModelError::Cancelled),
                () = cancel.cancelled() => return Err(ModelError::Cancelled),
                result = receive => result.map_err(|_| unavailable())?,
            };
            reply
                .into_response()
                .map_err(|error| ModelError::RequestFailed(error.to_string()))
        })
    }
}

#[derive(Default)]
struct Dispatch {
    operation: Option<WorkerIpcOperation>,
    cancel: Option<CancelToken>,
}

/// The scoped route retained by the existing parent-side protocol owner.
pub(crate) struct WorkerModelBroker {
    dispatch: Arc<Mutex<Dispatch>>,
    export: ChildModelExport,
    meter: WorkerModelMeter,
}

impl WorkerModelBroker {
    pub(crate) fn prepare(spec: &ChildRunSpec, io: &dyn ChildIo) -> io::Result<Self> {
        if spec.cancel.is_cancelled() || !spec.rights.tools.is_empty() {
            return Err(io::Error::other(
                "text model export requires an admitted text-only worker",
            ));
        }
        let tokens = spec
            .budget
            .as_ref()
            .and_then(|b| b.max_tokens)
            .ok_or_else(|| {
                io::Error::other("worker model export requires a finite token budget")
            })?;
        let dispatch: Arc<Mutex<Dispatch>> = Arc::default();
        let exported = dispatch.clone();
        let export = io
            .model_export(Arc::new(move || {
                let state = exported.lock().unwrap_or_else(PoisonError::into_inner);
                state
                    .cancel
                    .as_ref()
                    .is_some_and(|cancel| !cancel.is_cancelled())
                    && state
                        .operation
                        .as_ref()
                        .is_some_and(|live| live.admit().is_ok())
            }))
            .filter(|export| {
                export.child == spec.child
                    && export.parent == spec.parent
                    && export.role == spec.agent_id
            })
            .ok_or_else(|| io::Error::other("no exact model export for the admitted child"))?;
        let meter = WorkerModelMeter::new(tokens)
            .map_err(io::Error::other)?
            .with_output_cap(export.route.output_cap);
        Ok(Self {
            dispatch,
            export,
            meter,
        })
    }

    pub(crate) fn observed_fresh_tokens(&self) -> u64 {
        self.meter.observed_fresh_tokens()
    }

    pub(crate) fn attach(&self, operation: WorkerIpcOperation) {
        self.dispatch
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .operation = Some(operation);
    }

    pub(crate) async fn respond(
        &mut self,
        number: u32,
        prompt: WorkerPrompt,
        parent_cancel: &CancelToken,
    ) -> io::Result<WorkerTextReply> {
        let mut request = self.meter.admit(number, prompt).map_err(io::Error::other)?;
        let cancel = parent_cancel.child();
        let _owned = DispatchOwner {
            dispatch: &self.dispatch,
            cancel: cancel.clone(),
        };
        {
            let mut state = self.dispatch.lock().unwrap_or_else(PoisonError::into_inner);
            if cancel.is_cancelled() {
                return Err(io::Error::other("worker model request ended"));
            }
            state
                .operation
                .as_ref()
                .ok_or_else(|| io::Error::other("worker model mount missing"))?
                .admit()?;
            state.cancel = Some(cancel.clone());
        }
        if !(self.export.admission)() {
            return Err(io::Error::other("worker model admission ended"));
        }
        request.provider_id = self.export.route.provider_id.clone();
        request.model_id = self.export.route.model_id.clone();
        request.identity = Some(RequestIdentity {
            session: self.export.root.to_string(),
            agent: self.export.child.to_string(),
            role: self.export.role.clone(),
        });
        request.cancel = Some(cancel.clone());
        let reply = tokio::select! {
            biased;
            () = cancel.cancelled() => return Err(io::Error::other("worker model request ended")),
            response = self.export.route.provider.respond(request) => response
                .map_err(|_| io::Error::other("the admitted worker model request failed"))?,
        };
        let state = self.dispatch.lock().unwrap_or_else(PoisonError::into_inner);
        state
            .operation
            .as_ref()
            .ok_or_else(|| io::Error::other("worker model mount missing"))?
            .admit()?;
        drop(state);
        if !(self.export.admission)() {
            return Err(io::Error::other("worker model admission ended"));
        }
        self.meter.complete(number, reply).map_err(io::Error::other)
    }
}

struct DispatchOwner<'a> {
    dispatch: &'a Mutex<Dispatch>,
    cancel: CancelToken,
}

impl Drop for DispatchOwner<'_> {
    fn drop(&mut self) {
        self.cancel.cancel(CancelReason::LeaseLost);
        self.dispatch
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .cancel = None;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use harw_core::ConversationHistory;
    use std::{
        future::{Future as _, poll_fn},
        pin::pin,
        task::Poll,
    };

    #[tokio::test]
    async fn dropping_worker_model_call_retires_its_number_without_retry()
    -> Result<(), Box<dyn std::error::Error>> {
        let (send, mut receive) = mpsc::unbounded_channel();
        let client = WorkerModelClient::new(send.clone(), CancelToken::new());
        let request = || {
            let mut history = ConversationHistory::new();
            history.push_user_text("fixture");
            ModelRequest::new(Default::default(), Vec::new(), history, Vec::new())
        };
        {
            let mut first = pin!(client.respond(request()));
            assert!(
                poll_fn(|cx| Poll::Ready(first.as_mut().poll(cx)))
                    .await
                    .is_pending()
            );
            assert!(matches!(
                receive.recv().await,
                Some(ChildToParent::ModelRequest { number: 1, .. })
            ));
        }
        assert!(matches!(
            receive.recv().await,
            Some(ChildToParent::ModelCancel { number: 1 })
        ));
        assert!(matches!(
            client.respond(request()).await,
            Err(ModelError::RequestFailed(_))
        ));
        assert!(receive.try_recv().is_err());
        Ok(())
    }
}
