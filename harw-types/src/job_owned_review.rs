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
            && [self.lease_commitment, self.scope_commitment, self.coverage_digest]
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
        if args.get("hosted_review").is_some() { return None; }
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

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    #[test]
    fn job_owned_review_rejects_hosted_or_different_attempt_scope_and_product() {
        let d = ContentDigest::of(b"fixture");
        let source = JobOwnedReviewSource {
            work: WorkId::from_str("job"), job_revision: 17, attempt: 2, epoch: 3,
            lease_commitment: d, scope_commitment: d, goal_revision: 4, plan_revision: 5,
            coverage_digest: d, observations: 0,
        };
        let request = JobOwnedReview {
            purpose: JobOwnedReviewPurpose::EncodeCommandEvidenceV1, source: source.clone(),
            asset: d, release: d, partition: d, max_millis: 100,
        };
        let wire = json!({"job_owned_review":request});
        let parsed = JobOwnedReview::from_arguments(&wire).expect("fixture declaration");
        assert!(parsed.matches_request(&source, &d, &d, &d, 25));
        assert!(!parsed.matches_request(&source, &d, &d, &d, 101));
        let other = ContentDigest::of(b"other");
        for changed in [
            JobOwnedReviewSource { job_revision: 18, ..source.clone() },
            JobOwnedReviewSource { attempt: 3, ..source.clone() },
            JobOwnedReviewSource { epoch: 4, ..source.clone() },
            JobOwnedReviewSource { scope_commitment: other, ..source.clone() },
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
    }
}
