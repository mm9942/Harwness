//! Operations backend of the minor-4 `manage`/`stepup` methods (contract K-W3c §8.1).
use harw_protocol::ClientCaps;
use harw_protocol::session_wire::{
    CatalogGetParams, CatalogResult, CommandRunParams, CommandRunResult, CommandsListParams,
    CommandsListResult, ConfigGetParams, ConfigGetResult, ConfigResetParams, ConfigSetParams,
    SecretPutParams, SecretPutResult, StepUpCancelParams, StepUpConfirmParams,
};
use harw_types::{PermissionTier, SessionId, TenantId};

use crate::driver::{DriverFuture, LimitChange, SessionLimits, SessionLimitsPatch, allowed_range};
use crate::identity::ClientIdentity;

/// Who calls, as admitted by the host. Built only by `HostConnection`, never from the wire.
#[derive(Clone, Debug)]
pub struct OpsCaller {
    /// Identity of the admitted connection.
    pub identity: ClientIdentity,
    /// Caps granted at hello (already `requested ∩ ceiling`).
    pub granted: ClientCaps,
    /// Effective tier = min(`tier_for_caps(granted)`, listener tier of the profile share).
    pub tier: PermissionTier,
    /// Tenant of the shared profile the ops act on (`ShareSettings::tenant`); `None` for a local unscoped host.
    pub profile_tenant: Option<TenantId>,
    /// This connection negotiated the dedicated UIA model change and passed
    /// its current device gate. Never authorizes general step-up operations.
    pub uia_stepup: bool,
}

/// The session a call refers to, after host admission.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OpsSession {
    /// Id of the referenced session.
    pub session_id: SessionId,
    /// `true`: the host has a record/slot (typed session ways possible). `false`: profile-only row.
    pub hosted: bool,
    /// `TurnDriver::model_name`, when known.
    pub model: Option<String>,
}

/// A typed session way the HOST executes after its own admission (plan 4.1 slice 2).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SessionAction {
    /// `Setting::Model` via `HostConnection::set` (needs `control`).
    SetModel(String),
    /// `Setting::Mode` (needs `control`).
    SetMode(String),
    /// `Setting::Effort` (needs `control`).
    SetEffort(String),
    /// `turn.interrupt` without `turn_id` (needs `steer`). Used for `/stop` and `/cancel`. [OFFEN-4]
    Interrupt,
    /// Compact the history of the idle session now (needs `steer`).
    Compact,
    /// Show limits, ceilings and usage (needs `observe`).
    ShowBudget,
    /// Change the user's limits of the session (needs `control`).
    SetBudget(SessionLimitsPatch),
    /// Remove the user's limits of the session (needs `control`).
    ResetBudget,
    /// Show the temporary rights and open requests of the session (needs `observe`).
    ShowRights,
    /// Take a temporary right back or refuse an open request (needs `control`).
    RevokeRight {
        /// Id of the right or request.
        id: String,
        /// A sentence for the agent that held the right.
        note: Option<String>,
    },
}

const COMPACT_USAGE: &str = "Aufruf: /compact (ohne weitere Angaben)";
const BUDGET_USAGE: &str =
    "Aufruf: /budget [show | set rounds|tokens|minutes|agents|compact=<Zahl|default> | reset]";

/// The session action of `/compact`, `/budget`, `/agent grants` or
/// `/agent revoke`, for every ops backend. `None` for any other path and for the
/// other forms of `/agent`; the text of an error never repeats an argument.
///
/// This only reads the line. The caller decides first whether the command is
/// allowed at all, and the host checks the capability again.
#[must_use]
pub fn session_command_action(
    path: &str,
    args: &[String],
) -> Option<Result<SessionAction, String>> {
    match path {
        "/compact" => Some(if args.is_empty() {
            Ok(SessionAction::Compact)
        } else {
            Err(COMPACT_USAGE.to_owned())
        }),
        "/budget" => Some(budget_action(args)),
        "/agent" => crate::host::right_grants_action(args),
        _ => None,
    }
}

fn budget_action(args: &[String]) -> Result<SessionAction, String> {
    let Some((verb, rest)) = args.split_first() else {
        return Ok(SessionAction::ShowBudget);
    };
    match (verb.as_str(), rest) {
        ("show", []) => Ok(SessionAction::ShowBudget),
        ("reset", []) => Ok(SessionAction::ResetBudget),
        ("set", [_, ..]) => limits_patch(rest).map(SessionAction::SetBudget),
        _ => Err(BUDGET_USAGE.to_owned()),
    }
}

