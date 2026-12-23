//! Operations of the desktop in-process client: the read commands of the
//! phone host, the model catalogue, the allow-listed settings and their
//! confirmed changes.
//!
//! Built only by `LocalHost::open_client` for the connection of the process
//! owner; never installed on a listener. A change needs `control` and
//! `approve` of the connection. It is only parked here and written exactly once
//! after its confirmation. Secrets are never accepted, and no text of a
//! failed load reaches the client: it could name paths or quote the
//! configuration.

use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex};

use harw_authority::PermissionRequest;
use harw_config::ResolvedConfig;
use harw_operations::{OpContext, OpError, ServiceMap};
use harw_ops::settings::{ConfigChange, RemoteConfigCeiling, STALE_CHANGE};
use harw_protocol::session_wire::{
    CatalogGetParams, CatalogResult, CommandEffect, CommandRunParams, CommandRunResult,
    CommandsListParams, CommandsListResult, ConfigEntry, ConfigGetParams, ConfigGetResult,
    ConfigResetParams, ConfigSetParams, MAX_CLIENT_MSG_ID_BYTES, MAX_CONFIG_KEYS, SecretPutParams,
    SecretPutResult, StepUpCancelParams, StepUpChallenge, StepUpConfirmParams, refusal_codes,
};
use harw_runtime::RuntimeSpec;
use harw_session_host::driver::DriverFuture;
use harw_session_host::stepup::{StepUpError, StepUpRegistry, StepUpRequest, TracingStepUpAudit};
use harw_session_host::{ClientIdentity, HostError, OpsCaller, OpsPort, OpsRun, OpsSession};
use harw_tools::serde_json;
use harw_types::{PermissionTier, SessionId, TurnId};
use jiff::Timestamp;

use crate::read_ops::{PhoneReadOps, unavailable};

/// Answers kept per connection; the oldest drops out.
const DEDUP_PER_CONNECTION: usize = 64;

/// The setting that applies to new sessions only.
const DEFAULT_MODE_KEY: &str = "mode.default";

const STALE_TEXT: &str = "The confirmation is no longer valid; nothing was changed";
const UNBOUND_TEXT: &str = "The settings of this profile are not available";
const FAILED_TEXT: &str = "The settings could not be changed";

pub(crate) struct OperatorOps {
    reads: PhoneReadOps,
    stepups: StepUpRegistry<ConfigChange>,
    /// Answers per connection, so a repeated message id parks nothing twice.
    dedup: Mutex<HashMap<u64, VecDeque<(String, CommandRunResult)>>>,
}

impl OperatorOps {
    pub(crate) fn new(reads: PhoneReadOps) -> Self {
        Self {
            reads,
            stepups: StepUpRegistry::new(Arc::new(TracingStepUpAudit)),
            dedup: Mutex::new(HashMap::new()),
        }
    }

    /// The owner's own connection with every right a change needs.
    fn admit_change(&self, caller: &OpsCaller) -> Result<(), HostError> {
        self.reads.admit_owner(caller)?;
        if !(caller.granted.control && caller.granted.approve) {
            return Err(unavailable());
        }
        Ok(())
    }

    fn catalog(&self, session: Option<OpsSession>) -> Result<CatalogResult, HostError> {
        let (spec, session_id, model) = match session {
            Some(session) => (
                self.reads.session_spec(&session)?,
                session.session_id,
                session.model,
            ),
            None => (self.reads.spec.clone(), SessionId::new(), None),
        };
        let config = Arc::new(read_config(&spec)?);
        let mut services = ServiceMap::new();
        services.insert(config);
        let ctx = context(&spec, session_id, services).ok_or_else(unreadable)?;
        let mut view = harw_ops::models::catalog_view_for(&ctx).map_err(|_| unreadable())?;
        // Only what the driver knows; an unknown model stays unknown.
        view.live.model = model;
        serde_json::to_value(&view)
            .and_then(serde_json::from_value)
            .map_err(|_| unreadable())
    }

