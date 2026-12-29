//! `harw jobs list|show|approve|deny|cancel|retry|permits`: Hintergrund-Jobs von
//! der Kommandozeile aus verwalten.
//!
//! Lokale Artefakt- und Leseaktionen haben keinen Chat- oder Channel-Einstieg.
//! Jede andere Aktion ruft dieselbe Operation auf wie der entsprechende
//! Chat-Befehl (`/ps`, `/review`, `/approve`, `/deny`, `/cancel`,
//! `/retry`), damit Terminal und Chat identisch reagieren.
//!
//! `list` (`/ps`) kennt zwei Arten: Arbeitsaufträge (`work`) und die
//! Hintergrundprozesse aus `job.start` (`process`, aus
//! `<projekt>/.harw/state/jobs`). Ohne `--kind` zeigt es nur die Übersicht
//! je Art mit Zählern pro Zustand; `--kind work|process` listet die Zeilen
//! dieser Art mit Zustand, besitzendem Agenten, Sandbox-Profil und Endegrund. `show`, `approve`,
//! `deny`, `cancel` und `retry` wirken nur auf Arbeitsaufträge (`/review`,
//! `/approve`, `/deny`, `/cancel`, `/retry`); mit einer Prozess-ID scheitern
//! sie, weil es keinen solchen Arbeitsauftrag gibt. Prozess-Jobs steuert man
//! in der TUI über `/jobs`.

use std::path::PathBuf;

use crate::cli::{GlobalArgs, JobsAction};
use crate::op_bridge::{OpTarget, run_operation};
use crate::output::Printer;

/// Führt `harw jobs …` aus.
///
/// # Errors
/// Ein deutscher Fehlertext, wenn das Arbeitsverzeichnis nicht ermittelbar
/// ist, Pflichtangaben fehlen (z. B. die Begründung bei `deny`), die
/// Operation scheitert oder die Ausgabe fehlschlägt.
pub fn run(g: &GlobalArgs, a: JobsAction) -> Result<(), String> {
    if let JobsAction::AcknowledgeRead { project, plan_id, task_id, revision, job_id } = a {
        return verify_artifact(g, project, &plan_id, &task_id, ArtifactRequest::Acknowledge { revision, job_id });
    }
    if let JobsAction::AssignRead { project, plan_id, task_id, revision, new_goal } = a {
        return verify_artifact(g, project, &plan_id, &task_id, ArtifactRequest::Assign { revision, new_goal });
    }
    if let JobsAction::ProposeArtifact { project, plan_id, task_id, path, digest } = a {
        return verify_artifact(g, project, &plan_id, &task_id, ArtifactRequest::Propose { path, digest });
    }
    if let JobsAction::VerifyArtifact { project, plan_id, task_id, revision } = a {
        return verify_artifact(g, project, &plan_id, &task_id, ArtifactRequest::Admit(revision));
    }
    let (path, args) = operation_for(a)?;
    run_and_print(g, path, args)
}

/// Übersetzt eine `jobs`-Aktion in Operationspfad und Argumente.
fn operation_for(a: JobsAction) -> Result<(&'static str, Vec<String>), String> {
    let result = match a {
        JobsAction::AcknowledgeRead { .. } | JobsAction::AssignRead { .. } | JobsAction::VerifyArtifact { .. } | JobsAction::ProposeArtifact { .. } => {
            return Err("Diese Aufnahme erfordert den lokalen CLI-Einstieg.".into());
        }
        JobsAction::Permits { lane, limit } => {
            let args = match (lane, limit) {
                (Some(lane), Some(limit)) => vec!["permits".into(), lane, limit.to_string()],
                (None, None) => vec!["permits".into()],
                _ => return Err("Angabe von Jobart und Limit ist unvollständig.".into()),
            };
            ("/jobs", args)
        }
        // Art zuerst: `/ps` erkennt sie an erster Stelle, der Status folgt.
        JobsAction::List { filter, kind } => ("/ps", kind.into_iter().chain(filter).collect()),
        JobsAction::Show { id } => ("/review", vec![id]),
        JobsAction::Approve { id, note } => ("/approve", with_optional_text(id, note)),
        JobsAction::Deny { id, reason } => {
            let reason = reason
                .filter(|reason| !reason.trim().is_empty())
                .ok_or_else(|| {
                    "Zum Ablehnen ist eine Begründung nötig: harw jobs deny <ID> --reason <TEXT>"
                        .to_owned()
                })?;
            ("/deny", vec![id, reason])
        }
        JobsAction::Cancel { id } => ("/cancel", vec![id]),
        JobsAction::Retry { id } => ("/retry", vec![id]),
    };
    Ok(result)
}

