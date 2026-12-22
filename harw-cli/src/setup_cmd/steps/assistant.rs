//! Provision one Personal UIA instance for an existing member. No device
//! grant, model route or persona approval follows from it.

use std::fs::File;

use crate::setup_cmd::{
    flow::{
        Change, Effect, Evidence, Goal, Identifiers, LocalRequest, NO_IDENTIFIERS, PlanArgs, Proof,
        Review, StepAdapter, private_home,
    },
    journal::{Journal, Phase, Receipt},
    local::Site,
};

use super::HOSTED;

const NATIVE: &str = "harw uia provision-personal";

pub(in crate::setup_cmd) struct ProvisionAssistantStep;

impl StepAdapter for ProvisionAssistantStep {
    fn validate(&self, args: &PlanArgs) -> Result<(), String> {
        Identifiers {
            definition: Some(true),
            device: true,
            ..NO_IDENTIFIERS
        }
        .check(args)
    }

    fn prepare(
        &self,
        site: &Site,
        root: Option<&File>,
        args: &PlanArgs,
        _issued: i64,
    ) -> Result<Change, String> {
        hosted::prepare(site, private_home(root)?, args)
    }

    fn execute<'a>(
        &'a self,
        site: &'a Site,
        args: &'a PlanArgs,
        _journal: &'a Journal<'a>,
        receipt: &'a mut Receipt,
        deadline: i64,
    ) -> Effect<'a> {
        Box::pin(hosted::provision(site, args, receipt, deadline))
    }

    fn reconcile(
        &self,
        site: &Site,
        root: &File,
        args: &PlanArgs,
        receipt: &Receipt,
    ) -> Result<Option<Evidence>, String> {
        Ok(hosted::provisioned(site, root, args, &receipt.review)
            .unwrap_or(false)
            .then_some(Evidence::AssistantProvisioned))
    }

    fn accepts(&self, phase: Phase, evidence: Evidence) -> bool {
        matches!(
            (phase, evidence),
            (Phase::Verified, Evidence::AssistantProvisioned)
                | (Phase::Blocked, Evidence::NotApplied)
        )
    }

    fn needs_proof(&self) -> bool {
        true
    }

    fn proof<'a>(
        &'a self,
        site: &'a Site,
        args: &'a PlanArgs,
        review: &'a Review,
        deadline: i64,
    ) -> Proof<'a> {
        Box::pin(hosted::proof(site, args, review, deadline))
    }

    fn unsupported(&self) -> Option<&'static str> {
        (!HOSTED).then_some(NATIVE)
    }

    fn local_request(&self, _goal: Goal, _site: &Site, _root: &File) -> LocalRequest {
        Ok(None)
    }
}

#[cfg(all(target_os = "linux", feature = "onion"))]
mod hosted {
    use harw_protocol::uia::DefinitionRef;
    use harw_types::{ContentDigest, DeviceId};
    use serde_json::json;

    use super::*;
    use crate::{
        personal_uia_provision::{
            LocalAssistant, SetupProvision, installed_for_setup, local_assistants,
            setup_instance_id,
        },
        setup_cmd::{
            flow::{BAD_ARGS, exact},
            local::{CHANGED, STORAGE, digest},
            steps::settle,
        },
    };

    const DEFINITION: &str =
        "Definition nicht als UIA installiert. Mit harw uia list --device DEVICE prüfen.";
    const MEMBER: &str = "Mitgliedschaft oder vorhandene Instanzen nicht bestätigt. Mit harw uia list --device DEVICE prüfen.";
    const PROVISION: &str = "Instanz lokal nicht vorbereitet. Client-Onion-Zugang, AuthHub und freie Plätze im Profil prüfen.";

    fn request(args: &PlanArgs) -> Result<(&str, DeviceId), String> {
        let definition = args.definition.as_deref().ok_or(BAD_ARGS)?;
        let device = DeviceId::try_from_str(args.device.as_deref().ok_or(BAD_ARGS)?)
            .map_err(|_| BAD_ARGS)?;
        Ok((definition, device))
    }

    fn installed(site: &Site, root: &File, id: &str) -> Result<(DefinitionRef, String), String> {
        let config = site.resolve(&site.document(root)?)?;
        installed_for_setup(&config, id).map_err(|_| DEFINITION.into())
    }

    // A change of the revision counter alone is not another definition.
    fn matches(assistant: &LocalAssistant, definition: &DefinitionRef) -> bool {
        assistant.active
            && assistant.definition.id == definition.id
            && assistant.definition.digest == definition.digest
    }

