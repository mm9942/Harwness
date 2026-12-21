//! A foreground send is attempted once. Only a verified completed pair
//! yields an export. Recovery never prepares a new message or starts work.

use std::{fs::File, io::Write as _, os::fd::AsFd as _, path::Path};

use harw_fsutil::{
    OpenMode, ensure_owned_directory, ensure_private_regular, open_beneath, open_dir_nofollow,
};
use harwness_sdk::{AssistantSubmitOutcome, AssistantSubmitStatus};
use serde_json::json;

use super::{
    CHANGED, Capability, Chat, Command, OptionRow, Report, UNAVAILABLE, UNCERTAIN, digest, history,
    store::Pending,
};

const PENDING: &str = "Ein unbestätigter Versand ist offen. Zuerst den Beleg prüfen.";
const EXPORT: &str = "Arbeitsbezug konnte nicht in eine neue private Datei geschrieben werden.";

struct Destination<'a> {
    parent: File,
    name: &'a Path,
}

impl<'a> Destination<'a> {
    fn new(path: &'a Path) -> Result<Self, String> {
        let name = Path::new(path.file_name().ok_or(EXPORT)?);
        let dir = path
            .parent()
            .filter(|dir| !dir.as_os_str().is_empty())
            .unwrap_or(Path::new("."));
        let parent = File::from(open_dir_nofollow(dir).map_err(|_| EXPORT)?);
        ensure_owned_directory(&parent).map_err(|_| EXPORT)?;
        if !open_beneath(parent.as_fd(), name, OpenMode::read_only())
            .is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound)
        {
            return Err(EXPORT.into());
        }
        Ok(Self { parent, name })
    }

    fn write(self, bytes: &[u8]) -> Result<(), String> {
        let mut file = open_beneath(
            self.parent.as_fd(),
            self.name,
            OpenMode::write_create_new(0o600),
        )
        .map_err(|_| EXPORT)?;
        ensure_private_regular(&file).map_err(|_| EXPORT)?;
        file.write_all(bytes).map_err(|_| EXPORT)?;
        file.sync_all().map_err(|_| EXPORT)?;
        self.parent.sync_all().map_err(|_| EXPORT.into())
    }
}

impl Chat {
    pub(super) async fn submit(
        &mut self,
        text: &str,
        review: &str,
        export: Option<&Path>,
    ) -> Result<Report, String> {
        self.require(Capability::ReadConversation)?;
        let revision = self.require(Capability::SendMessage)?.config_revision;
        if self.store.state().current()?.pending.is_some() {
            return Err(PENDING.into());
        }
        let destination = export.map(Destination::new).transpose()?;
        self.history = None;
        self.completed = None;
        self.verify().await?;
        let mut conversation = self
            .client
            .open_conversation(&self.selection)
            .await
            .map_err(|_| UNAVAILABLE)?;
        self.verify().await?;
        let page = conversation
            .page(None, history::page_size()?)
            .await
            .map_err(|_| UNAVAILABLE)?;
        if !page.can_submit || self.page_review(&page.history.messages)? != review {
            return Err(CHANGED.into());
        }
        let intent = conversation
            .prepare_submit(text)
            .map_err(|_| "Nachricht ungültig oder neueste Seite abgelaufen.")?;
        let receipt = intent.receipt_handle();
        let checkpoint = String::from_utf8(
            conversation
                .encode_submit_checkpoint(&intent)
                .map_err(|_| UNAVAILABLE)?,
        )
        .map_err(|_| UNAVAILABLE)?;
        self.verify().await?;
        self.store.edit(|state| {
            let slot = state.current_mut()?;
            if slot.pending.is_some() || slot.snapshot.config_revision != revision {
                return Err(CHANGED.into());
            }
            slot.pending = Some(Pending {
                revision,
                checkpoint,
            });
            Ok(())
        })?;
        // A crash from here on must retain an inconclusive, read-only lookup.
        self.verify().await?;
        let outcome = conversation.submit_prepared(intent).await;
        drop(conversation);
        self.verify().await?;
        match outcome {
            Ok(AssistantSubmitOutcome::Completed {
                user_message,
                assistant_message,
            }) => {
                let exported = destination.map(|file| {
                    let bytes = receipt
                        .export_owner_work_reference()
                        .map_err(|_| EXPORT)?
                        .encode_document()
                        .map_err(|_| EXPORT)?;
                    file.write(&bytes)
                });
                self.completed = Some(receipt);
                self.clear_pending()?;
                let exported = exported.map(|result| result.is_ok());
                let mut report = match self.history(None, None, None).await {
                    Ok(report) => report,
                    Err(_) => {
                        // Commit is known, but redisclosure of the prior selection
                        // or message IDs would require a current history grant.
                        self.retire();
                        return Ok(Report {
                            view: super::View {
                                title: self
                                    .label(
                                        "personal.committed",
                                        "Delivery confirmed. Reopen the selection.",
                                    )
                                    .into(),
                                status: self.delivery_label(exported),
                                ..super::View::default()
                            },
                            cli_notes: Vec::new(),
                            json: json!({"version":1,"delivery":{"state":"completed","work_reference_exported":exported},"refresh_required":true}),
                        });
                    }
                };
                report.json["delivery"] = json!({
                    "state": "completed", "user_message": user_message, "assistant_message": assistant_message,
                    "work_reference_exported": exported,
                });
                report.view.status = self.delivery_label(exported);
                Ok(report)
            }
            Ok(AssistantSubmitOutcome::RefreshRequired) => {
                self.retire();
                Ok(Report {
                    view: super::View {
                        title: self
                            .label("personal.open_receipt", "Pending receipt")
                            .into(),
                        rows: vec![self.issue(UNCERTAIN).into()],
                        ..super::View::default()
                    },
                    cli_notes: Vec::new(),
                    json: json!({"version":1, "pending":true, "data":{"state":"unknown"},"refresh_required":true}),
                })
            }
            Err(_) => {
                // SDK errors are pre-dispatch refusals. Once attempted, even
                // a transport failure is reported as RefreshRequired.
                self.clear_pending()?;
                Err(CHANGED.into())
            }
        }
    }

