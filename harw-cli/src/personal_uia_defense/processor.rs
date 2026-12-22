//! The model which the owner chose for security assessments, independent of the
//! chat model. It receives one bounded summary without identities, digests or
//! text, only for `orient` and only at the destination the owner confirmed.
//! Every doubt ends in the local answer. No other route replaces the chosen one.

use std::{
    collections::BTreeSet,
    num::NonZeroU64,
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use harw_config::ResolvedConfig;
use harw_ops::dod_model::{TriageLocality, base_url_locality, parse_model_ref, trusted_config};
use harw_protocol::{
    dod::{
        FindingBasis, TerminalDisposition,
        incident::{
            AssessmentUsage, EvidenceRef, EvidenceSource, IncidentAssessment, SecurityAssessment,
            Uncertainty,
        },
    },
    uia::AssistantDefenseProcessor as Processor,
};
use harw_provider_http::{ExactRequestAdmission, SecretResolver};
use harw_runtime::dod_watch::{
    AssessmentBudget, AssessmentError, IncidentError, OwnedIncident, SecurityInput,
    SecurityProcessor, append_assessment, assess, triage_egress_ready,
};
use harw_session_host::HostError;
use harw_types::{
    ContentDigest, ImpactSeverity, ProviderId,
    dod_audit::{DefenseAction, DefenseOutcome},
};
use serde::Serialize;
use serde_json::{Value, json};

use super::{
    Charge, DodAssistantArgs, Duty, Evidence, Frame, Grant, Result, Session, State, Target, denied,
    digest, now, with_locked,
};

/// Most rows a device accepts in one reply.
const OFFERED: usize = 8;
const RUN_TOKENS: u32 = 4096;
/// Leaves time for the final check, the snapshot ends after 30 seconds.
const CALL_SECS: u64 = 12;
/// The call plus its margin, during which it holds its place.
const RESERVED_SECS: i64 = 15;

const CONTRACT: &str = "harwness.dod-assessment-input/v1";
/// Every field of [`Summary`], as named in each preview.
const FIELDS: [&str; 16] = [
    "contract",
    "rule",
    "severity",
    "basis",
    "sensor_bound",
    "source_gap",
    "coverage_incomplete",
    "target_known",
    "process_known",
    "controls",
    "receipt",
    "triage",
    "open_question",
    "evidence",
    "counterevidence",
    "uncertainty",
];
/// What the chat duty adds for this processor if it is also the chat model.
const CHAT_FIELDS: [&str; 11] = [
    "finding_and_incident_ids",
    "rule_and_severity",
    "times",
    "basis_and_coverage",
    "containment",
    "origin_sensor_service_container_port_protocol",
    "occurrence_and_report_counts",
    "with_orient:triage_receipt_open_question_hypotheses",
    "with_recommend:stored_recommendations_with_evidence_digest_prefixes",
    "with_learn:learned_preferences_and_kinds_of_accepted_lessons",
    "to_the_chat_model_if_it_is_this_route",
];

fn trusted(home: &Path, profile: &str) -> Option<ResolvedConfig> {
    let profile = harw_home::profile_dir(home, profile).ok()?;
    trusted_config(home, &profile).ok()
}

/// The exact route in the current configuration. The revision changes with the
/// endpoint, the credential reference, the headers and the model.
fn resolve(config: &ResolvedConfig, provider_id: &str, model_id: &str) -> Option<Processor> {
    let provider = config
        .providers
        .get(provider_id)
        .filter(|row| row.enabled)?;
    let rows = config
        .models
        .values()
        .filter(|row| row.provider == provider_id && row.id == model_id)
        .count();
    if rows > 1 || (rows == 0 && !provider.models.iter().any(|id| id == model_id)) {
        return None;
    }
    let identity = crate::personal_uia_model::profile_destination(config, provider_id).ok()?;
    let endpoint = ExactRequestAdmission::effective_endpoint(provider).ok()?;
    // Never the path. This endpoint has no user, query or fragment.
    let (scheme, rest) = endpoint.split_once("://")?;
    let host = rest.split('/').next()?;
    let bound = digest(&("harw.dod.security-processor.v1", identity, model_id))
        .ok()?
        .to_string();
    // 52 bits stay exact in a client which keeps numbers as floating point.
    let revision = u64::from_str_radix(bound.get(..13)?, 16).ok()?.max(1);
    let processor = Processor {
        route: provider_id.to_owned(),
        model: model_id.to_owned(),
        destination: format!("{scheme}://{host}"),
        revision: NonZeroU64::new(revision)?,
    };
    processor.valid().then_some(processor)
}

/// The processor for `PROVIDER/MODELL` as given by the owner.
pub(super) fn chosen(home: &Path, profile: &str, name: &str) -> Result<Processor> {
    parse_model_ref(name)
        .ok()
        .and_then(|name| name.split_once('/'))
        .and_then(|(provider, model)| resolve(&trusted(home, profile)?, provider, model))
        .ok_or_else(|| {
            denied(
                "Dieses Modell ist im aktiven Profil nicht für Sicherheitsbewertungen verfügbar. Erwartet wird PROVIDER/MODELL eines aktiven Anbieters mit eigenem Zugang.",
            )
        })
}

/// The current configuration, only while it names exactly this processor.
pub(super) fn approved(
    home: &Path,
    profile: &str,
    processor: &Processor,
) -> Option<ResolvedConfig> {
    let config = trusted(home, profile)?;
    let current = resolve(&config, &processor.route, &processor.model)?;
    (current == *processor).then_some(config)
}

/// Routes the owner may choose. Stored ones come first, then local ones.
pub(super) fn offered(home: &Path, profile: &str, stored: &[Processor]) -> Vec<Processor> {
    let Some(config) = trusted(home, profile) else {
        return Vec::new();
    };
    let names: BTreeSet<(&str, &str)> = config
        .models
        .values()
        .map(|row| (row.provider.as_str(), row.id.as_str()))
        .chain(config.providers.iter().flat_map(|(id, row)| {
            row.models
                .iter()
                .map(move |model| (id.as_str(), model.as_str()))
        }))
        .collect();
    let mut found: Vec<Processor> = names
        .into_iter()
        .filter_map(|(provider, model)| resolve(&config, provider, model))
        .collect();
    // Keeps the order by route and model within both parts.
    found.sort_by_key(|row| !local(row));
    let mut rows: Vec<Processor> = Vec::new();
    for row in stored
        .iter()
        .filter(|row| found.contains(row))
        .chain(&found)
    {
        if rows.len() == OFFERED {
            break;
        }
        if !rows.contains(row) {
            rows.push(row.clone());
        }
    }
    rows
}

fn local(processor: &Processor) -> bool {
    base_url_locality(&processor.destination) == TriageLocality::Local
}

/// A destination outside this machine needs the installed Sentinel policy.
fn reachable(processor: &Processor) -> bool {
    local(processor) || triage_egress_ready()
}

pub(super) fn destination(processor: Option<&Processor>) -> &str {
    processor.map_or("local_only", |processor| processor.destination.as_str())
}

/// Where the data goes, which fields and with which limits.
pub(super) fn disclosure(processor: &Processor) -> Value {
    json!({
        "route":processor.route, "model":processor.model,
        "destination":processor.destination, "local":local(processor),
        "fields":FIELDS, "max_tokens_per_run":RUN_TOKENS, "max_seconds":CALL_SECS,
        "turns":1, "tools":false,
    })
}

/// The same with the current state of the route. A changed one is not available.
/// A grant with the chat duty also names what the chat would send.
pub(super) fn described(
    home: &Path,
    profile: &str,
    processor: &Processor,
    grant: Option<&Grant>,
) -> Value {
    let mut view = disclosure(processor);
    view["available"] = json!(approved(home, profile, processor).is_some());
    if grant.is_some_and(|grant| grant.has(Duty::ChatEvidence)) {
        view["chat_fields"] = json!(CHAT_FIELDS);
    }
    view
}

/// Null is unknown, not off.
#[derive(Serialize)]
struct Controls {
    freeze_requested: Option<bool>,
    kernel_frozen: Option<bool>,
    warden_marker_present: Option<bool>,
    network_ingress: Option<bool>,
    network_egress: Option<bool>,
}

#[derive(Serialize)]
struct Receipt {
    action: DefenseAction,
    outcome: DefenseOutcome,
    recent: bool,
}

#[derive(Serialize)]
struct Cited {
    source: EvidenceSource,
    incomplete: bool,
}

/// The only content for a processor. It never holds an id, a digest, a
/// position, a time, a host, a sensor name, a path, process data or raw text.
#[derive(Serialize)]
struct Summary<'a> {
    contract: &'static str,
    rule: &'a str,
    severity: ImpactSeverity,
    basis: Option<FindingBasis>,
    sensor_bound: bool,
    source_gap: bool,
    coverage_incomplete: bool,
    target_known: bool,
    process_known: bool,
    controls: Controls,
    receipt: Option<Receipt>,
    triage: Option<&'static str>,
    open_question: bool,
    evidence: Vec<Cited>,
    counterevidence: Vec<Cited>,
    uncertainty: Vec<Uncertainty>,
}