    pub(super) fn prepare(site: &Site, root: &File, args: &PlanArgs) -> Result<Change, String> {
        let (id, device) = request(args)?;
        let (definition, name) = installed(site, root, id)?;
        let (member, assistants) = local_assistants(&site.home, &device).map_err(|_| MEMBER)?;
        let mut roster: Vec<_> = assistants
            .iter()
            .map(|row| (&row.instance, &row.definition, row.active))
            .collect();
        roster.sort_by_key(|(instance, _, _)| *instance);
        Ok(Change {
            before: digest(&(
                site.revision(root, &site.document(root)?)?,
                &definition,
                (
                    &member.device,
                    &member.node,
                    member.key_fingerprint,
                    member.issued_revision,
                ),
                roster,
            ))?,
            after: None,
            satisfied: assistants.iter().any(|row| matches(row, &definition)),
            preview: json!({
                "operation":"provision_personal_uia", "definition":definition,
                "display_name":name, "device":device, "existing_instances":assistants.len(),
                "local_authhub_public_key_lookup":true, "creates_device_grant":false,
                "sets_model_route":false, "running_gateway":"loads_it_at_next_start",
                "native_command":NATIVE,
            }),
        })
    }

    /// The exact plan which this review stands for, and its proof. Writes
    /// nothing, but asks the local AuthHub for the public node key.
    async fn preview(
        site: &Site,
        args: &PlanArgs,
        review: &Review,
        deadline: i64,
    ) -> Result<(SetupProvision, String, ContentDigest), String> {
        exact(site, args, review, deadline)?;
        let (definition, device) = request(args)?;
        let plan = SetupProvision::preview(&site.home, definition, &device, review.nonce)
            .await
            .map_err(|_| PROVISION)?;
        if plan.profile_name() != site.profile_name {
            return Err(CHANGED.into());
        }
        let token = plan.confirmation().map_err(|_| PROVISION)?;
        let proof = digest(&("harw.setup.provision/v1", &token))?;
        exact(site, args, review, deadline)?;
        Ok((plan, token, proof))
    }

    pub(super) async fn proof(
        site: &Site,
        args: &PlanArgs,
        review: &Review,
        deadline: i64,
    ) -> Result<ContentDigest, String> {
        Ok(preview(site, args, review, deadline).await?.2)
    }

    pub(super) async fn provision(
        site: &Site,
        args: &PlanArgs,
        receipt: &Receipt,
        deadline: i64,
    ) -> Result<Evidence, String> {
        let review = &receipt.review;
        if review.satisfied {
            let attempt = exact(site, args, review, deadline);
            return settle(site, args, receipt, attempt);
        }
        let mut untouched = true;
        let attempt = match preview(site, args, review, deadline).await {
            Ok((plan, token, proof)) if receipt.proof == Some(proof) => {
                let applied = plan.apply(&token);
                untouched = applied.is_err() && plan.unrecorded();
                applied
            }
            Ok(_) => Err(CHANGED.into()),
            Err(error) => Err(error),
        };
        match settle(site, args, receipt, attempt)? {
            // The roster is unchanged, but a record already exists.
            Evidence::NotApplied if !untouched => Err(STORAGE.into()),
            evidence => Ok(evidence),
        }
    }

    pub(super) fn provisioned(
        site: &Site,
        root: &File,
        args: &PlanArgs,
        review: &Review,
    ) -> Result<bool, String> {
        let (id, device) = request(args)?;
        let (definition, _) = installed(site, root, id)?;
        let (_, assistants) = local_assistants(&site.home, &device)?;
        let own = setup_instance_id(review.nonce)?;
        Ok(assistants
            .iter()
            .any(|row| (review.satisfied || row.instance == own) && matches(row, &definition)))
    }
}

#[cfg(not(all(target_os = "linux", feature = "onion")))]
mod hosted {
    use harw_types::ContentDigest;

    use super::*;
    use crate::setup_cmd::steps::UNSUPPORTED;

    pub(super) fn prepare(_: &Site, _: &File, _: &PlanArgs) -> Result<Change, String> {
        Err(UNSUPPORTED.into())
    }

    pub(super) async fn proof(
        _: &Site,
        _: &PlanArgs,
        _: &Review,
        _: i64,
    ) -> Result<ContentDigest, String> {
        Err(UNSUPPORTED.into())
    }

    pub(super) async fn provision(
        _: &Site,
        _: &PlanArgs,
        _: &Receipt,
        _: i64,
    ) -> Result<Evidence, String> {
        Err(UNSUPPORTED.into())
    }

    pub(super) fn provisioned(
        _: &Site,
        _: &File,
        _: &PlanArgs,
        _: &Review,
    ) -> Result<bool, String> {
        Err(UNSUPPORTED.into())
    }
}
