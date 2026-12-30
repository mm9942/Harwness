//! Job-owned review request vocabulary, separate from a hosted turn.
//! A descriptor is data, never a human witness, lease, reservation, model
//! loader, approval decision or permission to perform an additional action.
use crate::{ContentDigest, WorkId};
use serde::{Deserialize, Serialize};

/// Exact source selected by the local worker at a material review boundary.
/// Identifiers and commitments stay in the host control plane, not in the
/// model input. The retained-coverage digest includes unavailable receipts.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct JobOwnedReviewSource {
    pub work: WorkId,
    pub job_revision: u64,
    pub attempt: u32,
    pub epoch: u64,
    pub lease_commitment: ContentDigest,
    pub scope_commitment: ContentDigest,
    /// Stable objective/obligations and exact admitted Plan baseline.
    /// Evidence-only Goal revisions may change without changing this pin.
    pub target_commitment: ContentDigest,
    pub goal_revision: u64,
    pub plan_revision: u64,
    pub coverage_digest: ContentDigest,
    pub observations: u16,
}

impl JobOwnedReviewSource {
    #[must_use]
    pub fn valid(&self) -> bool {
        let id = self.work.as_str().as_bytes();
        !id.is_empty() && id.len() <= 128
            && id.iter().all(|b| b.is_ascii_alphanumeric() || matches!(*b, b'-' | b'_'))
            && self.job_revision > 0 && self.attempt > 0 && self.epoch > 0
            && self.goal_revision > 0 && self.plan_revision > 0
            && self.observations <= 128
            && [self.lease_commitment, self.scope_commitment, self.target_commitment, self.coverage_digest]
                .iter().all(|d| d.as_bytes() != &[0;32])
    }
}

/// A separately selected job-owned command-evidence product. Never alias a
/// hosted turn's purpose, even when the asset and partition are the same.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum JobOwnedReviewPurpose {
    #[serde(rename = "job_owned_command_evidence_v1")]
    EncodeCommandEvidenceV1,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct JobOwnedReview {
    pub purpose: JobOwnedReviewPurpose,
    pub source: JobOwnedReviewSource,
    pub asset: ContentDigest,
    pub release: ContentDigest,
    pub partition: ContentDigest,
    /// Elapsed-time ceiling for a single local encoding; the host and linked
    /// product must independently narrow this. Not a source-read budget.
    pub max_millis: u32,
}

impl JobOwnedReview {
    #[must_use]
    pub fn valid(&self) -> bool {
        self.source.valid() && (1..=60_000).contains(&self.max_millis)
            && [self.asset, self.release, self.partition].iter().all(|d| d.as_bytes() != &[0;32])
    }

    /// Parse only the independent job-owned review proposal. A mixed hosted
    /// and job-owned proposal is ambiguous and must be refused.
    pub fn from_arguments(args: &serde_json::Value) -> Option<Self> {
        if args.get("hosted_review").is_some() || args.get("job_owned_review_policy").is_some() { return None; }
        let review: Self = serde_json::from_value(args.get("job_owned_review")?.clone()).ok()?;
        review.valid().then_some(review)
    }

    /// Exact data comparison, not approval. The caller still needs a current
    /// human witness, actual owner and lease, linked product and reservation.
    #[must_use]
    pub fn matches_request(&self, source: &JobOwnedReviewSource, asset: &ContentDigest,
        release: &ContentDigest, partition: &ContentDigest, max_millis: u32) -> bool {
        self.valid() && self.source == *source
            && self.asset == *asset && self.release == *release && self.partition == *partition
            && max_millis > 0 && max_millis <= self.max_millis
    }

    /// Human-readable review scope; not evidence that a human saw or accepted it.
    pub fn notice(&self) -> Option<String> {
        if !self.valid() { return None; }
        Some(format!(
            "Allow one local command-evidence encoding for job {}, revision {}, attempt {}, epoch {}, Goal revision {}, Plan revision {} ({} journal observations; exact coverage {}). Agent {}, release {}, execution partition {}, up to {} ms. No learning, additional tool calls, worker delegation or authorization of a result.",
            self.source.work, self.source.job_revision, self.source.attempt, self.source.epoch,
            self.source.goal_revision, self.source.plan_revision, self.source.observations,
            self.source.coverage_digest, self.asset, self.release, self.partition, self.max_millis,
        ))
    }
}

