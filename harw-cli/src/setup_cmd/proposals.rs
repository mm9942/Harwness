//! One pending proposal per profile, kept beside the receipts. An assistant
//! prepares it and only the operator can use it, through a new plan with both
//! confirmations. A proposal is a comparison with the state it was made for.
//! Nothing here applies, probes, starts or confirms anything.

use std::fs::File;

use clap::ValueEnum as _;
use harw_fsutil::AtomicWriteOutcome;
use harw_protocol::uia::{AssistantSetupProposal, AssistantSetupStepId};
use harw_types::ContentDigest;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::{
    flow::{
        BAD_ARGS, Change, ExpectedProposal, Goal, PLAN_TTL, PlanArgs, adapter, now, parse_proposal,
    },
    journal::Journal,
    local::{CHANGED, INVALID, Identity, STORAGE, Site, digest},
    selection,
};

const SATISFIED: &str = "Dieser Vorschlag ist bereits umgesetzt.";

/// Who prepared the proposal. Neither of them can approve it.
#[derive(Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum Origin {
    Assistant,
    SetupHelp,
}

/// The repair a goal stands for. The steps in this list need no identifier
/// and grant no device, membership, trust, memory or credential.
pub(super) fn repair(goal: Goal) -> Option<AssistantSetupStepId> {
    match goal {
        Goal::ProtectHome => Some(AssistantSetupStepId::ProtectHome),
        Goal::GatewayService => Some(AssistantSetupStepId::GatewayService),
        Goal::ToolsMcp => Some(AssistantSetupStepId::ToolsMcp),
        Goal::WebAccess => Some(AssistantSetupStepId::WebAccess),
        Goal::Bootstrap
        | Goal::SelectModel
        | Goal::SelectUia
        | Goal::RestoreSelection
        | Goal::CheckProvider
        | Goal::CheckGateway
        | Goal::CheckDevice
        | Goal::Handoff
        | Goal::OnionIdentity
        | Goal::EnrollDevice
        | Goal::DeviceMembership
        | Goal::ProvisionAssistant
        | Goal::MemorySpace
        | Goal::TrustProject => None,
    }
}

pub(super) fn proposable(goal: Goal) -> bool {
    matches!(
        goal,
        Goal::SelectUia | Goal::SelectModel | Goal::CheckProvider | Goal::CheckGateway
    ) || repair(goal).is_some()
}

// A flag that is missing in the reviewed preview is an error, never false.
fn flag(preview: &Value, name: &str) -> Result<bool, String> {
    preview[name].as_bool().ok_or_else(|| INVALID.into())
}

/// The proposal for the current local state. Reads only.
pub(super) fn offered(
    site: &Site,
    root: &File,
    request: &PlanArgs,
    expires: i64,
) -> Result<(Change, AssistantSetupProposal), String> {
    let request = PlanArgs {
        expect_proposal: None,
        ..request.clone()
    };
    request.validate()?;
    // The proposal of a repair could not show which server is meant.
    if !proposable(request.goal) || request.server.is_some() {
        return Err(BAD_ARGS.into());
    }
    if request.goal == Goal::SelectUia {
        let (change, proposal, _) = selection::proposal(site, root, &request, expires)?;
        return Ok((change, proposal));
    }
    let adapter = adapter(request.goal);
    if adapter.unsupported().is_some() {
        return Err(BAD_ARGS.into());
    }
    let change = adapter.prepare(site, Some(root), &request, now())?;
    if change.satisfied {
        return Err(SATISFIED.into());
    }
    // A revision needs the private home which this one step only creates.
    let revision = if request.goal == Goal::ProtectHome {
        None
    } else {
        Some(site.revision(root, &site.document(root)?)?)
    };
    let reference = digest(&(
        "harw.setup.proposal/v1",
        site.scope,
        Identity::read(root)?,
        request.goal,
        digest(&request)?,
        revision,
        change.before,
        change.after,
        expires,
    ))?;
    let expires_at = jiff::Timestamp::from_second(expires).map_err(|_| CHANGED)?;
    let preview = &change.preview;
    let proposal = match request.goal {
        Goal::SelectModel => {
            let (provider, model) = request.model_ids()?;
            AssistantSetupProposal::SelectModel {
                reference,
                expires_at,
                provider: provider.to_owned(),
                model: model.to_owned(),
                replaces_selection: flag(preview, "replaces_selection")?,
                remote_processor: flag(preview, "remote_processor")?,
            }
        }
        Goal::CheckProvider => {
            let (provider, model) = request.model_ids()?;
            AssistantSetupProposal::CheckProvider {
                reference,
                expires_at,
                provider: provider.to_owned(),
                model: model.to_owned(),
                remote_processor: flag(preview, "remote_processor")?,
                sends_credential: flag(preview, "sends_credential")?,
            }
        }
        Goal::CheckGateway => AssistantSetupProposal::CheckGateway {
            reference,
            expires_at,
        },
        goal => AssistantSetupProposal::RepairStep {
            reference,
            expires_at,
            repair: repair(goal).ok_or(BAD_ARGS)?,
        },
    };
    Ok((change, proposal))
}

