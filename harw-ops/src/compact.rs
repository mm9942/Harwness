//! `/compact` — Session-Kontext-Kompaktierungsoperation.
//!
//! # Verantwortungsbereich
//! Dieses Modul beschreibt den `/compact`-Slash-Command (`CompactOperation`):
//! ältere Nachrichten der laufenden Sitzung werden zusammengefasst, die
//! neuesten bleiben wörtlich.
//!
//! Die Verdichtung braucht die Sitzung selbst, und die hat ein `OpContext`
//! nicht. Deshalb führen die Eigentümer der Sitzung den Command aus, bevor er
//! hier ankommt: die TUI für ihre eigene, der Session-Host für jede gehostete
//! Sitzung (`harw_session_host::ops::session_command_action`). Überall sonst
//! endet er mit [`OpError::NotAvailable`] und dem Hinweis, wo es geht.
//!
//! # Schlüsseltypen
//! - [`CompactArgs`] — optionale Zusatzanweisung, wird nicht verarbeitet.
//! - `CompactOperation` — generierter Unit-Struct (via `#[operation]`-Makro).
//!
//! # Nebenläufigkeit
//! `CompactOperation` ist `Send + Sync` (Unit-Struct ohne inneren Zustand,
//! generiert durch `#[operation]`-Makro).
//!
//! # Fehlertypen
//! Jede Invocation dieser Operation endet mit [`OpError::NotAvailable`].
//!
//! # Beispiel
//! ```rust,no_run
//! use harw_ops::compact::CompactArgs;
//! // Die Operation wird über den harw-operations-Registry-Mechanismus aufgerufen.
//! // Direkte Nutzung über die generierte `CompactOperation`-Struct:
//! // let op = CompactOperation;
//! // let meta = op.meta();
//! // assert_eq!(meta.name, "compact");
//! ```

use harw_macros::operation;
use harw_operations::{OpContext, OpError, OpOutput};

// ── Args ──────────────────────────────────────────────────────────────────────

/// Argumente für die `/compact`-Operation.
///
/// # Beschreibung
/// Der Parameter [`CompactArgs::instruction`] ist optional und wird nicht
/// verarbeitet.
///
/// # Deserialiserung
/// Das `#[operation]`-Makro deserialisiert `input.json_args` via `serde_json` in
/// diesen Typ. Bei `json_args == null` wird [`Default::default`] verwendet, was
/// `instruction = None` ergibt.
///
/// # Spec-Referenz
/// `/compact`-Command-Spec — Session-Governance, domain = "session",
/// permission = "operator".
///
/// # Beispiel
/// ```rust
/// use harw_ops::compact::CompactArgs;
///
/// let args: CompactArgs = serde_json::from_str(r#"{"instruction": "Fokus auf Fehler"}"#).unwrap();
/// assert_eq!(args.instruction.as_deref(), Some("Fokus auf Fehler"));
///
/// let default_args = CompactArgs::default();
/// assert!(default_args.instruction.is_none());
/// ```
#[derive(Default, serde::Deserialize, harw_macros::FromRawArgs)]
pub struct CompactArgs {
    /// Optionale Zusatzanweisung; wird nicht verarbeitet.
    #[serde(default)]
    #[raw(join)]
    pub instruction: Option<String>,
}

// ── Operation ─────────────────────────────────────────────────────────────────