impl<'a> Summary<'a> {
    fn of(rule: &'a str, frame: &Frame, evidence: &Evidence) -> Result<Self> {
        Ok(Self::new(
            rule,
            evidence,
            &evidence.supporting(frame.snapshot.as_of_unix)?,
            &evidence.contradicting(frame)?,
        ))
    }

    fn new(
        rule: &'a str,
        evidence: &Evidence,
        supporting: &[EvidenceRef],
        contradicting: &[EvidenceRef],
    ) -> Self {
        let live = evidence.live.as_ref();
        let cited = |list: &[EvidenceRef]| -> Vec<Cited> {
            list.iter()
                .map(|item| Cited {
                    source: item.source,
                    incomplete: item.incomplete,
                })
                .collect()
        };
        Self {
            contract: CONTRACT,
            rule,
            severity: evidence.severity,
            basis: evidence.basis,
            sensor_bound: evidence.sensor_bound,
            source_gap: evidence.gap,
            coverage_incomplete: evidence.coverage_incomplete,
            target_known: evidence.target.is_some(),
            process_known: evidence.process.is_some(),
            controls: Controls {
                freeze_requested: live.and_then(|live| live.freeze_requested),
                kernel_frozen: live.and_then(|live| live.kernel_frozen),
                warden_marker_present: live.and_then(|live| live.warden_marker_present),
                network_ingress: live.and_then(|live| live.network_ingress),
                network_egress: live.and_then(|live| live.network_egress),
            },
            receipt: evidence.receipt.map(|row| Receipt {
                action: row.action,
                outcome: row.outcome,
                recent: evidence.receipt_fresh,
            }),
            triage: evidence.terminal.as_ref().map(|end| match end {
                TerminalDisposition::Notice => "notice",
                TerminalDisposition::Dropped => "dropped",
                TerminalDisposition::Withdrawn => "withdrawn",
                TerminalDisposition::Failed => "failed",
                TerminalDisposition::Verdict { .. } => "verdict",
                TerminalDisposition::Grouped { .. } => "grouped",
            }),
            open_question: evidence.ticket.is_some(),
            evidence: cited(supporting),
            counterevidence: cited(contradicting),
            uncertainty: evidence.uncertainty(),
        }
    }