/// Optional second stage of the same reviewed direct job pipeline.
/// This never grants tools, additional source reads, a new attempt or a
/// cognitive verdict. The two compiled products and resource allowances
/// remain distinct; no legacy encoder approval implies this declaration.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct JobOwnedCognitionFollowup {
    pub asset: ContentDigest,
    pub release: ContentDigest,
    pub partition: ContentDigest,
    pub junction_spec: ContentDigest,
    pub program: ContentDigest,
    /// Exactly one bounded cognitive invocation, not the encoder budget.
    pub max_millis: u32,
    pub max_rows: u16,
}
impl JobOwnedCognitionFollowup {
    fn valid_for(&self, encoder:&JobOwnedReviewPolicy)->bool{
        (1..=60_000).contains(&self.max_millis) && (1..=512).contains(&self.max_rows)
            && self.asset!=encoder.asset && self.release!=encoder.release
            && self.partition!=encoder.partition
            && [self.asset,self.release,self.partition,self.junction_spec,self.program]
                .iter().all(|d|d.as_bytes()!=&[0;32])
    }
}
fn present_cognition_followup<'de,D:serde::Deserializer<'de>>(d:D)->Result<Option<JobOwnedCognitionFollowup>,D::Error>{
    JobOwnedCognitionFollowup::deserialize(d).map(Some)
}

/// Descriptive host-only request after successful exact encoder readback.
/// No Deserialize: it is not an additional generic tool or wire request.
/// It does not carry a permission, live witness, reservation or proof.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct JobOwnedCognitionRequest {
    pub encoder_review: JobOwnedReview,
    pub encoder_approval: ContentDigest,
    pub junction_spec: ContentDigest,
    pub program: ContentDigest,
    pub encoder_payload: ContentDigest,
    pub paired_payload: ContentDigest,
    pub asset: ContentDigest,
    pub release: ContentDigest,
    pub partition: ContentDigest,
    pub rows: u16,
    pub max_millis: u32,
}

/// A separate job-level policy declaration. It may cover multiple exact
/// material observation revisions without approving every observation
/// individually. It is not a human decision or reservation.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct JobOwnedReviewPolicy {
    pub purpose: JobOwnedReviewPurpose,
    pub work: WorkId,
    pub scope_commitment: ContentDigest,
    pub target_commitment: ContentDigest,
    pub attempt: u32,
    pub epoch: u64,
    pub from_goal_revision: u64,
    pub through_goal_revision: u64,
    pub plan_revision: u64,
    pub asset: ContentDigest,
    pub release: ContentDigest,
    pub partition: ContentDigest,
    pub max_calls: u16,
    pub max_millis_each: u32,
    pub max_total_millis: u32,
    pub max_observations: u16,
    /// Aggregate source-read allowance per invocation, to be enforced by
    /// the actual source reader before encoding (not a budget receipt).
    pub max_source_bytes: u32,
    pub expires_at: jiff::Timestamp,
    /// Absent for every legacy encoder-only review. Explicit null is invalid.
    #[serde(default,deserialize_with="present_cognition_followup",skip_serializing_if="Option::is_none")]
    pub cognition_followup:Option<JobOwnedCognitionFollowup>,
}

impl JobOwnedReviewPolicy {
    #[must_use]
    pub fn valid(&self) -> bool {
        let id = self.work.as_str().as_bytes();
        !id.is_empty() && id.len() <= 128
            && id.iter().all(|b| b.is_ascii_alphanumeric() || matches!(*b,b'-'|b'_'))
            && self.attempt > 0 && self.epoch > 0 && self.plan_revision > 0
            && self.from_goal_revision > 0
            && self.through_goal_revision.checked_sub(self.from_goal_revision).is_some_and(|delta| delta <= 128)
            && (1..=16).contains(&self.max_calls)
            && (1..=60_000).contains(&self.max_millis_each)
            && self.max_total_millis >= self.max_millis_each
            && self.max_total_millis <= u32::from(self.max_calls) * self.max_millis_each
            && self.max_observations <= 128
            && (1..=16*1024*1024).contains(&self.max_source_bytes)
            && self.cognition_followup.as_ref().is_none_or(|followup|followup.valid_for(self))
            && [self.scope_commitment,self.target_commitment,self.asset,self.release,self.partition]
                .iter().all(|digest| digest.as_bytes() != &[0;32])
    }

    /// The future trusted ingress must independently authenticate the
    /// operator and this exact policy. Never use a hosted grant as a policy.
    pub fn from_arguments(args: &serde_json::Value) -> Option<Self> {
        if args.get("hosted_review").is_some() || args.get("job_owned_review").is_some() {
            return None;
        }
        let policy: Self = serde_json::from_value(args.get("job_owned_review_policy")?.clone()).ok()?;
        // A two-stage pipeline is declared by the actual trusted compiled
        // mount, not enabled by adding a field to an agent argument.
        (policy.valid() && policy.cognition_followup.is_none()).then_some(policy)
    }

