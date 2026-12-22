//! Offline ChildInfo storage maintenance. This command never starts a
//! listener, activates a lease, resolves an uncertain send or signs a receipt.

use std::path::{Path, PathBuf};

use harw_session_remote::endpoint_credentials::{
    ChildInfoJournal, EndpointApproval, SealedChildInfoOutbox, SealedDeliveryLedger,
};
use harw_types::ContentDigest;
use serde_json::{Value, json};

const UNAVAILABLE: &str =
    "ChildInfo-Speicher nicht verfügbar. Freigabe, Schlüssel und unabhängigen Prüfstand prüfen.";

#[derive(Debug, Clone, PartialEq, Eq, clap::Args)]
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

#[derive(Debug, Clone, PartialEq, Eq, clap::Subcommand)]
pub(crate) enum Operation {
    /// Legt nur unveröffentlichte Speicher für ein aktuell signiertes Endpunktpaar an.
    Provision {
        #[arg(long)]
        confirm: Option<String>,
    },
    /// Prüft und aktiviert ein signiertes Paar für einen bestehenden verschlüsselten Bestand.
    Enroll {
        #[arg(long)]
        confirm: Option<String>,
    },
    /// Entzieht dem Paar an genau diesem Konfigurationspfad die Freigabe.
    Revoke {
        #[arg(long)]
        confirm: Option<ContentDigest>,
    },
    /// Öffnet nur verschlüsselte Bestände ohne Änderung der Zustellung.
    Verify,
    /// Prüft den Altbestand. Dieselbe Auswahl mit --confirm verschlüsselt die Dateien.
    Migrate {
        /// Exakte Prüfkennung der Vorschau. Keine Schlüssel oder Nachrichten angeben.
        #[arg(long)]
        confirm: Option<String>,
    },
}

#[derive(Clone, Copy)]
pub(crate) struct Scope<'a> {
    pub role: ChildInfoJournal,
    pub journal: &'a Path,
    pub floor: &'a Path,
    pub context: ContentDigest,
    pub config: ContentDigest,
}

impl Operation {
    pub(crate) fn provisioning(&self) -> bool {
        matches!(self, Self::Provision { .. })
    }

    pub(crate) fn enrolling(&self) -> bool {
        self.provisioning() || matches!(self, Self::Enroll { .. })
    }

    pub(crate) fn authorize(
        &self,
        path: &Path,
        scope: Scope<'_>,
        pair: &EndpointApproval,
        current: impl Fn() -> bool,
    ) -> Result<Value, String> {
        let (mode, confirmed) = match self {
            Self::Provision { confirm } => ("provision", confirm),
            Self::Enroll { confirm } => ("enroll", confirm),
            _ => return Err(UNAVAILABLE.into()),
        };
        let review = scope
            .role
            .approve_endpoints(path, Some(pair), None, &current)
            .map_err(|_| UNAVAILABLE)?;
        let digest = ContentDigest::of(
            &[
                b"harw.admin.sealed-pair/v1\0".as_slice(),
                mode.as_bytes(),
                scope.config.as_bytes(),
                review.approval.as_bytes(),
            ]
            .concat(),
        )
        .to_string();
        let Some(token) = confirmed else {
            return Ok(json!({
                "storage":"review", "operation":mode, "endpoints":review,
                "journal":scope.journal, "independent_floor":scope.floor,
                "delivery_authorized":false, "confirm":digest,
            }));
        };
        if token != &digest || !current() {
            return Err(UNAVAILABLE.into());
        }
        if self.provisioning() && review.changed {
            self.apply(scope, &current)?;
        }
        scope
            .role
            .verify(scope.journal, scope.floor, scope.context)
            .map_err(|_| UNAVAILABLE)?;
        let result = scope
            .role
            .approve_endpoints(path, Some(pair), Some(review.approval), &current)
            .map_err(|_| UNAVAILABLE)?;
        let pin = scope
            .role
            .pin_endpoints(path, pair)
            .map_err(|_| UNAVAILABLE)?;
        if !current() || !pin.current() {
            return Err(UNAVAILABLE.into());
        }
        Ok(json!({"storage":"prepared", "endpoints":result,"delivery_authorized":false}))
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
            Self::Provision { .. } => {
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
            Self::Enroll { .. } | Self::Revoke { .. } => return Err(UNAVAILABLE.into()),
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
        if let Operation::Revoke { confirm } = self.operation {
            let (role, path) = match (self.sender_config, self.recipient_config) {
                (Some(path), None) => (ChildInfoJournal::Sender, path),
                (None, Some(path)) => (ChildInfoJournal::Recipient, path),
                _ => return Err(UNAVAILABLE.into()),
            };
            let review = role
                .approve_endpoints(&path, None, confirm, || true)
                .map_err(|_| UNAVAILABLE)?;
            let result = json!({
                "operation":"revoke", "confirmed":confirm.is_some(),
                "confirm":review.approval, "endpoints":review,
            });
            println!("{result}");
            return Ok(());
        }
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
