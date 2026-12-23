//! Read-only owner inspection of one device's named disclosure.

use std::{num::NonZeroU64, path::Path, sync::Arc};

use harw_session_host::{
    HostError, membership::VerifiedUserMembership, uia_catalog::PersonalUiaRecord,
};
use jiff::Timestamp;
use serde::Serialize;

use super::{
    ApprovalTerm, RecallDirectory, Target, correction::Feedback, observation_processor, storage,
    valid_fact_name,
};

#[derive(Serialize)]
#[serde(rename_all = "snake_case")]
enum Authorization {
    Matches,
    Blocked,
    Expired,
    Revoked,
}

#[derive(Serialize)]
#[serde(rename_all = "snake_case")]
enum LocalArtifacts {
    Present,
    NoneFound,
    Unknown,
}

#[derive(Serialize)]
#[serde(rename_all = "snake_case")]
enum Reflection {
    Enabled,
    Recorded,
}

// Keep the projection independent of the change report and the stored row.
// No content digest, processor fingerprint, correction code or source receipt.
#[derive(Serialize)]
pub(super) struct Inspection {
    version: u8,
    action: &'static str,
    device: String,
    instance: String,
    fact: String,
    revision: NonZeroU64,
    #[serde(flatten)]
    term: ApprovalTerm,
    authorization: Authorization,
    corrections_opted_in: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    correction_sequence: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    feedback_sequence: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    feedback: Option<Feedback>,
    #[serde(skip_serializing_if = "Option::is_none")]
    reflection: Option<Reflection>,
    local_artifacts: LocalArtifacts,
}

pub(super) fn read(home: &Path, target: &Target, fact: &str) -> Result<Inspection, HostError> {
    target.with_current_work_directory(|instance, catalog| {
        let directory =
            RecallDirectory::new(target.instance_dir(), Arc::new(instance.try_clone()?));
        let member = target.member();
        // An owner can still inspect a withdrawn grant for cleanup. Only mark
        // a matching authorization while holding the current send grant.
        let send = match target.current_send_grant() {
            Ok(send) => send,
            Err(HostError::Revoked) => {
                return project(&directory, catalog, member, fact, None, Timestamp::now());
            }
            Err(error) => return Err(error),
        };
        target.with_current_recall_grant(&send, || {
            let route = match observation_processor(home, target, catalog) {
                Ok(route) => Some(route),
                Err(HostError::Denied(_)) => None,
                Err(HostError::Revoked)
                    if catalog.profile_policy.is_some()
                        && harw_home::active_profile_name(home) == target.profile_name() =>
                {
                    None
                }
                Err(error) => return Err(error),
            };
            let binding = route
                .as_deref()
                .map(|route| (send.revision, send.expires_at, route));
            project(&directory, catalog, member, fact, binding, Timestamp::now())
        })
    })
}

pub(super) fn project(
    directory: &RecallDirectory,
    catalog: &PersonalUiaRecord,
    member: &VerifiedUserMembership,
    fact: &str,
    binding: Option<(NonZeroU64, Timestamp, &str)>,
    now: Timestamp,
) -> Result<Inspection, HostError> {
    if !valid_fact_name(fact) {
        return Err(HostError::NotFound);
    }
    directory.with_locked_disclosure(&member.device, fact, |root, record| {
        if !record.belongs_to_fact_namespace(catalog, member) {
            return Err(HostError::NotFound);
        }
        let local_artifacts = match storage::has_fact_artifacts(root, &record) {
            Ok(true) => LocalArtifacts::Present,
            Ok(false) => LocalArtifacts::NoneFound,
            Err(_) => LocalArtifacts::Unknown,
        };
        // A long artifact scan can outlast the authorization sampled at entry.
        let now = now.max(Timestamp::now());
        let authorization = if record.revoked {
            Authorization::Revoked
        } else if now >= record.expires_at {
            Authorization::Expired
        } else if binding.is_some_and(|(revision, expiry, route)| {
            record.permits(catalog, member, revision, expiry, route, now)
        }) {
            Authorization::Matches
        } else {
            Authorization::Blocked
        };
        let (correction_sequence, review) = match authorization {
            Authorization::Matches => (record.correction_sequence(), record.feedback()),
            _ => (None, None),
        };
        let reflection = match authorization {
            Authorization::Matches if record.reflection_receipt().is_some() => {
                Some(Reflection::Recorded)
            }
            Authorization::Matches if record.reflection_source().is_some() => {
                Some(Reflection::Enabled)
            }
            _ => None,
        };
        let (feedback_sequence, feedback) = review.unzip();
        Ok(Inspection {
            version: 1,
            action: "inspect",
            device: member.device.as_str().to_owned(),
            instance: catalog.instance.instance_id.as_str().to_owned(),
            fact: fact.to_owned(),
            revision: record.revision,
            // A withdrawn approval must not look like one that still stands.
            term: ApprovalTerm(Some(record.expires_at).filter(|expiry| {
                !record.revoked || *expiry != harw_session_host::uia_grants::UNTIL_REVOKED
            })),
            authorization,
            corrections_opted_in: record.corrections_opted_in(),
            correction_sequence,
            feedback_sequence,
            feedback,
            reflection,
            local_artifacts,
        })
    })
}

impl Inspection {
    pub(super) fn text(&self) -> String {
        let status = match self.authorization {
            Authorization::Matches => "Die Freigabe passt zur aktuellen Geräte- und Modellbindung.",
            Authorization::Blocked => {
                "Die aktuelle Geräte- oder Modellbindung erlaubt keinen Abruf."
            }
            Authorization::Expired => "Die Freigabe ist abgelaufen.",
            Authorization::Revoked => "Die Freigabe ist widerrufen.",
        };
        let files = match self.local_artifacts {
            LocalArtifacts::Present => {
                "Lokale Dateien vorhanden. Zum Löschen zuerst forget ohne --confirm aufrufen."
            }
            LocalArtifacts::NoneFound => "Keine zugehörigen lokalen Dateien gefunden.",
            LocalArtifacts::Unknown => "Lokale Dateien konnten nicht vollständig geprüft werden.",
        };
        let correction = match self.correction_sequence {
            Some(sequence) => format!(
                "\nDie letzte bestätigte Korrektur stammt aus dem Beitrag mit Sequenznummer {sequence}."
            ),
            None => String::new(),
        };
        let feedback = match self.feedback.zip(self.feedback_sequence) {
            Some((outcome, sequence)) => {
                let rating = match outcome {
                    Feedback::Useful => "hilfreich",
                    Feedback::Unhelpful => "nicht hilfreich",
                };
                format!(
                    "\nDer bestätigte Beitrag mit Sequenznummer {sequence} bewertet diese Revision als {rating}."
                )
            }
            None => String::new(),
        };
        let reflection = match self.reflection {
            Some(Reflection::Enabled) => {
                "\nEine gesondert bestätigte lokale Ergebnisreflexion ist möglich."
            }
            Some(Reflection::Recorded) => "\nDie lokale Ergebnisreflexion wurde gespeichert.",
            None => "",
        };
        let corrections = if self.corrections_opted_in {
            "ja"
        } else {
            "nein"
        };
        format!(
            "Personal UIA · Faktfreigabe\nInstanz: {}\nGerät: {}\nFakt: {}\nRevision: {}{}\nKorrekturfreigabe gespeichert: {corrections}{correction}{feedback}{reflection}\n{status}\n{files}\nDer Inhalt wurde nicht gelesen. Jeder Abruf wird erneut geprüft.",
            self.instance.escape_default(),
            self.device.escape_default(),
            self.fact,
            self.revision,
            self.term.text(),
        )
    }
}
