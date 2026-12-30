//! Shared wire vocabulary for a separately approved hosted WorkDriver
//! observation. These values describe a request, never authenticate a human,
//! authorize an execution, reserve a resource or create a lease.
use crate::ContentDigest;
use serde::Deserialize;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize)]
pub enum ReviewPurpose {
    #[serde(rename = "review_command_history_v1")]
    ReviewCommandHistoryV1,
    #[serde(rename = "encode_command_evidence_v1")]
    EncodeCommandEvidenceV1,
    #[serde(rename = "encode_goal_history_v1")]
    EncodeGoalHistoryV1,
    #[serde(rename = "encode_plan_history_v1")]
    EncodePlanHistoryV1,
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HostedReview {
    pub purpose: ReviewPurpose,
    pub asset: ContentDigest,
    pub release: ContentDigest,
    pub through_revision: u64,
    /// Each encoder requires a separately selected execution partition.
    /// Omission is legacy history; explicit null is not omission.
    #[serde(default, deserialize_with = "present_partition")]
    pub partition: Option<ContentDigest>,
}

fn present_partition<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Option<ContentDigest>, D::Error> {
    ContentDigest::deserialize(d).map(Some)
}

impl HostedReview {
    #[must_use]
    pub fn valid(&self) -> bool {
        (2..=129).contains(&self.through_revision)
            && self.asset.as_bytes() != &[0;32]
            && self.release.as_bytes() != &[0;32]
            && match self.purpose {
                ReviewPurpose::ReviewCommandHistoryV1 => self.partition.is_none(),
                ReviewPurpose::EncodeCommandEvidenceV1 | ReviewPurpose::EncodeGoalHistoryV1
                | ReviewPurpose::EncodePlanHistoryV1 =>
                    self.partition.is_some_and(|p| p.as_bytes() != &[0;32]),
            }
    }

    /// Parse the original object, not a reconstructed list of fields.
    pub fn from_arguments(args: &serde_json::Value) -> Option<Self> {
        let review: Self = serde_json::from_value(args.get("hosted_review")?.clone()).ok()?;
        review.valid().then_some(review)
    }

    /// Common continuity bound only; this deliberately grants neither purpose.
    #[must_use]
    pub fn contains_revision(&self, revision: u64) -> bool {
        self.valid() && (2..=self.through_revision).contains(&revision)
    }

    /// Legacy history grant comparison. Command-evidence encoding can never
    /// be spent as a history/WorkAdvice review even with identical pins.
    #[must_use]
    pub fn permits(&self, asset: &[u8;32], release: &[u8;32], revision: u64) -> bool {
        self.purpose == ReviewPurpose::ReviewCommandHistoryV1
            && self.contains_revision(revision)
            && self.asset.as_bytes() == asset && self.release.as_bytes() == release
    }

    #[must_use]
    pub fn permits_encoding(&self, asset: &[u8;32], release: &[u8;32],
        partition: &[u8;32], revision: u64) -> bool {
        self.purpose == ReviewPurpose::EncodeCommandEvidenceV1
            && self.contains_revision(revision)
            && self.asset.as_bytes() == asset && self.release.as_bytes() == release
            && self.partition.is_some_and(|p| p.as_bytes() == partition)
    }

    #[must_use]
    pub fn permits_goal_history(&self,asset:&[u8;32],release:&[u8;32],partition:&[u8;32],revision:u64)->bool {
        self.purpose==ReviewPurpose::EncodeGoalHistoryV1
            && self.contains_revision(revision)
            && self.asset.as_bytes()==asset && self.release.as_bytes()==release
            && self.partition.is_some_and(|p|p.as_bytes()==partition)
    }

    #[must_use]
    pub fn permits_plan_history(&self,asset:&[u8;32],release:&[u8;32],partition:&[u8;32],revision:u64)->bool {
        self.purpose==ReviewPurpose::EncodePlanHistoryV1
            && self.contains_revision(revision)
            && self.asset.as_bytes()==asset && self.release.as_bytes()==release
            && self.partition.is_some_and(|p|p.as_bytes()==partition)
    }

