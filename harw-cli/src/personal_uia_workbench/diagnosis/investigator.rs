//! The permission of one conversation's assistant, for the tools of its turn.
//! Showing an offer reads files only. Anything missing or unreadable offers
//! nothing.

use std::{
    fs::File,
    io::ErrorKind,
    os::fd::AsFd as _,
    path::{Path, PathBuf},
    time::Duration,
};

use harw_fsutil::{ensure_owned_directory, open_dir_at};
use harw_session_host::{
    AssistantAdmission, HostError, membership::VerifiedUserMembership,
    uia_catalog::PersonalUiaRecord, uia_grants::UNTIL_REVOKED,
};
use jiff::Timestamp;

use super::{
    Result, Symptom, Target,
    investigate::{
        InvestigationReceipt, InvestigationRequest, InvestigationState, LIMIT, run_within,
    },
    requester::{State, UiaDiagnosticGrant, read},
};
use crate::{
    personal_uia_defense::{CheckLimits, Checked},
    personal_uia_grant::require_delegate_owner,
    personal_uia_provision::{STORE, open_private},
    personal_uia_workbench::{notebook_scope, setup::identity},
    session_serve::STATE_DIR_NAME,
    session_serve_remote::personal_uia::load_profile,
};

/// Ends what the network still holds after the result is there.
const SHUTDOWN: Duration = Duration::from_secs(2);
/// A recording leaves this much for the reads before it.
const CAPTURE_ROOM: Duration = Duration::from_secs(30);

/// What can be investigated now.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct InvestigationOffer {
    /// Seconds of the one approved recording, if it is unused.
    pub(crate) capture: Option<u16>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Refused {
    NotAllowed,
    Budget,
    Busy,
    /// It may have been started.
    Unknown,
}

impl Refused {
    pub(crate) fn text(self) -> &'static str {
        match self {
            Self::NotAllowed => {
                "This check is not allowed now, or its permission ended while it ran. There is no result."
            }
            Self::Budget => {
                "The owner's limit for these checks is used up for now. Nothing was started."
            }
            Self::Busy => "The permission is in use at the moment. Nothing was started.",
            Self::Unknown => "The outcome is unknown. Do not repeat this check.",
        }
    }
}

impl From<HostError> for Refused {
    fn from(error: HostError) -> Self {
        match error {
            HostError::Busy(_) => Self::Busy,
            HostError::Revoked | HostError::Denied(_) | HostError::NotFound => Self::NotAllowed,
            _ => Self::Unknown,
        }
    }
}

/// One authenticated conversation whose assistant may investigate.
pub(crate) struct Investigator {
    home: PathBuf,
    remote: PathBuf,
    profile: String,
    identity: (u64, u64),
    record: PersonalUiaRecord,
    /// The device of the conversation. It can differ from the one that gave
    /// the permission, but both must be current owner devices.
    member: VerifiedUserMembership,
    expires_at: Timestamp,
}

impl Investigator {
    pub(crate) fn new(
        home: &Path,
        admission: &AssistantAdmission,
        record: &PersonalUiaRecord,
    ) -> Option<Self> {
        let profile = harw_home::active_profile_name(home);
        let remote = harw_home::profile_dir(home, &profile)
            .ok()?
            .join(STATE_DIR_NAME)
            .join("remote");
        let identity = identity(&open_private(&remote).ok()?).ok()?;
        (admission.instance().key == record.instance).then(|| Self {
            home: home.to_owned(),
            remote,
            profile,
            identity,
            record: record.clone(),
            member: admission.member().clone(),
            expires_at: admission.expires_at(),
        })
    }

    /// For listing the offer of this assistant and for its checks of findings.
    pub(crate) fn local(target: &Target) -> Option<Self> {
        Some(Self {
            home: target.home().to_owned(),
            remote: target.remote_dir().to_owned(),
            profile: target.profile_name().to_owned(),
            identity: target.directory_identity().ok()?,
            record: target.record().clone(),
            member: target.member().clone(),
            expires_at: UNTIL_REVOKED,
        })
    }

    /// The directory of the assistant, while the conversation is allowed.
    fn admitted(&self, now: Timestamp) -> Result<File> {
        let shared = self.remote.join("private-writer-v1").symlink_metadata();
        if now >= self.expires_at
            || !self.record.is_active()
            || harw_home::active_profile_name(&self.home) != self.profile
            || !matches!(shared, Err(error) if error.kind() == ErrorKind::NotFound)
        {
            return Err(HostError::Revoked);
        }
        require_delegate_owner(&self.remote, &self.member)?;
        let remote = open_private(&self.remote)?;
        if identity(&remote)? != self.identity {
            return Err(HostError::Revoked);
        }
        let key = &self.record.instance;
        let slot = load_profile(&remote)?.slot(key).ok_or(HostError::Revoked)?;
        let state = open_dir_at(remote.as_fd(), Path::new(STORE))?;
        ensure_owned_directory(&state)?;
        slot.open_root(&state, key)
    }