    fn delivery_label(&self, exported: Option<bool>) -> String {
        match exported {
            Some(false) => format!("Gesendet. {EXPORT}"),
            Some(true) => "Gesendet · Arbeitsbezug privat gespeichert.".into(),
            None => self
                .label("personal.delivered", "Sent · Message pair confirmed.")
                .into(),
        }
    }

    fn clear_pending(&mut self) -> Result<(), String> {
        self.store.edit(|state| {
            state.current_mut()?.pending = None;
            Ok(())
        })
    }

    fn pending_review(&self) -> Result<String, String> {
        let slot = self.store.state().current()?;
        let pending = slot.pending.as_ref().ok_or(CHANGED)?;
        digest(&(
            "harw.cli.personal.ack.v1",
            self.store.binding(),
            &slot.snapshot.instance,
            slot.snapshot.config_revision,
            pending,
        ))
    }

    pub(super) fn acknowledge(&mut self, review: &str) -> Result<Report, String> {
        if review != self.pending_review()? {
            return Err(CHANGED.into());
        }
        self.clear_pending()?;
        let mut report = self.report(
            self.label("personal.receipt_removed", "Receipt removed locally."),
            json!({"state": "acknowledged_locally"}),
        )?;
        report.view.rows.push(
            self.label(
                "personal.uncertain",
                "Delivery unconfirmed. Check the receipt and history. No automatic retry.",
            )
            .into(),
        );
        Ok(report)
    }

    pub(super) async fn lookup(&mut self) -> Result<Report, String> {
        let Some(pending) = &self.store.state().current()?.pending else {
            let mut report = self.report(
                self.label("personal.receipt", "Delivery receipt"),
                json!({"state": "none"}),
            )?;
            report.view.rows.push(
                self.label("personal.no_receipt", "No pending delivery on this device.")
                    .into(),
            );
            return Ok(report);
        };
        let row = self.require(Capability::ReadConversation)?;
        let review = self.pending_review()?;
        let status = if row.config_revision == pending.revision {
            self.verify().await?;
            let result = self
                .client
                .read_submit_checkpoint(&self.selection, pending.checkpoint.as_bytes())
                .await;
            self.verify().await?;
            super::optional(result)?
        } else {
            None
        };
        let (body, message) = match status {
            Some(AssistantSubmitStatus::Completed {
                user_message,
                assistant_message,
            }) => {
                self.clear_pending()?;
                let mut report = self.report(self.label("personal.receipt","Delivery receipt"), json!({
                    "state": "completed", "user_message": user_message, "assistant_message": assistant_message,
                }))?;
                report.view.rows.push(
                    self.label("personal.delivered", "Sent · Message pair confirmed.")
                        .into(),
                );
                return Ok(report);
            }
            Some(AssistantSubmitStatus::UserCommitted { user_message }) => (
                json!({"state": "user_committed", "user_message": user_message}),
                self.label(
                    "personal.partial_receipt",
                    "Message saved. The reply is still unconfirmed.",
                ),
            ),
            Some(AssistantSubmitStatus::Unknown) => {
                (json!({"state": "unknown"}), self.issue(UNCERTAIN))
            }
            None => (
                json!({"state": "unavailable"}),
                self.label(
                    "personal.receipt_failed",
                    "Receipt unavailable. Delivery is uncertain.",
                ),
            ),
        };
        let mut report =
            self.report(self.label("personal.open_receipt", "Pending receipt"), body)?;
        report.json["data"]["review"] = json!(review);
        report.view.rows.push(message.into());
        report.view.options.push(OptionRow {
            label: self
                .label(
                    "personal.discard_receipt",
                    "Remove the receipt locally after checking the history",
                )
                .into(),
            command: Command::Acknowledge {
                review: review.clone(),
            },
            confirmation: Some(
                self.label(
                    "personal.receipt_confirm",
                    "Permanently remove this receipt? The original message might still arrive.",
                )
                .into(),
            ),
        });
        report.cli_notes.push(format!(
            "Nach Prüfung lokal entfernen mit acknowledge --review {review}"
        ));
        Ok(report)
    }
}
