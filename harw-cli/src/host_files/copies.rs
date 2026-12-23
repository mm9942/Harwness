//! Copies between hosts, the workspace and the files of the personal chat, as
//! one stored transfer each.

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

#[cfg(all(target_os = "linux", feature = "onion"))]
pub(super) use attached::{ATTACHMENT, SealedSource};
#[cfg(all(target_os = "linux", feature = "onion"))]
pub(crate) use attached::{AttachedFile, attached_file};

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
            (CopyFrom::Attachment(name), CopyTo::Host { host, target, rule }) => {
                let (place, size) = self
                    .attachment(&name)
                    .ok_or_else(|| notice(NO_ATTACHMENTS))?;
                let to = self.host(&host).await?;
                to.require_writable(&target.export)?;
                let upload = NewUpload {
                    host: to.key.clone(),
                    name,
                    folders: Vec::new(),
                    files: vec![UploadFile {
                        place,
                        size,
                        target,
                        rule,
                    }],
                };
                involved.push(to);
                Planned::Upload(upload)
            }
            (CopyFrom::Attachment(_), CopyTo::Workspace { .. }) => {
                return Err(notice(NO_ATTACHMENTS));
            }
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

/// Files that were attached to the personal chat. They stay sealed in their
/// store; the content is only decrypted into the memory of a running transfer.
#[cfg(all(target_os = "linux", feature = "onion"))]
mod attached {
    use std::path::Path;

    use harw_protocol::uia::AssistantInstanceRef;
    use harw_sealed_files::transfer::{LocalError, Source};
    use harw_types::{ContentDigest, ItemId};
    use serde::{Deserialize, Serialize};
    use zeroize::Zeroizing;

    use super::Files;
    use crate::session_serve_remote::personal_uia::open_stored_files;

    /// Start of the stored text of a place in the store of a chat.
    pub(in super::super) const ATTACHMENT: &str = "harw-attachment:";

    /// One file that a message of the chat holds. No `Debug`: name and digest
    /// are private.
    #[derive(Clone)]
    pub(crate) struct AttachedFile {
        name: String,
        size: u64,
        digest: ContentDigest,
        place: String,
    }

    impl AttachedFile {
        pub(crate) fn size(&self) -> u64 {
            self.size
        }

        pub(crate) fn digest(&self) -> ContentDigest {
            self.digest
        }

        #[cfg(test)]
        pub(crate) fn for_test(name: &str, content: &[u8]) -> Self {
            Self {
                name: name.to_owned(),
                size: content.len() as u64,
                digest: ContentDigest::of(content),
                place: format!("{ATTACHMENT}test"),
            }
        }
    }

    /// Everything that is needed to read the file again, also after a restart.
    #[derive(Serialize, Deserialize)]
    #[serde(deny_unknown_fields)]
    struct SealedPlace {
        directory: String,
        instance: AssistantInstanceRef,
        item: ItemId,
        digest: ContentDigest,
        size: u64,
    }

    /// The newest file with exactly this name in the conversation whose private
    /// directory this is. `None` also if the store cannot be read. Blocks.
    pub(crate) fn attached_file(
        instance: &AssistantInstanceRef,
        directory: &Path,
        name: &str,
    ) -> Option<AttachedFile> {
        let store = open_stored_files(instance, directory).ok()?;
        let (item, file) = store.named_file(name).ok()??;
        let place = SealedPlace {
            directory: directory.to_str()?.to_owned(),
            instance: instance.clone(),
            item,
            digest: file.digest,
            size: file.bytes,
        };
        let place = serde_json::to_string(&place).ok()?;
        Some(AttachedFile {
            name: file.name,
            size: file.bytes,
            digest: file.digest,
            place: format!("{ATTACHMENT}{place}"),
        })
    }

    impl Files {
        /// Place and size of the attachment that the sender of the message
        /// confirmed. A place is never accepted as a name.
        pub(super) fn attachment(&self, name: &str) -> Option<(String, u64)> {
            let file = self.attached.as_ref().filter(|file| file.name == name)?;
            Some((file.place.clone(), file.size))
        }
    }

    /// The whole content, at most as large as one attachment.
    pub(in super::super) struct SealedSource {
        bytes: Zeroizing<Vec<u8>>,
        read: usize,
    }

    impl SealedSource {
        pub(in super::super) fn open(place: &str) -> Result<Self, LocalError> {
            let place: SealedPlace = place
                .strip_prefix(ATTACHMENT)
                .and_then(|json| serde_json::from_str(json).ok())
                .ok_or(LocalError::Failed)?;
            let directory = Path::new(&place.directory);
            if !directory.is_absolute() {
                return Err(LocalError::Failed);
            }
            let store =
                open_stored_files(&place.instance, directory).map_err(|_| LocalError::Failed)?;
            let bytes = store
                .file_bytes(&place.item, place.digest)
                .map_err(|_| LocalError::Failed)?
                .ok_or(LocalError::Gone)?;
            if bytes.len() as u64 != place.size {
                return Err(LocalError::Failed);
            }
            Ok(Self { bytes, read: 0 })
        }
    }

    impl Source for SealedSource {
        fn size(&mut self) -> Result<u64, LocalError> {
            Ok(self.bytes.len() as u64)
        }

        fn read(&mut self, buffer: &mut [u8]) -> Result<usize, LocalError> {
            let rest = self.bytes.get(self.read..).unwrap_or_default();
            let count = rest.len().min(buffer.len());
            buffer[..count].copy_from_slice(&rest[..count]);
            self.read += count;
            Ok(count)
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn a_sealed_source_gives_every_byte_once() {
            let mut source = SealedSource {
                bytes: Zeroizing::new(b"abcde".to_vec()),
                read: 0,
            };
            assert!(matches!(source.size(), Ok(5)));
            let mut buffer = [0; 3];
            assert!(matches!(source.read(&mut buffer), Ok(3)));
            assert_eq!(&buffer, b"abc");
            assert!(matches!(source.read(&mut buffer), Ok(2)));
            assert_eq!(&buffer[..2], b"de");
            assert!(matches!(source.read(&mut buffer), Ok(0)));
        }

        #[test]
        fn only_a_complete_place_can_be_opened() {
            for place in ["photo.jpg", "harw-attachment:", "harw-attachment:{}"] {
                let opened = SealedSource::open(place);
                assert!(matches!(opened, Err(LocalError::Failed)), "{place}");
            }
        }
    }
}

#[cfg(not(all(target_os = "linux", feature = "onion")))]
impl Files {
    /// Only the personal chat of a gateway has attachments that can be read.
    fn attachment(&self, _name: &str) -> Option<(String, u64)> {
        None
    }
}
