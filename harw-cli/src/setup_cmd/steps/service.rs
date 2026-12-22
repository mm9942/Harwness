//! Run the gateway as a service of the own user. An existing service file
//! which differs is never replaced, and nothing is stopped or restarted.

use std::{fs::File, time::Duration};

use serde_json::json;
use tokio::time::Instant;

use crate::{
    lifecycle::{
        GatewayServiceState, GatewayUnit, ensure_gateway_service, gateway_service_managed,
        gateway_service_state,
    },
    setup_cmd::{
        flow::{
            Change, Effect, Evidence, Goal, NO_IDENTIFIERS, PlanArgs, StepAdapter, exact, now,
            prepare, private_home, random,
        },
        journal::{Journal, Phase, Receipt},
        local::{Site, digest},
        probe,
    },
};

use super::{off_runtime, settle};

const NATIVE: &str = "harw gateway start";
const START: Duration = Duration::from_secs(15);
const POLL: Duration = Duration::from_millis(250);
const FOREIGN: &str = "Vorhandene Dienstdatei des Gateways weicht ab und bleibt unverändert. Mit harw gateway status prüfen, mit harw gateway install ausdrücklich ersetzen.";
const STATE: &str = "Dienstzustand nicht bestätigt. Mit harw gateway status prüfen.";

pub(in crate::setup_cmd) struct GatewayServiceStep;

fn state(site: &Site) -> Result<GatewayServiceState, String> {
    gateway_service_state(&site.home).map_err(|_| STATE.into())
}

fn ready(state: &GatewayServiceState) -> bool {
    state.unit == GatewayUnit::Same && state.running && state.autostart == Some(true)
}

impl StepAdapter for GatewayServiceStep {
    fn validate(&self, args: &PlanArgs) -> Result<(), String> {
        NO_IDENTIFIERS.check(args)
    }

    fn prepare(
        &self,
        site: &Site,
        root: Option<&File>,
        _args: &PlanArgs,
        _issued: i64,
    ) -> Result<Change, String> {
        private_home(root)?;
        let state = state(site)?;
        let unit = match state.unit {
            GatewayUnit::Missing => "missing",
            GatewayUnit::Same => "own",
            GatewayUnit::Foreign => return Err(FOREIGN.into()),
        };
        // Never a process id, which changes without any decision.
        Ok(Change {
            before: digest(&(
                "harw.setup.gateway-service/v1",
                site.scope,
                unit,
                state.expected,
                state.running,
                state.autostart,
            ))?,
            after: Some(digest(&(site.scope, state.expected))?),
            satisfied: ready(&state),
            preview: json!({
                "operation":"run_gateway_as_user_service", "scope":"current_user_only",
                "service_file":unit, "service_content":state.expected,
                "running":state.running, "autostart":state.autostart,
                "installs":state.unit == GatewayUnit::Missing, "starts":!state.running,
                "enables_autostart":state.unit == GatewayUnit::Missing || state.autostart == Some(false),
                "stops_or_restarts":false, "replaces_existing_service":false,
                "system_wide_service":"manual_only",
                "timeout_seconds":START.as_secs(), "native_command":"harw gateway install",
            }),
        })
    }

    fn execute<'a>(
        &'a self,
        site: &'a Site,
        args: &'a PlanArgs,
        _journal: &'a Journal<'a>,
        receipt: &'a mut Receipt,
        deadline: i64,
    ) -> Effect<'a> {
        Box::pin(run(site, args, receipt, deadline))
    }

    fn reconcile(
        &self,
        site: &Site,
        _root: &File,
        _args: &PlanArgs,
        receipt: &Receipt,
    ) -> Result<Option<Evidence>, String> {
        let Ok(state) = state(site) else {
            return Ok(None);
        };
        Ok((state.unit == GatewayUnit::Same
            && state.running
            && Some(digest(&(site.scope, state.expected))?) == receipt.review.after)
            .then_some(Evidence::GatewayServiceRunning))
    }

    fn accepts(&self, phase: Phase, evidence: Evidence) -> bool {
        matches!(
            (phase, evidence),
            (Phase::Verified, Evidence::GatewayServiceRunning)
                | (
                    Phase::Blocked,
                    Evidence::EndpointUnavailable
                        | Evidence::InvalidResponse
                        | Evidence::NotApplied
                )
        )
    }

    fn repeatable(&self) -> bool {
        true
    }

    fn unsupported(&self) -> Option<&'static str> {
        (!gateway_service_managed().unwrap_or(false)).then_some(NATIVE)
    }
}

async fn run(
    site: &Site,
    args: &PlanArgs,
    receipt: &Receipt,
    deadline: i64,
) -> Result<Evidence, String> {
    let attempt = exact(site, args, &receipt.review, deadline).and_then(|()| {
        if receipt.review.satisfied {
            return Ok(());
        }
        off_runtime(|| ensure_gateway_service(&site.home))
    });
    if attempt.is_err() {
        return settle(site, args, receipt, attempt);
    }
    match answer(site, deadline).await {
        Evidence::LocalSessionHello => settle(site, args, receipt, attempt),
        blocked => Ok(blocked),
    }
}

/// Waits for the started service and one session.hello. The service manager
/// alone does not say that this profile answers.
async fn answer(site: &Site, deadline: i64) -> Evidence {
    let until = Instant::now() + START;
    loop {
        if state(site).is_ok_and(|state| state.running) {
            // The socket may still appear or be replaced while starting. An
            // error of this read-only check is therefore not final.
            match hello(site, deadline).await {
                Ok(Evidence::EndpointUnavailable) | Err(_) => {}
                Ok(evidence) => return evidence,
            }
        }
        if Instant::now() + POLL >= until || now() >= deadline {
            return Evidence::EndpointUnavailable;
        }
        tokio::time::sleep(POLL).await;
    }
}

async fn hello(site: &Site, deadline: i64) -> Result<Evidence, String> {
    let args = PlanArgs::new(Goal::CheckGateway);
    let (review, _) = prepare(site, &args, now(), random()?)?;
    probe::gateway(site, &args, &review, deadline).await
}