fn with_optional_text(id: String, text: Option<String>) -> Vec<String> {
    let mut args = vec![id];
    if let Some(text) = text.filter(|text| !text.trim().is_empty()) {
        args.push(text);
    }
    args
}

/// Arbeitsverzeichnis für Operationen: `-C/--cwd`, sonst das aktuelle
/// Prozessverzeichnis. Wird auch von den übrigen Befehlsmodulen genutzt.
pub(crate) fn working_dir(g: &GlobalArgs) -> Result<PathBuf, String> {
    match &g.cwd {
        Some(dir) => Ok(dir.clone()),
        None => std::env::current_dir()
            .map_err(|error| format!("Aktuelles Arbeitsverzeichnis nicht ermittelbar: {error}")),
    }
}

/// Führt eine Operation mit den globalen Optionen aus und gibt ihr Ergebnis
/// über den [`Printer`] aus. Gemeinsamer Weg für `jobs`, `knowledge` und
/// `agent`.
pub(crate) fn run_and_print(g: &GlobalArgs, path: &str, args: Vec<String>) -> Result<(), String> {
    let cwd = working_dir(g)?;
    let output = run_operation(
        OpTarget {
            home: g.home.clone(),
            cwd: &cwd,
        },
        path,
        args,
    )?;
    Printer::new(g.output()).op_output(&output)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn acknowledge_read_is_local_only_and_requires_source_revision_and_job() -> Result<(), String> {
        use clap::Parser;
        use crate::cli::{Cli, Command};
        let prefix = ["harw", "jobs", "acknowledge-read", "--project", ".", "--plan-id", "demo",
            "--task-id", "assigned-read-proof"];
        for args in [vec!["--job-id", "assigned-read-proof"], vec!["--revision", "3"],
            vec!["--revision", "0", "--job-id", "assigned-read-proof"]]
        {
            assert!(Cli::try_parse_from(prefix.into_iter().chain(args)).is_err());
        }
        let cli = Cli::try_parse_from(prefix.into_iter().chain([
            "--revision", "6", "--job-id", "assigned-read-proof",
        ])).map_err(|e| e.to_string())?;
        let Some(Command::Jobs { action }) = cli.command else { return Err("missing jobs".into()) };
        assert!(matches!(&action, JobsAction::AcknowledgeRead { revision: 6, .. }));
        assert!(operation_for(action).is_err());
        Ok(())
    }

    #[test]
    fn operator_profile_permits_use_the_jobs_operation() -> Result<(), String> {
        let (path, args) = operation_for(JobsAction::Permits {
            lane: None,
            limit: None,
        })?;
        assert_eq!(path, "/jobs");
        assert_eq!(args, ["permits"]);
        let (_, args) = operation_for(JobsAction::Permits {
            lane: Some("work_driver".into()),
            limit: Some(3),
        })?;
        assert_eq!(args, ["permits", "work_driver", "3"]);
        Ok(())
    }

    #[test]
    fn deny_without_reason_is_rejected() {
        let result = operation_for(JobsAction::Deny {
            id: "w1".to_owned(),
            reason: None,
        });
        assert!(result.is_err());
    }

    #[test]
    fn approve_passes_note_as_tail() -> Result<(), String> {
        let (path, args) = operation_for(JobsAction::Approve {
            id: "w1".to_owned(),
            note: Some("passt so".to_owned()),
        })?;
        assert_eq!(path, "/approve");
        assert_eq!(args, vec!["w1".to_owned(), "passt so".to_owned()]);
        Ok(())
    }

    #[test]
    fn list_without_filter_has_no_args() -> Result<(), String> {
        let (path, args) = operation_for(JobsAction::List {
            filter: None,
            kind: None,
        })?;
        assert_eq!(path, "/ps");
        assert!(args.is_empty());
        Ok(())
    }

    #[test]
    fn list_passes_kind_before_filter() -> Result<(), String> {
        let (path, args) = operation_for(JobsAction::List {
            filter: Some("running".to_owned()),
            kind: Some("process".to_owned()),
        })?;
        assert_eq!(path, "/ps");
        assert_eq!(args, vec!["process".to_owned(), "running".to_owned()]);
        Ok(())
    }

    #[test]
    fn work_item_actions_stay_on_work_operations() -> Result<(), String> {
        let id = || "w1".to_owned();
        let cases = [
            (JobsAction::Show { id: id() }, "/review"),
            (JobsAction::Cancel { id: id() }, "/cancel"),
            (JobsAction::Retry { id: id() }, "/retry"),
            (
                JobsAction::Approve {
                    id: id(),
                    note: None,
                },
                "/approve",
            ),
        ];
        for (action, expected) in cases {
            let (path, args) = operation_for(action)?;
            assert_eq!(path, expected);
            assert_eq!(args, vec![id()]);
        }
        Ok(())
    }
}

