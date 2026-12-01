//! Durable custody for a create intent until the exact container is absent.

use std::{
    fs::{self, DirBuilder, File, OpenOptions},
    io::{self, Write},
    os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt},
    path::{Path, PathBuf},
};

use harw_fsutil::{AtomicWriteOptions, ensure_owned_directory, open_dir_nofollow, write_atomic};
use harw_tool_container::{ContainerId, ContainerPlan};

const RECEIPT_LIMIT: usize = 128;

pub(crate) struct ContainerReceipt {
    path: PathBuf,
    directory: File,
}

impl ContainerReceipt {
    pub(crate) fn reserve(root: &Path, plan: &ContainerPlan) -> io::Result<Self> {
        match DirBuilder::new().mode(0o700).create(root) {
            Ok(()) => {
                let parent = root
                    .parent()
                    .ok_or_else(|| io::Error::other("receipt parent"))?;
                File::open(parent)?.sync_all()?;
            }
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
            Err(error) => return Err(error),
        }
        let directory = File::from(open_dir_nofollow(root)?);
        ensure_owned_directory(&directory)?;
        if directory.metadata()?.permissions().mode() & 0o077 != 0 {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "public receipt directory",
            ));
        }
        let initial = receipt(plan, None, "create-pending");
        for slot in 0..RECEIPT_LIMIT {
            let path = root.join(format!("slot-{slot:03}.json"));
            let mut file = match OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(&path)
            {
                Ok(file) => file,
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
                Err(error) => return Err(error),
            };
            file.write_all(initial.as_bytes())?;
            file.sync_all()?;
            directory.sync_all()?;
            return Ok(Self { path, directory });
        }
        Err(io::Error::other("container receipt capacity exhausted"))
    }

    pub(crate) fn known(&self, plan: &ContainerPlan, id: &ContainerId) -> io::Result<()> {
        self.update(plan, Some(id), "remove-pending")
    }

    pub(crate) fn update(
        &self,
        plan: &ContainerPlan,
        id: Option<&ContainerId>,
        phase: &str,
    ) -> io::Result<()> {
        write_atomic(
            &self.path,
            receipt(plan, id, phase).as_bytes(),
            AtomicWriteOptions::private(),
        )
    }

    pub(crate) fn complete(&self) -> io::Result<()> {
        fs::remove_file(&self.path)?;
        self.directory.sync_all()
    }
}

fn receipt(plan: &ContainerPlan, id: Option<&ContainerId>, phase: &str) -> String {
    let (owner, run_id) = plan.run_owner();
    serde_json::json!({
        "schema": "harw.container-custody/v1",
        "name": plan.container_name(),
        "owner": owner,
        "run_id": run_id,
        "profile": plan.profile().as_str(),
        "engine": plan.executable(),
        "connection": plan.connection(),
        "container_id": id.map(ContainerId::as_str),
        "phase": phase,
        "worker_origin": plan.worker_origin(),
    })
    .to_string()
}
