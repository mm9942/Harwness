//! Offline ChildInfo storage maintenance. This command never starts a
//! listener, activates a lease, resolves an uncertain send or signs a receipt.

use std::path::{Path, PathBuf};

use harw_session_remote::endpoint_credentials::{
    ChildInfoJournal, SealedChildInfoOutbox, SealedDeliveryLedger,
};
use harw_types::ContentDigest;
use serde_json::{Value, json};

const UNAVAILABLE: &str =
    "ChildInfo-Speicher nicht verfügbar. Freigabe, Schlüssel und unabhängigen Prüfstand prüfen.";

#[derive(Debug, Clone, clap::Args)]
pub struct Arguments {
    /// Absolute, private Worker-Freigabe für eine versiegelte Zustellung.
    #[arg(
        long,
        required_unless_present = "recipient_config",
        conflicts_with = "recipient_config"
    )]
    sender_config: Option<PathBuf>,
    /// Absolute, private Empfängerfreigabe für den Sitzungshost.
    #[arg(long, required_unless_present = "sender_config")]
    recipient_config: Option<PathBuf>,
    #[command(subcommand)]
    operation: Operation,
}

#[derive(Debug, Clone, clap::Subcommand)]
pub(crate) enum Operation {
    /// Legt nur unveröffentlichte Speicher für ein aktuell signiertes Endpunktpaar an.
    Provision,
    /// Öffnet nur verschlüsselte Bestände ohne Änderung der Zustellung.
    Verify,
    /// Prüft den Altbestand. Dieselbe Auswahl mit --confirm verschlüsselt die Dateien.
    Migrate {
        /// Exakte Prüfkennung der Vorschau. Keine Schlüssel oder Nachrichten angeben.
        #[arg(long)]
        confirm: Option<String>,
    },
}

pub(crate) struct Scope<'a> {
    pub role: ChildInfoJournal,
    pub journal: &'a Path,
    pub floor: &'a Path,
    pub context: ContentDigest,
    pub config: ContentDigest,
}

impl Operation {
    pub(crate) fn provisioning(&self) -> bool {
        matches!(self, Self::Provision)
    }

    pub(crate) fn apply(
        &self,
        scope: Scope<'_>,
        current: impl Fn() -> bool,
    ) -> Result<Value, String> {
        if !current() || !scope.journal.is_absolute() || !scope.floor.is_absolute() {
            return Err(UNAVAILABLE.into());
        }
        let role = match scope.role {
            ChildInfoJournal::Sender => "sender",
            ChildInfoJournal::Recipient => "recipient",
        };
        let mut output = json!({
            "role": role, "context": scope.context, "delivery_authorized": false,
        });
        let (journal, floor, context) = (scope.journal, scope.floor, scope.context);
        match self {
            Self::Provision => {
                match scope.role {
                    ChildInfoJournal::Sender => {
                        SealedChildInfoOutbox::initialize_unpublished(journal, floor, context)
                            .map_err(|_| UNAVAILABLE)?;
                    }
                    ChildInfoJournal::Recipient => {
                        SealedDeliveryLedger::initialize_unpublished(journal, floor, context)
                            .map_err(|_| UNAVAILABLE)?;
                    }
                }
                output["storage"] = json!("initial");
            }
            Self::Verify => {
                scope
                    .role
                    .verify(journal, floor, context)
                    .map_err(|_| UNAVAILABLE)?;
                match scope.role {
                    ChildInfoJournal::Sender => {
                        SealedChildInfoOutbox::reopen(journal, floor, context)
                            .and_then(|store| store.status())
                            .map_err(|_| UNAVAILABLE)?;
                    }
                    ChildInfoJournal::Recipient => {
                        SealedDeliveryLedger::reopen(journal, floor, context)
                            .map_err(|_| UNAVAILABLE)?;
                    }
                }
                output["storage"] = json!("opened");
            }
            Self::Migrate { confirm } => {
                let review = scope
                    .role
                    .migrate(journal, floor, context, None, &current)
                    .map_err(|_| UNAVAILABLE)?;
                let token = ContentDigest::of(
                    &[
                        b"harw.admin.child-info-upgrade/v1\0".as_slice(),
                        scope.config.as_bytes(),
                        review.approval.as_bytes(),
                    ]
                    .concat(),
                )
                .to_string();
                output["retained_revision"] = json!(review.retained_revision);
                output["records"] = json!(review.records);
                output["remaining"] = json!(review.remaining);
                if let Some(value) = confirm {
                    if value != &token || !current() {
                        return Err(
                            "Die bestätigte ChildInfo-Migration ist nicht mehr aktuell.".into()
                        );
                    }
                    let applied = scope
                        .role
                        .migrate(journal, floor, context, Some(review.approval), &current)
                        .map_err(|_| UNAVAILABLE)?;
                    output["storage"] = json!("migrated");
                    output["remaining"] = json!(applied.remaining);
                } else {
                    output["storage"] = json!("review");
                    output["confirm"] = json!(token);
                    output["journal"] = json!(journal);
                    output["independent_floor"] = json!(floor);
                }
            }
        }
        if !current() {
            return Err(UNAVAILABLE.into());
        }
        Ok(output)
    }
}

impl Arguments {
    pub(super) fn run(self) -> Result<(), String> {
        let result = match (self.sender_config, self.recipient_config) {
            (Some(path), None) => crate::job_worker::sender_journal(&path, &self.operation),
            (None, Some(path)) => {
                crate::session_listener::recipient_journal(&path, &self.operation)
            }
            _ => Err(UNAVAILABLE.into()),
        }?;
        println!("{result}");
        Ok(())
    }
}
