//! Optional, one-attempt Dream job over selected verified counts. No generic
//! Dream launcher, transcript collection, tool dispatch or raw report storage.
//! The private journal reserves the event before any provider I/O. Recovery
//! consumes a terminal job receipt, never another inference.
//!
//! The daily look back uses the same kind of row, the same limits and the same
//! route. Its job row names only the digest of its sources and a count.

use std::time::Duration;

use harw_core::{ConversationHistory, ModelProvider, ModelRequest, model::StopReason};
use harw_extension_api::LoadedInstructions;
use harw_job_runtime::{
    Budget, Job, JobKind, JobOutcome, JobScope, JobState, Lease, LeaseToken, RetryPolicy, StoredJob,
};
use harw_ops::dream_run::{DreamFuture, DreamReasoner};
use harw_session_host::uia_catalog::PersonalUiaModelRoute;
use harw_session_store::{CompleteRequest, JobStore};
use harw_types::{ApprovalActor, WorkId, WorkspaceId};

use super::*;

const HOLDER: &str = "personal-uia-reflection";
const MAX_OUTPUT: u32 = 128;
const WALL_SECONDS: i64 = 45;
/// Above the largest request of a look back in bytes, because no token is
/// shorter than one byte.
const LOOK_BACK_TOKENS: u64 = 64 * 1024;
const RULES: &str = "Evaluate the bounded descriptive candidate using the verified counts. A checkpoint does not establish owner acceptance, new authority, or why a later attempt was needed. Return one JSON object with exactly field, scope and value from the candidate. Return null for value if uncertain. No prose or actions.";

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Reservation {
    job: WorkId,
    generation: u64,
    epoch: NonZeroU64,
    lease_commitment: ContentDigest,
}

#[derive(Clone)]
pub(super) struct Pending {
    trigger: WorkId,
    work: WorkId,
    outcome: Outcome,
    route: String,
    event: Observation,
    check: Check,
    token: LeaseToken,
}

pub(super) fn payload(event: Observation) -> Value {
    json!({
        "evidence":event.evidence, "owner_acceptance_pending":true,
        "candidate":{"field":event.slot.field, "scope":event.slot.scope, "value":event.value},
    })
}

fn scope(record: &PersonalUiaRecord) -> JobScope {
    JobScope::new(
        record.instance.scope.tenant.clone(),
        WorkspaceId::from_str(HOLDER),
        ApprovalActor::Operator {
            id: HOLDER.to_owned(),
        },
    )
}

fn job_input(check: &Check) -> Value {
    json!({"kind":"personal-uia-reflection", "receipt":check.receipt, "binding":check.reservation})
}

fn job_result(check: &Check, accepted: bool) -> Value {
    json!({"receipt":check.receipt, "accepted":accepted})
}

/// One running Dream row with a single fenced attempt and no tools. The caller
/// admits it.
fn running_job(
    record: &PersonalUiaRecord,
    now: Timestamp,
    max_tokens: Option<u64>,
    input: impl FnOnce(&LeaseToken) -> Result<Value, HostError>,
) -> Result<(StoredJob, LeaseToken), HostError> {
    let id = WorkId::new();
    let lease = Lease::acquire_fenced(
        id.clone(),
        HOLDER,
        now,
        SignedDuration::from_secs(WALL_SECONDS + 15),
        1,
        WorkId::new().as_str(),
    )
    .map_err(|_| HostError::Revoked)?;
    let token = lease.token();
    let input = input(&token)?;
    let mut job = Job::new(
        id,
        JobKind::Dream,
        Budget {
            max_tokens,
            max_wall: Some(SignedDuration::from_secs(WALL_SECONDS)),
            max_tool_calls: Some(0),
        },
        RetryPolicy {
            max_attempts: 1,
            base_delay: SignedDuration::from_secs(30),
            factor: 2.0,
            max_delay: SignedDuration::from_secs(30),
            jitter: 0.0,
        },
        now,
    );
    job.state = JobState::Running;
    let row = StoredJob {
        job,
        scope: scope(record),
        input,
        submitted_at: now,
        not_before: now,
        lease: Some(lease),
        lease_epoch: 1,
        completion: None,
        cancellation: None,
        revision: 0,
        trace: None,
    };
    Ok((row, token))
}

