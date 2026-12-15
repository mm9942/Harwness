//! Read-only owner inspection of one device's named disclosure.

use std::{num::NonZeroU64, path::Path, sync::Arc};

use harw_session_host::{
    HostError, membership::VerifiedUserMembership, uia_catalog::PersonalUiaRecord,
};
use jiff::Timestamp;
use serde::Serialize;

use super::{
    RecallDirectory, Target, correction::Feedback, observation_processor, storage, valid_fact_name,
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
    expires_at: Timestamp,
    authorization: Authorization,
    corrections_opted_in: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    feedback: Option<Feedback>,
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
        let local_artifacts = match storage::has_fact_artifacts(root, &record) {
            Ok(true) => LocalArtifacts::Present,
            Ok(false) => LocalArtifacts::NoneFound,
            Err(_) => LocalArtifacts::Unknown,
        };
        Ok(Inspection {
            version: 1,
            action: "inspect",
            device: member.device.as_str().to_owned(),
            instance: catalog.instance.instance_id.as_str().to_owned(),
            fact: fact.to_owned(),
            revision: record.revision,
            expires_at: record.expires_at,
            feedback: match authorization {
                Authorization::Matches => record.feedback(),
                _ => None,
            },
            authorization,
            corrections_opted_in: record.corrections_opted_in(),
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
        let feedback = match self.feedback {
            Some(Feedback::Useful) => "\nBestätigte Rückmeldung zu dieser Revision: hilfreich.",
            Some(Feedback::Unhelpful) => {
                "\nBestätigte Rückmeldung zu dieser Revision: nicht hilfreich."
            }
            None => "",
        };
        let corrections = if self.corrections_opted_in {
            "ja"
        } else {
            "nein"
        };
        format!(
            "Personal UIA · Faktfreigabe\nInstanz: {}\nGerät: {}\nFakt: {}\nRevision: {}\nAblauf: {}\nKorrekturfreigabe gespeichert: {corrections}{feedback}\n{status}\n{files}\nDer Inhalt wurde nicht gelesen. Jeder Abruf wird erneut geprüft.",
            self.instance.escape_default(),
            self.device.escape_default(),
            self.fact,
            self.revision,
            self.expires_at,
        )
    }
}
