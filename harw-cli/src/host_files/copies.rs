//! Copies between hosts and the workspace, as one stored transfer each.

use harw_protocol::cloud_files::EntryKind;
use harw_protocol::cloud_files_v2::{FileOrigin, valid_path};
use harw_sealed_files::client::HostError;
use harw_sealed_files::transfer::{
    CopyFile, DownloadFile, LocalError, LocalFiles as _, NewCopy, NewDownload, NewUpload,
    UploadFile,
};
use harw_tool_hosts::{CopyFrom, CopyOrder, CopyTo, HostFail, LocalPlace, is_protected};

use super::workspace::{WorkspaceFiles, local_tree, place_text};
use super::{Files, Host, blocking, engine_fail, notice};

const INCOMPLETE_FOLDER: &str = "The folder holds entries that this computer cannot see or name. \
                                 Nothing was started. Copy the wanted files or subfolders one by \
                                 one.";
const LONG_PATH: &str =
    "A path of the copy is too long or not valid for the target. Nothing was started.";
const PROTECTED: &str = "The folder holds entries of git or harw, which may not be written to the \
                         workspace. Nothing was started. Copy the other parts one by one.";
const NO_ATTACHMENTS: &str = "An attachment of the chat cannot be read here. Nothing was started.";

/// Paths are relative to what is copied; the empty one is the source itself.
struct HostTree {
    folders: Vec<String>,
    files: Vec<HostLeaf>,
}

struct HostLeaf {
    path: String,
    revision: String,
    size: Option<u64>,
}

fn last_name(path: &str) -> String {
    path.rsplit('/').next().unwrap_or(path).to_owned()
}

fn on_host(base: &FileOrigin, relative: &str) -> Result<FileOrigin, HostFail> {
    let path = if relative.is_empty() {
        base.path.clone()
    } else {
        format!("{}/{relative}", base.path)
    };
    if !valid_path(&path) {
        return Err(notice(LONG_PATH));
    }
    Ok(FileOrigin {
        export: base.export.clone(),
        path,
    })
}

fn in_workspace(base: &LocalPlace, relative: &str) -> Result<String, HostFail> {
    // Joining the empty path would add a slash, which is no other place.
    Ok(place_text(&base.root, &base.path.join(relative))?)
}

fn into_workspace(base: &LocalPlace, relative: &str) -> Result<String, HostFail> {
    if is_protected(&base.path.join(relative)) {
        return Err(notice(PROTECTED));
    }
    in_workspace(base, relative)
}

/// Everything below the source or nothing: a part left out would look like a
/// complete copy.
async fn host_tree(
    host: &Host,
    origin: &FileOrigin,
    revision: String,
    kind: EntryKind,
    size: Option<u64>,
) -> Result<HostTree, HostFail> {
    let EntryKind::Directory = kind else {
        return Ok(HostTree {
            folders: Vec::new(),
            files: vec![HostLeaf {
                path: String::new(),
                revision,
                size,
            }],
        });
    };
    let listing = host.client().await?.folder_files(origin).await?;
    if listing.left_out || listing.unreachable > 0 {
        return Err(notice(INCOMPLETE_FOLDER));
    }
    let below = format!("{}/", origin.path);
    let relative = |path: &str| {
        path.strip_prefix(&below)
            .filter(|path| !path.is_empty())
            .map(str::to_owned)
            .ok_or(HostError::Protocol)
    };
    // The target folder itself comes first.
    let mut folders = vec![String::new()];
    for folder in &listing.folders {
        folders.push(relative(folder)?);
    }
    let files = listing
        .files
        .into_iter()
        .map(|file| {
            Ok(HostLeaf {
                path: relative(&file.path)?,
                revision: file.revision,
                size: file.size,
            })
        })
        .collect::<Result<_, HostError>>()?;
    Ok(HostTree { folders, files })
}

/// The folders and files of a workspace source with their exact sizes. Blocks.
fn sized_tree(place: &LocalPlace) -> Result<(Vec<String>, Vec<(String, String, u64)>), HostFail> {
    let tree = local_tree(place)?;
    let files = tree
        .files
        .into_iter()
        .map(|path| {
            let text = in_workspace(place, &path)?;
            let size = WorkspaceFiles.source(&text)?.size()?;
            Ok((path, text, size))
        })
        .collect::<Result<_, HostFail>>()?;
    Ok((tree.folders, files))
}

fn all_on_host(base: &FileOrigin, paths: &[String]) -> Result<Vec<FileOrigin>, HostFail> {
    paths.iter().map(|path| on_host(base, path)).collect()
}

