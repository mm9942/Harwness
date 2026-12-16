//! `/approve` — genehmigt einen wegen einer Freigabe blockierten Job.
//!
//! # Verantwortungsbereich
//! Implementiert die `approve`-Operation aus dem Interaktionsvertrag §2.3/§4.
//! Eine persönliche WorkDriver-Pause erfordert die genaue `ApprovalId` aus
//! `/review`. Gewöhnliche Jobs behalten ihre bisherige `WorkId`.
//! Exponiert **nur** einen Command `/approve <WorkId|ApprovalId> [note]` mit
//! `channel_parity`-Sichtbarkeit — **kein** `ModelTool`. Das laufende Modell
//! darf eine Genehmigungsentscheidung nicht selbst treffen, aus demselben
//! Grund, aus dem `/mode` kein `ModelTool` bekommt (siehe dessen Moduldoku):
//! ein Modell, das seine eigene gesperrte Aktion freigeben könnte, hätte eine
//! Bitte statt einer Grenze vor sich.
//!
//! # Freigabe und Notiz
//! [`harw_session_store::JobStore::unblock_reviewed`] prüft den pausierten
//! Schritt beim Übergang von `Blocked` zu `Ready`. Der persönliche Pfad prüft
//! zuvor die Identität des lokalen Operators und den ursprünglichen Workspace.
//! Das [`harw_session_store::JobApproval`]-Sidecar behält seine bestehende
//! Kennung `local-command` sowie die optionale Freitextnotiz.
//!
//! # Freitext statt `--note`-Flag
//! Das `#[derive(FromRawArgs)]`-Makro (`harw-macros`) kennt keine
//! `--flag=value`-Syntax — nur `first`/`nth`/`join`/`join_from`/`required`
//! auf dem Token-Slice. `note` ist deshalb der gesamte Rest der Zeile nach der
//! `WorkId` oder `ApprovalId` (`#[raw(join_from = 1)]`).

use harw_macros::operation;
use harw_operations::{OpContext, OpError, OpOutput};
use harw_session_store::JobStore;
use harw_types::{ApprovalActor, WorkId};
use std::sync::Arc;

/// Eingabe-Argumente für die `approve`-Operation.
#[derive(Default, serde::Deserialize, harw_macros::FromRawArgs)]
pub struct ApproveArgs {
    /// `WorkId` oder die vollständige `ApprovalId` der persönlichen Pause.
    #[serde(default)]
    #[raw(first)]
    pub work_id: Option<String>,
    /// Optionaler Freitext (siehe Moduldoku, „Freitext statt `--note`-Flag").
    #[serde(default)]
    #[raw(join_from = 1)]
    pub note: Option<String>,
}

