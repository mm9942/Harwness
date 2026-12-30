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
        policy.valid().then_some(policy)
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

    /// The actual decision surface must present and bind this exact policy.
    pub fn notice(&self) -> Option<String> {
        if !self.valid() { return None; }
        Some(format!(
            "Allow up to {} local command-evidence encodings for job {}, attempt {}, epoch {}, unchanged scope {}, target {}, Goal revisions {} through {}, Plan revision {}. Agent {}, release {}, partition {}. At most {} ms per invocation, {} ms total, {} journal observations and {} source bytes per invocation; expires {}. No additional tools, learning, delegation or authorization of a result.",
            self.max_calls,self.work,self.attempt,self.epoch,self.scope_commitment,self.target_commitment,
            self.from_goal_revision,self.through_goal_revision,self.plan_revision,self.asset,self.release,
            self.partition,self.max_millis_each,self.max_total_millis,self.max_observations,
            self.max_source_bytes,self.expires_at,
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{TestError,TestResult,ctx};
    use serde_json::json;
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
            max_source_bytes: 4096, expires_at,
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
