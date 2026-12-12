//! Read-only, connection-scoped Cloud Files selectors. File contents travel
//! in dedicated binary responses, separate from JSON control envelopes.

use serde::{Deserialize, Serialize};

pub const MAX_CHUNK_BYTES: usize = 64 * 1024;
pub const WIRE_MINOR: u32 = 5;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case", deny_unknown_fields)]
pub enum FilesCommand {
    ListExports,
    ListDirectory {
        export_id: String,
        directory: Option<String>,
        hidden: bool,
        cursor: Option<String>,
    },
    OpenFile {
        export_id: String,
        entry: String,
        expected_revision: String,
    },
    Cancel {
        ticket: String,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileExport {
    pub id: String,
    pub label: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub absolute_path: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EntryKind {
    Directory,
    File,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileEntry {
    pub id: String,
    pub name: String,
    pub kind: EntryKind,
    pub size: Option<u64>,
    pub revision: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FilesError {
    NotShared,
    Revoked,
    Changed,
    TooLarge,
    Busy,
    Unavailable,
}

impl FilesError {
    #[must_use]
    pub fn into_port_error(self) -> crate::PortError {
        use crate::PortError;
        match self {
            Self::NotShared => PortError::NotFound,
            Self::Revoked => PortError::Revoked,
            Self::Changed => PortError::Protocol("cloud_files.changed".into()),
            Self::TooLarge => PortError::Protocol("cloud_files.too_large".into()),
            Self::Busy => PortError::Busy("cloud_files.busy".into()),
            Self::Unavailable => PortError::Transport("cloud_files.unavailable".into()),
        }
    }

    #[must_use]
    pub fn from_port_error(error: &crate::PortError) -> Option<Self> {
        use crate::PortError;
        match error {
            PortError::NotFound => Some(Self::NotShared),
            PortError::Revoked => Some(Self::Revoked),
            PortError::Busy(_) => Some(Self::Busy),
            PortError::Protocol(s) if s == "cloud_files.changed" => Some(Self::Changed),
            PortError::Protocol(s) if s == "cloud_files.too_large" => Some(Self::TooLarge),
            PortError::Transport(_) => Some(Self::Unavailable),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "result", rename_all = "snake_case", deny_unknown_fields)]
pub enum FilesReply {
    Exports {
        exports: Vec<FileExport>,
    },
    Directory {
        entries: Vec<FileEntry>,
        next_cursor: Option<String>,
    },
    Opened {
        ticket: String,
        size: u64,
    },
    Cancelled,
    Failed {
        error: FilesError,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ChunkRequest {
    pub ticket: String,
    pub offset: u64,
}

#[derive(Clone, PartialEq, Eq)]
pub struct FileChunk {
    pub offset: u64,
    pub bytes: Vec<u8>,
    pub final_sha256: Option<[u8; 32]>,
}

impl std::fmt::Debug for FileChunk {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("FileChunk")
            .field("offset", &self.offset)
            .field("length", &self.bytes.len())
            .field("complete", &self.final_sha256.is_some())
            .finish()
    }
}