    fn settings(&self, params: &ConfigGetParams) -> Result<ConfigGetResult, HostError> {
        if params
            .keys
            .as_ref()
            .is_some_and(|keys| keys.len() > MAX_CONFIG_KEYS)
        {
            return Err(HostError::Protocol("too many config keys".to_owned()));
        }
        let config = read_config(&self.reads.spec)?;
        // The only error is an unknown key, and its text names just the key.
        let rows = harw_ops::settings::config_view(&config, params.keys.as_deref()).map_err(
            |error| match error {
                OpError::InvalidArguments(text) => HostError::Protocol(text),
                OpError::NotAvailable(_) | OpError::Execution(_) => unreadable(),
            },
        )?;
        Ok(ConfigGetResult {
            entries: rows
                .into_iter()
                .map(|row| ConfigEntry {
                    key: row.key.to_owned(),
                    value: row.value,
                    choices: row.choices.into_iter().map(str::to_owned).collect(),
                    scope: row.scope.to_owned(),
                    apply: row.apply.to_owned(),
                })
                .collect(),
        })
    }

    /// Parks one change (`None` resets the key) and writes nothing.
    fn change_at(
        &self,
        caller: &OpsCaller,
        key: &str,
        value: Option<&str>,
        client_msg_id: &str,
        now: Timestamp,
    ) -> Result<CommandRunResult, HostError> {
        self.admit_change(caller)?;
        if client_msg_id.is_empty()
            || client_msg_id.len() > MAX_CLIENT_MSG_ID_BYTES
            || client_msg_id.chars().any(char::is_control)
        {
            return Err(HostError::Protocol("invalid client_msg_id".to_owned()));
        }
        let method = if value.is_some() { "set" } else { "reset" };
        let id = format!("{method}:{client_msg_id}");
        // Held across the staging, so a parallel repeat finds the first answer.
        let mut dedup = self.dedup.lock().map_err(|_| unavailable())?;
        let answers = dedup.entry(caller.identity.connection.0).or_default();
        if let Some((_, answer)) = answers.iter().find(|(known, _)| *known == id) {
            return Ok(answer.clone());
        }
        let result = self.stage(caller, key, value, now)?;
        if answers.len() >= DEDUP_PER_CONNECTION {
            answers.pop_front();
        }
        answers.push_back((id, result.clone()));
        Ok(result)
    }

    fn stage(
        &self,
        caller: &OpsCaller,
        key: &str,
        value: Option<&str>,
        now: Timestamp,
    ) -> Result<CommandRunResult, HostError> {
        let Some(ctx) = write_context(&self.reads.spec) else {
            return Ok(refused(refusal_codes::NOT_AVAILABLE, UNBOUND_TEXT));
        };
        let ceiling = ceiling_for(caller.tier);
        let change = match harw_ops::settings::plan_config_change(&ctx, key, value, &ceiling) {
            Ok(change) => change,
            // Names the key or the rule, never the configuration.
            Err(OpError::InvalidArguments(text)) => {
                return Ok(refused(refusal_codes::OP_FAILED, &text));
            }
            Err(error) => return Ok(op_refused(&error)),
        };
        let action = if value.is_some() {
            "config.set"
        } else {
            "config.reset"
        };
        let text = change.canonical.clone();
        let request = StepUpRequest {
            action: action.to_owned(),
            target: change.key.to_owned(),
            text: text.clone(),
            payload: change,
        };
        match self.stepups.request(&caller.identity, request, now) {
            Ok(challenge) => Ok(CommandRunResult {
                ok: true,
                text,
                data: None,
                effect: CommandEffect::StepupRequired,
                reason_code: None,
                stepup: Some(StepUpChallenge {
                    stepup_id: challenge.stepup_id,
                    action: challenge.action,
                    target: challenge.target,
                    text: challenge.text,
                    nonce: challenge.nonce,
                    hash: challenge.hash,
                    expires_at: challenge.expires_at,
                }),
            }),
            Err(StepUpError::Denied(_)) => Err(unavailable()),
            Err(StepUpError::TooManyPending | StepUpError::RateLimited) => Ok(refused(
                refusal_codes::OP_FAILED,
                "Too many open confirmations; try again later",
            )),
            Err(_) => Ok(refused(refusal_codes::OP_FAILED, FAILED_TEXT)),
        }
    }