/// A checked copy that is not stored yet.
enum Planned {
    Copy(NewCopy),
    Download(NewDownload),
    Upload(NewUpload),
}

impl Files {
    /// Plans the whole copy, stores it once and lets it run in the background.
    pub(super) async fn start_copy(&self, order: CopyOrder) -> Result<String, HostFail> {
        let mut involved = Vec::new();
        let planned = match (order.from, order.to) {
            (
                CopyFrom::Host {
                    host,
                    origin,
                    revision,
                    kind,
                    size,
                },
                CopyTo::Host {
                    host: to,
                    target,
                    rule,
                },
            ) => {
                let (from, to) = (self.host(&host).await?, self.host(&to).await?);
                to.require_writable(&target.export)?;
                let tree = host_tree(&from, &origin, revision, kind, size).await?;
                let copy = NewCopy {
                    from: from.key.clone(),
                    to: to.key.clone(),
                    name: last_name(&origin.path),
                    folders: all_on_host(&target, &tree.folders)?,
                    files: tree
                        .files
                        .into_iter()
                        .map(|file| {
                            Ok(CopyFile {
                                origin: on_host(&origin, &file.path)?,
                                target: on_host(&target, &file.path)?,
                                revision: file.revision,
                                size: file.size,
                                rule: rule.clone(),
                            })
                        })
                        .collect::<Result<_, HostFail>>()?,
                };
                involved.extend([from, to]);
                Planned::Copy(copy)
            }
            (
                CopyFrom::Host {
                    host,
                    origin,
                    revision,
                    kind,
                    size,
                },
                CopyTo::Workspace { place, rule },
            ) => {
                let from = self.host(&host).await?;
                let tree = host_tree(&from, &origin, revision, kind, size).await?;
                let download = NewDownload {
                    host: from.key.clone(),
                    name: last_name(&origin.path),
                    folders: tree
                        .folders
                        .iter()
                        .map(|path| into_workspace(&place, path))
                        .collect::<Result<_, _>>()?,
                    files: tree
                        .files
                        .into_iter()
                        .map(|file| {
                            Ok(DownloadFile {
                                origin: on_host(&origin, &file.path)?,
                                place: into_workspace(&place, &file.path)?,
                                revision: file.revision,
                                size: file.size,
                                rule,
                            })
                        })
                        .collect::<Result<_, HostFail>>()?,
                };
                involved.push(from);
                Planned::Download(download)
            }
            (CopyFrom::Workspace(place), CopyTo::Host { host, target, rule }) => {
                let to = self.host(&host).await?;
                to.require_writable(&target.export)?;
                let name = place
                    .path
                    .file_name()
                    .and_then(|name| name.to_str())
                    .ok_or(LocalError::Failed)?
                    .to_owned();
                let (folders, files) = blocking(move || sized_tree(&place))
                    .await
                    .unwrap_or_else(|| Err(LocalError::Failed.into()))?;
                let upload = NewUpload {
                    host: to.key.clone(),
                    name,
                    folders: all_on_host(&target, &folders)?,
                    files: files
                        .into_iter()
                        .map(|(path, place, size)| {
                            Ok(UploadFile {
                                place,
                                size,
                                target: on_host(&target, &path)?,
                                rule: rule.clone(),
                            })
                        })
                        .collect::<Result<_, HostFail>>()?,
                };
                involved.push(to);
                Planned::Upload(upload)
            }
            (CopyFrom::Attachment(_), _) => return Err(notice(NO_ATTACHMENTS)),
            (CopyFrom::Workspace(_), CopyTo::Workspace { .. }) => {
                return Err(LocalError::Failed.into());
            }
        };
        let (disk, work) = self.hub.writer().await?;
        for host in &involved {
            // The folders may have taken a while. This also asks the enrolment
            // again, directly before the copy is stored.
            if self.hub.connect(host).await? {
                // Other transfers with this host lost their connection.
                work.engine.network_available();
            }
        }
        let stored = match planned {
            Planned::Copy(copy) => work.engine.enqueue_copy(copy).await,
            Planned::Download(download) => work.engine.enqueue_download(download).await,
            Planned::Upload(upload) => work.engine.enqueue_upload(upload).await,
        };
        let id = stored.map_err(engine_fail)?;
        if disk.remember(&work, &self.scope, &id).await.is_err() {
            // It runs all the same; only hosts.status cannot show it.
            tracing::warn!("a started transfer could not be added to the list of started jobs");
        }
        self.hub.run_transfers();
        Ok(id)
    }
}