    /// Pure comparison only. A legitimate heartbeat can change job revision
    /// while this policy still describes the same stable admission/target.
    /// The individual review below still binds the exact current revision.
    #[must_use]
    pub fn permits_source(&self, source: &JobOwnedReviewSource, now: jiff::Timestamp) -> bool {
        self.valid() && source.valid() && now < self.expires_at
            && self.work == source.work && self.scope_commitment == source.scope_commitment
            && self.target_commitment == source.target_commitment
            && self.attempt == source.attempt && self.epoch == source.epoch
            && (self.from_goal_revision..=self.through_goal_revision).contains(&source.goal_revision)
            && self.plan_revision == source.plan_revision
            && source.observations <= self.max_observations
    }

    /// Builds a descriptive, exact per-source request within the declared
    /// individual ceiling. No calls/time are reserved or spent here.
    pub fn review_for_source(&self, source: &JobOwnedReviewSource, now: jiff::Timestamp,
        max_millis: u32) -> Option<JobOwnedReview> {
        if !self.permits_source(source, now) || max_millis == 0 || max_millis > self.max_millis_each {
            return None;
        }
        Some(JobOwnedReview {
            purpose: self.purpose, source: source.clone(), asset: self.asset,
            release: self.release, partition: self.partition, max_millis,
        })
    }

    /// Pure comparison for the independently reviewed follow-up. A trusted
    /// owner must additionally check the live issued claim, exact completed
    /// encoder allocation/readback, real pair, junction and resource pool.
    /// No legacy encoder-only declaration authorizes this request.
    pub fn permits_cognition_request(&self,request:&JobOwnedCognitionRequest,
        approval:ContentDigest,now:jiff::Timestamp)->bool{
        let Some(followup)=self.cognition_followup.as_ref() else{return false;};
        self.valid() && self.permits_source(&request.encoder_review.source,now)
            && request.encoder_review.valid()
            && request.encoder_review.purpose==self.purpose
            && request.encoder_review.asset==self.asset && request.encoder_review.release==self.release
            && request.encoder_review.partition==self.partition
            && request.encoder_review.max_millis<=self.max_millis_each
            && request.encoder_approval==approval
            && request.asset==followup.asset && request.release==followup.release
            && request.partition==followup.partition && request.junction_spec==followup.junction_spec
            && request.program==followup.program
            && (1..=followup.max_rows).contains(&request.rows)
            && (1..=followup.max_millis).contains(&request.max_millis)
            && request.encoder_payload!=request.paired_payload
            && [approval,request.encoder_payload,request.paired_payload].iter().all(|d|d.as_bytes()!=&[0;32])
    }