    /// Takes the parked change out and writes it at most once. An expired,
    /// used or foreign confirmation is a definite refusal, not an unknown
    /// outcome.
    fn confirm_at(
        &self,
        caller: &OpsCaller,
        params: &StepUpConfirmParams,
        now: Timestamp,
    ) -> Result<CommandRunResult, HostError> {
        self.admit_change(caller)?;
        let change =
            match self
                .stepups
                .confirm(&caller.identity, &params.stepup_id, &params.hash, now)
            {
                Ok(change) => change,
                Err(
                    StepUpError::NotFound | StepUpError::Expired | StepUpError::HashMismatch,
                ) => return Ok(refused(refusal_codes::STALE, STALE_TEXT)),
                Err(error) => return Err(HostError::from(error)),
            };
        let Some(ctx) = write_context(&self.reads.spec) else {
            return Ok(refused(refusal_codes::NOT_AVAILABLE, UNBOUND_TEXT));
        };
        Ok(
            match harw_ops::settings::apply_config_change(&ctx, &change) {
                Ok(output) => CommandRunResult {
                    ok: true,
                    text: output.text,
                    data: output.data,
                    effect: if change.key == DEFAULT_MODE_KEY {
                        CommandEffect::NextSession
                    } else {
                        CommandEffect::Applied
                    },
                    reason_code: None,
                    stepup: None,
                },
                Err(OpError::Execution(text)) if text == STALE_CHANGE => {
                    refused(refusal_codes::STALE, STALE_TEXT)
                }
                Err(error) => op_refused(&error),
            },
        )
    }
}

/// Highest `mode.default` a caller may choose.
fn ceiling_for(tier: PermissionTier) -> RemoteConfigCeiling {
    let allowed_modes = harw_core::InteractionMode::names()
        .filter(|mode| match tier {
            PermissionTier::Observer => false,
            PermissionTier::Operator => matches!(*mode, "chat" | "plan" | "explore"),
            PermissionTier::Maintainer | PermissionTier::Owner => true,
        })
        .map(str::to_owned)
        .collect();
    RemoteConfigCeiling { allowed_modes }
}

fn unreadable() -> HostError {
    HostError::Denied("The configuration of this session cannot be read".to_owned())
}

fn read_config(spec: &RuntimeSpec) -> Result<ResolvedConfig, HostError> {
    harw_runtime::load_config(spec)
        .map(|(config, _)| config)
        .map_err(|_| unreadable())
}

/// An operation context without any permission or live controller.
fn context(spec: &RuntimeSpec, session: SessionId, services: ServiceMap) -> Option<OpContext> {
    let sandbox = harw_runtime::root_sandbox(spec.entry, &spec.cwd)
        .ok()?
        .restrict(&PermissionRequest::empty());
    Some(OpContext::new(session, TurnId::new(), sandbox, services))
}

/// The context of a settings change, bound to the active profile of this
/// host's own home. `None` when that cannot be bound: another home or
/// profile is never a substitute. It carries no loaded configuration, so
/// every step reads the files again.
fn write_context(spec: &RuntimeSpec) -> Option<OpContext> {
    let profile = harw_home::active_profile_name(&spec.home);
    let (config, _) = harw_runtime::load_config_for_profile(spec, &profile).ok()?;
    let project = harw_runtime::discover_memory_project(&spec.cwd, &config.harness).ok()?;
    let home = harw_home::ResolvedHomeContext::new(&spec.home, profile, project)
        .and_then(|home| home.with_config_discovery_cwd(&spec.cwd))
        .ok()?;
    let mut services = ServiceMap::new();
    services.insert(Arc::new(home));
    context(spec, SessionId::new(), services)
}

fn refused(code: &str, text: &str) -> CommandRunResult {
    CommandRunResult {
        ok: false,
        text: text.to_owned(),
        data: None,
        effect: CommandEffect::Refused,
        reason_code: Some(code.to_owned()),
        stepup: None,
    }
}

fn op_refused(error: &OpError) -> CommandRunResult {
    match error {
        OpError::NotAvailable(_) => refused(refusal_codes::NOT_AVAILABLE, UNBOUND_TEXT),
        OpError::InvalidArguments(_) | OpError::Execution(_) => {
            refused(refusal_codes::OP_FAILED, FAILED_TEXT)
        }
    }
}

impl OpsPort for OperatorOps {
    /// Only lets hello grant the feature; every change still needs `control`
    /// and `approve`.
    fn stepup_enabled(&self) -> bool {
        true
    }

