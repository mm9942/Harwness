//! Optional private sender commissioning after a local worker claims its
//! own lease. Only a pre-created slot for that work, attempt and epoch is
//! selected. No general directory scans or suspension of other jobs.
use std::{
    fs::File,
    io::Write as _,
    num::{NonZeroU32, NonZeroU64},
    os::{fd::AsFd as _, unix::fs::MetadataExt as _},
    path::{Path, PathBuf},
    time::Duration,
};

use harw_fsutil::{OpenMode, open_beneath, open_dir_nofollow};
use harw_job_runtime::{JobClaim, JobKind};
use harw_protocol::internal_probe::runtime::RuntimeAttempt;
use harw_session_store::JobStore;
use harw_types::ContentDigest;
use tokio::sync::watch;

use super::{Pin, private_directory};

pub(super) const ENV: &str = "HARW_WORKER_ATTEMPT_DIRECTORY";
const MAX_WAIT: Duration = Duration::from_secs(60);

pub(super) struct Slot {
    path: PathBuf,
    id: (u64, u64),
    runtime: RuntimeAttempt,
}

impl Slot {
    pub(super) fn select(root: &Path, claim: &JobClaim) -> Result<Option<Self>, ()> {
        let runtime = RuntimeAttempt {
            work_id: claim.job.id.clone(),
            attempt: claim
                .job
                .attempts
                .checked_add(1)
                .and_then(NonZeroU32::new)
                .ok_or(())?,
            epoch: NonZeroU64::new(claim.token.epoch).ok_or(())?,
            lease_commitment: claim.token.endpoint_commitment(),
        };
        let work = root.join(ContentDigest::of(runtime.work_id.as_str().as_bytes()).to_string());
        let path = work.join(format!("{}-{}", runtime.attempt, runtime.epoch));
        match path.symlink_metadata() {
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(_) => return Err(()),
            Ok(_) => {}
        }
        let id = private_directory(&path).ok_or(())?;
        if private_directory(root).is_none()
            || private_directory(&work).is_none()
            || claim.job.kind != JobKind::Worker
        {
            return Err(());
        }
        Ok(Some(Self { path, id, runtime }))
    }

    fn announce(&self, claim: &JobClaim, jobs: &JobStore) -> Option<()> {
        let dir = File::from(open_dir_nofollow(&self.path).ok()?);
        let metadata = dir.metadata().ok()?;
        if self.id != (metadata.dev(), metadata.ino()) {
            return None;
        }
        let bytes = serde_json::to_vec(&serde_json::json!({
            "version": 1,
            "execution_session": super::super::durable_job_session_id(&self.runtime.work_id),
            "runtime": self.runtime,
            "expires_at": claim.lease.expires_at,
        }))
        .ok()?;
        jobs.with_admitted_endpoint_attempt(
            &self.runtime.work_id,
            self.runtime.attempt.get(),
            self.runtime.epoch.get(),
            self.runtime.lease_commitment,
            |actual| {
                if actual.scope != claim.scope
                    || actual.job.kind != JobKind::Worker
                    || private_directory(&self.path) != Some(self.id)
                {
                    return None;
                }
                let mut file = open_beneath(
                    dir.as_fd(),
                    Path::new("lease.json"),
                    OpenMode::write_create_new(0o600),
                )
                .ok()?;
                file.write_all(&bytes).ok()?;
                file.sync_all().ok()?;
                dir.sync_all().ok()
            },
        )
        .ok()??
    }

    pub(super) async fn grant(
        self,
        claim: &JobClaim,
        jobs: &JobStore,
        mut cancellation: watch::Receiver<bool>,
    ) -> Option<PathBuf> {
        if *cancellation.borrow() || cancellation.has_changed().is_err() {
            return None;
        }
        self.announce(claim, jobs)?;
        let grant = self.path.join("grant.toml");
        tokio::time::timeout(MAX_WAIT, async {
            loop {
                if private_directory(&self.path) != Some(self.id)
                    || !jobs.get(&self.runtime.work_id).is_ok_and(|record| {
                        record.scope == claim.scope
                            && record.admits_endpoint_attempt(
                                self.runtime.attempt.get(),
                                self.runtime.epoch.get(),
                                self.runtime.lease_commitment,
                                jiff::Timestamp::now(),
                            )
                    })
                {
                    return None;
                }
                match grant.symlink_metadata() {
                    Ok(_) => return Pin::open(&grant).map(|_| grant.clone()),
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                    Err(_) => return None,
                }
                tokio::select! {
                    biased;
                    _ = cancellation.wait_for(|requested| *requested) => return None,
                    () = tokio::time::sleep(Duration::from_millis(250)) => {}
                }
            }
        })
        .await
        .ok()
        .flatten()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        job_worker::prompt_claim_guard_tests::{
            admit, claim_as_worker, operator_scope, record, temp_dir,
        },
        test_support::{TestResult, ctx, some_or},
    };
    use harw_job_runtime::Budget;
    use std::{fs, os::unix::fs::PermissionsExt as _};

    #[test]
    fn only_a_prepared_local_attempt_exports_a_public_commitment() -> TestResult {
        let home = temp_dir()?;
        let root = home.path().join("enrollments");
        let jobs = JobStore::new(home.path());
        let job = record(
            "runtime",
            serde_json::json!({"prompt":"private task"}),
            Budget::unbounded(),
            operator_scope(),
        )?;
        admit(&jobs, &job)?;
        let claim = claim_as_worker(&jobs, "runtime")?;
        assert!(matches!(Slot::select(&root, &claim), Ok(None)));
        let work = root.join(ContentDigest::of(b"runtime").to_string());
        let path = work.join(format!("1-{}", claim.token.epoch));
        for directory in [&root, &work, &path] {
            fs::create_dir(directory).map_err(ctx("slot"))?;
            fs::set_permissions(directory, fs::Permissions::from_mode(0o700))
                .map_err(ctx("private slot"))?;
        }
        let slot = some_or(Slot::select(&root, &claim).ok().flatten(), "prepared slot")?;
        some_or(slot.announce(&claim, &jobs), "attempt proof")?;
        let bytes = fs::read_to_string(path.join("lease.json")).map_err(ctx("read proof"))?;
        assert!(!bytes.contains(&claim.token.nonce));
        assert!(!bytes.contains("private task"));
        let proof: serde_json::Value = serde_json::from_str(&bytes).map_err(ctx("decode"))?;
        assert_eq!(
            proof["runtime"]["lease_commitment"],
            serde_json::json!(claim.token.endpoint_commitment())
        );
        assert!(slot.announce(&claim, &jobs).is_none());
        let mut next = claim.clone();
        next.token.epoch += 1;
        assert!(matches!(Slot::select(&root, &next), Ok(None)));
        fs::set_permissions(&path, fs::Permissions::from_mode(0o755))
            .map_err(ctx("withdraw slot"))?;
        assert!(Slot::select(&root, &claim).is_err());
        Ok(())
    }
}