/// Verdichtet den Verlauf der laufenden Sitzung.
///
/// # Beschreibung
/// TUI und Session-Host führen `/compact` selbst aus (siehe Moduldoku). Hier
/// kommen nur Aufrufe ohne Zugriff auf eine Sitzung an; sie werden abgewiesen,
/// statt eine erfolgreiche Verdichtung zu behaupten.
///
/// # Argumente
/// - `_ctx` (`&OpContext`): unbenutzt.
/// - `_args` (`CompactArgs`): unbenutzt.
///
/// # Fehler
/// Immer `Err(OpError::NotAvailable)`. Die Zusatzanweisung steht nicht in der
/// Meldung, da sie sensible Inhalte enthalten kann.
///
/// # Nebenläufigkeit
/// Zustandslos; sicher aus mehreren Threads aufrufbar.
///
/// # Beispiel
/// ```rust,no_run
/// // Aufruf erfolgt über Operation::run() — direkte Verwendung nur im Test-Kontext.
/// ```
#[operation(
    name = "compact",
    summary = "Verdichtet den Verlauf der laufenden Sitzung: ältere Nachrichten werden zusammengefasst, die neuesten bleiben wörtlich.",
    domain = "session",
    permission = "operator",
    command(path = "/compact", visibility = "channel_parity")
)]
async fn compact(_ctx: &OpContext, _args: CompactArgs) -> Result<OpOutput, OpError> {
    Err(OpError::NotAvailable(COMPACT_HINT.to_owned()))
}

/// Hinweistext für `/compact` ohne Zugriff auf eine Sitzung.
pub(crate) const COMPACT_HINT: &str = "Verdichtung läuft automatisch beim Erreichen der Kontextschwelle; in der TUI und in gehosteten Sitzungen führt /compact sie sofort aus.";

#[cfg(test)]
mod tests {
    use super::CompactArgs;
    use crate::test_support::{TestError, TestResult, ctx};
    use crate::testutil::toks;
    use harw_authority::{PermissionSet, SandboxSpec, WorkspaceRegistration, WorkspaceRegistry};
    use harw_operations::{FromRawArgs, OpContext, OpError, context::ServiceMap};
    use harw_types::{SessionId, TenantId, TurnId, WorkspaceId};
    use std::sync::atomic::{AtomicU64, Ordering};

    fn test_context() -> TestResult<(OpContext, std::path::PathBuf)> {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let id = COUNTER.fetch_add(1, Ordering::Relaxed);
        let root =
            std::env::temp_dir().join(format!("harw-compact-test-{}-{id}", std::process::id()));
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
        let sandbox = SandboxSpec::from_resolved(binding, PermissionSet::empty());
        Ok((
            OpContext::new(SessionId::new(), TurnId::new(), sandbox, ServiceMap::new()),
            root,
        ))
    }

    #[test]
    fn test_compact_args_from_raw_args_joins_tokens_with_space() -> TestResult {
        let args = CompactArgs::from_raw_args(&toks(&["a", "b"]))
            .map_err(ctx("CompactArgs::from_raw_args"))?;
        assert_eq!(args.instruction.as_deref(), Some("a b"));
        Ok(())
    }

    #[test]
    fn test_compact_args_from_raw_args_empty_tokens_sets_instruction_none() -> TestResult {
        let args =
            CompactArgs::from_raw_args(&toks(&[])).map_err(ctx("CompactArgs::from_raw_args"))?;
        assert!(args.instruction.is_none());
        Ok(())
    }

    #[tokio::test]
    async fn compact_without_hint_returns_not_available() -> TestResult {
        let (op_ctx, root) = test_context()?;

        let result = super::compact(&op_ctx, CompactArgs::default()).await;
        std::fs::remove_dir_all(root).map_err(ctx("remove test workspace"))?;

        assert!(
            matches!(result, Err(OpError::NotAvailable(message)) if message == super::COMPACT_HINT)
        );
        Ok(())
    }

    #[tokio::test]
    async fn compact_with_hint_returns_not_available_without_echoing_hint() -> TestResult {
        let (op_ctx, root) = test_context()?;
        let hint = "sensitive instruction that must not leak";

        let result = super::compact(
            &op_ctx,
            CompactArgs {
                instruction: Some(hint.to_owned()),
            },
        )
        .await;
        std::fs::remove_dir_all(root).map_err(ctx("remove test workspace"))?;

        match result {
            Err(OpError::NotAvailable(message)) => {
                assert!(!message.contains(hint));
                Ok(())
            }
            other => Err(TestError::Unexpected(format!(
                "expected NotAvailable, got: {other:?}"
            ))),
        }
    }
}
