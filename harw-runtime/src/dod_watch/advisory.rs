//! One bounded, durable, tool-free advisory attempt at a time.
//! This worker has no command, network-tool, approval or Warden port.
use std::io;
use std::sync::{Arc, Weak};
use std::time::Duration;

use harw_core::{ConversationHistory, ModelProvider, ModelRequest};
use harw_core_bridge::security_verdict::{VerdictBinding, VerdictSink, accept_security_verdict};
use harw_dod_client::{FindingsTail, HealthReport};
use harw_dod_dispatch::{TriageJob, TriageOutcome};
use harw_extension_api::types::LoadedInstructions;
use harw_protocol::dod::DispatchEventKind;
use harw_session_store::dod_verdict::{NewVerdict, VerdictRef, VerdictStore, VerdictStoreResult};
use harw_types::{ContentDigest, FindingId, ModelId, ProviderId, SystemClock};
use time::OffsetDateTime;

use super::{DodWatch, Live, invalid};

const BUDGET: Duration = Duration::from_secs(12);
const MAX_VERDICT_BYTES: usize = 16 * 1024;

/// Advisory execution with an already resolved, independently declared model pin.
pub struct DodAdvisoryWorker {
    provider: Arc<dyn ModelProvider>,
    provider_id: ProviderId,
    model_id: ModelId,
    label: String,
}

struct Attempt {
    job: TriageJob,
    expected: VerdictBinding,
}

impl DodAdvisoryWorker {
    /// An unpinned provider, a fallback router or a different model is refused.
    pub fn from_pin(
        provider: Arc<dyn ModelProvider>,
        provider_id: &str,
        model_id: &str,
    ) -> Result<Self, &'static str> {
        if provider_id.is_empty() || model_id.is_empty()
            || provider_id.len().saturating_add(model_id.len()) > 120
            || provider_id.chars().chain(model_id.chars()).any(char::is_control)
            || provider.pinned_provider_id().as_deref() != Some(provider_id)
            || provider.pinned_model_id().as_deref() != Some(model_id)
        {
            return Err("DoD advisory model must have the explicitly selected provider and model pins");
        }
        Ok(Self {
            provider,
            provider_id: ProviderId::from(provider_id),
            model_id: ModelId::from(model_id),
            label: format!("{provider_id}/{model_id}"),
        })
    }

    pub(super) async fn run_one(&self, owner: &Weak<DodWatch>) {
        let Some(active) = owner.upgrade() else { return; };
        let attempt = match tokio::task::spawn_blocking(move || claim(&active)).await {
            Ok(Ok(Some(attempt))) => attempt,
            _ => return,
        };
        let text = self.evaluate(&attempt.job).await;
        let Some(active) = owner.upgrade() else { return; };
        let label = self.label.clone();
        let _ = tokio::task::spawn_blocking(move || finish(&active, attempt, text, &label)).await;
    }

    async fn evaluate(&self, job: &TriageJob) -> Option<String> {
        let mut history = ConversationHistory::new();
        // This template contains only already checked IDs and static rule/enum
        // values. No raw export body, file path, address or credential is sent.
        let _ = history.push_user_text(format!(
            "{}severity={}\nsensor_status={}\n",
            job.template(), job.severity().as_str(),
            if job.sensors_degraded() { "degraded" } else { "current" },
        ));
        let request = ModelRequest::new(
            LoadedInstructions {
                system_prompt: concat!(
                    "You are a read-only DoD advisory classifier. Return only a single JSON ",
                    "object with contract harwness.security-verdict/v1, finding, bound_evidence, ",
                    "classification, severity, rationale, issued_by and issued_at (RFC3339). ",
                    "Use the supplied finding ID and exact digest for bound_evidence. ",
                    "No additional evidence is available: do not infer missing facts. ",
                    "Do not request tools or include suggested_response."
                ).to_owned(),
                fragments: Vec::new(),
            },
            Vec::new(), history, Vec::new(),
        )
        .with_provider_id(Some(self.provider_id.clone()))
        .with_model_id(Some(self.model_id.clone()))
        .with_max_output_tokens(Some(1024));
        let reply = tokio::time::timeout(BUDGET, self.provider.respond(request)).await.ok()?.ok()?;
        if !reply.is_final() {
            return None;
        }
        reply.message.filter(|text| !text.is_empty() && text.len() <= MAX_VERDICT_BYTES)
    }
}

fn current_health(health: Option<&HealthReport>, now: OffsetDateTime) -> bool {
    health.is_some_and(|report| {
        report.schema_version == harw_types::dod_health::SCHEMA_V1
            && !report.is_stale(now, harw_ops::dod::HEALTH_MAX_AGE)
    })
}