    /// The stored state, if it holds a current permission for this assistant.
    fn permitted(&self, now: Timestamp) -> Option<State> {
        let directory = self.admitted(now).ok()?;
        let scope = notebook_scope(&self.record).ok()?;
        let state = read(&directory, scope).ok()?;
        state
            .granted(now)
            .is_some_and(|grant| grant.instance == self.record.instance.instance_id)
            .then_some(state)
    }

    /// None if nothing can be investigated now.
    pub(crate) fn offer(&self) -> Option<InvestigationOffer> {
        let now = Timestamp::now();
        let state = self.permitted(now)?;
        let grant = state.granted(now)?;
        state.affords(grant, now).then(|| InvestigationOffer {
            capture: grant.capture.map(|permit| permit.seconds),
        })
    }

    /// Whether the owner's device still belongs to exactly this conversation.
    fn same(&self, target: &Target) -> bool {
        target.profile_name() == self.profile
            && target.remote_dir() == self.remote
            && *target.record() == self.record
            && target.member().tenant == self.member.tenant
            && target.member().user_id == self.member.user_id
            && target
                .directory_identity()
                .is_ok_and(|identity| identity == self.identity)
    }

    /// Investigate once. Blocks, and must not run on a thread that drives a
    /// runtime. The caller never repeats a call by itself.
    pub(crate) fn investigate(
        &self,
        request: InvestigationRequest,
    ) -> std::result::Result<InvestigationReceipt, Refused> {
        let now = Timestamp::now();
        let state = self.permitted(now).ok_or(Refused::NotAllowed)?;
        let grant = state.granted(now).ok_or(Refused::NotAllowed)?;
        self.send(&state, grant, request, LIMIT)
    }

    /// One check for a security finding within the bounds the owner set for
    /// it. Blocks like [`Self::investigate`] and is never repeated.
    pub(crate) fn check(&self, limits: &CheckLimits) -> std::result::Result<Checked, Refused> {
        let now = Timestamp::now();
        let state = self.permitted(now).ok_or(Refused::NotAllowed)?;
        let grant = state
            .granted(now)
            .ok_or(Refused::NotAllowed)?
            .narrowed(limits)?;
        let limit = Duration::from_secs(u64::from(limits.max_secs));
        // Without enough time the approval stays unused.
        let capture = grant.capture.is_some_and(|permit| {
            Duration::from_secs(u64::from(permit.seconds)) + CAPTURE_ROOM <= limit
        });
        let request = InvestigationRequest {
            symptom: Symptom::Other,
            capture,
        };
        let receipt = self.send(&state, &grant, request, limit)?;
        let result = receipt
            .investigation
            .as_ref()
            .and_then(|result| serde_json::to_value(result).ok())
            .ok_or(Refused::Unknown)?;
        Ok(Checked {
            partial: receipt.state == InvestigationState::Partial,
            observed_unix: receipt.observed_at.as_second(),
            result,
        })
    }

    /// Starts within `limit` what the stored state still affords.
    fn send(
        &self,
        state: &State,
        grant: &UiaDiagnosticGrant,
        request: InvestigationRequest,
        limit: Duration,
    ) -> std::result::Result<InvestigationReceipt, Refused> {
        if request.capture && grant.capture.is_none() {
            return Err(Refused::NotAllowed);
        }
        if !state.affords(grant, Timestamp::now()) {
            return Err(Refused::Budget);
        }
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(|_| Refused::NotAllowed)?;
        let outcome = runtime.block_on(async {
            let instance = Some(grant.instance.as_str());
            let target = Target::open(&self.home, &grant.binding.device, instance)
                .await
                .map_err(|_| Refused::NotAllowed)?;
            if !self.same(&target) {
                return Err(Refused::NotAllowed);
            }
            Ok(run_within(&self.home, &target, grant, request, limit).await?)
        });
        runtime.shutdown_timeout(SHUTDOWN);
        let receipt = outcome?;
        // The device of the conversation can have been removed meanwhile.
        if receipt.investigation.is_none() || self.admitted(Timestamp::now()).is_err() {
            return Err(Refused::NotAllowed);
        }
        Ok(receipt)
    }
}