enum ArtifactRequest {
    Acknowledge { revision: u64, job_id: String },
    Assign { revision: u64, new_goal: String },
    Propose { path: String, digest: String },
    Admit(u64),
}

/// Explicit local human entry only. The CLI principal is never relabelled as
/// TUI. The *target* is a confirmed, tenant-scoped local TUI plan. This
/// operation can also acknowledge a historical read. It never approves or executes it.
fn verify_artifact(
    g: &GlobalArgs, project: PathBuf, plan_id: &str, task_id: &str, request: ArtifactRequest,
) -> Result<(), String> {
    use crate::runtime_entry::{LocalMemory, local_principal, profile_sessions_root, runtime_spec};
    use harw_job_runtime::{Budget, JobScope, RetryPolicy};
    use harw_plan::{FilePlanStore, PlanId, RevisionId, ScopedPlanStore, TaskId};
    use harw_plan_bridge::{JobAdmissionTemplate, PlanJobBridge};
    use harw_runtime::EntryKind;
    use harw_types::{ApprovalActor, IngressSurface, PermissionTier, PrincipalKind};

    let id = PlanId::parse(plan_id).map_err(|_| "Ungültige Plan-ID.")?;
    if task_id.is_empty() || task_id.trim() != task_id || task_id.chars().any(char::is_control)
        || matches!(&request, ArtifactRequest::Admit(0))
    {
        return Err("Eine genaue Task-ID und Planrevision sind erforderlich.".into());
    }
    let task = TaskId::new(task_id);
    let project = project.canonicalize().map_err(|_| "Projektwurzel nicht verfügbar.")?;
    let cwd = working_dir(g)?.canonicalize().map_err(|_| "Arbeitsverzeichnis nicht verfügbar.")?;
    let discovered = harw_home::project::discover_project(&cwd, &[])
        .map_err(|_| "Projekt konnte nicht bestimmt werden.")?;
    if discovered.root != project {
        return Err("Projekt stimmt nicht mit dem Arbeitsverzeichnis überein.".into());
    }
    let home = std::path::absolute(crate::home::resolve_home(g.home.clone())?)
        .map_err(|_| "Profilverzeichnis nicht verfügbar.")?;
    let principal = local_principal(IngressSurface::Cli);
    if principal.kind() != PrincipalKind::Human || principal.tier() != PermissionTier::Operator
        || principal.surface() != IngressSurface::Cli
        || principal.id() != local_principal(IngressSurface::Tui).id()
    {
        return Err("Diese Aufnahme erfordert den lokalen Operator.".into());
    }
    let submitter = ApprovalActor::Operator { id: principal.id().to_owned() };
    let spec = runtime_spec(EntryKind::Analyze, &home, &cwd, principal.clone());
    if spec.embedded.is_some() {
        return Err("Die Aufnahme ist nur im lokalen Standardprofil verfügbar.".into());
    }
    let (config, agents, _) = harw_runtime::load_config_with_agents(&spec)
        .map_err(|_| "Lokale Projektkonfiguration nicht verfügbar.")?;
    let plan_config = crate::plan_tool_config_from_section(&config.harness.tools.plan)?;
    if !plan_config.is_enabled() || !plan_config.persist {
        return Err("Die lokale Planung benötigt einen aktivierten persistenten Store.".into());
    }
    let local = LocalMemory::resolve(&spec, &config, &agents, &profile_sessions_root(&home)?)?;
    let context = local.context();
    if context.memory.state() != harw_home::ProjectMemoryState::Ordinary
        || context.project.root != project
        || context.project_home != harw_home::project::ProjectHome::at(&discovered)
    {
        return Err("Keine eindeutige lokale Projektbindung.".into());
    }
    let ledger = harw_runtime::job_store_root(context).ok_or("Kein lokales Job-Ledger.")?;
    let jobs = harw_session_store::JobStore::new(&ledger);
    let target = harw_runtime::root_sandbox(EntryKind::Tui, &project)
        .map_err(|_| "TUI-Projekt ist nicht lokal gebunden.")?;
    let workspace = target.workspace();
    if workspace.canonical_root() != project || workspace.tenant().as_str() != "tui"
        || workspace.workspace().as_str() != "project"
        || !target.permissions().contains(harw_authority::Permission::ReadWorkspace)
    {
        return Err("Lokaler TUI-Arbeitsbereich nicht verfügbar.".into());
    }
    let scope = JobScope::new(workspace.tenant().clone(), workspace.workspace().clone(), submitter);
    let root = context.project_home.plans_dir().join(crate::DEFAULT_PLAN_SPACE);
    if !root.is_dir() {
        return Err("Im Projekt ist kein persistenter Plan verfügbar.".into());
    }
    let store = if matches!(&request, ArtifactRequest::Acknowledge { .. }) {
        FilePlanStore::open_existing(&root, plan_config)
    } else {
        FilePlanStore::with_config(&root, plan_config)
    }
        .map_err(|_| "Projektplan konnte nicht geöffnet werden.")?;
    let plans = ScopedPlanStore::new(&store, Some(scope.tenant().clone()));
    local.check_session(None)?;
    let active = harw_home::profile_dir(&home, &harw_home::active_profile_name(&home))
        .map_err(|_| "Lokales Profil nicht verfügbar.")?;
    if active != ledger || !harw_runtime::ledger_matches(context, &jobs) {
        return Err("Aktives Profil oder Job-Ledger hat sich geändert.".into());
    }
    let revision = match request {
        ArtifactRequest::Acknowledge { revision, job_id } => {
            use harw_plan_bridge::assigned_read::Recovery;
            let work = harw_types::WorkId::try_from_str(&job_id)
                .map_err(|_| "Ungültige Lesejob-ID.")?;
            if work.as_str() != job_id || id.as_str() != plan_id || task.as_str() != task_id {
                return Err("Für den Nachtrag sind die ursprünglichen Kennungen erforderlich.".into());
            }
            let goals = harw_plan::FileGoalStore::open_existing(
                &context.project_home.goals_dir().join("default"),
            ).map_err(|_| "Lokales Prüfziel nicht verfügbar.")?.with_live_reads();
            let request = Recovery {
                scope: &scope, operator: &principal, historical_operator: &local_principal(IngressSurface::Tui),
                root: &project, plan: &id, task: &task, source: RevisionId::new(revision), job: &work,
            };
            let confirmed = request.acknowledge(&plans, &goals, &jobs)
                .ok_or("Kein eindeutig bestätigter Leseauftrag mit passendem Nachweis. Plan und Job prüfen.")?;
            return Printer::new(g.output()).value(
                &format!("Lesenachweis für {task_id} in Plan {plan_id} @{} bestätigt.", confirmed.value()),
                serde_json::json!({"plan_id":plan_id, "task_id":task_id, "job":work,
                    "source_revision":revision, "revision":confirmed.value(), "acknowledged":true,
                    "executed":false}),
            );
        }
        ArtifactRequest::Propose { path, digest } => {
            let expected = digest.parse::<harw_types::ContentDigest>()
                .map_err(|_| "Erwarteter Digest ungültig.")?;
            if digest != expected.to_string() {
                return Err("Bitte den kanonischen Digest angeben.".into());
            }
            let proposed = PlanJobBridge::propose_artifact(
                &plans, &scope, &id, &task, &path, expected,
            )?;
            return Printer::new(g.output()).value(
                &format!("Prüfvorschlag {plan_id} ist aktiv. Vor Bestätigung Pfad und Digest prüfen."),
                serde_json::json!({"plan_id":plan_id, "task_id":task_id, "revision":proposed.value(),
                    "path":path, "expected":digest, "approved":false, "admitted":false}),
            );
        }
        ArtifactRequest::Assign { revision, new_goal } => {
            let goals = harw_plan::FileGoalStore::new(context.project_home.goals_dir().join("default"))
                .map_err(|_| "Lokaler Zielstore nicht verfügbar.")?.with_live_reads();
            let (work, bound, objective) = harw_plan_bridge::assigned_read::assign_new_goal(
                &plans, &goals, &scope, &id, &task, RevisionId::new(revision), &new_goal,
            )?;
            return Printer::new(g.output()).value(
                &format!("Leseauftrag {task_id} in Plan {plan_id} @{} vorbereitet. Beide Freigaben in der lokalen TUI stehen aus.", bound.value()),
                serde_json::json!({"plan_id":plan_id,"revision":bound.value(),"goal":new_goal,
                    "job":work,"admitted":false,"approved":false,"supervisor":"assigned-read-supervisor",
                    "target":{"id":task_id,"role":"assigned-reader","task":objective}}),
            );
        }
        ArtifactRequest::Admit(revision) => revision,
    };
    let template = |source_revision| {
        let base = crate::job_worker::local_artifact_base(
            &project, &scope, plan_id, task_id, source_revision,
        )?;
        let retry = RetryPolicy::try_new(
            1, jiff::SignedDuration::ZERO, 1.0, jiff::SignedDuration::ZERO,
        ).map_err(|_| "Ungültiges Wiederholungslimit.")?;
        Ok(JobAdmissionTemplate::new(
            scope.clone(),
            Budget {
                max_tokens: Some(0), max_tool_calls: Some(1),
                max_wall: Some(jiff::SignedDuration::from_secs(30)),
            },
            retry, base, jiff::Timestamp::now(),
        ))
    };
    let work = PlanJobBridge::admit_artifact_verification(
        &plans, &jobs, &id, &task, RevisionId::new(revision), template,
    )?;
    Printer::new(g.output()).value(
        &format!("Artefaktprüfung als Job {} aufgenommen.", work.as_str()),
        serde_json::json!({"work_id":work.as_str(), "plan_id":plan_id,
            "task_id":task_id, "requested_revision":revision, "admitted":true}),
    )
}