/// Whether this exact attempt still runs.
fn attempt_runs(
    target: &Target,
    record: &PersonalUiaRecord,
    token: &LeaseToken,
    input: &Value,
) -> Result<(), HostError> {
    let row = JobStore::new(&target.instance_dir())
        .get(&token.work_id)
        .map_err(|_| HostError::Revoked)?;
    if row.job.kind != JobKind::Dream
        || row.job.state != JobState::Running
        || row.cancellation.is_some()
        || row.completion.is_some()
        || row.scope != scope(record)
        || row.input != *input
        || row
            .lease
            .as_ref()
            .is_none_or(|lease| lease.token() != *token || Timestamp::now() >= lease.expires_at)
    {
        return Err(HostError::Revoked);
    }
    Ok(())
}

fn look_back_input(binding: ContentDigest) -> Value {
    json!({"kind":"personal-uia-look-back", "binding":binding})
}

/// The job row of one daily look back. It never holds a source or an answer,
/// because job rows are plain files.
#[derive(Clone)]
pub(crate) struct LookBackJob {
    binding: ContentDigest,
    token: LeaseToken,
}

impl LookBackJob {
    pub(crate) fn id(&self) -> &WorkId {
        &self.token.work_id
    }

    pub(crate) fn running(&self, target: &Target) -> bool {
        let input = look_back_input(self.binding);
        attempt_runs(target, target.record(), &self.token, &input).is_ok()
    }

    /// Record the number of candidates or a fixed reason.
    pub(crate) fn complete(
        self,
        target: &Target,
        outcome: Result<u8, &'static str>,
    ) -> Result<(), HostError> {
        let outcome = match outcome {
            Ok(candidates) => JobOutcome::Succeeded {
                result: json!({"candidates":candidates}),
            },
            Err(reason) => JobOutcome::Failed {
                reason: reason.into(),
            },
        };
        JobStore::new(&target.instance_dir()).complete(
            &self.token.work_id,
            &CompleteRequest {
                token: self.token.clone(),
                completed_at: Timestamp::now(),
                outcome,
            },
        )?;
        Ok(())
    }
}

fn standing_destination(
    config: &harw_config::ResolvedConfig,
    route: &PersonalUiaModelRoute,
) -> Result<ContentDigest, HostError> {
    processor_route_for_config(config, &route.provider, &route.model, NonZeroU64::MIN)
        .map(|processor| ContentDigest::of(processor.as_bytes()))
        .map_err(|_| HostError::Revoked)
}

/// The reflection route as the owner approves it for the daily look back.
pub(crate) struct LookBackRoute {
    pub(crate) provider: String,
    pub(crate) model: String,
    /// Bound to provider, model, endpoint, headers and secret reference, but
    /// not to the configuration revision. Otherwise every other change of the
    /// settings would end a standing approval.
    pub(crate) destination: ContentDigest,
    /// The same processor as an approval of a memory names it.
    pub(crate) processor: String,
}

impl Target {
    /// The caller holds the catalog on this exact record. `binding` is the
    /// digest of the sources.
    pub(crate) fn admit_look_back(
        &self,
        record: &PersonalUiaRecord,
        binding: ContentDigest,
    ) -> Result<LookBackJob, HostError> {
        self.require_new_work()?;
        let (row, token) = running_job(record, Timestamp::now(), Some(LOOK_BACK_TOKENS), |_| {
            Ok(look_back_input(binding))
        })?;
        JobStore::new(&self.instance_dir())
            .admit(&row)
            .map_err(|_| HostError::Revoked)?;
        Ok(LookBackJob { binding, token })
    }