    fn sources(&self) -> Vec<EvidenceSource> {
        self.evidence
            .iter()
            .chain(&self.counterevidence)
            .map(|item| item.source)
            .collect()
    }
}

/// The exact values `orient` would send now. Nothing is sent here.
pub(super) fn preview(
    processor: &Processor,
    rule: &str,
    frame: &Frame,
    evidence: &Evidence,
) -> Value {
    let mut view = disclosure(processor);
    view["input"] =
        Summary::of(rule, frame, evidence).map_or(Value::Null, |summary| json!(summary));
    view["sent"] = json!(false);
    view
}

pub(super) enum Outcome {
    /// The present unconfirmed local answer stays.
    Local {
        reason: &'static str,
        processor: Option<Processor>,
        /// None if a request was released and its fate is unknown.
        sent: Option<bool>,
    },
    Assessed(Box<Assessed>),
}

pub(super) struct Assessed {
    processor: Processor,
    input_digest: ContentDigest,
    output_digest: ContentDigest,
    usage: AssessmentUsage,
    result: SecurityAssessment,
    created_unix: i64,
}

struct Refused {
    reason: &'static str,
    sent: Option<bool>,
}

/// For every refusal before the request was handed over.
fn unsent(reason: &'static str) -> Refused {
    Refused {
        reason,
        sent: Some(false),
    }
}

