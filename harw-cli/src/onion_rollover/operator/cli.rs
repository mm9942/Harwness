use super::*;
use clap::{Args, ValueEnum};

#[path = "roster.rs"]
mod roster;

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum, Serialize)]
#[serde(rename_all = "snake_case")]
enum Action {
    /// Zeigt den geplanten Dienst, seine Grenzen und den Betriebszustand.
    Preview,
    /// Zeigt Generation, Fristen, Quorum, jeden erforderlichen Empfänger und den unabhängig aufzubewahrenden Prüfstand.
    Status,
    /// Reserviert einen einmaligen Versuch. Ohne Zeitangabe startet er sofort.
    Prepare,
    /// Hält Vorbereitung und Commit an. Bereits signierte Fristen bleiben bestehen.
    Pause,
    /// Gibt die pausierte Vorbereitung wieder frei.
    Resume,
    /// Erlaubt einen Commit nach frischem Nachweis genau des erforderlichen Empfängers.
    Commit,
    /// Bricht vor dem Commit unwiderruflich ab.
    Abort,
    /// Erlaubt die Stilllegung nach Ablauf der Frist auch ohne Empfangsbestätigung.
    Retire,
    /// Entfernt bei gestopptem Client-Dienst genau einen zusätzlichen Empfänger aus der Pflichtliste.
    /// Anders als retire beendet dies keine Frist. Das Gerät braucht danach eine neue Registrierung.
    RetireRecipient,
    /// Legt den Dienst still. Eine neue vertrauenswürdige Registrierung ist erforderlich.
    EmergencyStop,
    /// Zeigt die signierte Wechselhistorie eines Client-Empfängers als QR-Folge zum Abfilmen vor Ort.
    /// Wer die Codes sieht, kennt die alten und neuen Adressen. Zugriff erhält dadurch niemand.
    RecoveryQr,
    /// Gibt das Verbindungsdokument des getrennten Wiederherstellungsdienstes aus. Beim ersten Aufruf
    /// ohne locator in der Konfiguration entsteht dessen eigener Onion-Schlüssel.
    RecoveryEndpoint,
    /// Stellt die signierten Historien nur lesend als eigener Onion-Dienst bereit, bis Ctrl-C.
    RecoveryServe,
}