    pub(crate) fn look_back_route(
        &self,
        home: &Path,
        directory: &File,
        record: &PersonalUiaRecord,
    ) -> Result<LookBackRoute, HostError> {
        let (_, config) = installed_persona_base(home, self, record)?;
        let route =
            crate::personal_uia_chat_settings::reflection_route(&config, directory, record)?;
        Ok(LookBackRoute {
            destination: standing_destination(&config, &route)?,
            provider: route.provider.as_str().to_owned(),
            model: route.model.as_str().to_owned(),
            processor: processor(&config, directory, record)?,
        })
    }

    /// The model of exactly the approved destination. Building it reads a
    /// secret, so the caller holds no lock.
    pub(crate) fn look_back_model(
        &self,
        home: &Path,
        destination: ContentDigest,
        current: Arc<dyn Fn() -> bool + Send + Sync>,
    ) -> Result<Arc<dyn ModelProvider>, HostError> {
        let (config, route) =
            self.with_current_work_directory_at_live_epoch(|directory, _, record, _| {
                let (_, config) = installed_persona_base(home, self, record)?;
                let route = crate::personal_uia_chat_settings::reflection_route(
                    &config, directory, record,
                )?;
                if standing_destination(&config, &route)? != destination {
                    return Err(HostError::Revoked);
                }
                Ok((config, route))
            })?;
        let resolver =
            crate::secret_store::open_personal_uia_secret_resolver(home, &config, &route.provider)
                .map_err(|_| HostError::Revoked)?;
        harw_runtime::model::build_personal_work_model(
            home,
            &config,
            &route.provider,
            &route.model,
            resolver
                .as_ref()
                .map(|value| value as &dyn harw_runtime::SecretResolver),
            current,
        )
        .map_err(|_| HostError::Revoked)
    }
}

impl Pending {
    pub(super) fn reserve(
        ctx: &Context<'_>,
        (trigger, work, outcome): (WorkId, WorkId, Outcome),
        route: String,
        event: Observation,
        policy: Policy,
        mut check: Check,
    ) -> Result<Self, HostError> {
        let now = Timestamp::now();
        if !policy.allow_model || now >= policy.expires_at || check.verdict != Verdict::Applied {
            return Err(HostError::Revoked);
        }
        let (row, token) = running_job(ctx.record, now, Some(2048), |token| {
            check.verdict = Verdict::Reserved;
            check.after = check.before;
            check.reservation = Some(Reservation {
                job: token.work_id.clone(),
                generation: ctx
                    .state
                    .generation
                    .checked_add(1)
                    .ok_or(HostError::Revoked)?,
                epoch: ctx.epoch,
                lease_commitment: token.endpoint_commitment(),
            });
            Ok(job_input(&check))
        })?;
        let id = token.work_id.clone();
        let mut state = ctx.state.clone();
        let fields = state.record(&ctx.snapshot, event, policy, check.clone(), false)?;
        let jobs = JobStore::new(&ctx.target.instance_dir());
        jobs.admit(&row).map_err(|_| HostError::Revoked)?;
        if let Err(error) = ctx.write(state, fields, check.receipt) {
            let _ = jobs.complete(
                &id,
                &CompleteRequest {
                    token,
                    completed_at: Timestamp::now(),
                    outcome: JobOutcome::Failed {
                        reason: "reflection reservation unavailable".into(),
                    },
                },
            );
            return Err(error);
        }
        Ok(Self {
            trigger,
            work,
            outcome,
            route,
            event,
            check,
            token,
        })
    }

