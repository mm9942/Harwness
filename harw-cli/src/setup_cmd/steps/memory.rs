//! One hosted memory space of an assistant and its selection for one owner
//! device. This path cannot share a space or grant access to a record.

use std::fs::File;

use crate::setup_cmd::{
    flow::{
        BAD_ARGS, Change, Effect, Evidence, Goal, Identifiers, LocalRequest, NO_IDENTIFIERS,
        PlanArgs, Proof, Readback, Review, StepAdapter, private_home, unchanged,
    },
    journal::{Journal, Phase, Receipt},
    local::Site,
};

use super::HOSTED;

const NATIVE: &str = "harw uia memory";

pub(in crate::setup_cmd) struct MemorySpaceStep;

impl StepAdapter for MemorySpaceStep {
    fn validate(&self, args: &PlanArgs) -> Result<(), String> {
        Identifiers {
            instance: true,
            device: true,
            space: true,
            ..NO_IDENTIFIERS
        }
        .check(args)?;
        if args.space.as_deref().is_some_and(hosted::valid) {
            Ok(())
        } else {
            Err(BAD_ARGS.into())
        }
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
        Box::pin(hosted::select(site, args, receipt, deadline))
    }

    fn accepts(&self, phase: Phase, evidence: Evidence) -> bool {
        matches!(
            (phase, evidence),
            (Phase::Verified, Evidence::MemorySpaceSelected)
                | (
                    Phase::Blocked,
                    Evidence::MemorySpaceUnselected | Evidence::NotApplied
                )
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

    fn readback(&self) -> Option<Readback> {
        Some(Readback {
            domain: "harw.setup.reconcile-memory-space/v1",
            operation: "read_existing_state_only",
            flag: "writes_memory",
        })
    }

    fn read_back<'a>(
        &'a self,
        site: &'a Site,
        args: &'a PlanArgs,
        review: &'a Review,
        _proof: harw_types::ContentDigest,
        deadline: i64,
    ) -> Effect<'a> {
        Box::pin(hosted::read_back(site, args, review, deadline))
    }

    fn unsupported(&self) -> Option<&'static str> {
        (!HOSTED).then_some(NATIVE)
    }

    fn probes(&self) -> bool {
        true
    }

    fn repeatable(&self) -> bool {
        true
    }

    fn local_request(&self, _goal: Goal, _site: &Site, _root: &File) -> LocalRequest {
        Ok(None)
    }

    fn still_current(&self, site: &Site, _root: &File, args: &PlanArgs, receipt: &Receipt) -> bool {
        unchanged(site, args, &receipt.review)
    }
}

#[cfg(all(target_os = "linux", feature = "onion"))]
mod hosted {
    use harw_types::{ContentDigest, DeviceId};
    use serde::Deserialize;
    use serde_json::{Value, json};

    use super::*;
    use crate::{
        personal_uia_grant::{Target, require_delegate_owner},
        personal_uia_memory::{SetupSpace, setup_space, valid_fact_name},
        personal_uia_provision::local_assistants,
        setup_cmd::{
            flow::exact,
            local::{CHANGED, STORAGE, digest},
            steps::off_runtime,
        },
    };

    const INSTANCE: &str = "Aktive Instanz oder Mitgliedschaft nicht bestätigt. Mit harw uia list --device DEVICE prüfen.";
    const SPACE: &str = "Speicher geteilt, schreibgeschützt oder nicht erreichbar. Mit harw uia memory ausdrücklich verwalten.";

    pub(super) fn valid(space: &str) -> bool {
        valid_fact_name(space)
    }

    /// The part of the native status which this step relies on.
    #[derive(Deserialize)]
    struct Status {
        spaces: Vec<Space>,
        profile: Option<Selection>,
        profile_revision: u64,
        revision: u64,
    }

    #[derive(Deserialize)]
    struct Space {
        space: String,
        shared: bool,
        read_only: bool,
    }

    #[derive(Default, PartialEq, Eq, Deserialize)]
    struct Selection {
        read: Vec<String>,
        write: Option<String>,
    }

    impl Status {
        fn space(&self, name: &str) -> Option<&Space> {
            self.spaces.iter().find(|space| space.space == name)
        }

        fn selected(&self, name: &str) -> bool {
            self.space(name).is_some()
                && self
                    .profile
                    .as_ref()
                    .is_some_and(|profile| profile.read.iter().any(|read| read == name))
        }
    }

