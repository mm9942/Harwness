//! Explicit local review of a verified personal cycle. No profile transcripts,
//! model calls, permissions, persona patches or mutable job transitions.
use std::num::NonZeroU32;

use harw_memory::learning_gate::looks_like_instruction;
use harw_protocol::uia::AssistantCycleResult;
use serde::Deserialize;

use super::*;

#[derive(Args, Debug)]
pub(super) struct ReviewArgs {
    #[arg(long)]
    pub(super) fact: String,
    #[arg(long)]
    trigger: String,
    #[arg(long)]
    work: String,
    /// Optional einen JSON-Vorschlag aus stdin gegen den geprüften Bericht abgleichen.
    #[arg(long)]
    pub(super) candidate_stdin: bool,
    #[arg(long)]
    pub(super) confirm: Option<String>,
}

#[derive(Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Observation {
    FirstAttempt,
    LaterAttempt,
}

/// A candidate cannot represent an action, approval or free-form instruction.
/// A later lease is evidence of another attempt, not of why it was needed.
#[derive(Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Candidate {
    observation: Observation,
    verified_criteria: NonZeroU32,
    owner_acceptance_pending: bool,
}

impl Candidate {
    fn assess(result: AssistantCycleResult, proposed: Option<&str>) -> Result<Self, HostError> {
        if !result.requires_owner_acceptance {
            return Err(HostError::Revoked);
        }
        let expected = Self {
            observation: if result.attempt_epoch == NonZeroU64::MIN {
                Observation::FirstAttempt
            } else {
                Observation::LaterAttempt
            },
            verified_criteria: result.verified_criteria,
            owner_acceptance_pending: true,
        };
        if let Some(text) = proposed {
            let denied = || {
                HostError::Denied(
                    "Der Reflexionsvorschlag stimmt nicht mit dem geprüften Ergebnis überein."
                        .into(),
                )
            };
            if looks_like_instruction(text) {
                return Err(denied());
            }
            // Require a named JSON object. Serde also accepts positional
            // sequences for structs, which are not part of this contract.
            if !text.trim_start().starts_with('{')
                || serde_json::from_str::<Self>(text).map_err(|_| denied())? != expected
            {
                return Err(denied());
            }
        }
        Ok(expected)
    }
}

#[derive(Serialize)]
pub(super) struct Report {
    version: u8,
    state: &'static str,
    action: &'static str,
    instance: String,
    device: String,
    fact: String,
    fact_digest: ContentDigest,
    revision: NonZeroU64,
    trigger: WorkId,
    work: WorkId,
    attempt_epoch: NonZeroU64,
    checkpoint: NonZeroU64,
    owner_acceptance_pending: bool,
    candidate: Candidate,
    receipt: ContentDigest,
    #[serde(skip_serializing_if = "Option::is_none")]
    confirmation: Option<String>,
}

impl Report {
    pub(super) fn text(&self) -> String {
        let outcome = match self.candidate.observation {
            Observation::FirstAttempt => "Die Prüfkriterien wurden im ersten Versuch erfüllt.",
            Observation::LaterAttempt => "Die Prüfkriterien wurden in einem Folgeversuch erfüllt.",
        };
        let confirmation = match &self.confirmation {
            Some(token) => format!("Lokalen Beleg speichern mit --confirm {token}"),
            None => "Der lokale Beleg ist gespeichert.".to_owned(),
        };
        format!(
            "Persönliche UIA · Lokale Ergebnisreflexion\nInstanz {} · Gerät {}\nFakt {} · Revision {}\nTrigger {} · Auftrag {}\nVersuch {} · Prüfpunkt {} · {} bestätigte Kriterien\n{outcome} Die Abnahme durch den Eigentümer steht aus.\nBeleg {}\n{confirmation}",
            self.instance.escape_default(),
            self.device.escape_default(),
            self.fact,
            self.revision,
            self.trigger.as_str().escape_default(),
            self.work.as_str().escape_default(),
            self.attempt_epoch,
            self.checkpoint,
            self.candidate.verified_criteria,
            self.receipt,
        )
    }
}

fn digest(value: &impl Serialize) -> Result<ContentDigest, HostError> {
    serde_json::to_vec(value)
        .map(|bytes| ContentDigest::of(&bytes))
        .map_err(|_| HostError::Storage(STORAGE_ERROR.into()))
}

pub(super) fn source(
    row: &MemoryRecord,
    trigger: &WorkId,
    work: &WorkId,
) -> Result<ContentDigest, HostError> {
    digest(&(
        "harw.personal-uia.reflection-source/v1",
        row.reflection_basis(),
        trigger,
        work,
    ))
}

