use std::fs;
use std::os::unix::fs::{MetadataExt, PermissionsExt};

use harw_dod_client::paths::FINDINGS_FILE;
use harw_protocol::uia::{
    AssistantInstanceId, AssistantInstanceKey, AssistantScope, CoordinatorRef,
};
use harw_types::TenantId;
use serde_json::json;
use tempfile::TempDir;
use time::Duration;

use super::*;
use crate::test_support::{TestResult, ctx};

const FINDING: &str = "919e0f2a-e61c-4330-b937-2ff06d707dce";
const INSTANCE: &str = "0b4dac99-8300-42da-bb65-c44740a638d4";

struct TestExport {
    directory: TempDir,
    export: VerifiedFindingsExport,
    scope: DodAssignmentScope,
    now: OffsetDateTime,
}

impl TestExport {
    fn new() -> TestResult<Self> {
        let directory = tempfile::tempdir().map_err(ctx("export directory"))?;
        let uid = fs::metadata(directory.path())
            .map_err(ctx("metadata"))?
            .uid();
        let export =
            VerifiedFindingsExport::open(directory.path(), uid).map_err(ctx("pin export"))?;
        let node = |name| NodeId::try_from_str(name).map_err(ctx("node ID"));
        let scope = DodAssignmentScope {
            assistant: AssistantInstanceRef {
                key: AssistantInstanceKey {
                    scope: AssistantScope {
                        issuer: node("issuer")?,
                        issuer_key_fingerprint: [1; 32],
                        tenant: TenantId::try_from_str("tenant").map_err(ctx("tenant ID"))?,
                        user_id: "owner".to_owned(),
                    },
                    instance_id: AssistantInstanceId::parse("assistant-a")
                        .map_err(ctx("instance"))?,
                },
                coordinator: CoordinatorRef {
                    node: node("coordinator")?,
                    key_fingerprint: [2; 32],
                    epoch: NonZeroU64::MIN,
                },
            },
            source: DodAssignmentSource {
                node: node("node-a")?,
                key_fingerprint: [3; 32],
                epoch: NonZeroU64::MIN,
                export_host: HostId::try_from_str("sentinel-a").map_err(ctx("host ID"))?,
            },
            assignment_revision: NonZeroU64::MIN,
            grant_revision: NonZeroU64::MIN,
            duty: DodReadDuty::Orient,
            rule: "egress-flow".to_owned(),
        };
        Ok(Self {
            directory,
            export,
            scope,
            now: OffsetDateTime::UNIX_EPOCH + Duration::seconds(2),
        })
    }

    fn incident(&self) -> TestResult<DodIncidentRef> {
        Ok(DodIncidentRef {
            finding: FindingId::try_from_str(FINDING).map_err(ctx("finding ID"))?,
            cursor: FindingsCursor {
                instance: INSTANCE.to_owned(),
                seq: 7,
            },
            record_digest: ContentDigest::of(b"synthetic record"),
        })
    }

    fn write_rows(&self, count: usize) -> TestResult<()> {
        let row = json!({
            "schema_version": 3,
            "finding_id": FINDING,
            "host": self.scope.source.export_host.as_str(),
            "rule_id": self.scope.rule,
            "severity": "high",
            "summary": "synthetic finding",
            "observed_at": "1970-01-01T00:00:01Z",
            "instance": INSTANCE,
            "seq": 7,
            "record_digest": self.incident()?.record_digest.to_string(),
        });
        fs::write(
            self.directory.path().join(FINDINGS_FILE),
            format!("{row}\n").repeat(count),
        )
        .map_err(ctx("write findings"))
    }

    fn policy(&self) -> DodAssignmentPolicy {
        DodAssignmentPolicy::ReadOnly(DodReadAssignment {
            scope: self.scope.clone(),
            expires_at: self.now + Duration::minutes(1),
        })
    }

    fn grant(&self) -> CurrentDodReadGrant {
        CurrentDodReadGrant {
            scope: self.scope.clone(),
            export_identity: self.export.identity(),
            expires_at: self.now + Duration::seconds(30),
        }
    }
}

