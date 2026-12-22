//! `/budget` — Kontext- und Budgetgrenzen einer gehosteten Sitzung.
//!
//! # Verantwortungsbereich
//! Dieses Modul beschreibt den `/budget`-Slash-Command (`BudgetOperation`).
//! Grenzen, Obergrenzen und Verbrauch gehören zur gehosteten Sitzung; ein
//! `OpContext` hat keinen Zugriff darauf. Deshalb führt der Session-Host den
//! Command aus, bevor er hier ankommt
//! (`harw_session_host::ops::session_command_action` liest die Zeile). Überall
//! sonst endet er mit [`OpError::NotAvailable`].
//!
//! # Schlüsseltypen
//! - [`BudgetArgs`] — unveränderte Restzeile, wird nicht verarbeitet.
//! - `BudgetOperation` — generierter Unit-Struct (via `#[operation]`-Makro).
//!
//! # Nebenläufigkeit
//! `BudgetOperation` ist zustandslos und `Send + Sync`.
//!
//! # Fehlertypen
//! Jede Invocation dieser Operation endet mit [`OpError::NotAvailable`].

use harw_macros::operation;
use harw_operations::{OpContext, OpError, OpOutput};

/// Argumente für die `/budget`-Operation.
///
/// # Beispiel
/// ```rust
/// use harw_ops::budget::BudgetArgs;
///
/// assert!(BudgetArgs::default().line.is_none());
/// ```
#[derive(Default, serde::Deserialize, harw_macros::FromRawArgs)]
pub struct BudgetArgs {
    /// Restzeile, z. B. `set rounds=20`; wird hier nicht verarbeitet.
    #[serde(default)]
    #[raw(join)]
    pub line: Option<String>,
}

/// Zeigt oder setzt Kontext- und Budgetgrenzen einer gehosteten Sitzung.
///
/// # Beschreibung
/// Der Session-Host führt `/budget` selbst aus (siehe Moduldoku). Hier kommen
/// nur Aufrufe ohne gehostete Sitzung an.
///
/// # Fehler
/// Immer `Err(OpError::NotAvailable)`. Die Argumente stehen nicht in der
/// Meldung.
///
/// # Nebenläufigkeit
/// Zustandslos; sicher aus mehreren Threads aufrufbar.
#[operation(
    name = "budget",
    summary = "Zeigt oder setzt Kontext- und Budgetgrenzen einer gehosteten Sitzung.",
    domain = "session",
    permission = "operator",
    command(path = "/budget", visibility = "tui_only", busy = "immediate")
)]
async fn budget(_ctx: &OpContext, _args: BudgetArgs) -> Result<OpOutput, OpError> {
    Err(OpError::NotAvailable(BUDGET_HINT.to_owned()))
}

/// Hinweistext für `/budget` ohne gehostete Sitzung.
const BUDGET_HINT: &str = "/budget gibt es nur in einer gehosteten Sitzung, zum Beispiel in einem Chat der App.";

#[cfg(test)]
mod tests {
    use super::BudgetArgs;
    use crate::test_support::{TestError, TestResult, ctx};
    use crate::testutil::toks;
    use harw_authority::{PermissionSet, SandboxSpec, WorkspaceRegistration, WorkspaceRegistry};
    use harw_operations::{FromRawArgs, OpContext, OpError, context::ServiceMap};
    use harw_types::{SessionId, TenantId, TurnId, WorkspaceId};

    #[tokio::test]
    async fn budget_without_a_hosted_session_is_unavailable_and_echoes_nothing() -> TestResult {
        let root = std::env::temp_dir().join(format!("harw-budget-test-{}", std::process::id()));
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
        let op_ctx = OpContext::new(SessionId::new(), TurnId::new(), sandbox, ServiceMap::new());

        let args = BudgetArgs::from_raw_args(&toks(&["set", "geheim=1"]))
            .map_err(ctx("BudgetArgs::from_raw_args"))?;
        assert_eq!(args.line.as_deref(), Some("set geheim=1"));
        let result = super::budget(&op_ctx, args).await;
        std::fs::remove_dir_all(root).map_err(ctx("remove test workspace"))?;

        match result {
            Err(OpError::NotAvailable(message)) => {
                assert!(message.contains("gehosteten Sitzung") && !message.contains("geheim"));
                Ok(())
            }
            other => Err(TestError::Unexpected(format!(
                "expected NotAvailable, got: {other:?}"
            ))),
        }
    }
}
