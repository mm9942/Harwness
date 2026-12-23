//! Trust for one registered project folder, bound to its reviewed content.

use std::fs::File;

use harw_home::{ProjectId, TrustStatus};
use harw_types::ContentDigest;
use serde_json::json;

use crate::{
    project_trust::{ProjectReview, review, trust_reviewed},
    setup_cmd::{
        flow::{
            BAD_ARGS, Change, Effect, Evidence, Goal, Identifiers, LocalRequest, NO_IDENTIFIERS,
            PlanArgs, StepAdapter, exact, private_home,
        },
        journal::{Journal, Phase, Receipt},
        local::{CHANGED, Site, digest},
    },
};

use super::settle;

pub(in crate::setup_cmd) struct TrustProjectStep;

fn project(args: &PlanArgs) -> Result<ProjectId, String> {
    args.project
        .as_deref()
        .and_then(|id| id.parse().ok())
        .ok_or_else(|| BAD_ARGS.into())
}

fn folder(project: &ProjectReview) -> ContentDigest {
    ContentDigest::of(project.root.as_os_str().as_encoded_bytes())
}

fn trusted(id: &ProjectId, project: &ProjectReview) -> Result<ContentDigest, String> {
    digest(&(
        "harw.setup.project-trust/v1",
        id,
        folder(project),
        project.uid,
        &project.digest,
    ))
}

impl StepAdapter for TrustProjectStep {
    fn validate(&self, args: &PlanArgs) -> Result<(), String> {
        Identifiers {
            project: true,
            ..NO_IDENTIFIERS
        }
        .check(args)?;
        project(args).map(|_| ())
    }

    fn prepare(
        &self,
        site: &Site,
        root: Option<&File>,
        args: &PlanArgs,
        _issued: i64,
    ) -> Result<Change, String> {
        private_home(root)?;
        let id = project(args)?;
        let project = review(&site.home, &id)?;
        let prior = project
            .prior
            .as_ref()
            .map(|prior| (prior.owner_uid, &prior.digest));
        Ok(Change {
            before: digest(&(site.scope, project.revision, trusted(&id, &project)?, prior))?,
            after: Some(trusted(&id, &project)?),
            satisfied: project.status == TrustStatus::Trusted,
            preview: json!({
                "operation":"trust_registered_project", "project":id, "name":project.name,
                "folder":folder(&project), "content":project.digest,
                "previous":match project.status {
                    TrustStatus::Trusted => "trusted",
                    TrustStatus::Untrusted => "untrusted",
                    TrustStatus::Changed => "changed",
                },
                "allows":"project_configuration_agents_and_tools_of_exactly_this_content",
                "changes_project_files":false,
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
        Box::pin(trust(site, args, receipt, deadline))
    }

    fn reconcile(
        &self,
        site: &Site,
        _root: &File,
        args: &PlanArgs,
        receipt: &Receipt,
    ) -> Result<Option<Evidence>, String> {
        let id = project(args)?;
        let Ok(project) = review(&site.home, &id) else {
            return Ok(None);
        };
        Ok((project.status == TrustStatus::Trusted
            && Some(trusted(&id, &project)?) == receipt.review.after)
            .then_some(Evidence::ProjectTrusted))
    }

    fn accepts(&self, phase: Phase, evidence: Evidence) -> bool {
        matches!(
            (phase, evidence),
            (Phase::Verified, Evidence::ProjectTrusted) | (Phase::Blocked, Evidence::NotApplied)
        )
    }

    fn repeatable(&self) -> bool {
        true
    }

    fn local_identifiers(&self) -> bool {
        false
    }

    fn local_request(&self, _goal: Goal, _site: &Site, _root: &File) -> LocalRequest {
        Ok(None)
    }
}

async fn trust(
    site: &Site,
    args: &PlanArgs,
    receipt: &Receipt,
    deadline: i64,
) -> Result<Evidence, String> {
    let attempt = if receipt.review.satisfied {
        Ok(())
    } else {
        grant(site, args, receipt, deadline)
    };
    settle(site, args, receipt, attempt)
}

fn grant(site: &Site, args: &PlanArgs, receipt: &Receipt, deadline: i64) -> Result<(), String> {
    let id = project(args)?;
    let project = review(&site.home, &id)?;
    if Some(trusted(&id, &project)?) != receipt.review.after {
        return Err(CHANGED.into());
    }
    exact(site, args, &receipt.review, deadline)?;
    trust_reviewed(&site.home, &id, &project)
}
