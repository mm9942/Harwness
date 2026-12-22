//! Narrow request and response contract for the owner's optional advisory mode.
//! No snapshot, tool registry, executor or independent dispatcher enters this path.

use std::time::Duration;

use harw_core::{ConversationHistory, ModelRequest};
use harw_dod_client::FindingsTail;
use harw_dod_dispatch::TriageJob;
use harw_extension_api::types::LoadedInstructions;
use time::OffsetDateTime;

pub(super) const BUDGET: Duration = Duration::from_secs(12);
pub(super) const OUTPUT_TOKENS: u32 = 1024;

pub(super) fn retained(tail: &FindingsTail, job: &TriageJob) -> bool {
    let mut matching = tail
        .lines
        .iter()
        .filter(|line| line.finding_id.as_str() == job.finding_id());
    matching.next().is_some_and(|line| {
        line.record_digest.as_deref() == Some(job.record_digest())
            && line.rule_id == job.rule_id()
            && super::project(line).is_some()
    }) && matching.next().is_none()
}

pub(super) fn current(source: &super::DodSystemSource, job: &TriageJob) -> bool {
    let now = OffsetDateTime::now_utc();
    matches!(source.health(now), Ok(Some(_)))
        && matches!(source.tail(now), Ok(Some(capture)) if !capture.unstable && retained(&capture.tail, job))
}

const SYSTEM: &str = concat!(
    "You are a read-only DoD advisory classifier. Return only a single JSON ",
    "object with contract harwness.security-verdict/v1, finding, bound_evidence, ",
    "classification, severity, rationale, issued_by and issued_at (RFC3339). ",
    "Use the supplied finding ID and exact digest for bound_evidence. ",
    "Do not infer missing facts, request tools, suggest commands or include suggested_response."
);

pub(super) fn request(job: &TriageJob) -> ModelRequest {
    let mut history = ConversationHistory::new();
    // The dispatcher template contains checked IDs and canonical rule/role names.
    // A missing degradation marker does not establish sensor health.
    history.push_user_text(format!(
        "{}severity={}\nsensors_degraded_mark={}\n",
        job.template(),
        job.severity().as_str(),
        job.sensors_degraded(),
    ));
    ModelRequest::new(
        LoadedInstructions {
            system_prompt: SYSTEM.to_owned(),
            fragments: Vec::new(),
        },
        Vec::new(),
        history,
        Vec::new(),
    )
}

/// Restrict the existing verdict contract before passing the original bytes to
/// the shared parser and binding check. Even a null suggestion is out of scope.
pub(super) fn classification_only(raw: &str) -> bool {
    const FIELDS: [&str; 8] = [
        "contract",
        "finding",
        "bound_evidence",
        "classification",
        "severity",
        "rationale",
        "issued_by",
        "issued_at",
    ];
    serde_json::from_str::<serde_json::Value>(raw).is_ok_and(|value| {
        value.as_object().is_some_and(|fields| {
            fields.len() == FIELDS.len()
                && FIELDS
                    .iter()
                    .all(|key| fields.get(*key).is_some_and(serde_json::Value::is_string))
        })
    })
}
