//! `fs.write` — Tool-Executor für schreibenden Dateizugriff.
//!
//! # Verantwortung
//! Dieses Modul besitzt den `fs.write`-Executor:
//! - [`FsWriteExecutor`]: implementiert [`ToolExecutor`]; schreibt eine Datei in
//!   den Workspace. Prüft `WriteWorkspace`-Permission, lehnt geschützte Pfade
//!   ab, öffnet das Elternverzeichnis symlinkfrei unterhalb der
//!   Workspace-Wurzel und schreibt atomar über [`harw_fsutil::write_atomic_at_checked`].
//!
//! # Sicherheitsregeln (W1-02)
//! - **Geschützte Pfade:** jede Pfadkomponente `.git` oder `.harw`
//!   (ASCII-Groß-/Kleinschreibung egal) wird abgelehnt — Git-Hooks und
//!   `.git/config` führen sonst Code auf dem Host aus, `.harw/` ist die
//!   repo-lokale Konfigurationsebene.
//! - **Elternverzeichnis:** wird mit `open_beneath` geöffnet (kein Pfadglied
//!   darf ein Symlink sein). Tempdatei, Rename und Sync verwenden genau
//!   diesen Deskriptor. Abbruch und Zielzustand werden vor dem Rename geprüft.
//! - **Zielname:** bereits aufgelöste reguläre Datei oder fehlender Eintrag.
//!   Die Rechte einer ersetzten Datei bleiben erhalten, neue erhalten `0644`.
//! - Elternverzeichnisse werden nicht angelegt.
//!
//! # Schlüsseltypen
//! - [`FsWriteExecutor`]
//!
//! # Nebenläufigkeit
//! [`FsWriteExecutor`] ist `Send + Sync`. `fs.write` ist NICHT `parallel_safe`
//! (Writes sind nicht commutative). Die Datei-IO läuft im Blocking-Pool.
//!
//! # Fehler
//! Permission-Fehler → `Ok(ToolOutput::error(...))`. Kein Panic.

use crate::error::FsToolError;
use crate::symlink::resolve_for_write;
use crate::tree::{Workspace, normalize_relative};
use harw_authority::Permission;
use harw_fsutil::{
    AtomicWriteOptions, AtomicWriteOutcome, EntryType, entry_type_at, write_atomic_at_checked,
};
use harw_tools::{
    ToolCall, ToolOutput,
    error::ToolsError,
    executor::{ToolExecutionContext, ToolExecutor, ToolExecutorFuture},
};
use serde::Deserialize;
use std::os::fd::AsFd;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Component, Path};

/// Rechte-Bits neu angelegter Dateien (unabhängig vom `umask`).
const NEW_FILE_MODE: u32 = 0o644;

/// A local preimage check for legacy workspace-wide writes. This cannot make
/// concurrent topology changes impossible, so exact ceilings remain refused.
pub(crate) fn publish_workspace_file(
    ctx: &ToolExecutionContext,
    relative: &Path,
    parent: &std::fs::File,
    expected: Option<&std::fs::Metadata>,
    bytes: &[u8],
) -> std::io::Result<()> {
    use harw_tools::sandbox_guard::check_file_publication;
    use std::io::{Error, ErrorKind};

    let Some((name, parent_rel)) = relative.file_name().zip(relative.parent()) else {
        return Err(Error::new(ErrorKind::InvalidInput, "missing target"));
    };
    let changed = || Error::new(ErrorKind::PermissionDenied, "write target changed");
    let authorize = || {
        check_file_publication(ctx, relative)
            .map_err(|reason| Error::new(ErrorKind::PermissionDenied, reason))
    };
    let verify = || {
        let workspace = Workspace::open_strict(ctx.sandbox().workspace().canonical_root())?;
        let live = workspace.open_dir(parent_rel)?.metadata()?;
        let held = parent.metadata()?;
        if (live.dev(), live.ino()) != (held.dev(), held.ino()) {
            return Err(changed());
        }
        match (expected, entry_type_at(parent.as_fd(), Path::new(name))?) {
            (None, None) => {}
            (Some(old), Some(EntryType::File)) if old.is_file() => {
                let path = workspace.dir_path(parent, parent_rel).join(name);
                let now = std::fs::symlink_metadata(path)?;
                let identity = |m: &std::fs::Metadata| (
                    m.dev(), m.ino(), m.mode(), m.len(), m.ctime(), m.ctime_nsec(),
                    m.mtime(), m.mtime_nsec(),
                );
                if identity(old) != identity(&now) {
                    return Err(changed());
                }
            }
            _ => return Err(changed()),
        }
        authorize()
    };
    authorize()?;
    verify()?;
    let mode = expected.map_or(NEW_FILE_MODE, |old| old.permissions().mode() & 0o777);
    match write_atomic_at_checked(
        parent.as_fd(), name, bytes, AtomicWriteOptions::with_mode(mode), verify,
    )? {
        AtomicWriteOutcome::Committed => Ok(()),
        AtomicWriteOutcome::DurabilityUncertain(error) =>
            Err(Error::other(format!("replacement visible, durability uncertain: {error}"))),
    }
}