/// Releases at most one request, also if its check fails or is asked again.
#[derive(Default)]
struct Once {
    used: AtomicBool,
    released: AtomicBool,
}

impl Once {
    fn admit(&self, current: impl FnOnce() -> bool) -> bool {
        if self.used.swap(true, Ordering::AcqRel) || !current() {
            return false;
        }
        self.released.store(true, Ordering::Release);
        true
    }

    fn failed(&self, reason: &'static str) -> Refused {
        Refused {
            reason,
            sent: (!self.released.load(Ordering::Acquire)).then_some(false),
        }
    }
}

/// The last check, directly before the request leaves. It takes the catalog
/// and assignment locks itself, so the caller must not hold them.
struct Gate {
    once: Once,
    target: Arc<Target>,
    home: PathBuf,
    args: DodAssistantArgs,
    expected: State,
    frame: Arc<Frame>,
    processor: Processor,
}

impl Gate {
    fn admit(&self) -> bool {
        self.once.admit(|| self.current().is_ok())
    }

    fn current(&self) -> Result<()> {
        let record = self.target.record();
        if !record.is_active()
            || self.target.profile_name() != harw_home::active_profile_name(&self.home)
            || !crate::personal_uia_lifecycle::hosted_here(&self.home, record)
        {
            return Err(HostError::Revoked);
        }
        with_locked(&self.target, &self.args.rule, |locked| {
            let assignment = locked.current.current(&locked.principal)?;
            if locked.current != self.expected
                || !assignment.covers_rule(&self.args.rule)
                || assignment.processor() != Some(&self.processor)
            {
                return Err(HostError::Revoked);
            }
            assignment.authorize(&locked.principal, &self.args.action, now())?;
            self.target.require_new_work()?;
            self.frame.revalidate(&assignment.source)
        })?;
        if approved(&self.home, self.target.profile_name(), &self.processor).is_none()
            || !reachable(&self.processor)
        {
            return Err(HostError::Revoked);
        }
        Ok(())
    }
}

/// Asks the chosen processor once. Call this without any lock.
pub(super) fn run(
    session: &Session<'_>,
    state: &State,
    frame: &Arc<Frame>,
    evidence: &Evidence,
) -> Outcome {
    let Some(processor) = state.assignment.as_ref().and_then(|a| a.processor()) else {
        return Outcome::Local {
            reason: "not_selected",
            processor: None,
            sent: Some(false),
        };
    };
    match attempt(session, state, processor, frame, evidence) {
        Ok(assessed) => Outcome::Assessed(Box::new(assessed)),
        Err(Refused { reason, sent }) => Outcome::Local {
            reason,
            processor: Some(processor.clone()),
            sent,
        },
    }
}

fn attempt(
    session: &Session<'_>,
    state: &State,
    processor: &Processor,
    frame: &Arc<Frame>,
    evidence: &Evidence,
) -> std::result::Result<Assessed, Refused> {
    let home = &session.home;
    let config = approved(home, session.target.profile_name(), processor)
        .ok_or_else(|| unsent("route_unavailable"))?;
    if !reachable(processor) {
        return Err(unsent("egress_unavailable"));
    }
    let summary = Summary::of(&session.args.rule, frame, evidence)
        .map_err(|_| unsent("input_unavailable"))?;
    let input = SecurityInput::new(&summary).map_err(|_| unsent("input_unavailable"))?;

    let gate = Arc::new(Gate {
        once: Once::default(),
        target: Arc::clone(&session.target),
        home: home.clone(),
        args: session.args.clone(),
        expected: state.clone(),
        frame: Arc::clone(frame),
        processor: processor.clone(),
    });
    let admission = {
        let gate = Arc::clone(&gate);
        ExactRequestAdmission::new(move || gate.admit())
    };
    let provider_id = ProviderId::from(processor.route.as_str());
    let resolver =
        crate::secret_store::open_personal_uia_secret_resolver(home, &config, &provider_id)
            .map_err(|_| unsent("route_unavailable"))?;
    let worker = SecurityProcessor::from_config(
        &config,
        home,
        resolver
            .as_ref()
            .map(|resolver| resolver as &dyn SecretResolver),
        &processor.route,
        &processor.model,
        admission,
    )
    .map_err(|_| unsent("route_unavailable"))?;

    let tokens = reserve(session, state, frame).map_err(unsent)?;
    let budget = AssessmentBudget {
        tokens,
        time: Duration::from_secs(CALL_SECS),
    };
    let assessed = session
        .runtime
        .block_on(assess(&worker, &input, budget))
        .map_err(|error| {
            gate.once.failed(match error {
                AssessmentError::Unavailable => "route_unavailable",
                AssessmentError::Withheld => "not_current",
                AssessmentError::Budget => "budget_exhausted",
                AssessmentError::Failed | AssessmentError::Timeout => "no_answer",
                AssessmentError::Invalid => "invalid_answer",
            })
        })?;
    if !assessed.result.cites(&summary.sources()) {
        return Err(gate.once.failed("invalid_answer"));
    }
    Ok(Assessed {
        processor: processor.clone(),
        input_digest: input.digest(),
        output_digest: assessed.output_digest,
        usage: assessed.usage,
        result: assessed.result,
        created_unix: now(),
    })
}

