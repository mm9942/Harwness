//! Model access in an explicitly selected local work root. The status reply
//! has no transcript, worker output, lease token, endpoint or acceptance text.

use std::{
    num::NonZeroU64,
    os::unix::fs::MetadataExt as _,
    path::{Path, PathBuf},
    sync::{Arc, OnceLock},
};

use harw_job_runtime::StoredJob;
use harw_operations::{OpError, OpOutput};
use harw_ops::work_driver::personal::PersonalDriverControl;
use harw_runtime::model::PersonalWorkAdmission;
use harw_session_host::{HostError, uia_grants::PersonalUiaGrantState};
use harw_session_store::{CancelRequest, JobStore};
use harw_types::{ContentDigest, PermissionTier, SessionId};
use jiff::Timestamp;
use serde_json::json;

use super::{owner_admission, owner_fingerprint, unavailable};
use crate::personal_uia_grant::{Target, active_device};

type Workspace = Arc<OnceLock<(PathBuf, ContentDigest)>>;

struct Control {
    session: SessionId,
    home: PathBuf,
    target: Arc<Target>,
    admission: PersonalWorkAdmission,
    workspace: Workspace,
    endpoint: ContentDigest,
    epoch: NonZeroU64,
    grant: PersonalUiaGrantState,
    allow_stop: bool,
}

fn owner(target: &Target, stop: bool) -> Result<ContentDigest, HostError> {
    let device = active_device(target.remote_dir(), target.member())?;
    if device.tier != PermissionTier::Owner || (stop && !device.approve_optin) {
        return Err(unavailable());
    }
    // The device file has no monotonic approval revision. Bind a stop
    // proposal to the precise policy image even across disable/re-enable.
    let path = target
        .remote_dir()
        .join(harw_node_listener::identity::REGISTRY_FILE);
    let file = harw_fsutil::open_nofollow(&path, harw_fsutil::OpenMode::read_only())?;
    let meta = file.metadata()?;
    let snapshot = serde_json::to_vec(&(
        "harw/personal-work-driver/device-policy/v1",
        meta.dev(),
        meta.ino(),
        meta.ctime(),
        meta.ctime_nsec(),
        meta.len(),
    ))
    .map_err(|_| unavailable())?;
    Ok(ContentDigest::of(&snapshot))
}

/// A pre-existing chat grant never grants activity or job cancellation. A
/// missing activity grant keeps both model operations out of the registry.
pub(crate) fn bind(
    session: &SessionId,
    home: &Path,
    target: Arc<Target>,
    admission: PersonalWorkAdmission,
    workspace: Workspace,
    endpoint: ContentDigest,
    allow_stop: bool,
) -> Result<Option<Arc<dyn PersonalDriverControl>>, String> {
    let grants = target.with_current_work_directory_at_live_epoch(|_, _, record, epoch| {
        owner(&target, allow_stop)?;
        crate::personal_uia_cycle::require_local_writer(&target)?;
        if !record.lifecycle.visible_at(epoch) {
            return Err(unavailable());
        }
        let grant = target.current_send_grant()?;
        target.with_exact_activity_grant(epoch, &grant, || Ok((epoch, grant.clone())))
    });
    let Ok((epoch, grant)) = grants else {
        return if allow_stop {
            Err("Stoppprüfungen benötigen ein aktives Owner-Gerät mit approve, Nachrichten- und Aktivitätsfreigabe.".into())
        } else {
            Ok(None)
        };
    };
    Ok(Some(Arc::new(Control {
        session: session.clone(),
        home: home.to_owned(),
        target,
        admission,
        workspace,
        endpoint,
        epoch,
        grant,
        allow_stop,
    })))
}

impl Control {
    fn apply(
        &self,
        jobs: &JobStore,
        observed: &StoredJob,
        stop_review: Option<ContentDigest>,
    ) -> Result<OpOutput, HostError> {
        if !(self.admission)() || (stop_review.is_some() && !self.allow_stop) {
            return Err(unavailable());
        }
        let (cwd, _) = self.workspace.get().ok_or_else(unavailable)?;
        let target = &self.target;
        let work = &observed.job.id;
        target.with_current_work_directory_at_live_epoch(|directory, _, record, epoch| {
            let policy = owner(target, self.allow_stop)?;
            if epoch != self.epoch || !record.lifecycle.visible_at(epoch)
                || !crate::personal_uia_lifecycle::hosted_here(&self.home, record)
                || self.grant != target.current_send_grant()?
            {
                return Err(unavailable());
            }
            target.with_exact_activity_grant(epoch, &self.grant, || {
                let (local_jobs, approved) = owner_admission(
                    &self.home, cwd, target, directory, record, work,
                )?;
                if local_jobs.root() != jobs.root()
                    || &approved.job != observed
                    || approved.origin.endpoint != self.endpoint
                    || !harw_ops::work_driver::has_admitted_launch(observed)
                {
                    return Err(unavailable());
                }
                let selector = approved.selector(epoch);
                let continuation = approved.continuation;
                let status = approved.status(&selector, Timestamp::now())?;
                let review = if self.allow_stop {
                    jobs.personal_driver_stop_review(observed)?
                } else {
                    None
                };
                let token = review.map(|attempt| {
                    let owner = owner_fingerprint(target.member()).map_err(|_| unavailable())?;
                    let bytes = serde_json::to_vec(&(
                        "harw.personal-uia.operator-stop/v1", &self.session, owner, &self.grant,
                        policy, &selector, continuation, attempt,
                    )).map_err(|_| unavailable())?;
                    Ok::<_, HostError>(ContentDigest::of(&bytes))
                }).transpose()?;
                if let Some(requested) = stop_review {
                    if token != Some(requested) {
                        return Err(unavailable());
                    }
                    let transition = jobs.stop_personal_driver(
                        work, review.ok_or_else(unavailable)?, self.grant.expires_at,
                        &CancelRequest {
                            cancelled_at: Timestamp::now(),
                            cancelled_by: observed.scope.submitter().clone(),
                            reason: "Operator approved stopping the reviewed personal WorkDriver attempt".into(),
                        },
                    )?;
                    return Ok(OpOutput {
                        text: format!("WorkDriver {} cancellation recorded at revision {}.", work.as_str(), transition.revision),
                        data: Some(json!({
                            "job_id": work, "state": "cancelled", "revision": transition.revision,
                        })),
                    });
                }
                let mut data = json!({
                    "job_id": work,
                    "state": status.state,
                    "revision": status.job_revision,
                    "attempt_epoch": status.attempt_epoch,
                    "updated_at": status.updated_at,
                });
                if let Some(token) = token {
                    data["stop_review"] = json!(token);
                }
                if Timestamp::now() >= self.grant.expires_at {
                    return Err(unavailable());
                }
                Ok(OpOutput { text: data.to_string(), data: Some(data) })
            })
        })
    }
}

impl PersonalDriverControl for Control {
    fn session(&self) -> &SessionId {
        &self.session
    }

    fn allow_reviewed_stop(&self) -> bool {
        self.allow_stop
    }

    fn perform(
        &self,
        jobs: &JobStore,
        observed: &StoredJob,
        stop_review: Option<ContentDigest>,
    ) -> Result<OpOutput, OpError> {
        self.apply(jobs, observed, stop_review).map_err(|_| {
            OpError::NotAvailable("Personal WorkDriver approval or attempt is unavailable.".into())
        })
    }
}