impl Action {
    /// Reads only the recovery exports. No controller state is involved.
    fn is_recovery(self) -> bool {
        matches!(
            self,
            Self::RecoveryQr | Self::RecoveryEndpoint | Self::RecoveryServe
        )
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
enum Plane {
    Client,
    Internal,
}

#[derive(Debug, Clone, PartialEq, Eq, Args)]
pub struct Arguments {
    /// Privates Kontrollverzeichnis des laufenden Dienstes.
    /// Für recovery-* das private Verzeichnis der Wiederherstellungsdateien.
    #[arg(long)]
    directory: PathBuf,
    /// Der konkrete Client- oder interne Dienst.
    #[arg(long)]
    plane: Plane,
    /// Exakte Dienstkennung aus der Registrierung.
    #[arg(long)]
    service: String,
    #[arg(value_enum)]
    operation: Action,
    /// Einmaliger frühester Start von Prepare in Unix-Millisekunden.
    #[arg(long)]
    not_before_ms: Option<u64>,
    /// Nur für retire-recipient und recovery-qr. Kennzeichen des Empfängers aus status.
    #[arg(long)]
    recipient: Option<String>,
    /// Für retire-recipient die private Konfigurationsdatei des gestoppten Controllers.
    /// Für recovery-endpoint und recovery-serve die des Wiederherstellungsdienstes.
    #[arg(long)]
    config: Option<PathBuf>,
    /// Prüfwert aus dem unveränderten Aufruf ohne diese Option.
    #[arg(long)]
    confirm: Option<String>,
}

impl State {
    fn request(&mut self, action: Action, not_before: Option<u64>, now: u64) -> Result<()> {
        if action != Action::Prepare && not_before.is_some() {
            return Err("only prepare accepts a start time");
        }
        let pending = matches!(
            self.phase,
            Phase::Ready
                | Phase::Scheduled
                | Phase::Preparing
                | Phase::Publishing
                | Phase::Proving
                | Phase::Offered
                | Phase::Staged
        );
        if self.emergency || self.phase == Phase::Withdrawn {
            return Err("withdrawn service requires independent re-enrollment");
        }
        if self.abort_requested && action != Action::EmergencyStop {
            return Err("abort is already requested");
        }
        match action {
            Action::Prepare if self.phase == Phase::Ready && !self.paused => {
                let start = not_before.unwrap_or(now);
                if start < now || start > now.saturating_add(MAX_OFFER_LIFETIME_MS) {
                    return Err("scheduled start must be within the next 72 hours");
                }
                self.phase = Phase::Scheduled;
                self.not_before_ms = Some(start);
            }
            Action::Pause if pending && !self.paused => {
                self.paused = true;
                self.commit_requested = false;
            }
            Action::Resume if pending && self.paused => self.paused = false,
            Action::Abort if pending && self.phase != Phase::Ready => {
                self.abort_requested = true;
                self.commit_requested = false;
            }
            Action::Commit
                if matches!(self.phase, Phase::Offered | Phase::Staged)
                    && !self.commit_requested
                    && !self.paused
                    && self.stage_current(now)
                    && self.offer_expires_ms.is_some_and(|expires| now < expires) =>
            {
                self.commit_requested = true;
            }
            Action::Retire
                if matches!(self.phase, Phase::Draining | Phase::AwaitingRetirement)
                    && (!self.confirmed || self.additional.2 != self.additional.0)
                    && !self.forced_retirement =>
            {
                self.forced_retirement = true;
            }
            Action::EmergencyStop => self.emergency = true,
            _ => return Err("operation unavailable at this service generation or phase"),
        }
        Ok(())
    }

    fn review(&self, action: Action, not_before: Option<u64>) -> Result<String> {
        let bytes = serde_json::to_vec(&("harw.rollover.admin/v1", self, action, not_before))
            .map_err(|_| "operator review unavailable")?;
        Ok(blake3::hash(&bytes).to_hex().to_string())
    }

    fn report(&self, online: bool) -> serde_json::Value {
        serde_json::json!({
            "plane": self.plane, "service": self.service, "operator_online": online,
            "phase": self.phase, "paused": self.paused, "generation": self.active_generation,
            "planned_generation": self.generation, "plan_digest": blake3::Hash::from_bytes(self.plan).to_hex().to_string(),
            "checkpoint": self.checkpoint, "checkpoint_hex": blake3::Hash::from_bytes(self.checkpoint).to_hex().to_string(),
            "required": 1 + self.additional.0, "quorum": 1 + self.additional.0,
            "staged": u16::from(self.staged) + self.additional.1,
            "confirmed": u16::from(self.confirmed) + self.additional.2,
            "not_before_ms": self.not_before_ms, "offer_lifetime_ms": self.offer_lifetime_ms,
            "offer_expires_ms": self.offer_expires_ms, "drain_ms": self.drain_ms,
            "primary_stage_until_ms": self.stage_until_ms,
            "drain_until_ms": self.drain_until_ms, "commit_requested": self.commit_requested,
            "abort_requested": self.abort_requested, "forced_retirement": self.forced_retirement,
            "emergency_withdrawal": self.emergency,
            "pending_exports": self.pending_exports,
        })
    }
}

impl Arguments {
    pub(crate) fn run(self) -> Result<()> {
        if self.operation.is_recovery() {
            return self.recover();
        }
        let output = self.execute()?;
        println!("{output}");
        Ok(())
    }

    /// These operations print or serve by themselves and change no rotation.
    fn recover(&self) -> Result<()> {
        use crate::onion_rollover::recovery_export;

        if self.plane != Plane::Client || self.confirm.is_some() || self.not_before_ms.is_some() {
            return Err("recovery is a Client operation without confirmation or start time");
        }
        match (
            self.operation,
            self.recipient.as_deref(),
            self.config.as_deref(),
        ) {
            (Action::RecoveryQr, recipient, None) => {
                recovery_export::show_qr(&self.directory, &self.service, recipient)
            }
            (Action::RecoveryEndpoint, None, Some(config)) => {
                recovery_export::print_endpoint(&self.directory, config)
            }
            (Action::RecoveryServe, None, Some(config)) => {
                recovery_export::serve(&self.directory, &self.service, config)
            }
            _ => Err(
                "recovery-qr takes only --recipient, recovery-endpoint and recovery-serve only --config",
            ),
        }
    }

    pub(super) fn execute(self) -> Result<serde_json::Value> {
        if self.operation.is_recovery() {
            return Err("recovery operations run on their own");
        }
        let plane = match self.plane {
            Plane::Client => RolloverPlane::Client,
            Plane::Internal => RolloverPlane::Internal,
        };
        let dir = Directory(PrivateDirectory::open(&self.directory)?);
        let mut guard = dir.lock()?;
        if guard.state.plane != plane || guard.state.service != self.service {
            return Err("operator directory belongs to another plane or service");
        }
        let online = dir.online()?;
        if self.operation == Action::RetireRecipient {
            return self.retire_recipient(&dir, plane, online);
        }
        if self.recipient.is_some() || self.config.is_some() {
            return Err("only retire-recipient accepts a recipient and a configuration");
        }
        let observed = roster::Observed::read(&dir, &guard.state, online);
        let describe = |state: &State, online| {
            let mut report = state.report(online);
            roster::describe(&mut report, state, observed.as_ref());
            report
        };
        let mut report = describe(&guard.state, online);
        if matches!(self.operation, Action::Preview | Action::Status) {
            if self.confirm.is_some() || self.not_before_ms.is_some() {
                return Err("read-only operation takes no confirmation or schedule");
            }
            return Ok(report);
        }
        if !online {
            return Err("controller is offline");
        }
        let mut token = guard.state.review(self.operation, self.not_before_ms)?;
        guard
            .state
            .request(self.operation, self.not_before_ms, now_ms()?)?;
        if self.operation == Action::Commit {
            // The controller still waits for the signed proof of everyone. Only
            // the membership that the operator reviewed must stay the same.
            token = observed
                .as_ref()
                .ok_or("the required recipients are not known yet; repeat the preview")?
                .bind(&token)?;
        }
        match self.confirm {
            Some(provided) if provided == token => {
                if !dir.online()? {
                    return Err("controller changed before review");
                }
                guard.save()?;
                report = describe(&guard.state, true);
                report["request_saved"] = true.into();
            }
            Some(_) => return Err("operator review changed; repeat the preview"),
            None => {
                report["review"] = token.into();
                report["request_saved"] = false.into();
                report["requested_not_before_ms"] = self.not_before_ms.into();
            }
        }
        report["operation"] =
            serde_json::to_value(self.operation).map_err(|_| "operation unavailable")?;
        Ok(report)
    }

    /// The caller holds the mailbox lock. The controller lease is kept until
    /// the roster and the configuration agree again.
    fn retire_recipient(
        &self,
        dir: &Directory,
        plane: RolloverPlane,
        online: bool,
    ) -> Result<serde_json::Value> {
        let (Some(label), Some(config)) = (&self.recipient, &self.config) else {
            return Err("retire-recipient requires --recipient and --config");
        };
        if plane != RolloverPlane::Client || self.not_before_ms.is_some() {
            return Err("only a Client recipient can be removed, without a start time");
        }
        if online {
            return Err("stop the controller before removing a recipient");
        }
        let _lease = dir.acquire()?;
        crate::onion_rollover::recipients::remove(
            &self.directory,
            config,
            label,
            self.confirm.as_deref(),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::super::tests::state;
    use super::*;

    #[test]
    fn pause_revokes_commit_and_signed_deadlines_are_never_extended() -> Result<()> {
        let mut control = state();
        assert!(control.request(Action::Commit, None, 100).is_err());
        assert!(
            control
                .request(Action::Prepare, Some(u64::MAX), 100)
                .is_err()
        );
        control.request(Action::Prepare, None, 100)?;
        assert!(control.request(Action::Retire, None, 101).is_err());
        control.phase = Phase::Offered;
        control.offer_expires_ms = Some(130);
        control.request(Action::Commit, None, 102)?;
        control.request(Action::Pause, None, 103)?;
        assert!(!control.commit_requested);
        assert!(control.request(Action::Commit, None, 104).is_err());
        control.request(Action::Resume, None, 130)?;
        assert!(control.request(Action::Commit, None, 130).is_err());
        control.request(Action::Abort, None, 131)?;
        assert!(control.request(Action::Resume, None, 132).is_err());
        Ok(())
    }

    #[test]
    fn operator_approval_cannot_cross_generations_actions_or_launches() -> Result<()> {
        let mut control = state();
        let token = control.review(Action::Prepare, None)?;
        assert_ne!(token, control.review(Action::EmergencyStop, None)?);
        assert_ne!(token, control.review(Action::Prepare, Some(99))?);
        control.generation += 1;
        assert_ne!(token, control.review(Action::Prepare, None)?);
        control.generation -= 1;
        control.boot = [90; 32];
        assert_ne!(token, control.review(Action::Prepare, None)?);
        control.phase = Phase::AwaitingRetirement;
        assert!(control.request(Action::Abort, None, 100).is_err());
        control.request(Action::Retire, None, 100)?;
        assert!(control.forced_retirement);
        control.request(Action::EmergencyStop, None, 101)?;
        assert!(control.request(Action::Prepare, None, 102).is_err());
        Ok(())
    }

    type TestResult = std::result::Result<(), Box<dyn std::error::Error>>;

    fn arguments(directory: &Path, operation: Action) -> Arguments {
        Arguments {
            directory: directory.into(),
            plane: Plane::Client,
            service: CLIENT_ONION_SERVICE.into(),
            operation,
            not_before_ms: None,
            recipient: None,
            config: None,
            confirm: None,
        }
    }

    fn private_directory()
    -> std::result::Result<(tempfile::TempDir, Directory), Box<dyn std::error::Error>> {
        use std::os::unix::fs::PermissionsExt as _;
        let root = tempfile::tempdir()?;
        std::fs::set_permissions(root.path(), std::fs::Permissions::from_mode(0o700))?;
        let directory = Directory(PrivateDirectory::open(root.path())?);
        Ok((root, directory))
    }

    #[test]
    fn a_commit_is_bound_to_the_reviewed_membership() -> TestResult {
        use super::roster::tests::{install, observed};

        let (root, directory) = private_directory()?;
        let _lease = directory.acquire()?;
        let mut offered = state();
        offered.phase = Phase::Offered;
        offered.offer_expires_ms = Some(u64::MAX);
        directory.initialize(offered.clone())?;
        let commit = arguments(root.path(), Action::Commit);
        // Unknown recipients are shown as unknown and cannot be reviewed.
        let status = arguments(root.path(), Action::Status).execute()?;
        assert!(status["recipients"].is_null() && status["cutover_blocked_by"].is_null());
        assert!(commit.clone().execute().is_err());

        let preview = |digest: &str| -> Result<String> {
            install(&directory, &observed(&offered, digest))?;
            let report = commit.clone().execute()?;
            assert_eq!(report["recipient_roster_digest"], digest);
            assert_eq!(report["staged"], 0);
            report["review"]
                .as_str()
                .map(str::to_owned)
                .ok_or("missing review")
        };
        let first = preview("first")?;
        let second = preview("second")?;
        assert_ne!(first, second);
        let mut confirmed = commit.clone();
        confirmed.confirm = Some(first);
        assert!(confirmed.clone().execute().is_err());
        confirmed.confirm = Some(second);
        assert_eq!(confirmed.execute()?["commit_requested"], true);
        Ok(())
    }

    #[test]
    fn an_internal_commit_needs_known_peers_but_a_pause_does_not() -> TestResult {
        use super::roster::tests::{install, observed};

        let (root, directory) = private_directory()?;
        let _lease = directory.acquire()?;
        let mut offered = state();
        offered.plane = RolloverPlane::Internal;
        offered.service = "agent-internal".into();
        offered.phase = Phase::Offered;
        offered.offer_expires_ms = Some(u64::MAX);
        directory.initialize(offered.clone())?;
        let internal = |operation| Arguments {
            plane: Plane::Internal,
            service: offered.service.clone(),
            ..arguments(root.path(), operation)
        };
        assert_eq!(
            internal(Action::Commit).execute().err(),
            Some("the required recipients are not known yet; repeat the preview")
        );
        for operation in [Action::Pause, Action::Abort, Action::EmergencyStop] {
            assert!(internal(operation).execute()?["review"].is_string());
        }
        install(&directory, &observed(&offered, "first"))?;
        assert!(internal(Action::Commit).execute()?["review"].is_string());
        Ok(())
    }

    #[test]
    fn removing_a_recipient_needs_a_stopped_client_and_its_own_options() -> TestResult {
        let (root, directory) = private_directory()?;
        let lease = directory.acquire()?;
        directory.initialize(state())?;
        let mut other = arguments(root.path(), Action::Status);
        other.recipient = Some("label".into());
        assert!(other.execute().is_err());
        let mut removal = arguments(root.path(), Action::RetireRecipient);
        assert_eq!(
            removal.clone().execute().err(),
            Some("retire-recipient requires --recipient and --config")
        );
        removal.recipient = Some("label".into());
        removal.config = Some(root.path().join("controller.json"));
        assert_eq!(
            removal.clone().execute().err(),
            Some("stop the controller before removing a recipient")
        );
        drop(lease);
        // Without its configuration nothing can be removed.
        assert!(removal.execute().is_err());
        assert!(state().request(Action::RetireRecipient, None, 100).is_err());
        Ok(())
    }

    #[test]
    fn recovery_never_touches_the_controller_and_checks_its_own_options() -> TestResult {
        let (root, directory) = private_directory()?;
        let _lease = directory.acquire()?;
        directory.initialize(state())?;
        for operation in [
            Action::RecoveryQr,
            Action::RecoveryEndpoint,
            Action::RecoveryServe,
        ] {
            let recovery = arguments(root.path(), operation);
            assert!(recovery.clone().execute().is_err());
            assert!(state().request(operation, None, 100).is_err());
            let mut internal = recovery.clone();
            internal.plane = Plane::Internal;
            assert_eq!(
                internal.run().err(),
                Some("recovery is a Client operation without confirmation or start time")
            );
            let mut confirmed = recovery;
            confirmed.confirm = Some("token".into());
            assert!(confirmed.run().is_err());
        }
        let options = "recovery-qr takes only --recipient, recovery-endpoint and recovery-serve only --config";
        assert_eq!(
            arguments(root.path(), Action::RecoveryServe).run().err(),
            Some(options)
        );
        let mut display = arguments(root.path(), Action::RecoveryQr);
        assert_eq!(
            display.clone().run().err(),
            Some("no recovery history is stored for this service and recipient")
        );
        display.config = Some(root.path().join("service.json"));
        assert_eq!(display.run().err(), Some(options));
        Ok(())
    }
}