    /// Preserve the original history notice byte-for-byte; the new purpose
    /// gets its own human-visible action and exact immutable pins.
    pub fn notice(&self) -> Option<String> {
        if !self.valid() { return None; }
        let Self { asset, release, through_revision: through, .. } = self;
        Some(match self.purpose {
            ReviewPurpose::ReviewCommandHistoryV1 => format!(
                "Also allow one model review of command history in this turn, job revisions 2 through {through}. Agent {asset}, model release {release}. No learning or additional actions. "),
            ReviewPurpose::EncodeCommandEvidenceV1 => {
                let partition = self.partition?;
                format!("Also allow one local model encoding of independently checked command observations, separated by Goal revision, in this turn, job revisions 2 through {through}. Agent {asset}, model release {release}, execution partition {partition}. No learning, additional actions or authorization of a result. ")
            }
            ReviewPurpose::EncodeGoalHistoryV1 => {
                let partition=self.partition?;
                format!("Also allow one local model encoding of the exact approved Goal's current sealed history in this turn, job revisions 2 through {through}. Agent {asset}, model release {release}, execution partition {partition}. No previous Goal cohort, learning, additional actions or authorization of a result. ")
            }
            ReviewPurpose::EncodePlanHistoryV1 => {
                let partition=self.partition?;
                format!("Also allow one local model encoding of the exact approved Plan's recorded history, separated by strategy epoch, in this turn, job revisions 2 through {through}. Agent {asset}, model release {release}, execution partition {partition}. No other Plan, learning, additional actions or authorization of a result. ")
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn exact_purposes_never_substitute_for_one_another() {
        let asset=ContentDigest::of(b"asset");
        let release=ContentDigest::of(b"release");
        let partition=ContentDigest::of(b"partition");
        let legacy=json!({"hosted_review":{"purpose":"review_command_history_v1",
            "asset":asset,"release":release,"through_revision":3}});
        let encoder=json!({"hosted_review":{"purpose":"encode_command_evidence_v1",
            "asset":asset,"release":release,"partition":partition,"through_revision":3}});
        let a=HostedReview::from_arguments(&legacy).unwrap();
        let b=HostedReview::from_arguments(&encoder).unwrap();
        assert!(a.permits(asset.as_bytes(),release.as_bytes(),2));
        assert!(!b.permits(asset.as_bytes(),release.as_bytes(),2));
        assert!(!a.permits_encoding(asset.as_bytes(),release.as_bytes(),partition.as_bytes(),2));
        assert!(b.permits_encoding(asset.as_bytes(),release.as_bytes(),partition.as_bytes(),2));
        assert!(!b.permits_encoding(asset.as_bytes(),release.as_bytes(),release.as_bytes(),2));
        assert!(!b.permits_encoding(asset.as_bytes(),release.as_bytes(),partition.as_bytes(),1));
        assert!(!b.permits_encoding(asset.as_bytes(),release.as_bytes(),partition.as_bytes(),4));
        assert!(a.notice().unwrap().starts_with("Also allow one model review of command history"));
        assert!(b.notice().unwrap().contains(&partition.to_string()));
    }

    #[test]
    fn goal_and_plan_reviews_have_unique_exact_pins_and_notices() {
        let asset=ContentDigest::of(b"asset");
        let release=ContentDigest::of(b"release");
        let partition=ContentDigest::of(b"partition");
        for (purpose,goal) in [("encode_goal_history_v1",true),("encode_plan_history_v1",false)] {
            let mut wire=json!({"hosted_review":{"purpose":purpose,"asset":asset,"release":release,"through_revision":3}});
            assert!(HostedReview::from_arguments(&wire).is_none());
            wire["hosted_review"]["partition"]=json!(partition);
            let grant=HostedReview::from_arguments(&wire).unwrap();
            assert_eq!(grant.permits_goal_history(asset.as_bytes(),release.as_bytes(),partition.as_bytes(),2),goal);
            assert_eq!(grant.permits_plan_history(asset.as_bytes(),release.as_bytes(),partition.as_bytes(),2),!goal);
            assert!(!grant.permits_encoding(asset.as_bytes(),release.as_bytes(),partition.as_bytes(),2));
            assert!(!grant.permits(asset.as_bytes(),release.as_bytes(),2));
            assert!(!grant.permits_goal_history(asset.as_bytes(),release.as_bytes(),asset.as_bytes(),2));
            assert!(!grant.permits_plan_history(asset.as_bytes(),release.as_bytes(),partition.as_bytes(),4));
            assert!(grant.notice().unwrap().contains(if goal {"current sealed history"} else {"strategy epoch"}));
            wire["hosted_review"]["partition"]=serde_json::Value::Null;
            assert!(HostedReview::from_arguments(&wire).is_none());
        }
    }

    #[test]
    fn explicit_null_foreign_or_missing_partition_fails_closed() {
        let asset=ContentDigest::of(b"asset");
        let release=ContentDigest::of(b"release");
        let mut wire=json!({"hosted_review":{"purpose":"encode_command_evidence_v1",
            "asset":asset,"release":release,"through_revision":3}});
        assert!(HostedReview::from_arguments(&wire).is_none());
        for v in [json!(null),json!("0".repeat(64)),json!("bad")] {
            wire["hosted_review"]["partition"]=v;
            assert!(HostedReview::from_arguments(&wire).is_none());
        }
        wire["hosted_review"]["partition"]=json!(asset);
        wire["hosted_review"]["purpose"]=json!("review_command_history_v1");
        assert!(HostedReview::from_arguments(&wire).is_none());
        wire["hosted_review"].as_object_mut().unwrap().remove("partition");
        wire["hosted_review"]["extra"]=json!(true);
        assert!(HostedReview::from_arguments(&wire).is_none());
    }
}