fn limits_patch(pairs: &[String]) -> Result<SessionLimitsPatch, String> {
    let mut patch = SessionLimitsPatch::default();
    for pair in pairs {
        let (key, value) = pair.split_once('=').ok_or(BUDGET_USAGE)?;
        match key {
            "rounds" => change(&mut patch.turn_rounds, "rounds", value)?,
            "tokens" => change(&mut patch.turn_tokens, "tokens", value)?,
            "minutes" => change(&mut patch.turn_minutes, "minutes", value)?,
            "agents" => change(&mut patch.agents_tokens, "agents", value)?,
            "compact" => change(&mut patch.compact_percent, "compact", value)?,
            _ => return Err(BUDGET_USAGE.to_owned()),
        }
    }
    patch.apply(SessionLimits::default()).check()?;
    Ok(patch)
}

fn change<T: std::str::FromStr>(
    field: &mut LimitChange<T>,
    key: &str,
    value: &str,
) -> Result<(), String> {
    if !matches!(field, LimitChange::Keep) {
        return Err(format!("{key}: nur einmal angeben"));
    }
    if value == "default" {
        *field = LimitChange::Default;
        return Ok(());
    }
    // `parse` alone would accept a leading plus sign.
    if value.is_empty() || !value.bytes().all(|byte| byte.is_ascii_digit()) {
        return Err(format!(
            "{}; als ganze Zahl oder default",
            allowed_range(key)
        ));
    }
    *field = value
        .parse()
        .map(LimitChange::Set)
        .map_err(|_| format!("Zahl zu groß; {}", allowed_range(key)))?;
    Ok(())
}

/// Outcome of `command_run`.
#[derive(Clone, Debug, PartialEq)]
pub enum OpsRun {
    /// Finished (read, refusal, step-up challenge).
    Done(CommandRunResult),
    /// The host runs `action` on `OpsSession::session_id`; on success it answers `result`,
    /// on a host error it answers that error (no partial success).
    Session {
        /// Typed session way the host executes.
        action: SessionAction,
        /// Answer on success of `action`.
        result: CommandRunResult,
    },
}

/// Implemented in `harw-cli/src/session_ops.rs` (`HostedOps`). All methods are fail closed.
pub trait OpsPort: Send + Sync + 'static {
    /// Whether feature `stepup` may be granted (B5: `REMOTE_ENABLED_SLICE >= Global`).
    fn stepup_enabled(&self) -> bool;
    /// Check the current device policy for the dedicated UIA model change.
    /// Called at hello and again at admission, with `caller.uia_stepup` still false.
    /// Backends must independently restrict staging and confirmation to this verb.
    fn uia_stepup_enabled(&self, _caller: &OpsCaller) -> bool {
        false
    }
    /// Lists the commands the caller may see.
    fn commands_list(
        &self,
        caller: OpsCaller,
        session: Option<OpsSession>,
        params: CommandsListParams,
    ) -> DriverFuture<'_, CommandsListResult>;
    /// Runs one allow-listed command line.
    fn command_run(
        &self,
        caller: OpsCaller,
        session: Option<OpsSession>,
        params: CommandRunParams,
    ) -> DriverFuture<'_, OpsRun>;
    /// Returns the redacted catalog view.
    fn catalog_get(
        &self,
        caller: OpsCaller,
        session: Option<OpsSession>,
        params: CatalogGetParams,
    ) -> DriverFuture<'_, CatalogResult>;
    /// Reads redacted config values.
    fn config_get(
        &self,
        caller: OpsCaller,
        params: ConfigGetParams,
    ) -> DriverFuture<'_, ConfigGetResult>;
    /// Sets one config value.
    fn config_set(
        &self,
        caller: OpsCaller,
        params: ConfigSetParams,
    ) -> DriverFuture<'_, CommandRunResult>;
    /// Resets one config value.
    fn config_reset(
        &self,
        caller: OpsCaller,
        params: ConfigResetParams,
    ) -> DriverFuture<'_, CommandRunResult>;
    /// Stages a write-only secret.
    fn secret_put(
        &self,
        caller: OpsCaller,
        params: SecretPutParams,
    ) -> DriverFuture<'_, SecretPutResult>;
    /// Confirms a pending step-up.
    fn stepup_confirm(
        &self,
        caller: OpsCaller,
        params: StepUpConfirmParams,
    ) -> DriverFuture<'_, CommandRunResult>;
    /// Cancels a pending step-up.
    fn stepup_cancel(&self, caller: OpsCaller, params: StepUpCancelParams) -> DriverFuture<'_, ()>;
    /// Connection closed: drop its step-ups and staged secrets. Never panics, never blocks long.
    fn connection_closed(&self, identity: &ClientIdentity);
}