/// Reserves the run in full under the current grant. A failed call keeps its
/// reservation.
fn reserve(
    session: &Session<'_>,
    state: &State,
    frame: &Frame,
) -> std::result::Result<u32, &'static str> {
    session
        .locked(|locked| {
            let assignment = session.require(&locked, state)?;
            frame.revalidate(&assignment.source)?;
            if session.target.require_new_work().is_err() {
                return Ok(Err("paused"));
            }
            let tokens = assignment
                .terms
                .as_ref()
                .ok_or(HostError::Revoked)?
                .policy
                .max_tokens
                .min(RUN_TOKENS);
            let at = now();
            let charge = Charge::Run {
                tokens,
                until: at.saturating_add(RESERVED_SECS),
            };
            Ok(locked
                .charge(&charge, at)
                .map(|()| tokens)
                .map_err(|error| match error {
                    HostError::Denied(_) => "budget_exhausted",
                    HostError::Storage(_) => "budget_unknown",
                    _ => "not_current",
                }))
        })
        .unwrap_or(Err("not_current"))
}

/// Shows the outcome and adds a finished assessment to its incident. A failed
/// write is named, it never repeats the call.
pub(super) fn settle(
    outcome: &Outcome,
    assistant: &str,
    evidence: &Evidence,
    incident: Option<&mut OwnedIncident<'_>>,
) -> Value {
    let done = match outcome {
        Outcome::Local {
            reason,
            processor,
            sent,
        } => {
            let mut view = json!({
                "state":"local", "reason":reason, "destination":destination(None), "sent":sent,
            });
            if let Some(processor) = processor {
                view["processor"] = json!(processor);
            }
            return view;
        }
        Outcome::Assessed(done) => done,
    };
    let stored = incident.map_or(Some(false), |incident| {
        let entry = IncidentAssessment {
            assistant: assistant.to_owned(),
            position: evidence.position.clone(),
            record_digest: evidence.record,
            bound: incident.record().facts,
            processor: done.processor.clone(),
            input_digest: done.input_digest,
            output_digest: done.output_digest,
            usage: done.usage.clone(),
            result: done.result.clone(),
            created_unix: done.created_unix,
        };
        let revision = incident.record().revision;
        match append_assessment(incident, revision, entry) {
            Ok(()) => Some(true),
            Err(IncidentError::Uncertain) => None,
            Err(_) => Some(false),
        }
    });
    json!({
        "state":"assessed", "processor":done.processor,
        "destination":destination(Some(&done.processor)),
        "input_digest":done.input_digest, "output_digest":done.output_digest,
        "usage":done.usage, "result":done.result, "created_unix":done.created_unix,
        "confidence":"unconfirmed", "sent":true, "stored":stored,
    })
}

#[cfg(test)]
mod tests {
    use std::fs;

    use super::*;
    use crate::personal_uia_defense::assessment::tests::evidence;

    type TestResult<T = ()> = std::result::Result<T, Box<dyn std::error::Error>>;

    const PROFILE: &str = "default";

