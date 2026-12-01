//! An independently driven terminal socket for one workspace window.

use std::sync::Arc;

use harw_session_remote::terminal::{
    OpenIntent, TerminalConnection, TerminalError, TerminalEvent, TerminalProfileInfo,
    TerminalSize, TerminalSnapshot,
};
use tokio::sync::{mpsc, oneshot};

use crate::frame_requester::FrameRequester;

use super::capture::{Capture, QueuedAction};
use super::opening::Opening;
use super::{Operation, Start, TerminalConnectionFactory, TerminalSource};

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
    Receipt(TerminalSnapshot),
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
        let source = factory.select(&start.alias).await?;
        let mut connection = source.connect().await?;
        let snapshot = match start.operation {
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
                let (displayed, observed) = oneshot::channel();
                self.emit(Update::Opening(Opening {
                    request: intent.request_id().to_owned(),
                    node: connection.authenticated_node().to_string(),
                    profile,
                    account,
                    size,
                    displayed: Some(displayed),
                }))
                .await?;
                // Publish the exact request and source in the active terminal
                // window before Open can mutate the remote broker.
                tokio::time::timeout(std::time::Duration::from_secs(30), observed)
                    .await
                    .map_err(|_| "Open was not submitted because its request was not displayed")?
                    .map_err(|_| "the terminal window closed before submission")?;
                let result = match connection.begin_open(&mut intent).await {
                    Ok(()) => connection.next_event().await,
                    Err(error) => Err(error),
                };
                match result {
                    Ok(TerminalEvent::Opened(snapshot)) => snapshot,
                    Ok(TerminalEvent::OpenReceipt(snapshot)) => {
                        return self.emit(Update::Receipt(snapshot)).await;
                    }
                    Ok(TerminalEvent::Refused(code)) => return Err(code.to_string()),
                    Ok(_) => return Err("unexpected terminal open reply".into()),
                    Err(error @ TerminalError::OutcomeUnknown(_)) => {
                        drop(connection);
                        return self.reconcile(source.as_ref(), &intent, error).await;
                    }
                    Err(error) => return Err(error.to_string()),
                }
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
        loop {
            tokio::select! {
                action = self.actions.recv(), if !connection.has_pending() => {
                    let Some(action) = action else { return Ok(()) };
                    if let Some(action) = action.take_current(&self.capture) {
                        action.send(&mut connection).await?;
                    } else {
                        self.emit(Update::InputDiscarded).await?;
                    }
                }
                event = connection.next_event() => {
                    let event = event.map_err(|error| error.to_string())?;
                    let finished = matches!(&event, TerminalEvent::Detached(_) | TerminalEvent::State(_));
                    self.emit(Update::Event(event)).await?;
                    if finished { return Ok(()); }
                }
            }
        }
    }

    async fn reconcile(
        &self,
        source: &dyn TerminalSource,
        intent: &OpenIntent,
        cause: TerminalError,
    ) -> Result<(), String> {
        let lookup = async {
            let mut connection: TerminalConnection = source.connect().await?;
            connection
                .begin_list()
                .await
                .map_err(|error| error.to_string())?;
            match connection
                .next_event()
                .await
                .map_err(|error| error.to_string())?
            {
                TerminalEvent::Listed(sessions) => Ok(intent.reconcile(&sessions).cloned()),
                TerminalEvent::Refused(code) => Err(code.to_string()),
                _ => Err("unexpected receipt list reply".into()),
            }
        };
        match lookup.await {
            Ok(Some(snapshot)) => self.emit(Update::Receipt(snapshot)).await,
            Ok(None) => Err(format!("{cause}. No receipt in the bounded terminal list")),
            Err(error) => Err(format!("{cause}. Receipt lookup failed ({error})")),
        }
    }
}