/// R18 F7: Lenkungssatz für die Modellbeschreibung von `fs.write`.
///
/// Gegenstück zu [`crate::edit::FS_EDIT_STEERING`]: neue Dateien und
/// vollständige Neufassungen gehen über `fs.write`, nie über Shell-Umwege.
/// Die Beschreibung in `provider.rs` hängt diesen Satz an.
pub const FS_WRITE_STEERING: &str = "Use fs.write to create a file or replace its whole \
    content, and fs.edit for partial changes. Never write files through shell.exec \
    heredocs (cat > file <<EOF), echo/printf redirection or python3 -.";

/// Pfadkomponenten, unter die `fs.write` nie schreibt.
///
/// `.harw` bleibt fest geschützt, auch wenn eine personalisierte harw (#22)
/// gerade unter einem anderen Namen läuft — ein Projekt kann Zustand unter
/// beiden Namen tragen (etwa nach einem Namenswechsel), und beide bleiben
/// schreibgeschützt. Der jeweils *aktuelle* projekt-lokale Name kommt zur
/// Prüfzeit aus [`harw_home::project_dir_name`] hinzu, siehe
/// [`protected_component`].
const PROTECTED_COMPONENTS: &[&str] = &[".git", ".harw"];

/// Liefert die erste geschützte Komponente von `relative`, falls vorhanden.
///
/// Geschützt sind `.git`, `.harw` und — falls verschieden — der aktuell
/// aktive, projekt-lokale Name einer personalisierten harw (#22,
/// [`harw_home::project_dir_name`]), damit `fs.write`/`fs.edit` niemals in
/// den eigenen Harness-Zustand schreiben, unabhängig davon, unter welchem
/// Namen dieser gerade lebt.
pub(crate) fn protected_component(relative: &Path) -> Option<&'static str> {
    let named = harw_home::project_dir_name();
    relative.components().find_map(|component| {
        let Component::Normal(part) = component else {
            return None;
        };
        let part = part.to_str()?;
        PROTECTED_COMPONENTS
            .iter()
            .copied()
            .chain(std::iter::once(named))
            .find(|protected| part.eq_ignore_ascii_case(protected))
    })
}

/// Deserialisierte Argumente für `fs.write`.
#[derive(Debug, Deserialize)]
struct FsWriteArgs {
    /// Pfad relativ zum Workspace-Root.
    path: String,
    /// Inhalt, der in die Datei geschrieben wird.
    content: String,
}

/// Führt `fs.write`-Aufrufe aus.
///
/// # Description
/// Schreibt `content` atomar in eine Datei relativ zum Workspace-Root des
/// Sandbox-Kontexts. Prüft `WriteWorkspace`-Permission, lehnt geschützte
/// Pfade (`.git`, `.harw`) ab und öffnet das Elternverzeichnis symlinkfrei.
///
/// # Concurrency
/// `Send + Sync`; über [`std::sync::Arc`] teilbar. Schreiboperationen sind
/// NICHT commutative — `fs.write` ist NICHT `parallel_safe`.
///
/// # Errors
/// Permission-Fehler → `Ok(ToolOutput::error(...))`.
/// I/O/Pfad-Fehler → `Ok(ToolOutput::error(...))`.
///
/// # Examples
/// ```rust,no_run
/// use harw_tool_fs::FsWriteExecutor;
/// let _executor = FsWriteExecutor;
/// ```
pub struct FsWriteExecutor;

impl FsWriteExecutor {
    /// Descriptive activity metadata of `fs.write` (PL-71, PL-97 M2), written by
    /// hand in the form `#[harw_macros::tool(activity(...))]` generates: domain
    /// `filesystem`, verb `write`, resource field `path`, effect `mutate`.
    ///
    /// It grants, implies or checks no permission and is not part of the
    /// model-facing `ToolSpec`.
    pub const ACTIVITY: Option<harw_tools::ActivityDescriptor> =
        Some(harw_tools::ActivityDescriptor::new(
            "filesystem",
            "write",
            Some("path"),
            harw_tools::Effect::Mutate,
        ));