    fn provider(home: &Path, name: &str, url: &str, models: &[&str], more: &str) -> TestResult {
        let directory = home.join("providers");
        fs::create_dir_all(&directory)?;
        fs::write(
            directory.join(format!("{name}.toml")),
            format!(
                "name = {name:?}\napi = \"openai-chat\"\nbase_url = {url:?}\nmodels = {models:?}\n{more}\n"
            ),
        )?;
        Ok(())
    }

    fn near(home: &Path) -> TestResult {
        provider(home, "near", "http://127.0.0.1:39101/v1", &["small"], "")
    }

    #[test]
    fn only_an_enabled_known_route_is_offered_and_without_its_path() -> TestResult {
        let temp = tempfile::tempdir()?;
        let home = temp.path();
        assert!(offered(home, PROFILE, &[]).is_empty());
        near(home)?;
        provider(
            home,
            "far",
            "https://models.example.test:8443/private/v1",
            &["large"],
            "",
        )?;
        provider(
            home,
            "off",
            "http://127.0.0.1:39102/v1",
            &["small"],
            "enabled = false",
        )?;
        provider(home, "lan", "http://192.168.1.10:8000/v1", &["small"], "")?;
        fs::write(
            home.join("providers/plan.toml"),
            format!(
                "name = \"plan\"\napi = {:?}\nbase_url = {:?}\nmodels = [\"large\"]\n",
                harw_provider_http::CHATGPT_PLAN_API,
                harw_provider_http::CHATGPT_PLAN_BASE_URL,
            ),
        )?;
        let rows = offered(home, PROFILE, &[]);
        let shown: Vec<_> = rows
            .iter()
            .map(|row| (row.route.as_str(), row.destination.as_str()))
            .collect();
        assert_eq!(
            shown,
            [
                ("near", "http://127.0.0.1:39101"),
                ("far", "https://models.example.test:8443"),
            ]
        );
        assert!(local(&rows[0]) && !local(&rows[1]));
        assert!(chosen(home, PROFILE, "near/small")? == rows[0]);
        for name in [
            "near/unknown",
            "missing/small",
            "off/small",
            "lan/small",
            "plan/large",
            "near",
            "",
        ] {
            let Err(error) = chosen(home, PROFILE, name) else {
                return Err(name.into());
            };
            assert!(name.is_empty() || !error.to_string().contains(name));
        }
        assert_eq!(destination(None), "local_only");
        assert_eq!(destination(rows.first()), "http://127.0.0.1:39101");
        assert!(!disclosure(&rows[1]).to_string().contains("private"));
        Ok(())
    }

    #[test]
    fn a_changed_endpoint_credential_or_model_ends_the_approval() -> TestResult {
        let temp = tempfile::tempdir()?;
        let home = temp.path();
        near(home)?;
        let old = chosen(home, PROFILE, "near/small")?;
        assert!(approved(home, PROFILE, &old).is_some());
        assert!(old.revision.get() < 1 << 52);
        let changes: [(&str, &str); 3] = [
            ("http://127.0.0.1:39109/v1", ""),
            ("http://127.0.0.1:39101/v2", ""),
            ("http://127.0.0.1:39101/v1", "auth = \"env:FIXTURE\""),
        ];
        for (url, more) in changes {
            provider(home, "near", url, &["small"], more)?;
            let new = chosen(home, PROFILE, "near/small")?;
            assert_ne!(new.revision, old.revision, "{url}");
            assert!(approved(home, PROFILE, &old).is_none(), "{url}");
            assert_eq!(described(home, PROFILE, &old, None)["available"], false);
        }
        provider(
            home,
            "near",
            "http://127.0.0.1:39101/v1",
            &["small", "other"],
            "",
        )?;
        assert!(approved(home, PROFILE, &old).is_some());
        assert_ne!(chosen(home, PROFILE, "near/other")?.revision, old.revision);
        provider(home, "near", "http://127.0.0.1:39101/v1", &["other"], "")?;
        assert!(approved(home, PROFILE, &old).is_none());
        Ok(())
    }