    struct Request<'a> {
        site: &'a Site,
        device: &'a str,
        instance: &'a str,
        space: &'a str,
        nonce: ContentDigest,
    }

    impl<'a> Request<'a> {
        fn new(site: &'a Site, args: &'a PlanArgs, nonce: ContentDigest) -> Result<Self, String> {
            Ok(Self {
                site,
                device: args.device.as_deref().ok_or(BAD_ARGS)?,
                instance: args.instance.as_deref().ok_or(BAD_ARGS)?,
                space: args.space.as_deref().ok_or(BAD_ARGS)?,
                nonce,
            })
        }

        fn call(
            &self,
            operation: SetupSpace<'_>,
            mutation: Option<&str>,
            confirm: Option<&str>,
        ) -> Result<Value, String> {
            let (home, device, instance) = (&self.site.home, self.device, self.instance);
            off_runtime(|| setup_space(home, device, instance, operation, mutation, confirm))
                .map_err(|_| SPACE.into())
        }

        fn status(&self) -> Result<Status, String> {
            serde_json::from_value(self.call(SetupSpace::Status, None, None)?)
                .map_err(|_| STORAGE.into())
        }

        /// One stable ID per review, so that a change is never made twice.
        fn mutation(&self, prefix: &str) -> Result<String, String> {
            let digest = digest(&("harw.setup.memory-mutation/v1", prefix, self.nonce))?;
            let id = format!(
                "{prefix}{}",
                data_encoding::HEXLOWER.encode(&digest.as_bytes()[..16])
            );
            if valid_fact_name(&id) {
                Ok(id)
            } else {
                Err(STORAGE.into())
            }
        }

        fn create_token(&self) -> Result<String, String> {
            let id = self.mutation("setup-create-")?;
            token(&self.call(SetupSpace::Create { space: self.space }, Some(&id), None)?)
        }

        fn create(&self, confirm: &str) -> Result<(), String> {
            let id = self.mutation("setup-create-")?;
            self.call(
                SetupSpace::Create { space: self.space },
                Some(&id),
                Some(confirm),
            )
            .map(|_| ())
        }

        fn select(&self, plan: &Plan, confirm: Option<&str>) -> Result<Value, String> {
            let id = self.mutation("setup-select-")?;
            let mut read = plan.current.read.clone();
            read.push(self.space.to_owned());
            self.call(
                SetupSpace::Select {
                    read,
                    write: plan.current.write.clone(),
                    expected_revision: plan.profile_revision,
                },
                Some(&id),
                confirm,
            )
        }
    }

    fn token(preview: &Value) -> Result<String, String> {
        preview["confirmation"]
            .as_str()
            .map(str::to_owned)
            .ok_or_else(|| STORAGE.into())
    }

    pub(super) fn prepare(site: &Site, root: &File, args: &PlanArgs) -> Result<Change, String> {
        let request = Request::new(site, args, ContentDigest::of(b"local preview"))?;
        let device = DeviceId::try_from_str(request.device).map_err(|_| BAD_ARGS)?;
        let (member, assistants) = local_assistants(&site.home, &device).map_err(|_| INSTANCE)?;
        let assistant = assistants
            .iter()
            .find(|row| row.instance == request.instance && row.active)
            .ok_or(INSTANCE)?;
        Ok(Change::check(
            digest(&(
                site.revision(root, &site.document(root)?)?,
                (
                    &member.device,
                    &member.node,
                    member.key_fingerprint,
                    member.issued_revision,
                ),
                (&assistant.instance, &assistant.definition),
                request.space,
            ))?,
            json!({
                "operation":"create_and_select_memory_space", "space":request.space,
                "instance":request.instance, "device":device, "shared":false,
                "record_grants":false, "selects_for_this_device_only":true,
                "keeps_other_read_spaces":true, "changes_write_target":false,
                "owner_proof_after_confirmation":true, "local_authhub_public_key_lookup":true,
                "native_command":NATIVE,
            }),
        ))
    }

    /// The live membership of exactly this active instance and profile.
    async fn member(
        site: &Site,
        args: &PlanArgs,
        review: &Review,
        deadline: i64,
    ) -> Result<ContentDigest, String> {
        let device = DeviceId::try_from_str(args.device.as_deref().ok_or(BAD_ARGS)?)
            .map_err(|_| BAD_ARGS)?;
        let instance = args.instance.as_deref().ok_or(BAD_ARGS)?;
        let target = Target::open_reviewed(&site.home, &device, Some(instance), |profile, _| {
            if profile != site.profile_name {
                return Err(CHANGED.into());
            }
            exact(site, args, review, deadline)
        })
        .await
        .map_err(|_| INSTANCE)?;
        if target.profile_name() != site.profile_name || !target.record().is_active() {
            return Err(CHANGED.into());
        }
        let member = target.member();
        require_delegate_owner(target.remote_dir(), member).map_err(|_| INSTANCE)?;
        let member = digest(&(
            target.record(),
            &member.device,
            &member.node,
            member.key_fingerprint,
            member.issued_revision,
        ))?;
        exact(site, args, review, deadline)?;
        Ok(member)
    }

    struct Plan {
        proof: ContentDigest,
        current: Selection,
        profile_revision: u64,
        selected: bool,
        /// The native confirmation, only where the space does not exist.
        create: Option<String>,
    }

    async fn reviewed(
        site: &Site,
        args: &PlanArgs,
        review: &Review,
        deadline: i64,
    ) -> Result<Plan, String> {
        let member = member(site, args, review, deadline).await?;
        let request = Request::new(site, args, review.nonce)?;
        let status = request.status()?;
        let create = match status.space(request.space) {
            Some(space) if space.shared || space.read_only => return Err(SPACE.into()),
            Some(_) => None,
            None => Some(request.create_token()?),
        };
        let selected = status.selected(request.space);
        let current = status.profile.unwrap_or_default();
        let proof = digest(&(
            "harw.setup.memory-space/v1",
            member,
            status.revision,
            status.profile_revision,
            &current.read,
            &current.write,
            &create,
            selected,
        ))?;
        exact(site, args, review, deadline)?;
        Ok(Plan {
            proof,
            current,
            profile_revision: status.profile_revision,
            selected,
            create,
        })
    }

    pub(super) async fn proof(
        site: &Site,
        args: &PlanArgs,
        review: &Review,
        deadline: i64,
    ) -> Result<ContentDigest, String> {
        Ok(reviewed(site, args, review, deadline).await?.proof)
    }

    pub(super) async fn select(
        site: &Site,
        args: &PlanArgs,
        receipt: &Receipt,
        deadline: i64,
    ) -> Result<Evidence, String> {
        let review = &receipt.review;
        let request = Request::new(site, args, review.nonce)?;
        let mut created = false;
        // The status below decides. A refusal here only stops what follows.
        let _attempt = apply(&request, args, receipt, deadline, &mut created).await;
        let status = request.status()?;
        if status.selected(request.space) {
            return Ok(Evidence::MemorySpaceSelected);
        }
        if created && status.space(request.space).is_some() {
            return Ok(Evidence::MemorySpaceUnselected);
        }
        if unchanged(site, args, review) {
            return Ok(Evidence::NotApplied);
        }
        Err(CHANGED.into())
    }

    async fn apply(
        request: &Request<'_>,
        args: &PlanArgs,
        receipt: &Receipt,
        deadline: i64,
        created: &mut bool,
    ) -> Result<(), String> {
        let (site, review) = (request.site, &receipt.review);
        let plan = reviewed(site, args, review, deadline).await?;
        if receipt.proof != Some(plan.proof) {
            return Err(CHANGED.into());
        }
        if let Some(confirm) = &plan.create {
            exact(site, args, review, deadline)?;
            *created = true;
            request.create(confirm)?;
        }
        let status = request.status()?;
        if status.space(request.space).is_none()
            || status.profile_revision != plan.profile_revision
            || status.profile.unwrap_or_default() != plan.current
        {
            return Err(CHANGED.into());
        }
        if plan.selected {
            return Ok(());
        }
        let confirm = token(&request.select(&plan, None)?)?;
        exact(site, args, review, deadline)?;
        request.select(&plan, Some(&confirm)).map(|_| ())
    }

    /// Membership and status only. The interrupted change is not repeated.
    pub(super) async fn read_back(
        site: &Site,
        args: &PlanArgs,
        review: &Review,
        deadline: i64,
    ) -> Result<Evidence, String> {
        member(site, args, review, deadline).await?;
        let request = Request::new(site, args, review.nonce)?;
        let status = request.status()?;
        exact(site, args, review, deadline)?;
        Ok(if status.selected(request.space) {
            Evidence::MemorySpaceSelected
        } else if status.space(request.space).is_some() {
            Evidence::MemorySpaceUnselected
        } else {
            Evidence::NotApplied
        })
    }
}

#[cfg(not(all(target_os = "linux", feature = "onion")))]
mod hosted {
    use harw_types::ContentDigest;

    use super::*;
    use crate::setup_cmd::steps::UNSUPPORTED;

    // Nothing is planned here. The name is only checked where it is used.
    pub(super) fn valid(_: &str) -> bool {
        true
    }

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

    pub(super) async fn select(
        _: &Site,
        _: &PlanArgs,
        _: &Receipt,
        _: i64,
    ) -> Result<Evidence, String> {
        Err(UNSUPPORTED.into())
    }

    pub(super) async fn read_back(
        _: &Site,
        _: &PlanArgs,
        _: &Review,
        _: i64,
    ) -> Result<Evidence, String> {
        Err(UNSUPPORTED.into())
    }
}