/// Inverse of `caps_for_tier` for a granted cap set: `gateway_admin` -> Owner, `control` -> Maintainer,
/// `steer` or `approve` -> Operator, else Observer.
#[must_use]
pub const fn tier_for_caps(caps: ClientCaps) -> PermissionTier {
    if caps.gateway_admin {
        PermissionTier::Owner
    } else if caps.control {
        PermissionTier::Maintainer
    } else if caps.steer || caps.approve {
        PermissionTier::Operator
    } else {
        PermissionTier::Observer
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tier_for_caps_maps_each_cap_set() {
        assert_eq!(tier_for_caps(ClientCaps::NONE), PermissionTier::Observer);
        assert_eq!(tier_for_caps(ClientCaps::OBSERVE), PermissionTier::Observer);
        assert_eq!(tier_for_caps(ClientCaps::OPERATE), PermissionTier::Operator);
        assert_eq!(tier_for_caps(ClientCaps::ALL), PermissionTier::Maintainer);
        assert_eq!(
            tier_for_caps(ClientCaps::ALL.with(ClientCaps::GATEWAY_ADMIN)),
            PermissionTier::Owner
        );
        let approve_only = ClientCaps {
            approve: true,
            ..ClientCaps::NONE
        };
        assert_eq!(tier_for_caps(approve_only), PermissionTier::Operator);
    }

    fn command(path: &str, line: &str) -> Option<Result<SessionAction, String>> {
        let args: Vec<String> = line.split_ascii_whitespace().map(str::to_owned).collect();
        session_command_action(path, &args)
    }

    #[test]
    fn session_commands_are_read_exactly() {
        for path in ["/status", "/model", "/stop", "compact", "/budgets"] {
            assert_eq!(command(path, ""), None, "{path}");
        }
        assert_eq!(command("/compact", ""), Some(Ok(SessionAction::Compact)));
        assert!(matches!(command("/compact", "now"), Some(Err(_))));
        for line in ["", "show"] {
            assert_eq!(
                command("/budget", line),
                Some(Ok(SessionAction::ShowBudget))
            );
        }
        assert_eq!(
            command("/budget", "reset"),
            Some(Ok(SessionAction::ResetBudget))
        );
        assert_eq!(
            command(
                "/budget",
                "set rounds=5 tokens=10000 minutes=default compact=70"
            ),
            Some(Ok(SessionAction::SetBudget(SessionLimitsPatch {
                turn_rounds: LimitChange::Set(5),
                turn_tokens: LimitChange::Set(10_000),
                turn_minutes: LimitChange::Default,
                agents_tokens: LimitChange::Keep,
                compact_percent: LimitChange::Set(70),
            })))
        );
        for line in ["", "list", "stop x"] {
            assert_eq!(command("/agent", line), None, "{line}");
        }
        assert_eq!(
            command("/agent", "grants"),
            Some(Ok(SessionAction::ShowRights))
        );
    }

    #[test]
    fn a_bad_budget_line_is_refused_without_repeating_it() {
        let secret = "x".repeat(200);
        for line in [
            "foo",
            "show all",
            "reset now",
            "set",
            "set rounds",
            "set rounds=",
            "set rounds=0",
            "set rounds=+5",
            "set rounds=-5",
            "set rounds=1_000",
            "set rounds=5.0",
            "set rounds=5 rounds=6",
            "set rounds=default rounds=6",
            "set rounds=4294967296",
            "set tokens=9999",
            "set tokens=99999999999999999999999",
            "set minutes=0",
            "set agents=100000001",
            "set compact=29",
            "set compact=71",
            "set compact=256",
            "set Rounds=5",
            &format!("set {secret}=5"),
            &format!("set tokens={secret}"),
        ] {
            let Some(Err(text)) = command("/budget", line) else {
                panic!("accepted: {line}");
            };
            assert!(!text.contains(&secret));
        }
        let Some(Err(text)) = command("/budget", "set compact=80") else {
            panic!("accepted a late threshold");
        };
        assert!(text.contains("compact") && text.contains("30") && text.contains("70"));
    }
}