/// Compare a key with the current state. This does not look at the clock,
/// because a finished receipt is compared again after the key ran out. The
/// caller limits every new effect with the deadline of its review.
pub(super) fn matched(
    site: &Site,
    root: &File,
    request: &PlanArgs,
    issued: i64,
    expected: ExpectedProposal,
) -> Result<(Change, AssistantSetupProposal), String> {
    if expected.expires > issued.saturating_add(PLAN_TTL) {
        return Err(CHANGED.into());
    }
    let (mut change, proposal) = offered(site, root, request, expected.expires)?;
    if proposal.review_key() != format!("{}.{}", expected.expires, expected.reference) {
        return Err(CHANGED.into());
    }
    change.preview["matched_proposal"] = json!(proposal);
    Ok((change, proposal))
}

/// Only the request and its comparison. No preview, path or address.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Stored {
    version: u8,
    origin: Origin,
    scope: ContentDigest,
    created: i64,
    expires: i64,
    reference: ContentDigest,
    goal: Goal,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    provider: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    definition: Option<String>,
    /// It took the place of one that was still valid.
    replaced: bool,
}

impl Stored {
    fn request(&self) -> PlanArgs {
        PlanArgs {
            provider: self.provider.clone(),
            model: self.model.clone(),
            definition: self.definition.clone(),
            ..PlanArgs::new(self.goal)
        }
    }

    fn valid(&self) -> bool {
        self.version == 1
            && (0..=now()).contains(&self.created)
            && self.created < self.expires
            && self.expires <= self.created.saturating_add(PLAN_TTL)
            && proposable(self.goal)
            && self.request().validate().is_ok()
    }

    /// The proposal as long as it still describes this computer.
    fn current(&self, site: &Site, root: &File) -> Option<AssistantSetupProposal> {
        if self.scope != site.scope {
            return None;
        }
        let expected = ExpectedProposal {
            expires: self.expires,
            reference: self.reference,
        };
        matched(site, root, &self.request(), self.created, expected)
            .ok()
            .map(|(_, proposal)| proposal)
    }
}

fn slot(site: &Site) -> Result<ContentDigest, String> {
    digest(&("harw.setup.pending-proposal/v1", &site.profile_name))
}

fn file(site: &Site) -> Result<String, String> {
    Ok(format!("pending-proposal-{}", slot(site)?))
}

// A damaged file is an error. It never reads like a missing one.
fn load(journal: &Journal<'_>) -> Result<Option<Stored>, String> {
    let Some(bytes) = journal.entry(&file(journal.site)?)? else {
        return Ok(None);
    };
    let stored: Stored = serde_json::from_str(&bytes).map_err(|_| STORAGE)?;
    if !stored.valid() {
        return Err(STORAGE.into());
    }
    Ok(Some(stored))
}