pub(super) fn review(
    home: &Path,
    target: &Target,
    args: &ReviewArgs,
    proposed: Option<&str>,
) -> Result<Report, HostError> {
    let trigger = WorkId::try_from_str(args.trigger.as_str()).map_err(|_| HostError::NotFound)?;
    let work = WorkId::try_from_str(args.work.as_str()).map_err(|_| HostError::NotFound)?;
    let member = target.member();
    target.with_current_work_directory_at_live_epoch(|directory, _, catalog, epoch| {
        catalog.require_active()?;
        if !crate::personal_uia_persona::learning::may_remember(
            directory,
            &catalog.canonical_session,
        ) {
            return Err(HostError::Revoked);
        }
        let send = target.current_send_grant()?;
        let row =
            storage::load_at(directory, &member.device, &args.fact)?.ok_or(HostError::NotFound)?;
        let approved_source = row.reflection_source().ok_or(HostError::Revoked)?;
        let origin = source(&row, &trigger, &work)?;
        let check_grant = || {
            let route = observation_processor(home, target, catalog)?;
            if approved_source != origin
                || !row.permits(
                    catalog,
                    member,
                    send.revision,
                    send.expires_at,
                    &route,
                    Timestamp::now(),
                )
            {
                return Err(HostError::Revoked);
            }
            Ok(())
        };
        check_grant()?;
        let (body, result) =
            crate::personal_uia_result::reviewed_cycle(home, target, &trigger, &work)?;
        let body = checked_result_body(body)?;
        if fact_text_projection_digest(FACT_DESCRIPTION, &body).map_err(|_| HostError::Revoked)?
            != row.fact_digest
        {
            return Err(HostError::Revoked);
        }
        let candidate = Candidate::assess(result, proposed)?;
        let receipt = digest(&("harw.personal-uia.reflection-receipt/v1", origin, candidate))?;
        let (state, revision, confirmation) = target.with_current_recall_grant(&send, || {
            check_grant()?;
            let path = target.instance_dir();
            if let Some(stored) = row.reflection_receipt() {
                if stored != receipt || args.confirm.is_some() {
                    return Err(HostError::Denied(INVALID_CONFIRMATION.into()));
                }
                storage::verify_current_fact(directory, &path, &row)?;
                return Ok(("recorded", row.revision, None));
            }
            let next = row.with_reflection(origin, receipt)?;
            let token = confirmation_token(
                target,
                catalog,
                Some(&row),
                &next,
                ConfirmationEffect::Reflection(epoch),
                false,
            )?;
            match args.confirm.as_deref() {
                None => {
                    storage::verify_current_fact(directory, &path, &row)?;
                    Ok(("preview", next.revision, Some(token)))
                }
                Some(value) if value == token => {
                    storage::publish_reflection(directory, &path, &row, &next)?;
                    Ok(("applied", next.revision, None))
                }
                Some(_) => Err(HostError::Denied(INVALID_CONFIRMATION.into())),
            }
        })?;
        Ok(Report {
            version: 1,
            state,
            action: "reflect-result",
            instance: catalog.instance.instance_id.as_str().to_owned(),
            device: member.device.as_str().to_owned(),
            fact: args.fact.clone(),
            fact_digest: row.fact_digest,
            revision,
            trigger,
            work,
            attempt_epoch: result.attempt_epoch,
            checkpoint: result.sequence,
            owner_acceptance_pending: result.requires_owner_acceptance,
            candidate,
            receipt,
            confirmation,
        })
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{TestResult, ctx};

    #[test]
    fn later_attempt_is_an_observation_and_never_grants_acceptance() -> TestResult {
        let mut result = AssistantCycleResult {
            attempt_epoch: NonZeroU64::MIN.saturating_add(1),
            sequence: NonZeroU64::MIN,
            verified_criteria: NonZeroU32::MIN,
            requires_owner_acceptance: true,
        };
        let observed = Candidate::assess(result, None).map_err(ctx("review verified counts"))?;
        assert!(observed.observation == Observation::LaterAttempt);
        let document = serde_json::to_string(&observed).map_err(ctx("serialize candidate"))?;
        assert!(Candidate::assess(result, Some(&document)).is_ok());
        let candidate = document.as_str();
        for other in [
            candidate.replace("true", "false"),
            candidate.replace("later_attempt", "first_attempt"),
            candidate.replace("later_attempt", "approved"),
            candidate.replacen('{', "{\"owner_acceptance_pending\":true,", 1),
            candidate.replacen('{', "{\"route\":\"new-provider\",", 1),
            candidate.replacen('{', "{\"grant\":{\"delegate\":true},", 1),
            String::from("[\"later_attempt\",1,true]"),
        ] {
            assert!(Candidate::assess(result, Some(&other)).is_err());
        }
        result.requires_owner_acceptance = false;
        assert!(Candidate::assess(result, None).is_err());
        Ok(())
    }
}