    /// Führt den Schreib-Vorgang synchron (blockierend) aus.
    ///
    /// # Errors
    /// Gibt `Err(ToolsError::InvalidArguments)` bei ungültigen JSON-Argumenten.
    /// Alle anderen Fehler → `Ok(ToolOutput::error(...))`.
    fn write_file(
        &self,
        ctx: &ToolExecutionContext,
        call: &ToolCall,
    ) -> Result<ToolOutput, ToolsError> {
        // Permission check — fail closed
        if !ctx
            .sandbox()
            .permissions()
            .contains(Permission::WriteWorkspace)
        {
            return Ok(ToolOutput::error(
                "fs.write denied: WriteWorkspace permission missing",
            ));
        }

        // Parse arguments
        let args: FsWriteArgs = match serde_json::from_value::<FsWriteArgs>(call.arguments.clone())
        {
            Ok(a) => a,
            Err(err) => {
                return Err(ToolsError::InvalidArguments {
                    name: "fs.write".to_owned(),
                    reason: err.to_string(),
                });
            }
        };

        let relative = match normalize_relative(&args.path) {
            Ok(rel) => rel,
            Err(reason) => return Ok(ToolOutput::error(format!("fs.write: {reason}"))),
        };
        // Symlinks im Pfad (auch als letztes Glied) nur folgen, wenn das Ziel
        // im Workspace bleibt (siehe `crate::symlink`); der Schutzbereich gilt
        // danach für das aufgelöste Ziel. Ein fehlendes Glied fällt unten in
        // die bisherige Meldung („Verzeichnisse werden nicht angelegt“).
        let relative =
            match resolve_for_write(ctx.sandbox().workspace().canonical_root(), &relative) {
                Ok(resolved) => resolved,
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => relative,
                Err(err) => {
                    return Ok(ToolOutput::error(format!(
                        "fs.write: '{}': {err}",
                        args.path
                    )));
                }
            };
        // Scope applies to the resolved destination, not the spelling of an
        // in-workspace symlink supplied by the model.
        if let Some(denied) =
            harw_tools::sandbox_guard::require_file_write(ctx, &relative, "fs.write")
        {
            return Ok(denied);
        }
        if let Some(protected) = protected_component(&relative) {
            return Ok(ToolOutput::error(format!(
                "fs.write: '{}' liegt im geschützten Bereich '{protected}/' und wird nicht \
                 geschrieben",
                args.path
            )));
        }
        let (Some(name), Some(parent_rel)) = (relative.file_name(), relative.parent()) else {
            return Ok(ToolOutput::error(format!(
                "fs.write: '{}' enthält keinen Dateinamen",
                args.path
            )));
        };

        // Elternverzeichnis symlinkfrei öffnen (legt nichts an).
        let workspace = match Workspace::open_strict(ctx.sandbox().workspace().canonical_root()) {
            Ok(workspace) => workspace,
            Err(err) => return Ok(ToolOutput::error(FsToolError::Io(err).to_string())),
        };
        let parent = match workspace.open_dir(parent_rel) {
            Ok(parent) => parent,
            Err(err) => {
                return Ok(ToolOutput::error(format!(
                    "fs.write: Elternverzeichnis von '{}' ist nicht nutzbar \
                     (Verzeichnisse werden nicht angelegt): {err}",
                    args.path
                )));
            }
        };
        let target = workspace.dir_path(&parent, parent_rel).join(name);
        let expected = match std::fs::symlink_metadata(target) {
            Ok(meta) => Some(meta),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
            Err(error) => return Ok(ToolOutput::error(FsToolError::Io(error).to_string())),
        };
        let byte_count = args.content.len();
        match publish_workspace_file(
            ctx, &relative, &parent, expected.as_ref(), args.content.as_bytes(),
        ) {
            Ok(()) => Ok(ToolOutput::text(format!(
                "wrote {byte_count} bytes to {}",
                args.path
            ))),
            Err(err) => Ok(ToolOutput::error(FsToolError::Io(err).to_string())),
        }
    }
}