/// Keep one proposal for the operator. The same proposal again changes
/// neither its key nor its expiry. This writes no other file.
pub(super) fn propose(site: &Site, request: &PlanArgs, origin: Origin) -> Result<Value, String> {
    let created = now();
    let expires = created.saturating_add(PLAN_TTL);
    let root = site.require_root()?;
    // Everything is checked before the journal could be created.
    let (_, proposal) = offered(site, &root, request, expires)?;
    let ExpectedProposal { reference, .. } = parse_proposal(&proposal.review_key())?;
    let journal = Journal::lock(site, root, slot(site)?)?;
    let replaced = match load(&journal)? {
        Some(prior) if prior.expires > now() => {
            if digest(&prior.request())? == digest(request)?
                && let Some(proposal) = prior.current(site, &journal.root)
            {
                return Ok(prepared(&prior, &proposal, true));
            }
            true
        }
        Some(_) => false,
        None => {
            journal.room()?;
            false
        }
    };
    let stored = Stored {
        version: 1,
        origin,
        scope: site.scope,
        created,
        expires,
        reference,
        goal: request.goal,
        provider: request.provider.clone(),
        model: request.model.clone(),
        definition: request.definition.clone(),
        replaced,
    };
    let bytes = serde_json::to_vec(&stored).map_err(|_| STORAGE)?;
    match journal.replace(&file(site)?, &bytes)? {
        AtomicWriteOutcome::Committed => Ok(prepared(&stored, &proposal, false)),
        AtomicWriteOutcome::DurabilityUncertain(_) => {
            Err("Vorschlag nicht sicher synchronisiert. Mit harw setup proposals prüfen.".into())
        }
    }
}

/// What the operator can review now. Reads only and creates nothing.
pub(super) fn list(site: &Site) -> Result<Value, String> {
    let journal = Journal::observe(site, slot(site)?)?;
    let stored = journal.as_ref().map(load).transpose()?.flatten();
    let mut value = match (journal, stored) {
        (Some(journal), Some(stored)) => {
            if stored.expires <= now() {
                view(&stored, "expired", None)
            } else if let Some(proposal) = stored.current(site, &journal.root) {
                view(&stored, "pending", Some(&proposal))
            } else {
                view(&stored, "outdated", None)
            }
        }
        _ => json!({"version":1, "state":"none", "approval":"none"}),
    };
    value["writes"] = json!(false);
    Ok(value)
}

fn prepared(stored: &Stored, proposal: &AssistantSetupProposal, unchanged: bool) -> Value {
    let mut value = view(stored, "pending", Some(proposal));
    value["unchanged"] = json!(unchanged);
    value["applied"] = json!(false);
    value
}

fn view(stored: &Stored, state: &str, proposal: Option<&AssistantSetupProposal>) -> Value {
    let mut value = json!({
        "version":1, "state":state, "origin":stored.origin, "kind":stored.goal,
        "created_at_unix":stored.created, "expires_at_unix":stored.expires,
        "replaced_previous":stored.replaced, "approval":"none",
    });
    if let Some(proposal) = proposal {
        let key = proposal.review_key();
        value["proposal"] = json!(proposal);
        value["plan_command"] = json!(format!(
            "harw setup plan --step {}{} --expect-proposal {key}",
            name(stored.goal),
            identifiers(stored),
        ));
        // Sharing needs a private home. An installed UIA keeps its own way
        // with --definition.
        if cfg!(all(target_os = "linux", feature = "onion"))
            && !matches!(stored.goal, Goal::SelectUia | Goal::ProtectHome)
        {
            value["share_command"] = json!(format!(
                "harw setup plan --step handoff --instance INSTANCE --device DEVICE --source-receipt BOOTSTRAP --offer {}{} --expect-proposal {key}",
                name(stored.goal),
                identifiers(stored),
            ));
        }
        value["expect_proposal"] = json!(key);
    }
    value
}

/// The value accepted by `--step` and `--offer`.
fn name(goal: Goal) -> String {
    goal.to_possible_value()
        .map(|value| value.get_name().to_owned())
        .unwrap_or_default()
}

// These passed the check of the plan arguments and need no quoting.
fn identifiers(stored: &Stored) -> String {
    [
        ("--provider", &stored.provider),
        ("--model-id", &stored.model),
        ("--definition", &stored.definition),
    ]
    .into_iter()
    .filter_map(|(flag, id)| id.as_ref().map(|id| format!(" {flag} {id}")))
    .collect()
}