    /// The actual decision surface must present and bind this exact policy.
    pub fn notice(&self) -> Option<String> {
        if !self.valid() { return None; }
        let mut notice=format!(
            "Allow up to {} local command-evidence encodings for job {}, attempt {}, epoch {}, unchanged scope {}, target {}, Goal revisions {} through {}, Plan revision {}. Agent {}, release {}, partition {}. At most {} ms per invocation, {} ms total, {} journal observations and {} source bytes per invocation; expires {}. No additional tools, learning, delegation or authorization of a result.",
            self.max_calls,self.work,self.attempt,self.epoch,self.scope_commitment,self.target_commitment,
            self.from_goal_revision,self.through_goal_revision,self.plan_revision,self.asset,self.release,
            self.partition,self.max_millis_each,self.max_total_millis,self.max_observations,
            self.max_source_bytes,self.expires_at,
        );
        if let Some(followup)=&self.cognition_followup{
            notice.push_str(&format!(
                " Additionally allow exactly one cognitive command review only for the same claim's successfully rechecked, paired encoder result. Cognition agent {}, release {}, partition {}, junction {}, program {}. Independent ceiling {} ms and {} obligation rows; same expiry. No new source reads, tool execution, training, or effect authorization.",
                followup.asset,followup.release,followup.partition,followup.junction_spec,
                followup.program,followup.max_millis,followup.max_rows));
        }
        Some(notice)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{TestError,TestResult,ctx};
    use serde_json::json;
    #[test]
    fn cognitive_followup_requires_explicit_pinned_declaration()->TestResult{
        let d=ContentDigest::of(b"encoder");
        let p=|value:&[u8]|ContentDigest::of(value);
        let now=jiff::Timestamp::UNIX_EPOCH;
        let followup=JobOwnedCognitionFollowup{asset:p(b"cognitive owner"),release:p(b"cognitive release"),
            partition:p(b"cognitive partition"),junction_spec:p(b"junction"),program:p(b"program"),
            max_millis:250,max_rows:16};
        let legacy=JobOwnedReviewPolicy{purpose:JobOwnedReviewPurpose::EncodeCommandEvidenceV1,
            work:WorkId::from_str("job"),scope_commitment:p(b"scope"),target_commitment:p(b"target"),
            attempt:1,epoch:1,from_goal_revision:2,through_goal_revision:3,plan_revision:1,
            asset:d,release:d,partition:d,max_calls:1,max_millis_each:500,max_total_millis:500,
            max_observations:8,max_source_bytes:4096,
            expires_at:now.checked_add(jiff::SignedDuration::from_secs(30)).map_err(ctx("expiry"))?,
            cognition_followup:None};
        let source=JobOwnedReviewSource{work:legacy.work.clone(),job_revision:1,attempt:1,epoch:1,
            lease_commitment:p(b"lease"),scope_commitment:legacy.scope_commitment,target_commitment:legacy.target_commitment,
            goal_revision:2,plan_revision:1,coverage_digest:p(b"coverage"),observations:2};
        let review=legacy.review_for_source(&source,now,100).expect("synthetic exact review");
        let approval=p(b"approved");
        let request=JobOwnedCognitionRequest{encoder_review:review,encoder_approval:approval,
            junction_spec:followup.junction_spec,program:followup.program,encoder_payload:p(b"encoder payload"),
            paired_payload:p(b"paired payload"),asset:followup.asset,release:followup.release,partition:followup.partition,
            rows:8,max_millis:100};
        assert!(legacy.valid());
        assert!(!legacy.permits_cognition_request(&request,approval,now));
        let combined=JobOwnedReviewPolicy{cognition_followup:Some(followup.clone()),..legacy.clone()};
        assert!(combined.permits_cognition_request(&request,approval,now));
        assert!(!combined.permits_cognition_request(&request,p(b"other approval"),now));
        assert!(!combined.permits_cognition_request(&JobOwnedCognitionRequest{max_millis:251,..request.clone()},approval,now));
        assert!(!combined.permits_cognition_request(&JobOwnedCognitionRequest{rows:17,..request.clone()},approval,now));
        assert!(!combined.permits_cognition_request(&JobOwnedCognitionRequest{paired_payload:request.encoder_payload,..request.clone()},approval,now));
        assert!(!combined.permits_cognition_request(&JobOwnedCognitionRequest{program:p(b"wrong program"),..request},approval,now));
        assert!(!(JobOwnedReviewPolicy{cognition_followup:Some(JobOwnedCognitionFollowup{release:d,..followup}),..legacy.clone()}).valid());
        let serialized=serde_json::to_value(&legacy).map_err(ctx("legacy"))?;
        assert!(serialized.get("cognition_followup").is_none());
        let mut malformed=serialized.clone();malformed["cognition_followup"]=serde_json::Value::Null;
        assert!(serde_json::from_value::<JobOwnedReviewPolicy>(malformed).is_err());
        assert!(JobOwnedReviewPolicy::from_arguments(&json!({"job_owned_review_policy":combined})).is_none());
        assert!(combined.notice().is_some_and(|notice|notice.contains("exactly one cognitive command review")));
        Ok(())
    }

    #[test]
    fn job_policy_only_derives_exact_reviews_for_an_unchanged_target_and_attempt() -> TestResult {
        let d = ContentDigest::of(b"fixture");
        let other = ContentDigest::of(b"other");
        let now = jiff::Timestamp::UNIX_EPOCH;
        let expires_at = now.checked_add(jiff::SignedDuration::from_secs(60)).map_err(ctx("fixture time"))?;
        let policy = JobOwnedReviewPolicy {
            purpose: JobOwnedReviewPurpose::EncodeCommandEvidenceV1,
            work: WorkId::from_str("job"), scope_commitment: d, target_commitment: d,
            attempt: 1, epoch: 1, from_goal_revision: 4, through_goal_revision: 8,
            plan_revision: 2, asset: d, release: d, partition: d, max_calls: 2,
            max_millis_each: 100, max_total_millis: 150, max_observations: 8,
            cognition_followup:None,max_source_bytes: 4096, expires_at,
        };
        let mut source = JobOwnedReviewSource {
            work: policy.work.clone(), job_revision: 3, attempt: 1, epoch: 1,
            lease_commitment: d, scope_commitment: d, target_commitment: d,
            goal_revision: 4, plan_revision: 2, coverage_digest: d, observations: 0,
        };
        let first = policy.review_for_source(&source, now, 50).ok_or(TestError::Missing("first review"))?;
        source.job_revision = 19;
        source.goal_revision = 6;
        source.coverage_digest = other;
        source.observations = 2;
        let current = policy.review_for_source(&source, now, 50).ok_or(TestError::Missing("current review"))?;
        assert_ne!(first.source, current.source);
        assert!(current.matches_request(&source, &d, &d, &d, 25));
        assert!(!first.matches_request(&source, &d, &d, &d, 25));
        for changed in [
            JobOwnedReviewSource { target_commitment: other, ..source.clone() },
            JobOwnedReviewSource { scope_commitment: other, ..source.clone() },
            JobOwnedReviewSource { attempt: 2, ..source.clone() },
            JobOwnedReviewSource { epoch: 2, ..source.clone() },
            JobOwnedReviewSource { goal_revision: 9, ..source.clone() },
            JobOwnedReviewSource { plan_revision: 3, ..source.clone() },
            JobOwnedReviewSource { observations: 9, ..source.clone() },
        ] { assert!(policy.review_for_source(&changed, now, 50).is_none()); }
        assert!(policy.review_for_source(&source, expires_at, 50).is_none());
        assert!(policy.review_for_source(&source, now, 101).is_none());
        let wire = json!({"job_owned_review_policy":policy});
        assert!(JobOwnedReviewPolicy::from_arguments(&wire).is_some());
        assert!(JobOwnedReview::from_arguments(&wire).is_none());
        Ok(())
    }

    #[test]
    fn job_owned_review_rejects_hosted_or_different_attempt_scope_and_product() -> TestResult {
        let d = ContentDigest::of(b"fixture");
        let source = JobOwnedReviewSource {
            work: WorkId::from_str("job"), job_revision: 17, attempt: 2, epoch: 3,
            lease_commitment: d, scope_commitment: d, target_commitment: d,
            goal_revision: 4, plan_revision: 5,
            coverage_digest: d, observations: 0,
        };
        let request = JobOwnedReview {
            purpose: JobOwnedReviewPurpose::EncodeCommandEvidenceV1, source: source.clone(),
            asset: d, release: d, partition: d, max_millis: 100,
        };
        let wire = json!({"job_owned_review":request});
        let parsed = JobOwnedReview::from_arguments(&wire).ok_or(TestError::Missing("fixture declaration"))?;
        assert!(parsed.matches_request(&source, &d, &d, &d, 25));
        assert!(!parsed.matches_request(&source, &d, &d, &d, 101));
        let other = ContentDigest::of(b"other");
        for changed in [
            JobOwnedReviewSource { job_revision: 18, ..source.clone() },
            JobOwnedReviewSource { attempt: 3, ..source.clone() },
            JobOwnedReviewSource { epoch: 4, ..source.clone() },
            JobOwnedReviewSource { scope_commitment: other, ..source.clone() },
            JobOwnedReviewSource { target_commitment: other, ..source.clone() },
            JobOwnedReviewSource { lease_commitment: other, ..source.clone() },
            JobOwnedReviewSource { goal_revision: 6, ..source.clone() },
            JobOwnedReviewSource { plan_revision: 6, ..source.clone() },
            JobOwnedReviewSource { coverage_digest: other, ..source.clone() },
            JobOwnedReviewSource { observations: 1, ..source.clone() },
        ] {
            assert!(!parsed.matches_request(&changed, &d, &d, &d, 25));
        }
        assert!(!parsed.matches_request(&source, &d, &other, &d, 25));
        assert!(!parsed.matches_request(&source, &d, &d, &other, 25));
        assert!(crate::hosted_work_review::HostedReview::from_arguments(&wire).is_none());
        let hosted = json!({"hosted_review":{"purpose":"encode_command_evidence_v1",
            "asset":d,"release":d,"partition":d,"through_revision":17}});
        assert!(JobOwnedReview::from_arguments(&hosted).is_none());
        let mut mixed = wire.clone();
        mixed["hosted_review"] = hosted["hosted_review"].clone();
        assert!(JobOwnedReview::from_arguments(&mixed).is_none());
        let mut bad_limit = wire.clone();
        bad_limit["job_owned_review"]["max_millis"] = json!(0);
        assert!(JobOwnedReview::from_arguments(&bad_limit).is_none());
        let mut no_partition = wire.clone();
        no_partition["job_owned_review"]["partition"] = serde_json::Value::Null;
        assert!(JobOwnedReview::from_arguments(&no_partition).is_none());
        let mut unknown = wire;
        unknown["job_owned_review"]["other"] = json!(true);
        assert!(JobOwnedReview::from_arguments(&unknown).is_none());
        Ok(())
    }
}