    fn commands_list(
        &self,
        caller: OpsCaller,
        session: Option<OpsSession>,
        params: CommandsListParams,
    ) -> DriverFuture<'_, CommandsListResult> {
        self.reads.commands_list(caller, session, params)
    }

    fn command_run(
        &self,
        caller: OpsCaller,
        session: Option<OpsSession>,
        params: CommandRunParams,
    ) -> DriverFuture<'_, OpsRun> {
        self.reads.command_run(caller, session, params)
    }

    fn catalog_get(
        &self,
        caller: OpsCaller,
        session: Option<OpsSession>,
        _: CatalogGetParams,
    ) -> DriverFuture<'_, CatalogResult> {
        Box::pin(async move {
            let session = match session {
                Some(session) => Some(self.reads.admit(&caller, Some(session))?),
                None => {
                    self.reads.admit_owner(&caller)?;
                    None
                }
            };
            self.catalog(session)
        })
    }

    fn config_get(
        &self,
        caller: OpsCaller,
        params: ConfigGetParams,
    ) -> DriverFuture<'_, ConfigGetResult> {
        Box::pin(async move {
            self.reads.admit_owner(&caller)?;
            self.settings(&params)
        })
    }

    fn config_set(
        &self,
        caller: OpsCaller,
        params: ConfigSetParams,
    ) -> DriverFuture<'_, CommandRunResult> {
        Box::pin(async move {
            self.change_at(
                &caller,
                &params.key,
                Some(&params.value),
                &params.client_msg_id,
                Timestamp::now(),
            )
        })
    }

    fn config_reset(
        &self,
        caller: OpsCaller,
        params: ConfigResetParams,
    ) -> DriverFuture<'_, CommandRunResult> {
        Box::pin(async move {
            self.change_at(
                &caller,
                &params.key,
                None,
                &params.client_msg_id,
                Timestamp::now(),
            )
        })
    }

    fn secret_put(&self, _: OpsCaller, _: SecretPutParams) -> DriverFuture<'_, SecretPutResult> {
        Box::pin(async { Err(unavailable()) })
    }

    fn stepup_confirm(
        &self,
        caller: OpsCaller,
        params: StepUpConfirmParams,
    ) -> DriverFuture<'_, CommandRunResult> {
        Box::pin(async move { self.confirm_at(&caller, &params, Timestamp::now()) })
    }

    fn stepup_cancel(&self, caller: OpsCaller, params: StepUpCancelParams) -> DriverFuture<'_, ()> {
        Box::pin(async move {
            self.reads.admit_owner(&caller)?;
            self.stepups
                .cancel(&caller.identity, &params.stepup_id, Timestamp::now())
                .map_err(HostError::from)
        })
    }

    fn connection_closed(&self, identity: &ClientIdentity) {
        let _ = self
            .stepups
            .drop_connection(identity.connection, Timestamp::now());
        if let Ok(mut dedup) = self.dedup.lock() {
            dedup.remove(&identity.connection.0);
        }
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use harw_protocol::session_wire::{ClientCaps, WireSecret};
    use harw_runtime::EntryKind;
    use harw_session_host::ConnectionId;
    use harw_types::{ApprovalActor, IngressSurface, TenantId, TrustZone};
    use jiff::SignedDuration;

    use super::*;
    use crate::LocalOwner;

    type TestResult<T = ()> = Result<T, Box<dyn std::error::Error + Send + Sync>>;

    fn owner() -> LocalOwner {
        // The identity ceiling must hold `control`, as the registry checks it.
        LocalOwner::new("desktop:owner", PermissionTier::Owner)
    }

    struct Fixture {
        ops: OperatorOps,
        /// `config.toml` of the active profile.
        config: PathBuf,
        _dir: tempfile::TempDir,
    }

    fn fixture() -> TestResult<Fixture> {
        let dir = tempfile::tempdir()?;
        let home = dir.path().join("home");
        let workspace = dir.path().join("workspace");
        std::fs::create_dir_all(&workspace)?;
        let profile = harw_home::profile_dir(&home, &harw_home::active_profile_name(&home))?;
        std::fs::create_dir_all(profile.join("providers"))?;
        let config = profile.join("config.toml");
        std::fs::write(&config, "# kept\n[tui]\nlanguage = \"en\"\n")?;
        let ops = OperatorOps::new(PhoneReadOps::new(
            owner().actor(),
            crate::runtime_spec(
                EntryKind::SessionHost,
                &home,
                &workspace,
                owner().principal(IngressSurface::Tui),
            ),
            None,
            dir.path().join("sessions"),
        ));
        Ok(Fixture {
            ops,
            config,
            _dir: dir,
        })
    }

    /// One connection; a clone is the same connection.
    fn caller(granted: ClientCaps) -> OpsCaller {
        OpsCaller {
            identity: owner().identity(),
            granted,
            tier: harw_session_host::tier_for_caps(granted),
            profile_tenant: None,
            uia_stepup: false,
        }
    }

    fn challenge(result: CommandRunResult) -> TestResult<StepUpChallenge> {
        assert!(result.ok, "{result:?}");
        assert_eq!(result.effect, CommandEffect::StepupRequired);
        result.stepup.ok_or_else(|| "no challenge".into())
    }

    fn answer(challenge: &StepUpChallenge) -> StepUpConfirmParams {
        StepUpConfirmParams {
            stepup_id: challenge.stepup_id.clone(),
            hash: challenge.hash.clone(),
        }
    }

    fn is_refused(result: &CommandRunResult, code: &str) -> bool {
        !result.ok
            && result.effect == CommandEffect::Refused
            && result.reason_code.as_deref() == Some(code)
    }

    #[tokio::test]
    async fn an_operator_reads_the_redacted_catalog_and_the_settings() -> TestResult {
        let fixture = fixture()?;
        let providers = fixture
            .config
            .parent()
            .ok_or("profile folder")?
            .join("providers");
        std::fs::write(
            providers.join("p1.toml"),
            "name = \"p1\"\napi = \"openai-chat\"\n\
             base_url = \"https://user:pw-fake@api.example.test/v1?key=q-fake\"\n\
             auth = \"env:FAKE_KEY\"\nmodels = [\"m1\"]\n\
             [headers]\nX-Fake = \"hdr-fake\"\n",
        )?;
        let caller = caller(ClientCaps::OPERATE);
        let catalog = fixture
            .ops
            .catalog_get(caller.clone(), None, CatalogGetParams::default())
            .await?;
        assert!(catalog.providers.iter().any(|provider| provider.name == "p1"));
        assert_eq!(catalog.live.model, None);
        let json = serde_json::to_string(&catalog)?;
        for forbidden in ["pw-fake", "q-fake", "hdr-fake", "X-Fake"] {
            assert!(!json.contains(forbidden), "{forbidden}");
        }

        let all = fixture
            .ops
            .config_get(caller.clone(), ConfigGetParams::default())
            .await?;
        let keys: Vec<&str> = all.entries.iter().map(|entry| entry.key.as_str()).collect();
        assert_eq!(keys, harw_ops::settings::REMOTE_CONFIG_KEYS);
        assert_eq!(all.entries[0].value, "en");
        for keys in [
            vec!["default_model".to_owned()],
            vec!["tui.theme".to_owned(); MAX_CONFIG_KEYS + 1],
        ] {
            assert!(matches!(
                fixture
                    .ops
                    .config_get(caller.clone(), ConfigGetParams { keys: Some(keys) })
                    .await,
                Err(HostError::Protocol(_))
            ));
        }
        Ok(())
    }

    #[tokio::test]
    async fn an_unreadable_configuration_is_refused_without_its_text() -> TestResult {
        let fixture = fixture()?;
        std::fs::write(&fixture.config, "secret-marker = [")?;
        let caller = caller(ClientCaps::ALL);
        let error = fixture
            .ops
            .config_get(caller.clone(), ConfigGetParams::default())
            .await
            .err()
            .ok_or("must be refused")?;
        let text = format!("{error:?}");
        assert!(matches!(error, HostError::Denied(_)));
        assert!(!text.contains("secret-marker") && !text.contains("config.toml"));
        let result = fixture.ops.change_at(
            &caller,
            "tui.theme",
            Some("dark"),
            "m-1",
            Timestamp::now(),
        )?;
        assert!(is_refused(&result, refusal_codes::NOT_AVAILABLE));
        assert!(!result.text.contains("secret-marker"));
        Ok(())
    }

    #[tokio::test]
    async fn a_change_needs_control_and_approve() -> TestResult {
        let fixture = fixture()?;
        let before = std::fs::read_to_string(&fixture.config)?;
        let control_only = ClientCaps {
            control: true,
            ..ClientCaps::OBSERVE
        };
        for granted in [ClientCaps::OPERATE, control_only] {
            let caller = caller(granted);
            let set = ConfigSetParams {
                key: "tui.theme".to_owned(),
                value: "dark".to_owned(),
                client_msg_id: "m-1".to_owned(),
            };
            let reset = ConfigResetParams {
                key: "tui.theme".to_owned(),
                client_msg_id: "m-2".to_owned(),
            };
            let confirm = StepUpConfirmParams {
                stepup_id: "0".repeat(32),
                hash: "0".repeat(64),
            };
            for result in [
                fixture.ops.config_set(caller.clone(), set).await,
                fixture.ops.config_reset(caller.clone(), reset).await,
                fixture.ops.stepup_confirm(caller.clone(), confirm).await,
            ] {
                assert!(matches!(result, Err(HostError::Denied(_))), "{result:?}");
            }
        }
        assert_eq!(std::fs::read_to_string(&fixture.config)?, before);
        Ok(())
    }

    #[test]
    fn a_change_is_parked_and_written_once_after_its_confirmation() -> TestResult {
        let fixture = fixture()?;
        let ops = &fixture.ops;
        let caller = caller(ClientCaps::ALL);
        let now = Timestamp::now();
        let before = std::fs::read_to_string(&fixture.config)?;

        let first = ops.change_at(&caller, "tui.language", Some("de"), "m-1", now)?;
        let parked = challenge(first.clone())?;
        assert_eq!(parked.action, "config.set");
        assert_eq!(parked.target, "tui.language");
        assert_eq!(parked.text, "config.set tui.language: en -> de");
        // A repeated message id answers the same challenge.
        let repeat = ops.change_at(&caller, "tui.language", Some("de"), "m-1", now)?;
        assert_eq!(repeat, first);
        assert_eq!(std::fs::read_to_string(&fixture.config)?, before);

        let done = ops.confirm_at(&caller, &answer(&parked), now)?;
        assert!(done.ok);
        assert_eq!(done.effect, CommandEffect::Applied);
        let after = std::fs::read_to_string(&fixture.config)?;
        assert!(after.contains("# kept") && after.contains("\"de\""), "{after}");
        let again = ops.confirm_at(&caller, &answer(&parked), now)?;
        assert!(is_refused(&again, refusal_codes::STALE));
        assert_eq!(std::fs::read_to_string(&fixture.config)?, after);

        let mode = ops.change_at(&caller, "mode.default", Some("plan"), "m-2", now)?;
        let done = ops.confirm_at(&caller, &answer(&challenge(mode)?), now)?;
        assert_eq!(done.effect, CommandEffect::NextSession);

        let reset = challenge(ops.change_at(&caller, "tui.language", None, "m-3", now)?)?;
        assert_eq!(reset.action, "config.reset");
        assert!(ops.confirm_at(&caller, &answer(&reset), now)?.ok);
        Ok(())
    }

    #[test]
    fn expired_mismatched_and_overtaken_confirmations_write_nothing() -> TestResult {
        let fixture = fixture()?;
        let ops = &fixture.ops;
        let caller = caller(ClientCaps::ALL);
        let now = Timestamp::now();
        let before = std::fs::read_to_string(&fixture.config)?;

        let parked = challenge(ops.change_at(&caller, "tui.theme", Some("dark"), "m-1", now)?)?;
        let late = now.checked_add(SignedDuration::from_secs(61))?;
        let expired = ops.confirm_at(&caller, &answer(&parked), late)?;
        assert!(is_refused(&expired, refusal_codes::STALE));

        let parked = challenge(ops.change_at(&caller, "tui.theme", Some("dark"), "m-2", now)?)?;
        let wrong = StepUpConfirmParams {
            hash: "0".repeat(64),
            ..answer(&parked)
        };
        assert!(is_refused(
            &ops.confirm_at(&caller, &wrong, now)?,
            refusal_codes::STALE
        ));
        // The wrong hash burned the challenge.
        assert!(is_refused(
            &ops.confirm_at(&caller, &answer(&parked), now)?,
            refusal_codes::STALE
        ));
        assert_eq!(std::fs::read_to_string(&fixture.config)?, before);

        let parked = challenge(ops.change_at(&caller, "tui.language", Some("de"), "m-3", now)?)?;
        let moved = "[tui]\nlanguage = \"fr\"\n";
        std::fs::write(&fixture.config, moved)?;
        let stale = ops.confirm_at(&caller, &answer(&parked), now)?;
        assert!(is_refused(&stale, refusal_codes::STALE));
        assert_eq!(std::fs::read_to_string(&fixture.config)?, moved);
        Ok(())
    }

    #[test]
    fn unknown_keys_values_and_message_ids_park_nothing() -> TestResult {
        let fixture = fixture()?;
        let ops = &fixture.ops;
        let caller = caller(ClientCaps::ALL);
        let now = Timestamp::now();
        for (index, (key, value)) in [("default_model", "x"), ("tui.theme", "neon")]
            .into_iter()
            .enumerate()
        {
            let result = ops.change_at(&caller, key, Some(value), &format!("m-{index}"), now)?;
            assert!(is_refused(&result, refusal_codes::OP_FAILED), "{key}");
            assert!(result.stepup.is_none());
        }
        let long = "x".repeat(MAX_CLIENT_MSG_ID_BYTES + 1);
        for id in ["", "a\nb", long.as_str()] {
            assert!(matches!(
                ops.change_at(&caller, "tui.theme", Some("dark"), id, now),
                Err(HostError::Protocol(_))
            ));
        }
        assert!(ceiling_for(PermissionTier::Observer).allowed_modes.is_empty());
        assert_eq!(
            ceiling_for(PermissionTier::Operator).allowed_modes,
            ["chat", "plan", "explore"]
        );
        Ok(())
    }

    #[test]
    fn a_challenge_belongs_to_one_open_connection() -> TestResult {
        let fixture = fixture()?;
        let ops = &fixture.ops;
        let first = caller(ClientCaps::ALL);
        let mut second = first.clone();
        second.identity.connection = ConnectionId::next();
        let now = Timestamp::now();
        let before = std::fs::read_to_string(&fixture.config)?;

        let parked = challenge(ops.change_at(&first, "tui.theme", Some("dark"), "m-1", now)?)?;
        let foreign = ops.confirm_at(&second, &answer(&parked), now)?;
        assert!(is_refused(&foreign, refusal_codes::STALE));

        ops.connection_closed(&first.identity);
        let closed = ops.confirm_at(&first, &answer(&parked), now)?;
        assert!(is_refused(&closed, refusal_codes::STALE));
        assert_eq!(std::fs::read_to_string(&fixture.config)?, before);
        // The answers of the closed connection are gone as well.
        let fresh = challenge(ops.change_at(&first, "tui.theme", Some("dark"), "m-1", now)?)?;
        assert_ne!(fresh.stepup_id, parked.stepup_id);
        Ok(())
    }

    #[tokio::test]
    async fn secrets_and_strangers_are_denied() -> TestResult {
        let fixture = fixture()?;
        let secret = SecretPutParams {
            name: "key".to_owned(),
            for_provider: "p1".to_owned(),
            value: WireSecret::new("value-fake".to_owned()),
        };
        assert!(matches!(
            fixture
                .ops
                .secret_put(caller(ClientCaps::ALL), secret)
                .await,
            Err(HostError::Denied(_))
        ));

        let mut other = caller(ClientCaps::ALL);
        other.identity.actor = ApprovalActor::Operator {
            id: "someone".to_owned(),
        };
        let mut tenant = caller(ClientCaps::ALL);
        tenant.identity.tenant = Some(TenantId::from_str("t"));
        let mut remote = caller(ClientCaps::ALL);
        remote.identity.zone = TrustZone::Remote;
        for stranger in [other, tenant, remote] {
            assert!(matches!(
                fixture
                    .ops
                    .catalog_get(stranger.clone(), None, CatalogGetParams::default())
                    .await,
                Err(HostError::Denied(_))
            ));
            assert!(matches!(
                fixture
                    .ops
                    .config_get(stranger.clone(), ConfigGetParams::default())
                    .await,
                Err(HostError::Denied(_))
            ));
            assert!(matches!(
                fixture.ops.change_at(
                    &stranger,
                    "tui.theme",
                    Some("dark"),
                    "m-1",
                    Timestamp::now()
                ),
                Err(HostError::Denied(_))
            ));
        }
        Ok(())
    }
}