#[operation(
    name = "approve",
    summary = "Gibt einen blockierten Job mit WorkId oder persönlicher ApprovalId aus /review frei.",
    domain = "execution",
    permission = "operator",
    command(path = "/approve", visibility = "channel_parity", busy = "immediate")
)]
async fn approve(ctx: &OpContext, args: ApproveArgs) -> Result<OpOutput, OpError> {
    let Some(work_id) = args.work_id.as_deref() else {
        return Err(OpError::InvalidArguments(
            "work_id ist erforderlich".to_owned(),
        ));
    };
    let store = ctx
        .service::<Arc<JobStore>>()
        .ok_or_else(|| OpError::NotAvailable("durable job store is not configured".to_owned()))?;

    let note = args
        .note
        .as_deref()
        .map(str::trim)
        .filter(|n| !n.is_empty())
        .map(str::to_owned);
    // '@' is outside the store's WorkId alphabet. Never reinterpret free text
    // as a selector, or use the latest pause to fill a missing identifier.
    let (work_id, approval_id) = match work_id.split_once('@') {
        Some((id, _)) => (id, Some(work_id)),
        None => (work_id, None),
    };
    let work_id_typed = WorkId::from_str(work_id);
    // H12: ein fremder Job wird wie ein unbekannter behandelt.
    let event = crate::job_tenant::ensure_job_visible(ctx, store, &work_id_typed)
        .and_then(|()| {
            if let Some(expected) = approval_id {
                let record = store.get(&work_id_typed)?;
                if !crate::review::owned_pause(ctx, store, &record)?
                    .is_some_and(|pause| pause.approval_id == expected)
                {
                    return Err(harw_session_store::SessionStoreError::JobApprovalMismatch {
                        work_id: work_id_typed.clone(),
                    });
                }
            } else if work_id
                .strip_prefix("work-driver-")
                .is_some_and(|suffix| suffix.parse::<harw_types::ContentDigest>().is_ok())
            {
                // A direct Goal or Plan has no launch pin. Validate its typed
                // input and checkpoint before the store checks the absence
                // of all personal markers again under the mutation lock.
                let record = store.get(&work_id_typed)?;
                if crate::work_driver::is_work_driver_job(&record)
                    && !crate::work_driver::has_admitted_launch(&record)
                    && !store.has_work_driver_launch_metadata(&work_id_typed)?
                    && (crate::work_driver::WorkDriverRunInput::from_job(&record).is_err()
                        || crate::work_driver::read_state_sidecar(store, &work_id_typed).is_err())
                {
                    return Err(harw_session_store::SessionStoreError::JobApprovalMismatch {
                        work_id: work_id_typed.clone(),
                    });
                }
            }
            store.unblock_reviewed(
                &work_id_typed,
                approval_id,
                jiff::Timestamp::now(),
                ApprovalActor::Operator {
                    id: "local-command".to_owned(),
                },
                note.clone(),
            )
        })
        .map_err(|error| {
            OpError::Execution(format!(
                "could not approve (unblock) job `{work_id}`: {error}"
            ))
        })?;

    let mut text = format!(
        "Approved {} (now {:?}, revision {}).",
        event.work_id, event.state, event.revision
    );
    if let Some(note) = note {
        text.push_str(&format!("\nNote: {note}"));
    }
    Ok(OpOutput::from(text))
}

