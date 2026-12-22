//! An independently driven terminal socket for one workspace window.

use std::future::Future;
use std::sync::Arc;

use harw_session_remote::terminal::{
    OpenIntent, TerminalError, TerminalEvent, TerminalHandle, TerminalProfileInfo, TerminalSize,
    TerminalSnapshot,
};
use tokio::sync::{mpsc, oneshot};

use crate::frame_requester::FrameRequester;

use super::super::{STILL_OPEN, describe};
use super::capture::{Capture, QueuedAction};
use super::opening::Opening;
use super::{
    Operation, SavedTerminalOpen, Start, TerminalConnectionFactory, TerminalOpenLookup,
    TerminalOpenRequest, TerminalSource,
};

pub(super) enum Update {
    Opening(Opening),
    Profiles {
        node: String,
        profiles: Vec<TerminalProfileInfo>,
    },
    Attached {
        snapshot: TerminalSnapshot,
        node: String,
        account: String,
        max_input: usize,
    },
    /// The attachment moved to a fresh connection in this new generation.
    Renewed(TerminalHandle),
    Report {
        text: String,
        status: String,
    },
    ReceiptWarning(String),
    Event(TerminalEvent),
    InputDiscarded,
    End(String),
}

pub(super) struct Worker {
    pub(super) actions: mpsc::Receiver<QueuedAction>,
    pub(super) capture: Capture,
    pub(super) updates: mpsc::Sender<Update>,
    pub(super) wake: FrameRequester,
}

impl Worker {
    async fn emit(&self, event: Update) -> Result<(), String> {
        self.updates
            .send(event)
            .await
            .map_err(|_| "terminal window closed".to_owned())?;
        self.wake.schedule_frame();
        Ok(())
    }

    pub(super) async fn run(
        mut self,
        factory: Arc<dyn TerminalConnectionFactory>,
        start: Start,
        size: TerminalSize,
    ) {
        if let Err(error) = self.serve(factory.as_ref(), start, size).await {
            let _ = self.emit(Update::End(error)).await;
        }
    }

    async fn serve(
        &mut self,
        factory: &dyn TerminalConnectionFactory,
        start: Start,
        size: TerminalSize,
    ) -> Result<(), String> {
        let operation = match start.operation {
            Operation::Receipts => {
                let receipts = factory.open_receipts().await?;
                let text = if receipts.is_empty() {
                    "No saved Open requests for this enrolled caller.".into()
                } else {
                    receipts
                        .iter()
                        .map(receipt_text)
                        .collect::<Vec<_>>()
                        .join("\n\n")
                };
                return self
                    .emit(Update::Report {
                        text,
                        status: "Saved Open requests · ↑/↓ to scroll · recover REQUEST from F2"
                            .into(),
                    })
                    .await;
            }
            Operation::Recover(request_id) => {
                return self
                    .show_lookup(factory.recover_open(&request_id).await?)
                    .await;
            }
            operation => operation,
        };
        let source: Arc<dyn TerminalSource> = Arc::from(factory.select(&start.alias).await?);
        let mut connection = source.connect().await?;
        let mut receipt_warning = None;
        let snapshot = match operation {
            Operation::Profiles => {
                return self
                    .emit(Update::Profiles {
                        node: connection.authenticated_node().to_string(),
                        profiles: connection.profiles().to_vec(),
                    })
                    .await;
            }

            Operation::Open(profile) => {
                let mut intent =
                    OpenIntent::new(&profile, size).map_err(|error| error.to_string())?;
                let account = connection
                    .profiles()
                    .iter()
                    .find(|approved| approved.id == profile)
                    .ok_or("terminal grant refused for the selected execution profile")?
                    .account
                    .clone();
                let request = TerminalOpenRequest {
                    request_id: intent.request_id().to_owned(),
                    profile,
                    account,
                    size,
                };
                let node = connection.authenticated_node().to_string();
                let (displayed, observed) = oneshot::channel();
                self.emit(Update::Opening(Opening {
                    request: request.request_id.clone(),
                    node: node.clone(),
                    profile: request.profile.clone(),
                    account: request.account.clone(),
                    size: request.size,
                    displayed: Some(displayed),
                }))
                .await?;
                tokio::time::timeout(std::time::Duration::from_secs(30), observed)
                    .await
                    .map_err(|_| "Open was not submitted because its request was not displayed")?
                    .map_err(|_| "the terminal window closed before submission")?;
                let origin = connection.managed_route_record();
                let result = with_durable_receipt(source.save_open_on(&request, origin), async {
                    match connection.begin_open(&mut intent).await {
                        Ok(()) => connection.next_event().await,
                        Err(error) => Err(error),
                    }
                })
                .await?;
                let snapshot =
                    match result {
                        Ok(TerminalEvent::Opened(snapshot)) => snapshot,
                        Ok(TerminalEvent::OpenReceipt(snapshot)) => {
                            let warning = source.confirm_open(&request.request_id).err();
                            return self
                                .show_lookup(TerminalOpenLookup {
                                    receipt: SavedTerminalOpen {
                                        alias: start.alias,
                                        node,
                                        confirmed: true,
                                        request,
                                    },
                                    snapshot: Some(snapshot),
                                    warning,
                                })
                                .await;
                        }
                        Ok(TerminalEvent::Refused(code)) => {
                            return Err(format!(
                                "{code}. Open request {} is saved for recovery.",
                                request.request_id
                            ));
                        }
                        Ok(_) => {
                            return Err(format!(
                                "Unexpected Open reply. Request {} is saved for recovery.",
                                request.request_id
                            ));
                        }
                        Err(error @ TerminalError::OutcomeUnknown(_)) => {
                            drop(connection);
                            let found = source.lookup_open(&request.request_id).await.map_err(
                                |lookup| {
                                    format!(
                                        "{error}. Request {} is saved. Lookup failed ({lookup}).",
                                        request.request_id
                                    )
                                },
                            )?;
                            return self.show_lookup(found).await;
                        }
                        Err(error) => {
                            return Err(format!(
                                "{error}. Open request {} is saved for recovery.",
                                request.request_id
                            ));
                        }
                    };
                receipt_warning = source.confirm_open(&request.request_id).err();
                snapshot
            }
            Operation::Attach { handle, offset } => {
                connection
                    .begin_attach(&handle, offset)
                    .await
                    .map_err(|error| error.to_string())?;
                match connection
                    .next_event()
                    .await
                    .map_err(|error| error.to_string())?
                {
                    TerminalEvent::Attached(snapshot) => snapshot,
                    TerminalEvent::Refused(code) => return Err(code.to_string()),
                    _ => return Err("unexpected terminal attach reply".into()),
                }
            }
            Operation::Receipts | Operation::Recover(_) => {
                return Err("invalid terminal action".into());
            }
        };
        let account = connection
            .profiles()
            .iter()
            .find(|profile| profile.id == snapshot.profile)
            .ok_or("selected terminal account is unavailable")?
            .account
            .clone();
        self.emit(Update::Attached {
            snapshot,
            node: connection.authenticated_node().to_string(),
            max_input: connection.limits().max_block_bytes as usize,
            account,
        })
        .await?;
        if let Some(error) = receipt_warning {
            self.emit(Update::ReceiptWarning(format!(
                "Local receipt settlement failed. {error}"
            )))
            .await?;
        }
        // Every successor passes the source's identity, route and pin checks.
        let mut renewal = connection
            .renew_with(move || {
                let source = Arc::clone(&source);
                async move { source.connect().await }
            })
            .map_err(describe)?;
        loop {
            if renewal.is_prepared() && !connection.has_pending() {
                match connection.hand_over(&mut renewal).await {
                    Ok(Some(snapshot)) => self.emit(Update::Renewed(snapshot.handle)).await?,
                    Ok(None) => {}
                    Err(error) => return Err(format!("{error}. {STILL_OPEN}")),
                }
            }
            // A queued action stays unsent in its channel during a handover.
            // Without an attachment only the final events are left to read.
            let accepts_action = connection.output_offset().is_some()
                && !connection.has_pending()
                && !renewal.is_prepared();
            tokio::select! {
                () = renewal.prepare() => {}
                action = self.actions.recv(), if accepts_action => {
                    let Some(action) = action else { return Ok(()) };
                    if let Some(action) = action.take_current(&self.capture) {
                        action.send(&mut connection).await?;
                    } else {
                        self.emit(Update::InputDiscarded).await?;
                    }
                }
                event = connection.next_event() => {
                    let event = event.map_err(describe)?;
                    let finished = matches!(&event, TerminalEvent::Detached(_) | TerminalEvent::State(_));
                    self.emit(Update::Event(event)).await?;
                    if finished { return Ok(()); }
                }
            }
        }
    }