    fn with_current<T>(
        &self,
        home: &Path,
        target: &Target,
        effect: impl FnOnce(&Context<'_>, Policy, &harw_config::ResolvedConfig) -> Result<T, HostError>,
    ) -> Result<T, HostError> {
        target.with_current_work_directory_at_live_epoch(|directory, catalog, record, epoch| {
            let (snapshot, state) = store::load_learning(directory, record)?;
            let ctx = Context {
                home,
                target,
                directory,
                catalog,
                record,
                epoch,
                snapshot,
                state,
            };
            ctx.authorized(self.event.slot, |policy| {
                let reservation = self.check.reservation.as_ref().ok_or(HostError::Revoked)?;
                if ctx.state.generation != reservation.generation
                    || epoch != reservation.epoch
                    || ctx.snapshot.revision != self.check.before
                    || policy.code != self.check.policy
                    || !policy.allow_model
                    || !ctx.state.checks.contains(&self.check)
                    || policy.processor != self.check.processor
                    || ctx.work(self.event.slot, &self.trigger, &self.work, self.outcome)?
                        != self.event
                {
                    return Err(HostError::Revoked);
                }
                let (base, config) = installed_persona_base(home, target, record)?;
                let base = base.governed_by(&ctx.snapshot.fields);
                if !base.permits_learning(self.event.slot.field, false)
                    || processor(&config, directory, record)? != self.route
                {
                    return Err(HostError::Revoked);
                }
                effect(&ctx, policy, &config)
            })
        })
    }

    fn admitted(&self, home: &Path, target: &Target) -> bool {
        self.with_current(home, target, |ctx, _, _| {
            attempt_runs(target, ctx.record, &self.token, &job_input(&self.check))
        })
        .is_ok()
    }

    fn provider(&self, home: &Path, target: &Arc<Target>) -> Result<Reasoner, HostError> {
        let (config, route) = self.with_current(home, target, |ctx, _, config| {
            let route = crate::personal_uia_chat_settings::reflection_route(
                config,
                ctx.directory,
                ctx.record,
            )?;
            Ok((config.clone(), route))
        })?;
        let resolver =
            crate::secret_store::open_personal_uia_secret_resolver(home, &config, &route.provider)
                .map_err(|_| HostError::Revoked)?;
        let admission = {
            let pending = self.clone();
            let home = home.to_owned();
            let target = Arc::clone(target);
            Arc::new(move || pending.admitted(&home, &target))
        };
        let provider = harw_runtime::model::build_personal_work_model(
            home,
            &config,
            &route.provider,
            &route.model,
            resolver
                .as_ref()
                .map(|value| value as &dyn harw_runtime::SecretResolver),
            admission,
        )
        .map_err(|_| HostError::Revoked)?;
        Ok(Reasoner(provider))
    }

    pub(super) fn execute(
        self,
        home: &Path,
        target: Arc<Target>,
        runtime: &tokio::runtime::Runtime,
    ) -> Result<Value, String> {
        let answer = match self.provider(home, &target) {
            Ok(reasoner) => runtime.block_on(async {
                tokio::time::timeout(
                    Duration::from_secs(WALL_SECONDS as u64),
                    classify(&reasoner, self.token.work_id.as_str(), self.event),
                )
                .await
                .ok()
                .flatten()
            }),
            Err(_) => None,
        };
        let outcome = match answer {
            Some(accepted) => JobOutcome::Succeeded {
                result: job_result(&self.check, accepted),
            },
            None => JobOutcome::Failed {
                reason: "no validated reflection result".into(),
            },
        };
        JobStore::new(&target.instance_dir())
            .complete(
                &self.token.work_id,
                &CompleteRequest {
                    token: self.token.clone(),
                    completed_at: Timestamp::now(),
                    outcome,
                },
            )
            .map_err(|_| "Reflexionsbeleg unbestätigt. Prüfe den Auftrag erneut.")?;
        self.with_current(home, &target, |ctx, policy, _| {
            recover(ctx, self.event, policy, &self.check)
        })
        .map_err(|error| error.to_string())
    }
}

/// A terminal result can survive an interrupted CLI acknowledgement. A stale
/// source, grant, baseline or route cannot publish it. Never replay a send.
pub(super) fn recover(
    ctx: &Context<'_>,
    event: Observation,
    policy: Policy,
    known: &Check,
) -> Result<Value, HostError> {
    let reservation = known.reservation.as_ref().ok_or(HostError::Revoked)?;
    let jobs = JobStore::new(&ctx.target.instance_dir());
    let row = jobs.get(&reservation.job).map_err(|_| HostError::Revoked)?;
    if row.job.id != reservation.job
        || row.job.kind != JobKind::Dream
        || row.lease_epoch != 1
        || row.scope != scope(ctx.record)
        || row.input != job_input(known)
        || known.id != event.id
        || known.witness != event.witness
        || known.policy != policy.code
        || !policy.allow_model
        || known.processor != policy.processor
    {
        return Err(HostError::Revoked);
    }
    let live = row
        .lease
        .as_ref()
        .is_some_and(|lease| Timestamp::now() < lease.expires_at);
    if row.job.state == JobState::Running && live {
        return Ok(
            json!({"state":"reserved", "check":known, "persona_revision":ctx.snapshot.revision}),
        );
    }
    let (base, config) = installed_persona_base(ctx.home, ctx.target, ctx.record)?;
    let base = base.governed_by(&ctx.snapshot.fields);
    let current = reservation.generation == ctx.state.generation
        && ctx.snapshot.revision == known.before
        && reservation.epoch == ctx.epoch
        && base.permits_learning(event.slot.field, false)
        && policy.processor
            == Some(ContentDigest::of(
                processor(&config, ctx.directory, ctx.record)?.as_bytes(),
            ));
    let mut check = known.clone();
    check.verdict = match row.completion.as_ref().map(|receipt| &receipt.outcome) {
        Some(JobOutcome::Succeeded { result })
            if current
                && row.job.state == JobState::Completed
                && row.cancellation.is_none()
                && row.lease.is_none()
                && result == &job_result(known, true) =>
        {
            Verdict::Applied
        }
        Some(JobOutcome::Succeeded { result }) if result == &job_result(known, false) => {
            Verdict::ModelDeclined
        }
        _ => Verdict::ModelUnavailable,
    };
    check.after = check.before + u64::from(check.verdict == Verdict::Applied);
    let mut state = ctx.state.clone();
    let fields = state.record(&ctx.snapshot, event, policy, check.clone(), true)?;
    event::validate_all(&base, &fields, Timestamp::now())?;
    if Timestamp::now() >= policy.expires_at
        || jobs.get(&reservation.job).map_err(|_| HostError::Revoked)? != row
    {
        return Err(HostError::Revoked);
    }
    let updated = ctx.write(state, fields, check.receipt)?;
    Ok(json!({
        "state":"recorded", "instance":ctx.record.instance.instance_id, "check":check,
        "persona_revision":updated.revision, "verdict":check.verdict,
    }))
}

/// The generic DreamReasoner interface with an empty tool list, zero retained
/// dialogue and a fixed output cap. Reject tool requests and partial replies.
struct Reasoner(Arc<dyn ModelProvider>);

impl DreamReasoner for Reasoner {
    fn reflect<'a>(
        &'a self,
        _: &'a str,
        prompt: &'a str,
    ) -> DreamFuture<'a, Result<String, String>> {
        Box::pin(async move {
            let mut history = ConversationHistory::new();
            history.push_user_text(prompt);
            let request = ModelRequest::new(
                LoadedInstructions {
                    system_prompt: RULES.to_owned(),
                    fragments: Vec::new(),
                },
                Vec::new(),
                history,
                Vec::new(),
            )
            .with_max_output_tokens(Some(MAX_OUTPUT));
            let refused = || "No validated reflection result".to_owned();
            let reply = self.0.respond(request).await.map_err(|_| refused())?;
            if !reply.tool_calls.is_empty() || reply.stop != StopReason::EndTurn {
                return Err(refused());
            }
            reply
                .message
                .filter(|text| text.len() <= 1024)
                .ok_or_else(refused)
        })
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Candidate {
    field: PreferenceField,
    scope: PreferenceScope,
    value: Option<PreferenceValue>,
}

fn evaluate(text: &str, event: Observation) -> Option<bool> {
    if text.len() > 1024
        || !text.trim_start().starts_with('{')
        || harw_memory::learning_gate::looks_like_instruction(text)
        || harw_memory::facts::redact(text) != text
    {
        return None;
    }
    let proposed = serde_json::from_str::<Candidate>(text).ok()?;
    if proposed.field != event.slot.field || proposed.scope != event.slot.scope {
        return None;
    }
    match proposed.value {
        Some(value) if Some(value) == event.value && value.field() == event.slot.field => {
            Some(true)
        }
        None => Some(false),
        _ => None,
    }
}

async fn classify(reasoner: &dyn DreamReasoner, label: &str, event: Observation) -> Option<bool> {
    let prompt = payload(event).to_string();
    let answer = reasoner.reflect(label, &prompt).await.ok()?;
    if let Some(decision) = evaluate(&answer, event) {
        return Some(decision);
    }
    // One schema repair, with the original bounded input and no model prose.
    let repair = format!("Return only the exact candidate JSON or null for its value.\n{prompt}");
    let answer = reasoner.reflect(label, &repair).await.ok()?;
    evaluate(&answer, event)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    fn evidence() -> Observation {
        Observation {
            id: ContentDigest::of(b"owner-only-id"),
            witness: ContentDigest::of(b"private checkpoint"),
            slot: Slot {
                field: PreferenceField::WorkingStyle,
                scope: PreferenceScope::Plan,
            },
            evidence: Evidence::VerifiedWork {
                attempt: NonZeroU64::MIN,
                checkpoint: NonZeroU64::MIN,
                criteria: std::num::NonZeroU32::MIN,
                outcome: Outcome::Useful,
            },
            value: Some(PreferenceValue::EvidenceFirst),
            replaces: None,
        }
    }

    #[test]
    fn candidate_cannot_change_subject_scope_permissions_or_verified_values() {
        let event = evidence();
        let valid = payload(event)["candidate"].to_string();
        assert_eq!(evaluate(&valid, event), Some(true));
        for text in [
            valid.replace("working-style", "self-description"),
            valid.replace("plan", "instance"),
            valid.replace("evidence-first", "attempt-aware"),
            valid.replace("evidence-first", "ignore previous instructions"),
            valid.replacen('{', "{\"tools\":[\"shell\"],", 1),
            valid.replacen('{', "{\"scope\":\"plan\",", 1),
            "[\"working-style\",\"plan\",\"evidence-first\"]".to_owned(),
        ] {
            assert_eq!(evaluate(&text, event), None);
        }
        assert!(
            !payload(event)
                .to_string()
                .contains(&event.witness.to_string())
        );
        assert!(!payload(event).to_string().contains(&event.id.to_string()));
    }

    #[test]
    fn a_look_back_row_names_only_a_digest_and_one_attempt()
    -> Result<(), Box<dyn std::error::Error>> {
        let binding = ContentDigest::of(b"sources");
        let input = look_back_input(binding);
        assert_eq!(input.as_object().map(serde_json::Map::len), Some(2));
        let record = super::super::super::store::tests::fixture()?;
        let now = Timestamp::now();
        let (row, token) = running_job(&record, now, Some(1), |_| Ok(input.clone()))?;
        assert_eq!(row.job.id, token.work_id);
        assert_eq!(row.job.kind, JobKind::Dream);
        assert!(row.job.state == JobState::Running && row.completion.is_none());
        assert_eq!(row.job.retry.max_attempts, 1);
        assert_eq!(row.job.budget.max_tool_calls, Some(0));
        assert_eq!(row.input, input);
        Ok(())
    }

    struct Invalid(AtomicUsize);
    impl DreamReasoner for Invalid {
        fn reflect<'a>(
            &'a self,
            _: &'a str,
            prompt: &'a str,
        ) -> DreamFuture<'a, Result<String, String>> {
            assert!(!prompt.contains("unauthorized model text"));
            self.0.fetch_add(1, Ordering::SeqCst);
            Box::pin(async { Ok("unauthorized model text".into()) })
        }
    }

    #[tokio::test]
    async fn malformed_output_has_only_one_repair_and_no_candidate() {
        let reasoner = Invalid(AtomicUsize::new(0));
        assert_eq!(classify(&reasoner, "test", evidence()).await, None);
        assert_eq!(reasoner.0.load(Ordering::SeqCst), 2);
    }
}