#[cfg(test)]
mod tests {
    use super::{ApproveArgs, approve};
    use crate::test_support::{TestError, TestResult, ctx};
    use crate::testutil::toks;
    use harw_authority::{
        Permission, PermissionSet, SandboxSpec, WorkspaceRegistration, WorkspaceRegistry,
    };
    use harw_job_runtime::JobScope;
    use harw_job_runtime::{Budget, Job, JobKind, JobState, RetryPolicy, StoredJob};
    use harw_operations::{FromRawArgs, OpContext, OpError, context::ServiceMap};
    use harw_session_store::JobStore;
    use harw_types::{ApprovalActor, SessionId, TenantId, TurnId, WorkId, WorkspaceId};
    use jiff::{SignedDuration, Timestamp};
    use std::sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    };

    fn make_test_ctx(
        with_store: bool,
    ) -> TestResult<(OpContext, std::path::PathBuf, Option<Arc<JobStore>>)> {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let id = COUNTER.fetch_add(1, Ordering::Relaxed);
        let root =
            std::env::temp_dir().join(format!("harw-approve-test-{}-{id}", std::process::id()));
        std::fs::create_dir_all(root.join("ws")).map_err(ctx("create test workspace"))?;
        let registry = WorkspaceRegistry::build(
            &root,
            [WorkspaceRegistration {
                tenant: TenantId::from_str("test-tenant"),
                workspace: WorkspaceId::from_str("ws"),
                root: std::path::PathBuf::from("ws"),
            }],
        )
        .map_err(ctx("build workspace registry"))?;
        let binding = registry
            .resolve(
                &TenantId::from_str("test-tenant"),
                &WorkspaceId::from_str("ws"),
            )
            .map_err(ctx("resolve workspace binding"))?;
        let sandbox = SandboxSpec::from_resolved(
            binding,
            PermissionSet::from_policy([Permission::ReadWorkspace]),
        );
        let store = with_store.then(|| Arc::new(JobStore::new(&root.join("jobs"))));
        let mut services = ServiceMap::new();
        if let Some(store) = &store {
            services.insert(Arc::clone(store));
        }
        Ok((
            OpContext::new(SessionId::new(), TurnId::new(), sandbox, services),
            root,
            store,
        ))
    }

    fn blocked_job(id: &str) -> StoredJob {
        let now = Timestamp::now();
        let mut job = Job::new(
            WorkId::from_str(id),
            JobKind::Worker,
            Budget::unbounded(),
            RetryPolicy {
                max_attempts: 2,
                base_delay: SignedDuration::from_secs(1),
                factor: 2.0,
                max_delay: SignedDuration::from_secs(10),
                jitter: 0.0,
            },
            now,
        );
        job.state = JobState::Blocked;
        StoredJob {
            job,
            scope: JobScope::new(
                TenantId::from_str("test-tenant"),
                WorkspaceId::from_str("ws"),
                ApprovalActor::Operator {
                    id: "test-operator".to_owned(),
                },
            ),
            input: serde_json::json!({"task": "approve me"}),
            submitted_at: now,
            not_before: now,
            lease: None,
            lease_epoch: 0,
            completion: None,
            cancellation: None,
            revision: 0,
            trace: None,
        }
    }

    #[test]
    fn test_approve_args_from_raw_args_splits_work_id_and_note() -> TestResult {
        let args = ApproveArgs::from_raw_args(&toks(&["work-1", "looks", "fine"]))
            .map_err(ctx("ApproveArgs::from_raw_args"))?;
        assert_eq!(args.work_id.as_deref(), Some("work-1"));
        assert_eq!(args.note.as_deref(), Some("looks fine"));
        Ok(())
    }

    #[tokio::test]
    async fn approve_without_work_id_returns_invalid_arguments() -> TestResult {
        let (ctx, root, _) = make_test_ctx(false)?;
        let result = approve(&ctx, ApproveArgs::default()).await;
        std::fs::remove_dir_all(root).map_err(crate::test_support::ctx("remove test workspace"))?;

        match result {
            Err(OpError::InvalidArguments(message)) => assert!(message.contains("work_id")),
            other => {
                return Err(TestError::Unexpected(format!(
                    "expected InvalidArguments, got: {other:?}"
                )));
            }
        }
        Ok(())
    }

    #[tokio::test]
    async fn approve_without_job_store_returns_not_available() -> TestResult {
        let (ctx, root, _) = make_test_ctx(false)?;
        let result = approve(
            &ctx,
            ApproveArgs {
                work_id: Some("work-missing-store".to_owned()),
                note: None,
            },
        )
        .await;
        std::fs::remove_dir_all(root).map_err(crate::test_support::ctx("remove test workspace"))?;

        match result {
            Err(OpError::NotAvailable(message)) => assert!(message.contains("job store")),
            other => {
                return Err(TestError::Unexpected(format!(
                    "expected NotAvailable, got: {other:?}"
                )));
            }
        }
        Ok(())
    }

    #[tokio::test]
    async fn approve_unblocks_a_blocked_job_and_reports_ready_state() -> TestResult {
        let (ctx, root, store) = make_test_ctx(true)?;
        let store = store.ok_or(TestError::Missing("test context includes job store"))?;
        let work_id = WorkId::from_str("work-approve");
        store
            .admit(&blocked_job(work_id.as_str()))
            .map_err(crate::test_support::ctx("admit blocked job"))?;

        let wrong = approve(
            &ctx,
            ApproveArgs {
                work_id: Some(format!("{work_id}@wrong")),
                note: None,
            },
        )
        .await;
        assert!(wrong.is_err());
        assert!(
            store
                .get_approval(&work_id)
                .map_err(crate::test_support::ctx("ordinary job remains blocked"))?
                .is_none()
        );

        let output = approve(
            &ctx,
            ApproveArgs {
                work_id: Some(work_id.as_str().to_owned()),
                note: Some("reviewed, fine".to_owned()),
            },
        )
        .await
        .map_err(crate::test_support::ctx("approve unblocks the job"))?;
        let persisted = store
            .get(&work_id)
            .map_err(crate::test_support::ctx("read unblocked job"))?;
        let approval = store
            .get_approval(&work_id)
            .map_err(crate::test_support::ctx("read approval sidecar"))?
            .ok_or(TestError::Missing("approval was recorded"))?;
        std::fs::remove_dir_all(root).map_err(crate::test_support::ctx("remove test workspace"))?;

        assert_eq!(persisted.job.state, JobState::Ready);
        assert!(output.text.contains(work_id.as_str()));
        assert!(output.text.contains("reviewed, fine"));
        assert_eq!(approval.note.as_deref(), Some("reviewed, fine"));
        assert_eq!(approval.revision, persisted.revision);
        assert!(matches!(
            approval.approved_by,
            ApprovalActor::Operator { ref id } if id == "local-command"
        ));
        Ok(())
    }

    #[tokio::test]
    async fn approve_fails_for_a_job_that_is_not_blocked() -> TestResult {
        let (ctx, root, store) = make_test_ctx(true)?;
        let store = store.ok_or(TestError::Missing("test context includes job store"))?;
        let work_id = WorkId::from_str("work-not-blocked");
        let mut job = blocked_job(work_id.as_str());
        job.job.state = JobState::Ready;
        store
            .admit(&job)
            .map_err(crate::test_support::ctx("admit ready job"))?;

        let result = approve(
            &ctx,
            ApproveArgs {
                work_id: Some(work_id.as_str().to_owned()),
                note: None,
            },
        )
        .await;
        std::fs::remove_dir_all(root).map_err(crate::test_support::ctx("remove test workspace"))?;

        assert!(matches!(result, Err(OpError::Execution(_))));
        Ok(())
    }

    // H12: Mandanten-Filter (unscoped sieht alles, scoped nur den eigenen
    // Mandanten, fremde Jobs verhalten sich wie unbekannte).
    #[tokio::test]
    async fn approve_unscoped_caller_reaches_every_tenant() -> TestResult {
        use crate::job_tenant::fixtures::{JOB_B, context, state_of, two_tenants};
        let jobs = two_tenants(JobState::Blocked)?;
        let op_ctx = context(&jobs, None)?;
        let output = approve(
            &op_ctx,
            ApproveArgs {
                work_id: Some(JOB_B.to_owned()),
                note: None,
            },
        )
        .await
        .map_err(ctx("approve foreign job without scope"))?;
        assert!(output.text.contains(JOB_B), "{}", output.text);
        assert_eq!(state_of(&jobs, JOB_B)?, JobState::Ready);
        Ok(())
    }

    #[tokio::test]
    async fn approve_scoped_caller_reaches_own_tenant() -> TestResult {
        use crate::job_tenant::fixtures::{JOB_A, TENANT_A, context, state_of, two_tenants};
        let jobs = two_tenants(JobState::Blocked)?;
        let op_ctx = context(&jobs, Some(TENANT_A))?;
        let output = approve(
            &op_ctx,
            ApproveArgs {
                work_id: Some(JOB_A.to_owned()),
                note: None,
            },
        )
        .await
        .map_err(ctx("approve own job"))?;
        assert!(output.text.contains(JOB_A), "{}", output.text);
        assert_eq!(state_of(&jobs, JOB_A)?, JobState::Ready);
        Ok(())
    }

    #[tokio::test]
    async fn approve_scoped_caller_foreign_job_is_hidden_like_missing() -> TestResult {
        use crate::job_tenant::fixtures::{
            JOB_B, MISSING, TENANT_A, assert_hidden_like_missing, context, state_of, two_tenants,
        };
        let jobs = two_tenants(JobState::Blocked)?;
        let op_ctx = context(&jobs, Some(TENANT_A))?;
        let foreign = approve(
            &op_ctx,
            ApproveArgs {
                work_id: Some(JOB_B.to_owned()),
                note: None,
            },
        )
        .await;
        let missing = approve(
            &op_ctx,
            ApproveArgs {
                work_id: Some(MISSING.to_owned()),
                note: None,
            },
        )
        .await;
        assert_hidden_like_missing(foreign, missing)?;
        assert_eq!(
            state_of(&jobs, JOB_B)?,
            JobState::Blocked,
            "foreign job untouched"
        );
        Ok(())
    }
}