    async fn show_lookup(&self, lookup: TerminalOpenLookup) -> Result<(), String> {
        let TerminalOpenLookup {
            receipt,
            snapshot,
            warning,
        } = lookup;
        let mut text = receipt_text(&receipt);
        let status = match snapshot {
            Some(snapshot) => {
                text.push_str(&format!(
                    "\n\nTerminal {}:{} · {:?}",
                    snapshot.handle.id, snapshot.handle.epoch, snapshot.state,
                ));
                "Original worker returned a matching Open receipt".into()
            }
            None => {
                text.push_str("\n\nNo matching receipt appears in the worker's bounded List. The lookup is inconclusive.");
                "No receipt found".into()
            }
        };
        if let Some(warning) = warning {
            text.push_str("\n\nLocal receipt confirmation could not be saved. ");
            text.push_str(&crate::sanitize::sanitize_inline(&warning));
        }
        self.emit(Update::Report { text, status }).await
    }
}

fn receipt_text(receipt: &SavedTerminalOpen) -> String {
    let request = &receipt.request;
    let clean = crate::sanitize::sanitize_inline;
    let state = if receipt.confirmed {
        "confirmed"
    } else {
        "outcome unconfirmed"
    };
    format!(
        "Open {} · {state}\n{} ({}) · {} / {} · {} rows x {} cols",
        clean(&request.request_id),
        clean(&receipt.alias),
        clean(&receipt.node),
        clean(&request.profile),
        clean(&request.account),
        request.size.rows,
        request.size.cols,
    )
}

// Do not poll the Open dispatch before the exact request is durable.
async fn with_durable_receipt<T>(
    persist: impl Future<Output = Result<(), String>>,
    dispatch: impl Future<Output = T>,
) -> Result<T, String> {
    persist.await?;
    Ok(dispatch.await)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;

    #[tokio::test]
    async fn storage_failure_prevents_open_dispatch() {
        let attempts = Cell::new(0);
        let error =
            with_durable_receipt(async { Err("receipt store unavailable".into()) }, async {
                attempts.set(attempts.get() + 1)
            })
            .await;
        assert!(error.is_err());
        assert_eq!(attempts.get(), 0);
        let result =
            with_durable_receipt(async { Ok(()) }, async { attempts.set(attempts.get() + 1) })
                .await;
        assert!(result.is_ok());
        assert_eq!(attempts.get(), 1);
    }
}