#[test]
fn disabled_and_wrong_scope_read_nothing() -> TestResult {
    let fixture = TestExport::new()?;
    let mut consulted = false;
    let result = DodAssignmentPolicy::default().read_incident(
        fixture.incident()?,
        &fixture.export,
        || fixture.now,
        |_| {
            consulted = true;
            Some(fixture.grant())
        },
    );
    assert!(matches!(result, Err(DodAssignmentReadError::Disabled)));
    assert!(!consulted);

    let policy = fixture.policy();
    let read = |mut grant: Option<CurrentDodReadGrant>| -> TestResult<_> {
        let mut calls = 0;
        let result = policy.read_incident(
            fixture.incident()?,
            &fixture.export,
            || fixture.now,
            |_| {
                calls += 1;
                grant.take()
            },
        );
        assert_eq!(
            calls, 1,
            "invalid authorization must be rejected before the read"
        );
        Ok(result)
    };
    assert!(matches!(read(None)?, Err(DodAssignmentReadError::Denied)));
    for mismatch in [
        "owner",
        "assistant",
        "node",
        "epoch",
        "assignment",
        "grant",
        "duty",
        "rule",
        "descriptor",
        "expiry",
    ] {
        let mut grant = fixture.grant();
        match mismatch {
            "owner" => grant.scope.assistant.key.scope.user_id = "other".to_owned(),
            "assistant" => {
                grant.scope.assistant.key.instance_id =
                    AssistantInstanceId::parse("assistant-b").map_err(ctx("other assistant"))?;
            }
            "node" => {
                grant.scope.source.node =
                    NodeId::try_from_str("node-b").map_err(ctx("other node"))?;
            }
            "epoch" => grant.scope.source.epoch = NonZeroU64::MIN.saturating_add(1),
            "assignment" => grant.scope.assignment_revision = NonZeroU64::MIN.saturating_add(1),
            "grant" => grant.scope.grant_revision = NonZeroU64::MIN.saturating_add(1),
            "duty" => grant.scope.duty = DodReadDuty::Monitor,
            "rule" => grant.scope.rule = "different-rule".to_owned(),
            "descriptor" => grant.export_identity.1 ^= 1,
            _ => grant.expires_at = fixture.now,
        }
        assert!(
            matches!(read(Some(grant))?, Err(DodAssignmentReadError::Denied)),
            "{mismatch}"
        );
    }
    Ok(())
}

#[test]
fn only_current_grant_and_exact_verified_occurrence_produce_observation() -> TestResult {
    let fixture = TestExport::new()?;
    fixture.write_rows(1)?;
    let policy = fixture.policy();
    let read = |incident| {
        policy.read_incident(
            incident,
            &fixture.export,
            || fixture.now,
            |_| Some(fixture.grant()),
        )
    };
    let result = read(fixture.incident()?).map_err(ctx("read verified row"))?;
    assert_eq!(result.severity, ImpactSeverity::High);
    assert_eq!(result.summary, "synthetic finding");
    let mut wrong = fixture.incident()?;
    wrong.record_digest = ContentDigest::of(b"another revision");
    assert!(matches!(
        read(wrong),
        Err(DodAssignmentReadError::FindingUnavailable)
    ));

    let mut checks = 0;
    let result = policy.read_incident(
        fixture.incident()?,
        &fixture.export,
        || fixture.now,
        |_| {
            checks += 1;
            (checks == 1).then(|| fixture.grant())
        },
    );
    assert!(matches!(result, Err(DodAssignmentReadError::Denied)));
    assert_eq!(checks, 2);

    fixture.write_rows(2)?;
    assert!(matches!(
        read(fixture.incident()?),
        Err(DodAssignmentReadError::FindingUnavailable)
    ));
    fs::set_permissions(
        fixture.directory.path().join(FINDINGS_FILE),
        fs::Permissions::from_mode(0o666),
    )
    .map_err(ctx("simulate untrusted export"))?;
    assert!(matches!(
        read(fixture.incident()?),
        Err(DodAssignmentReadError::ExportUnavailable)
    ));
    Ok(())
}