fn contains_exact(tail: Option<&FindingsTail>, expected: &VerdictBinding) -> bool {
    tail.is_some_and(|tail| tail.lines.iter().any(|line| {
        line.finding_id == expected.finding_id
            && line.record_digest.as_deref()
                .and_then(|digest| digest.parse::<ContentDigest>().ok()) == Some(expected.record_digest)
            && line.schema_version == Some(4)
            && line.dispatch.as_ref().is_some_and(|origin| origin.valid())
    }))
}

fn claim(owner: &DodWatch) -> io::Result<Option<Attempt>> {
    let now = OffsetDateTime::now_utc();
    let (tail, health) = owner.checked_observation(now)?;
    if !current_health(health.as_ref(), now) {
        return Ok(None);
    }
    let mut live = owner.live.lock().map_err(|_| invalid())?;
    if !DodWatch::current(&live) {
        return Ok(None);
    }
    owner.checked_source()?;
    owner.ns.confirm()?;
    let Some(job) = live.dispatcher.next_triage(now.unix_timestamp()) else { return Ok(None); };
    let expected = job.record_digest().parse::<ContentDigest>().ok().map(|record_digest| VerdictBinding {
        finding_id: FindingId::from_str(job.finding_id()),
        record_digest,
    });
    let Some(expected) = expected.filter(|binding| contains_exact(tail.as_ref(), binding)) else {
        close(owner, &mut live, &job, TriageOutcome::Cancelled, "advisory-evidence-unavailable", now)?;
        return Ok(None);
    };
    let store = VerdictStore::new(&owner.ns.home_path);
    // After a crash the dispatcher can restore an in-flight job to its
    // queue. The already committed exact verdict is authoritative.
    match store.latest_for(&expected.finding_id) {
        Ok(Some(prior)) if prior.record_digest() == expected.record_digest => {
            close(owner, &mut live, &job, TriageOutcome::Verdict, "advisory-reconciled", now)?;
            return Ok(None);
        }
        Ok(_) => {}
        Err(_) => {
            close(owner, &mut live, &job, TriageOutcome::Failed, "advisory-store-unavailable", now)?;
            return Ok(None);
        }
    }
    save(owner, &mut live)?;
    Ok(Some(Attempt { job, expected }))
}

fn finish(owner: &DodWatch, attempt: Attempt, text: Option<String>, label: &str) -> io::Result<()> {
    let now = OffsetDateTime::now_utc();
    let snapshot = owner.checked_observation(now);
    let mut live = owner.live.lock().map_err(|_| invalid())?;
    if live.poisoned {
        return Err(invalid());
    }
    owner.ns.confirm()?;
    let current = DodWatch::current(&live) && owner.checked_source().is_ok()
        && snapshot.is_ok_and(|(tail, health)| {
            current_health(health.as_ref(), now) && contains_exact(tail.as_ref(), &attempt.expected)
        });
    if !current {
        return close(owner, &mut live, &attempt.job, TriageOutcome::Cancelled, "advisory-evidence-stale", now);
    }
    let store = AdvisorySink(VerdictStore::new(&owner.ns.home_path));
    let finished = text.is_some_and(|text| accept_security_verdict(
        &text, &attempt.expected, Some(label), &SystemClock, &store,
    ).is_ok());
    let (outcome, detail) = if finished {
        (TriageOutcome::Verdict, "advisory-verdict-stored")
    } else {
        (TriageOutcome::Failed, "advisory-verdict-unavailable")
    };
    close(owner, &mut live, &attempt.job, outcome, detail, now)
}

struct AdvisorySink(VerdictStore);

impl VerdictSink for AdvisorySink {
    fn persist(&self, verdict: &NewVerdict) -> VerdictStoreResult<VerdictRef> {
        let mut advisory = verdict.clone();
        advisory.suggested_response = None;
        self.0.append(&advisory)
    }
}

fn close(
    owner: &DodWatch, live: &mut Live, job: &TriageJob, outcome: TriageOutcome,
    detail: &'static str, now: OffsetDateTime,
) -> io::Result<()> {
    let kind = if matches!(outcome, TriageOutcome::Verdict) {
        DispatchEventKind::Notice
    } else {
        DispatchEventKind::Dropped
    };
    live.dispatcher.complete(&job.job_id(), outcome, now.unix_timestamp());
    live.header.record(now.unix_timestamp(), kind, Some(job.finding_id()),
        Some(job.job_id().as_u64()), None, None, Some(detail), Some(job.severity().as_str()));
    save(owner, live)
}

fn save(owner: &DodWatch, live: &mut Live) -> io::Result<()> {
    owner.ns.save(&live.header, &live.dispatcher).inspect_err(|_| {
        live.poisoned = true;
        live.last_poll = None;
    })
}
