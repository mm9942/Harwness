use super::*;
use clap::{Args, ValueEnum};

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum, Serialize)]
#[serde(rename_all = "snake_case")]
enum Action {
    /// Zeigt den geplanten Dienst, seine Grenzen und den Betriebszustand.
    Preview,
    /// Zeigt Generation, Fristen, Quorum und den unabhängig aufzubewahrenden Prüfstand.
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
    /// Legt den Dienst still. Eine neue vertrauenswürdige Registrierung ist erforderlich.
    EmergencyStop,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
enum Plane {
    Client,
    Internal,
}

#[derive(Debug, Clone, PartialEq, Eq, Args)]
pub struct Arguments {
    /// Privates Kontrollverzeichnis des laufenden Dienstes.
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
        })
    }
}

impl Arguments {
    pub(crate) fn run(self) -> Result<()> {
        let output = self.execute()?;
        println!("{output}");
        Ok(())
    }

    pub(super) fn execute(self) -> Result<serde_json::Value> {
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
        let mut report = guard.state.report(online);
        if matches!(self.operation, Action::Preview | Action::Status) {
            if self.confirm.is_some() || self.not_before_ms.is_some() {
                return Err("read-only operation takes no confirmation or schedule");
            }
            return Ok(report);
        }
        if !online {
            return Err("controller is offline");
        }
        let token = guard.state.review(self.operation, self.not_before_ms)?;
        guard
            .state
            .request(self.operation, self.not_before_ms, now_ms()?)?;
        match self.confirm {
            Some(provided) if provided == token => {
                if !dir.online()? {
                    return Err("controller changed before review");
                }
                guard.save()?;
                report = guard.state.report(true);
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
}