impl ToolExecutor for FsWriteExecutor {
    /// Führt eine `fs.write`-Invokation aus.
    ///
    /// # Arguments
    /// - `context` (`&ToolExecutionContext`): harness-etablierte Autorität mit
    ///   Sandbox-Spec (Permissions + Workspace).
    /// - `call` (`&ToolCall`): die ungeprüfte Invokation mit JSON-Argumenten.
    ///
    /// # Returns
    /// `Ok(ToolOutput::Text { content: "wrote N bytes to path" })` bei Erfolg.
    /// `Ok(ToolOutput::Error { message })` bei Permission- oder I/O-Fehler.
    ///
    /// # Errors
    /// - [`ToolsError::InvalidArguments`]: fehlende oder fehlerhafte JSON-Argumente.
    ///
    /// # Concurrency
    /// Nicht parallel-safe (Writes nicht commutative); läuft im Blocking-Pool.
    fn execute<'a>(
        &'a self,
        context: &'a ToolExecutionContext,
        call: &'a ToolCall,
    ) -> ToolExecutorFuture<'a> {
        let context = context.clone();
        let call = call.clone();
        Box::pin(crate::blocking::run_blocking("fs.write", move || {
            FsWriteExecutor.write_file(&context, &call)
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{Fixture, SECRET, TestError, TestResult, call, ctx, render};
    use harw_authority::{
        Permission, PermissionSet, SandboxSpec, WorkspaceRegistration, WorkspaceRegistry,
    };
    use harw_types::{SessionId, TenantId, ToolCallId, TurnId, WorkspaceId};
    use std::fs;
    use std::path::{Path, PathBuf};
    use tempfile::TempDir;

    #[test]
    fn abgebrochener_write_behaelt_guard_bis_zum_dateieffekt() -> TestResult {
        use std::sync::mpsc;
        use std::task::{Context, Poll, Waker};
        use std::time::Duration;

        struct ReleaseSignal(mpsc::Sender<()>);
        impl Drop for ReleaseSignal {
            fn drop(&mut self) {
                let _ = self.0.send(());
            }
        }

        let fixture = Fixture::new()?;
        let runtime = tokio::runtime::Builder::new_current_thread()
            .max_blocking_threads(1)
            .build()?;
        let (started_tx, started_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        let (dropped_tx, dropped_rx) = mpsc::channel();
        // Besetze den einzigen Blocking-Thread: der echte fs.write-Aufruf
        // wird garantiert eingereiht, bevor sein Future verworfen wird.
        let blocker = runtime.spawn_blocking(move || {
            let _ = started_tx.send(());
            let _ = release_rx.recv_timeout(Duration::from_secs(10));
        });
        started_rx
            .recv_timeout(Duration::from_secs(10))
            .map_err(ctx("blocker started"))?;
        let context = fixture
            .ctx(vec![Permission::WriteWorkspace])?
            .with_lifetime_guard(Some(harw_tools::ToolLifetimeGuard::new(Box::new(
                ReleaseSignal(dropped_tx),
            ))));
        let call = call(
            "fs.write",
            serde_json::json!({"path": "after-abort.txt", "content": "effect"}),
        );
        runtime.block_on(async {
            let executor = FsWriteExecutor;
            let mut future = executor.execute(&context, &call);
            let mut cx = Context::from_waker(Waker::noop());
            assert!(matches!(future.as_mut().poll(&mut cx), Poll::Pending));
            drop(future);
        });
        drop(context);
        let retained = matches!(dropped_rx.try_recv(), Err(mpsc::TryRecvError::Empty));
        assert!(!fixture.ws.join("after-abort.txt").exists());
        release_tx.send(()).map_err(ctx("release blocker"))?;
        runtime.block_on(blocker).map_err(ctx("join blocker"))?;
        dropped_rx
            .recv_timeout(Duration::from_secs(10))
            .map_err(ctx("effect guard released"))?;
        assert!(retained, "guard released while real write was queued");
        assert_eq!(
            fs::read_to_string(fixture.ws.join("after-abort.txt"))?,
            "effect"
        );
        Ok(())
    }

    fn make_sandbox_with_permissions(
        root: &Path,
        permissions: Vec<Permission>,
    ) -> TestResult<SandboxSpec> {
        let ws_dir = root.join("ws");
        fs::create_dir_all(&ws_dir)?;
        let registry = WorkspaceRegistry::build(
            root,
            [WorkspaceRegistration {
                tenant: TenantId::from_str("t"),
                workspace: WorkspaceId::from_str("w"),
                root: PathBuf::from("ws"),
            }],
        )
        .map_err(ctx("registry"))?;
        let binding = registry
            .resolve(&TenantId::from_str("t"), &WorkspaceId::from_str("w"))
            .map_err(ctx("binding"))?;
        Ok(SandboxSpec::from_resolved(
            binding,
            PermissionSet::from_policy(permissions),
        ))
    }

    fn make_ctx(sandbox: SandboxSpec) -> ToolExecutionContext {
        ToolExecutionContext::new(SessionId::new(), TurnId::new(), sandbox)
    }

    fn make_call(args: serde_json::Value) -> ToolCall {
        ToolCall {
            id: ToolCallId::new(),
            name: harw_tools::spec::ToolName::new("fs.write"),
            arguments: args,
        }
    }

    #[test]
    fn publication_rejects_stop_and_replaced_parent_or_target() -> TestResult {
        use harw_types::cancel::{CancelReason, CancelToken};

        let fixture = Fixture::new()?;
        let stop = CancelToken::new();
        let active = fixture.ctx(vec![Permission::WriteWorkspace])?.with_cancel(stop.clone());
        let relative = Path::new("out/file");
        fs::create_dir(fixture.ws.join("out"))?;
        let workspace = Workspace::open(&fixture.ws)?;
        let parent = workspace.open_dir(Path::new("out"))?;
        let path = fixture.ws.join(relative);
        fs::write(&path, "before")?;
        let before = fs::metadata(&path)?;
        fs::write(&path, "changed")?;
        assert!(publish_workspace_file(&active, relative, &parent, Some(&before), b"x").is_err());
        assert!(publish_workspace_file(&active, relative, &parent, None, b"x").is_err());
        assert_eq!(fs::read_to_string(&path)?, "changed");
        let current = fs::metadata(&path)?;
        stop.cancel(CancelReason::LeaseLost);
        assert!(publish_workspace_file(&active, relative, &parent, Some(&current), b"x").is_err());
        let restarted = fixture.ctx(vec![Permission::WriteWorkspace])?;
        fs::rename(fixture.ws.join("out"), fixture.ws.join("moved"))?;
        fs::create_dir(fixture.ws.join("out"))?;
        assert!(publish_workspace_file(&restarted, relative, &parent, Some(&current), b"x").is_err());
        assert_eq!(fs::read_to_string(fixture.ws.join("moved/file"))?, "changed");
        assert!(!path.exists());
        Ok(())
    }

    #[test]
    fn exact_scope_refuses_mutation_until_topology_isolation_exists() -> TestResult {
        let fixture = Fixture::new()?;
        fs::write(fixture.ws.join("owned.rs"), "old")?;
        fs::write(fixture.ws.join("neighbor.rs"), "foreign")?;
        std::os::unix::fs::symlink("neighbor.rs", fixture.ws.join("alias.rs"))?;
        let scoped = fixture.scoped_writer(&["owned.rs", "alias.rs"])?;
        for path in ["neighbor.rs", "alias.rs", "new.rs"] {
            let output = FsWriteExecutor.write_file(
                &scoped,
                &make_call(serde_json::json!({
                    "path": path, "content": "must not write"
                })),
            )?;
            assert!(matches!(output, ToolOutput::Error { .. }), "path {path}");
        }
        assert_eq!(
            fs::read_to_string(fixture.ws.join("neighbor.rs"))?,
            "foreign"
        );
        assert!(!fixture.ws.join("new.rs").exists());
        let output = FsWriteExecutor.write_file(
            &scoped,
            &make_call(serde_json::json!({
                "path": "owned.rs", "content": "owned change"
            })),
        )?;
        match output {
            ToolOutput::Error { message } => assert!(message.contains("isolated writer backend")),
            other => {
                return Err(TestError::Unexpected(format!(
                    "scoped write must fail closed: {other:?}"
                )));
            }
        }
        assert_eq!(fs::read_to_string(fixture.ws.join("owned.rs"))?, "old");
        // An admitted path with no parent must still reach the backend denial,
        // not an attempted parent open or an unsafe path-based fallback.
        let scoped = fixture.scoped_writer(&["missing/new.rs"])?;
        let output = FsWriteExecutor.write_file(
            &scoped,
            &make_call(serde_json::json!({
                "path": "missing/new.rs", "content": "must not create"
            })),
        )?;
        match output {
            ToolOutput::Error { message } => assert!(message.contains("isolated writer backend")),
            other => {
                return Err(TestError::Unexpected(format!(
                    "scoped creation must fail closed: {other:?}"
                )));
            }
        }
        assert!(!fixture.ws.join("missing").exists());
        Ok(())
    }

    #[test]
    fn test_fs_write_writes_file_successfully() -> TestResult {
        let dir = TempDir::new()?;
        let ws = dir.path().join("ws");
        fs::create_dir_all(&ws)?;

        let executor = FsWriteExecutor;
        let sandbox = make_sandbox_with_permissions(dir.path(), vec![Permission::WriteWorkspace])?;
        let ctx = make_ctx(sandbox);
        let call = make_call(serde_json::json!({
            "path": "output.txt",
            "content": "hello from test"
        }));

        let result = executor.write_file(&ctx, &call)?;
        match &result {
            ToolOutput::Text { content } => {
                assert!(content.contains("15"), "expected byte count 15: {content}");
                assert!(content.contains("output.txt"), "unexpected: {content}");
            }
            other => {
                return Err(TestError::Unexpected(format!(
                    "expected text output, got: {other:?}"
                )));
            }
        }

        // Verify the file was actually written
        let written = fs::read_to_string(ws.join("output.txt"))?;
        assert_eq!(written, "hello from test");
        let names = fs::read_dir(&ws)?
            .map(|entry| entry.map(|e| e.file_name().to_string_lossy().into_owned()))
            .collect::<std::io::Result<Vec<String>>>()?;
        assert_eq!(
            names,
            vec!["output.txt".to_owned()],
            "temporary write file should be renamed or cleaned up"
        );
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn test_fs_write_preserves_existing_file_permissions() -> TestResult {
        use std::os::unix::fs::PermissionsExt;

        let dir = TempDir::new()?;
        let ws = dir.path().join("ws");
        fs::create_dir_all(&ws)?;
        let target = ws.join("private.txt");
        fs::write(&target, "old content")?;
        fs::set_permissions(&target, fs::Permissions::from_mode(0o600))?;

        let executor = FsWriteExecutor;
        let sandbox = make_sandbox_with_permissions(dir.path(), vec![Permission::WriteWorkspace])?;
        let ctx = make_ctx(sandbox);
        let call = make_call(serde_json::json!({
            "path": "private.txt",
            "content": "replacement"
        }));

        let result = executor.write_file(&ctx, &call)?;
        assert!(matches!(result, ToolOutput::Text { .. }));
        assert_eq!(fs::read_to_string(&target)?, "replacement");
        assert_eq!(fs::metadata(&target)?.permissions().mode() & 0o777, 0o600);
        Ok(())
    }

    #[test]
    fn test_fs_write_denied_when_no_write_permission() -> TestResult {
        let dir = TempDir::new()?;
        let ws = dir.path().join("ws");
        fs::create_dir_all(&ws)?;

        let executor = FsWriteExecutor;
        let sandbox = make_sandbox_with_permissions(dir.path(), vec![])?;
        let ctx = make_ctx(sandbox);
        let call = make_call(serde_json::json!({
            "path": "any.txt",
            "content": "data"
        }));

        let result = executor.write_file(&ctx, &call)?;
        match result {
            ToolOutput::Error { message } => {
                assert!(message.contains("WriteWorkspace"), "unexpected: {message}");
            }
            other => {
                return Err(TestError::Unexpected(format!(
                    "expected error output, got: {other:?}"
                )));
            }
        }
        Ok(())
    }

    #[test]
    fn test_fs_write_invalid_args_returns_err() -> TestResult {
        let dir = TempDir::new()?;
        let ws = dir.path().join("ws");
        fs::create_dir_all(&ws)?;

        let executor = FsWriteExecutor;
        let sandbox = make_sandbox_with_permissions(dir.path(), vec![Permission::WriteWorkspace])?;
        let ctx = make_ctx(sandbox);
        // Missing "content"
        let call = make_call(serde_json::json!({ "path": "out.txt" }));

        let result = executor.write_file(&ctx, &call);
        assert!(
            matches!(result, Err(ToolsError::InvalidArguments { .. })),
            "expected InvalidArguments, got: {result:?}"
        );
        Ok(())
    }

    #[test]
    fn test_fs_write_rejects_protected_paths() -> TestResult {
        let fixture = Fixture::new()?;
        fs::create_dir_all(fixture.ws.join(".git/hooks"))?;
        fs::create_dir_all(fixture.ws.join(".harw"))?;
        fs::create_dir_all(fixture.ws.join("vendor/lib/.GIT"))?;
        let ctx = fixture.ctx(vec![Permission::WriteWorkspace])?;

        for path in [
            ".git/hooks/pre-commit",
            ".git/config",
            "./.git/hooks/post-checkout",
            ".git",
            ".harw/config.toml",
            "vendor/lib/.GIT/config",
        ] {
            let args = serde_json::json!({ "path": path, "content": "#!/bin/sh" });
            let call = call("fs.write", args);
            match FsWriteExecutor.write_file(&ctx, &call)? {
                ToolOutput::Error { message } => {
                    assert!(message.contains("geschützt"), "{path}: {message}");
                }
                other => {
                    return Err(TestError::Unexpected(format!(
                        "{path}: expected error, got {other:?}"
                    )));
                }
            }
        }
        assert!(!fixture.ws.join(".git/hooks/pre-commit").exists());
        assert!(!fixture.ws.join(".git/config").exists());
        assert!(!fixture.ws.join(".harw/config.toml").exists());
        assert!(!fixture.ws.join("vendor/lib/.GIT/config").exists());
        // Ähnliche, aber ungeschützte Namen bleiben schreibbar.
        let call = call(
            "fs.write",
            serde_json::json!({ "path": ".gitignore", "content": "x" }),
        );
        assert!(matches!(
            FsWriteExecutor.write_file(&ctx, &call)?,
            ToolOutput::Text { .. }
        ));
        Ok(())
    }

    /// #22: sobald eine personalisierte harw ihren eigenen projekt-lokalen
    /// Namen gesetzt hat ([`harw_home::set_named_home`]), bleibt `.harw`
    /// weiterhin geschützt (ein Projekt kann Zustand unter beiden Namen
    /// tragen), und der neue Name wird zusätzlich geschützt. Läuft in einer
    /// eigenen Funktion, weil [`harw_home::paths::set_named_home`] einen
    /// prozessweiten `OnceLock` setzt (genau einmal, für den ganzen
    /// Testbinary-Prozess) — beide Zustände (vorher/nachher) müssen deshalb
    /// hier, in dieser Reihenfolge, geprüft werden statt in zwei Tests, die
    /// parallel laufen könnten.
    #[test]
    fn test_fs_write_protects_both_dot_harw_and_the_active_named_dir() -> TestResult {
        let fixture = Fixture::new()?;
        fs::create_dir_all(fixture.ws.join(".harw"))?;
        fs::create_dir_all(fixture.ws.join(".mia"))?;
        let ctx = fixture.ctx(vec![Permission::WriteWorkspace])?;

        // Vor `set_named_home`: nur `.harw` ist geschützt, `.mia` noch ein
        // gewöhnliches Verzeichnis.
        assert_eq!(
            protected_component(Path::new(".harw/config.toml")),
            Some(".harw")
        );
        assert_eq!(protected_component(Path::new(".mia/config.toml")), None);

        harw_home::set_named_home("mia")
            .map_err(|error| TestError::Unexpected(format!("set_named_home(\"mia\"): {error}")))?;
        assert_eq!(harw_home::project_dir_name(), ".mia");

        // Danach: beide Namen sind geschützt.
        for path in [".harw/config.toml", ".mia/config.toml"] {
            let args = serde_json::json!({ "path": path, "content": "x" });
            let call = call("fs.write", args);
            match FsWriteExecutor.write_file(&ctx, &call)? {
                ToolOutput::Error { message } => {
                    assert!(message.contains("geschützt"), "{path}: {message}");
                }
                other => {
                    return Err(TestError::Unexpected(format!(
                        "{path}: expected error, got {other:?}"
                    )));
                }
            }
        }
        assert!(!fixture.ws.join(".harw/config.toml").exists());
        assert!(!fixture.ws.join(".mia/config.toml").exists());
        Ok(())
    }

    #[test]
    fn test_fs_write_refuses_target_symlink_pointing_outside() -> TestResult {
        let fixture = Fixture::new()?;
        let secret = fixture.outside.join("secret.txt");
        fixture.plant_escapes()?;
        let ctx = fixture.ctx(vec![Permission::WriteWorkspace])?;

        let call = call(
            "fs.write",
            serde_json::json!({ "path": "link_file", "content": "neu" }),
        );
        let output = FsWriteExecutor.write_file(&ctx, &call)?;
        assert!(matches!(output, ToolOutput::Error { .. }), "{output:?}");
        let rendered = render(&output)?;
        assert!(
            rendered.contains("Symlink zeigt außerhalb des Arbeitsbereichs"),
            "{rendered}"
        );
        assert!(
            rendered.contains(&secret.display().to_string()),
            "die Meldung nennt das Ziel: {rendered}"
        );
        assert_eq!(
            fs::read_to_string(&secret)?,
            SECRET,
            "Ziel darf unberührt bleiben"
        );
        assert!(
            fs::symlink_metadata(fixture.ws.join("link_file"))?
                .file_type()
                .is_symlink(),
            "der Symlink bleibt unangetastet"
        );
        Ok(())
    }

    #[test]
    fn test_fs_write_follows_symlink_inside_workspace() -> TestResult {
        let fixture = Fixture::new()?;
        fs::create_dir_all(fixture.ws.join("real"))?;
        fs::write(fixture.ws.join("real/target.txt"), "alt")?;
        std::os::unix::fs::symlink("real/target.txt", fixture.ws.join("file_link"))?;
        std::os::unix::fs::symlink("real", fixture.ws.join("dir_link"))?;
        let ctx = fixture.ctx(vec![Permission::WriteWorkspace])?;

        for (path, file) in [("file_link", "target.txt"), ("dir_link/new.txt", "new.txt")] {
            let call = call(
                "fs.write",
                serde_json::json!({ "path": path, "content": "neu" }),
            );
            let output = FsWriteExecutor.write_file(&ctx, &call)?;
            assert!(
                matches!(output, ToolOutput::Text { .. }),
                "{path}: {output:?}"
            );
            assert_eq!(
                fs::read_to_string(fixture.ws.join("real").join(file))?,
                "neu"
            );
        }
        assert!(
            fs::symlink_metadata(fixture.ws.join("file_link"))?
                .file_type()
                .is_symlink(),
            "der Symlink selbst bleibt ein Symlink"
        );
        Ok(())
    }

    #[test]
    fn test_fs_write_through_symlink_into_protected_area_is_refused() -> TestResult {
        let fixture = Fixture::new()?;
        fs::create_dir_all(fixture.ws.join(".git"))?;
        std::os::unix::fs::symlink(".git", fixture.ws.join("gitlink"))?;
        let ctx = fixture.ctx(vec![Permission::WriteWorkspace])?;
        let call = call(
            "fs.write",
            serde_json::json!({ "path": "gitlink/config", "content": "x" }),
        );
        let output = FsWriteExecutor.write_file(&ctx, &call)?;
        assert!(matches!(output, ToolOutput::Error { .. }), "{output:?}");
        assert!(!fixture.ws.join(".git/config").exists());
        Ok(())
    }

    #[test]
    fn test_fs_write_rejects_symlinked_parent_and_traversal() -> TestResult {
        let fixture = Fixture::new()?;
        fixture.plant_escapes()?;
        let ctx = fixture.ctx(vec![Permission::WriteWorkspace])?;

        // `loop` (-> `.`) und `nested/up` (-> `..`) bleiben im Workspace und
        // werden gefolgt; alles andere führt hinaus oder fehlt.
        let escapes = [
            "link_dir/planted.txt",
            "../planted.txt",
            "/tmp/planted.txt",
            "missing/planted.txt",
        ];
        for path in escapes {
            let call = call(
                "fs.write",
                serde_json::json!({ "path": path, "content": "x" }),
            );
            let output = FsWriteExecutor.write_file(&ctx, &call)?;
            assert!(
                matches!(output, ToolOutput::Error { .. }),
                "{path}: {output:?}"
            );
            assert!(!render(&output)?.contains(SECRET));
        }
        assert!(!fixture.outside.join("planted.txt").exists());
        assert!(!fixture.ws.join("planted.txt").exists());
        for path in ["loop/planted.txt", "nested/up/planted.txt"] {
            let call = call(
                "fs.write",
                serde_json::json!({ "path": path, "content": "x" }),
            );
            let output = FsWriteExecutor.write_file(&ctx, &call)?;
            assert!(
                matches!(output, ToolOutput::Text { .. }),
                "{path}: {output:?}"
            );
        }
        assert!(fixture.ws.join("planted.txt").exists(), "innen gefolgt");
        assert!(!fixture.outside.join("planted.txt").exists());
        assert!(
            !fixture.ws.join("missing").exists(),
            "Elternverzeichnisse werden nicht angelegt"
        );
        Ok(())
    }

    #[test]
    fn test_fs_write_race_parent_replaced_by_symlink() -> TestResult {
        let fixture = Fixture::new()?;
        fs::create_dir_all(fixture.ws.join("out"))?;
        let ctx = fixture.ctx(vec![Permission::WriteWorkspace])?;
        let call = call(
            "fs.write",
            serde_json::json!({ "path": "out/file.txt", "content": "x" }),
        );
        let output = FsWriteExecutor.write_file(&ctx, &call)?;
        assert!(matches!(output, ToolOutput::Text { .. }), "{output:?}");

        // Wettlauf-Surrogat: Elternverzeichnis gegen Symlink nach außen getauscht.
        fs::rename(fixture.ws.join("out"), fixture.ws.join("out_old"))?;
        std::os::unix::fs::symlink(&fixture.outside, fixture.ws.join("out"))?;
        let output = FsWriteExecutor.write_file(&ctx, &call)?;
        assert!(matches!(output, ToolOutput::Error { .. }), "{output:?}");
        assert!(!fixture.outside.join("file.txt").exists());
        Ok(())
    }

    /// R18 EX-04: der Lenkungssatz nennt das Werkzeug und die Shell-Umwege,
    /// die er ersetzt.
    #[test]
    fn fs_write_steering_names_the_shell_detours() {
        for needle in ["fs.write", "fs.edit", "heredoc", "python3 -", "shell.exec"] {
            assert!(
                FS_WRITE_STEERING.contains(needle),
                "missing {needle:?} in {FS_WRITE_STEERING}"
            );
        }
    }
}