    #[test]
    fn only_a_grant_with_the_chat_duty_names_the_chat_fields() -> TestResult {
        let temp = tempfile::tempdir()?;
        let home = temp.path();
        near(home)?;
        let processor = chosen(home, PROFILE, "near/small")?;
        let shown = |grant: Option<&Grant>| described(home, PROFILE, &processor, grant);
        let grant = |duties: &[Duty]| Grant::of(NonZeroU64::MIN, 100, duties);
        let other = shown(Some(&grant(&[Duty::Orient, Duty::Learn, Duty::Notify])));
        assert!(other.get("chat_fields").is_none());
        assert_eq!(other, shown(None));
        let chat = shown(Some(&grant(&[Duty::ChatEvidence])));
        assert_eq!(chat["chat_fields"], json!(CHAT_FIELDS));
        assert_eq!(chat["fields"], json!(FIELDS));
        Ok(())
    }

    #[test]
    fn a_reply_offers_eight_routes_and_keeps_the_stored_one_first() -> TestResult {
        let temp = tempfile::tempdir()?;
        let home = temp.path();
        let models = ["a", "b", "c", "d", "e", "f", "g", "h", "i", "j"];
        provider(home, "near", "http://127.0.0.1:39101/v1", &models, "")?;
        provider(home, "far", "https://models.example.test/v1", &["z"], "")?;
        let stored = chosen(home, PROFILE, "far/z")?;
        let mut changed = stored.clone();
        changed.revision = NonZeroU64::MIN;
        let rows = offered(
            home,
            PROFILE,
            &[changed.clone(), stored.clone(), stored.clone()],
        );
        assert_eq!(rows.len(), OFFERED);
        assert_eq!(rows.first(), Some(&stored));
        assert!(!rows.contains(&changed));
        let names: Vec<_> = rows.iter().skip(1).map(|row| row.model.as_str()).collect();
        assert_eq!(names, models[..OFFERED - 1]);
        assert!(!offered(home, PROFILE, &[]).contains(&stored));
        Ok(())
    }

    #[test]
    fn the_summary_holds_exactly_the_named_fields_and_no_identity() -> TestResult {
        let mut evidence = evidence();
        evidence.gap = true;
        let summary = Summary::new("exec", &evidence, &evidence.supporting(100)?, &[]);
        assert_eq!(
            summary.sources(),
            [
                EvidenceSource::FindingRecord,
                EvidenceSource::SensorCoverage,
                EvidenceSource::LiveContainment,
            ]
        );
        let value = serde_json::to_value(&summary)?;
        let keys: BTreeSet<_> = value
            .as_object()
            .ok_or("object")?
            .keys()
            .map(String::as_str)
            .collect();
        assert_eq!(keys, BTreeSet::from(FIELDS));
        assert_eq!(value["uncertainty"], json!(["source_gap"]));
        // An unknown control is null, never false.
        assert!(value["controls"]["kernel_frozen"].is_null());
        let text = value.to_string();
        for hidden in [
            evidence.finding.clone(),
            evidence.position.instance.clone(),
            evidence.record.to_string(),
            evidence.target.ok_or("target")?.to_string(),
        ] {
            assert!(!text.contains(&hidden));
        }
        Ok(())
    }

    #[test]
    fn a_gate_releases_one_request_and_a_refused_one_was_not_sent() {
        let gate = Once::default();
        assert_eq!(gate.failed("no_answer").sent, Some(false));
        assert!(gate.admit(|| true));
        assert!(!gate.admit(|| true));
        // Released, so its fate is unknown.
        assert_eq!(gate.failed("no_answer").sent, None);

        let refused = Once::default();
        assert!(!refused.admit(|| false));
        assert!(!refused.admit(|| true));
        assert_eq!(refused.failed("not_current").sent, Some(false));
    }

    #[test]
    fn a_local_answer_names_the_chosen_processor_of_an_unclear_request() -> TestResult {
        let evidence = evidence();
        let show = |processor, sent| {
            let outcome = Outcome::Local {
                reason: "no_answer",
                processor,
                sent,
            };
            settle(&outcome, "assistant-a", &evidence, None)
        };
        let value = show(None, Some(false));
        assert_eq!(value["state"], "local");
        assert_eq!(value["destination"], "local_only");
        assert_eq!(value["sent"], false);
        assert!(value.get("processor").is_none());

        let temp = tempfile::tempdir()?;
        near(temp.path())?;
        let processor = chosen(temp.path(), PROFILE, "near/small")?;
        let value = show(Some(processor), None);
        assert!(value["sent"].is_null());
        assert_eq!(value["processor"]["destination"], "http://127.0.0.1:39101");
        Ok(())
    }
}
