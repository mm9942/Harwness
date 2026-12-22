//! Hold one incomplete file across the signed generation change. Old bytes
//! and the original ticket must never become part of the successor result.
use super::*;
use harw_protocol::cloud_files::{
    ChunkRequest, FileEntry, FilesCommand, FilesError, FilesReply, MAX_CHUNK_BYTES,
};
use std::{fs, os::unix::fs::PermissionsExt as _, path::PathBuf, process::Command};

pub(super) struct Folder(tempfile::TempDir);

impl Folder {
    pub(super) fn mount(
        host: &SessionHost,
        root: &Path,
        gateway: &NodeId,
        member: &VerifiedUserMembership,
    ) -> TestResult<Self> {
        let home = PathBuf::from(std::env::var_os("HOME").ok_or("missing fixture account home")?);
        let folder = tempfile::Builder::new()
            .permissions(fs::Permissions::from_mode(0o700))
            .prefix("harw-rotation-files-")
            .tempdir_in(home)?;
        fs::write(
            folder.path().join("rotation.bin"),
            vec![0x31; MAX_CHUNK_BYTES + 23],
        )?;
        let binary =
            std::env::var_os("HARW_FILES_TEST_ADMIN").ok_or("missing HARW_FILES_TEST_ADMIN")?;
        let policy = root.join("cloud-policy");
        let run = |args: &[&str]| -> TestResult {
            let result = Command::new(&binary)
                .arg("--state-dir")
                .arg(&policy)
                .arg("--source")
                .arg(gateway.as_str())
                .args(args)
                .output()?;
            if !result.status.success() {
                return Err("isolated Cloud Files fixture administration refused".into());
            }
            Ok(())
        };
        run(&["init"])?;
        let key = member
            .key_fingerprint
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect::<String>();
        let recipient = format!("{}={key}", member.device.as_str());
        run(&[
            "share-folder",
            "--path",
            folder.path().to_str().ok_or("invalid fixture folder")?,
            "--label",
            "Rotation",
            "--tenant",
            member.tenant.as_str(),
            "--recipient",
            &recipient,
            "--confirm",
        ])?;
        host.install_cloud_files(&policy, gateway.as_str())?;
        Ok(Self(folder))
    }

    pub(super) async fn open(self, port: RemotePort) -> TestResult<Download> {
        let (export, entry) = catalog(&port).await?;
        let (ticket, size) = open(&port, &export, &entry).await?;
        assert_eq!(size, (MAX_CHUNK_BYTES + 23) as u64);
        Ok(Download {
            folder: self,
            port,
            export,
            entry,
            ticket,
        })
    }
}

async fn catalog(port: &RemotePort) -> TestResult<(String, FileEntry)> {
    let FilesReply::Exports { exports } = port.cloud_files(FilesCommand::ListExports).await? else {
        return Err("missing fixture export".into());
    };
    let [export] = exports.as_slice() else {
        return Err("unexpected file export count".into());
    };
    assert_eq!(export.label, "Rotation");
    let FilesReply::Directory {
        entries,
        next_cursor: None,
    } = port
        .cloud_files(FilesCommand::ListDirectory {
            export_id: export.id.clone(),
            directory: None,
            hidden: false,
            cursor: None,
        })
        .await?
    else {
        return Err("missing fixture directory".into());
    };
    let [entry] = entries.as_slice() else {
        return Err("unexpected file entry count".into());
    };
    assert_eq!(entry.name, "rotation.bin");
    Ok((export.id.clone(), entry.clone()))
}

async fn open(port: &RemotePort, export: &str, entry: &FileEntry) -> TestResult<(String, u64)> {
    let FilesReply::Opened { ticket, size } = port
        .cloud_files(FilesCommand::OpenFile {
            export_id: export.to_owned(),
            entry: entry.id.clone(),
            expected_revision: entry.revision.clone(),
        })
        .await?
    else {
        return Err("open did not supply a ticket".into());
    };
    Ok((ticket, size))
}

pub(super) struct Download {
    folder: Folder,
    port: RemotePort,
    export: String,
    entry: FileEntry,
    ticket: String,
}

pub(super) struct Prefix(Download);

impl Download {
    pub(super) async fn take_prefix(self) -> TestResult<Prefix> {
        let first = self
            .port
            .cloud_file_chunk(ChunkRequest {
                ticket: self.ticket.clone(),
                offset: 0,
            })
            .await?;
        assert_eq!(first.offset, 0);
        assert!(first.final_sha256.is_none());
        assert_eq!(first.bytes.len(), MAX_CHUNK_BYTES);
        assert!(first.bytes.iter().all(|byte| *byte == 0x31));
        Ok(Prefix(self))
    }
}

impl Prefix {
    pub(super) async fn renew(
        self,
        owner: &Arc<MountedRollover>,
        cancel: &ConnectCancellation,
    ) -> TestResult {
        let prior = self.0;
        assert!(prior.port.connection().route_retired());
        let next = ChunkRequest {
            ticket: prior.ticket.clone(),
            offset: MAX_CHUNK_BYTES as u64,
        };
        assert!(prior.port.cloud_file_chunk(next.clone()).await.is_err());
        let fresh = acquire(owner, cancel, ClientChannel::Files).await?;
        assert!(!std::ptr::eq(fresh.connection(), prior.port.connection()));
        timeout(RPC, async {
            // The identical publisher and grant still apply. The renewed
            // socket alone must be sufficient to invalidate the old ticket.
            assert!(matches!(
                fresh.cloud_file_chunk(next).await,
                Err(PortError::Revoked)
            ));
            let replacement = vec![0x49; MAX_CHUNK_BYTES + 91];
            fs::write(prior.folder.0.path().join("rotation.bin"), &replacement)?;
            let (export, entry) = catalog(&fresh).await?;
            assert_eq!(export, prior.export);
            assert_ne!(entry.revision, prior.entry.revision);
            let mismatch = fresh
                .cloud_files(FilesCommand::OpenFile {
                    export_id: export.clone(),
                    entry: entry.id.clone(),
                    expected_revision: prior.entry.revision,
                })
                .await?;
            assert_eq!(
                mismatch,
                FilesReply::Failed {
                    error: FilesError::Changed
                }
            );
            let (ticket, size) = open(&fresh, &export, &entry).await?;
            assert_ne!(ticket, prior.ticket);
            assert_eq!(size, replacement.len() as u64);
            let mut verified = Vec::new();
            for index in 0..2 {
                let offset = verified.len() as u64;
                let part = fresh
                    .cloud_file_chunk(ChunkRequest {
                        ticket: ticket.clone(),
                        offset,
                    })
                    .await?;
                assert_eq!(part.offset, offset);
                verified.extend_from_slice(&part.bytes);
                if index == 0 {
                    assert!(part.final_sha256.is_none());
                } else {
                    use aws_lc_rs::digest::{SHA256, digest};
                    let hash = part.final_sha256.ok_or("incomplete successor transfer")?;
                    assert_eq!(&hash, digest(&SHA256, &verified).as_ref());
                }
            }
            assert!(verified == replacement);
            Ok::<_, Box<dyn std::error::Error + Send + Sync>>(())
        })
        .await?
    }
}
