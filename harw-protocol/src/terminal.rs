//! Bounded wire types for the authenticated Onion terminal connection.
//! Identity and authority come from the authenticated transport.

use serde::{Deserialize, Serialize};

/// Feature selected by the terminal Hello exchange.
pub const TERMINAL_FEATURE: &str = "terminal_v1";
/// Dedicated HTTP upgrade path.
pub const TERMINAL_WS_PATH: &str = "/v1/terminal-ws";
/// Dedicated RFC 6455 subprotocol.
pub const TERMINAL_WS_SUBPROTOCOL: &str = "harw.terminal.v1";
/// Single upgrade offer, ordered by the client's supported versions.
pub const TERMINAL_WS_OFFER: &str = "harw.terminal.v3, harw.terminal.v2, harw.terminal.v1";

/// The variant order is the contract behind [`TerminalVersion::at_least`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TerminalVersion {
    V1,
    V2,
    V3,
}

impl TerminalVersion {
    pub const fn subprotocol(self) -> &'static str {
        match self {
            Self::V1 => TERMINAL_WS_SUBPROTOCOL,
            Self::V2 => "harw.terminal.v2",
            Self::V3 => "harw.terminal.v3",
        }
    }

    pub const fn feature(self) -> &'static str {
        match self {
            Self::V1 => TERMINAL_FEATURE,
            Self::V2 => "terminal_v2",
            Self::V3 => "terminal_v3",
        }
    }

    /// Whether this version includes everything that `minimum` introduced.
    pub const fn at_least(self, minimum: Self) -> bool {
        self as u8 >= minimum as u8
    }
}
/// Text control envelope bound, applied before JSON decoding.
pub const MAX_TERMINAL_CONTROL_BYTES: usize = 4096;
/// Binary envelope bound, including the big-endian byte offset.
pub const MAX_TERMINAL_BINARY_BYTES: usize = MAX_TERMINAL_BLOCK_BYTES + 8;
/// Maximum decoded bytes in a single input/output block.
pub const MAX_TERMINAL_BLOCK_BYTES: usize = 16 * 1024;
/// Maximum rows or columns of the virtual terminal.
pub const MAX_TERMINAL_DIMENSION: u16 = 512;
/// Maximum UTF-8 bytes in a requested start folder.
pub const MAX_TERMINAL_DIRECTORY_BYTES: usize = 1024;

/// Untrusted requested terminal dimensions.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TerminalSize {
    pub rows: u16,
    pub cols: u16,
}

/// A validation refusal, not an authorization decision.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TerminalFrameError {
    InvalidControl,
    InvalidSize,
    InvalidBlock,
    UnexpectedOffset,
    OffsetOverflow,
    InvalidDirectory,
}

impl std::fmt::Display for TerminalFrameError {
    fn fmt(&self, out: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        out.write_str(match self {
            Self::InvalidControl => "invalid terminal control",
            Self::InvalidSize => "invalid terminal size",
            Self::InvalidBlock => "invalid terminal block",
            Self::UnexpectedOffset => "unexpected terminal offset",
            Self::OffsetOverflow => "terminal offset overflow",
            Self::InvalidDirectory => "invalid terminal directory",
        })
    }
}

impl std::error::Error for TerminalFrameError {}

impl TerminalSize {
    /// Validate dimensions before allocating an emulator or resizing a PTY.
    ///
    /// # Errors
    /// Zero or excessive dimensions are rejected.
    pub fn validate(self) -> Result<Self, TerminalFrameError> {
        if self.rows == 0
            || self.cols == 0
            || self.rows > MAX_TERMINAL_DIMENSION
            || self.cols > MAX_TERMINAL_DIMENSION
        {
            return Err(TerminalFrameError::InvalidSize);
        }
        Ok(self)
    }
}

/// Validate the spelling of a requested start folder. This checks the raw
/// string, because `Path::components` silently drops `.` parts. It neither
/// proves that the folder exists nor grants access to it.
///
/// # Errors
/// Rejects relative and oversized paths, control characters and `.` or `..` parts.
pub fn validate_directory(directory: &str) -> Result<&str, TerminalFrameError> {
    if !directory.starts_with('/')
        || directory.len() > MAX_TERMINAL_DIRECTORY_BYTES
        || directory.chars().any(char::is_control)
        || directory.split('/').any(|part| matches!(part, "." | ".."))
    {
        return Err(TerminalFrameError::InvalidDirectory);
    }
    Ok(directory)
}

/// Validate a decoded binary block against the receiver's expected offset.
/// Does not mutate state; advance only after the actual write/accept succeeds.
///
/// # Errors
/// Rejects empty/oversized blocks, gaps, replays and integer overflow.
pub fn next_block_offset(
    expected: u64,
    offset: u64,
    len: usize,
) -> Result<u64, TerminalFrameError> {
    if len == 0 || len > MAX_TERMINAL_BLOCK_BYTES {
        return Err(TerminalFrameError::InvalidBlock);
    }
    if expected != offset {
        return Err(TerminalFrameError::UnexpectedOffset);
    }
    let len = u64::try_from(len).map_err(|_| TerminalFrameError::OffsetOverflow)?;
    offset
        .checked_add(len)
        .ok_or(TerminalFrameError::OffsetOverflow)
}

/// Opaque server-assigned terminal and its attachment generation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TerminalHandle {
    pub id: String,
    pub epoch: u64,
}

impl TerminalHandle {
    pub fn is_valid(&self) -> bool {
        self.epoch > 0
            && self.id.len() == 32
            && self
                .id
                .bytes()
                .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TerminalProfileInfo {
    pub id: String,
    pub account: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TerminalLimits {
    pub max_block_bytes: u32,
    pub output_buffer_bytes: u32,
    pub detached_grace_secs: u32,
    pub idle_secs: u32,
    pub lifetime_secs: u32,
    pub sessions_per_device: u32,
    pub sessions_per_node: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TerminalState {
    Attached,
    Detached,
    Closing,
    Exited,
    Revoked,
    Lost,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TerminalSnapshot {
    pub handle: TerminalHandle,
    pub profile: String,
    pub open_request_id: String,
    pub state: TerminalState,
    pub size: TerminalSize,
    pub input_offset: u64,
    pub output_start: u64,
    pub output_end: u64,
    pub exit_code: Option<i32>,
    pub signal: Option<i32>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TerminalErrorCode {
    Denied,
    Unavailable,
    Invalid,
    Busy,
    Stale,
    NotFound,
    Backpressure,
    /// v3 only, in reply to `OpenIn`: the start folder is missing or refused.
    /// Nothing was started.
    DirectoryUnavailable,
    /// v3 only, in reply to `OpenIn`: the launcher predates start folders.
    /// Nothing was started.
    UpdateRequired,
}

impl std::fmt::Display for TerminalErrorCode {
    fn fmt(&self, out: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        out.write_str(match self {
            Self::Denied => "terminal grant refused",
            Self::Unavailable => "terminal unavailable",
            Self::Invalid => "invalid terminal request",
            Self::Busy => "terminal busy",
            Self::Stale => "stale terminal generation",
            Self::NotFound => "terminal not found",
            Self::Backpressure => "terminal input backpressure",
            Self::DirectoryUnavailable => "terminal start folder unavailable",
            Self::UpdateRequired => "terminal service needs an update",
        })
    }
}

impl std::error::Error for TerminalErrorCode {}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum TerminalClientControl {
    Hello {
        feature: String,
    },
    List,
    Open {
        request_id: String,
        profile: String,
        size: TerminalSize,
    },
    /// v3 only. `Open` with an absolute start folder on the host.
    OpenIn {
        request_id: String,
        profile: String,
        size: TerminalSize,
        directory: String,
    },
    Attach {
        handle: TerminalHandle,
        output_offset: u64,
    },
    Resize {
        size: TerminalSize,
    },
    Detach,
    Close {
        handle: TerminalHandle,
    },
    Status {
        handle: TerminalHandle,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum TerminalServerControl {
    Ready {
        feature: String,
        profiles: Vec<TerminalProfileInfo>,
        limits: TerminalLimits,
    },
    Listed {
        sessions: Vec<TerminalSnapshot>,
    },
    Opened {
        session: TerminalSnapshot,
    },
    Attached {
        session: TerminalSnapshot,
    },
    Resized {
        size: TerminalSize,
    },
    /// v2 only. The exact attached PTY still has the last confirmed grid.
    ResizeRefused {
        requested: TerminalSize,
        unchanged: TerminalSize,
    },
    Detached {
        session: TerminalSnapshot,
    },
    Status {
        session: TerminalSnapshot,
    },
    InputConsumed {
        offset: u64,
    },
    OutputGap {
        from: u64,
        to: u64,
    },
    Error {
        code: TerminalErrorCode,
    },
}

fn decode_control<'a, T: Deserialize<'a>>(bytes: &'a [u8]) -> Result<T, TerminalFrameError> {
    if bytes.len() > MAX_TERMINAL_CONTROL_BYTES {
        return Err(TerminalFrameError::InvalidControl);
    }
    serde_json::from_slice(bytes).map_err(|_| TerminalFrameError::InvalidControl)
}

impl TerminalClientControl {
    pub fn decode(bytes: &[u8]) -> Result<Self, TerminalFrameError> {
        let control = decode_control(bytes)?;
        if matches!(control, Self::List | Self::Detach) {
            // Serde's internally tagged unit variants can ignore map keys.
            #[derive(Deserialize)]
            #[serde(deny_unknown_fields)]
            struct UnitEnvelope<'a> {
                #[serde(rename = "type")]
                _kind: &'a str,
            }
            let _: UnitEnvelope<'_> = decode_control(bytes)?;
        }
        Ok(control)
    }
}

impl TerminalServerControl {
    pub fn decode(bytes: &[u8]) -> Result<Self, TerminalFrameError> {
        decode_control(bytes)
    }
}

/// One directional binary WebSocket message. Debug output omits terminal bytes.
#[derive(Clone, PartialEq, Eq)]
pub struct TerminalBlock {
    pub offset: u64,
    pub bytes: Vec<u8>,
}

impl std::fmt::Debug for TerminalBlock {
    fn fmt(&self, out: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        out.debug_struct("TerminalBlock")
            .field("offset", &self.offset)
            .field("len", &self.bytes.len())
            .finish()
    }
}

impl TerminalBlock {
    pub fn encode(&self) -> Result<Vec<u8>, TerminalFrameError> {
        next_block_offset(self.offset, self.offset, self.bytes.len())?;
        let mut out = Vec::with_capacity(8 + self.bytes.len());
        out.extend_from_slice(&self.offset.to_be_bytes());
        out.extend_from_slice(&self.bytes);
        Ok(out)
    }

    pub fn decode(bytes: &[u8]) -> Result<Self, TerminalFrameError> {
        if !(9..=MAX_TERMINAL_BINARY_BYTES).contains(&bytes.len()) {
            return Err(TerminalFrameError::InvalidBlock);
        }
        let Some((header, payload)) = bytes.split_first_chunk::<8>() else {
            return Err(TerminalFrameError::InvalidBlock);
        };
        let offset = u64::from_be_bytes(*header);
        next_block_offset(offset, offset, payload.len())?;
        Ok(Self {
            offset,
            bytes: payload.to_vec(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dimensions_are_bounded() {
        let valid = TerminalSize { rows: 24, cols: 80 };
        assert_eq!(valid.validate(), Ok(valid));
        for invalid in [
            TerminalSize { rows: 0, cols: 80 },
            TerminalSize { rows: 24, cols: 0 },
            TerminalSize {
                rows: 513,
                cols: 80,
            },
            TerminalSize {
                rows: 24,
                cols: 513,
            },
        ] {
            assert_eq!(invalid.validate(), Err(TerminalFrameError::InvalidSize));
        }
    }

    #[test]
    fn stream_offsets_reject_replay_gap_and_overflow() {
        assert_eq!(next_block_offset(10, 10, 8), Ok(18));
        assert_eq!(
            next_block_offset(18, 10, 8),
            Err(TerminalFrameError::UnexpectedOffset)
        );
        assert_eq!(
            next_block_offset(18, 19, 8),
            Err(TerminalFrameError::UnexpectedOffset)
        );
        assert_eq!(
            next_block_offset(u64::MAX, u64::MAX, 1),
            Err(TerminalFrameError::OffsetOverflow)
        );
        for len in [0, MAX_TERMINAL_BLOCK_BYTES + 1] {
            assert_eq!(
                next_block_offset(0, 0, len),
                Err(TerminalFrameError::InvalidBlock)
            );
        }
    }

    #[test]
    fn wire_size_refuses_identity_fields() {
        assert!(serde_json::from_str::<TerminalSize>(r#"{"rows":24,"cols":80,"uid":0}"#).is_err());
    }
}

#[cfg(test)]
mod terminal_contract_tests {
    use super::*;

    #[test]
    fn binary_terminal_block_has_one_exact_bounded_layout() -> Result<(), TerminalFrameError> {
        let block = TerminalBlock {
            offset: 7,
            bytes: vec![0, 0xff],
        };
        let encoded = block.encode()?;
        assert_eq!(encoded, [0, 0, 0, 0, 0, 0, 0, 7, 0, 0xff]);
        assert_eq!(TerminalBlock::decode(&encoded)?, block);
        assert_eq!(
            TerminalBlock::decode(&[0; 8]),
            Err(TerminalFrameError::InvalidBlock)
        );
        assert_eq!(
            TerminalBlock::decode(&[0xff; 9]),
            Err(TerminalFrameError::OffsetOverflow)
        );
        assert!(TerminalBlock::decode(&vec![0; MAX_TERMINAL_BLOCK_BYTES + 9]).is_err());
        Ok(())
    }

    #[test]
    fn terminal_controls_refuse_client_os_configuration() {
        let forged = br#"{"type":"open","request_id":"0123456789abcdef0123456789abcdef","profile":"ops","size":{"rows":24,"cols":80},"uid":0}"#;
        assert!(TerminalClientControl::decode(forged).is_err());
        assert!(TerminalClientControl::decode(br#"{"type":"list","uid":0}"#).is_err());
        assert_eq!(
            TerminalClientControl::decode(br#"{"type":"list"}"#),
            Ok(TerminalClientControl::List)
        );
        assert!(
            TerminalClientControl::decode(&vec![b' '; MAX_TERMINAL_CONTROL_BYTES + 1]).is_err()
        );
    }

    #[test]
    fn versions_are_ordered_and_the_client_offers_the_newest_first() {
        use TerminalVersion::{V1, V2, V3};

        assert_eq!(V3.subprotocol(), "harw.terminal.v3");
        assert_eq!(V3.feature(), "terminal_v3");
        for (version, includes) in [
            (V1, [true, false, false]),
            (V2, [true, true, false]),
            (V3, [true, true, true]),
        ] {
            assert_eq!(
                [V1, V2, V3].map(|minimum| version.at_least(minimum)),
                includes
            );
        }
        assert_eq!(
            TERMINAL_WS_OFFER,
            format!(
                "{}, {}, {}",
                V3.subprotocol(),
                V2.subprotocol(),
                V1.subprotocol()
            )
        );
    }

    #[test]
    fn a_start_folder_has_its_own_exact_control() -> Result<(), Box<dyn std::error::Error>> {
        let control = TerminalClientControl::OpenIn {
            request_id: "0123456789abcdef0123456789abcdef".into(),
            profile: "ops".into(),
            size: TerminalSize { rows: 24, cols: 80 },
            directory: "/srv/project".into(),
        };
        let mut wire = serde_json::to_value(&control)?;
        assert_eq!(wire["type"], "open_in");
        assert_eq!(wire["directory"], "/srv/project");
        let decode = |wire: &serde_json::Value| -> serde_json::Result<_> {
            Ok(TerminalClientControl::decode(&serde_json::to_vec(wire)?))
        };
        assert_eq!(decode(&wire)?, Ok(control));
        wire["uid"] = 0.into();
        assert_eq!(decode(&wire)?, Err(TerminalFrameError::InvalidControl));

        // An older control never carries a folder that its peer would ignore.
        let open = br#"{"type":"open","request_id":"0123456789abcdef0123456789abcdef","profile":"ops","size":{"rows":24,"cols":80},"directory":"/srv"}"#;
        assert!(TerminalClientControl::decode(open).is_err());
        Ok(())
    }

    #[test]
    fn start_folders_are_absolute_bounded_and_free_of_relative_parts() {
        let longest = format!("/{}", "a".repeat(MAX_TERMINAL_DIRECTORY_BYTES - 1));
        let multibyte = format!(
            "/a{}",
            "\u{e4}".repeat(MAX_TERMINAL_DIRECTORY_BYTES / 2 - 1)
        );
        assert_eq!(multibyte.len(), MAX_TERMINAL_DIRECTORY_BYTES);
        for valid in [
            "/",
            "/srv/project",
            "/srv/..x/x..",
            "/srv/...",
            longest.as_str(),
            multibyte.as_str(),
        ] {
            assert_eq!(validate_directory(valid), Ok(valid));
        }
        let too_long = format!("{longest}a");
        let too_many_bytes = format!("{multibyte}\u{e4}");
        assert!(too_many_bytes.chars().count() < MAX_TERMINAL_DIRECTORY_BYTES);
        for invalid in [
            "",
            "srv/project",
            "~/project",
            "/a/../b",
            "/a/..",
            "/a/.",
            "/./a",
            "/a\nb",
            "/a\u{7f}",
            "/a\0",
            too_long.as_str(),
            too_many_bytes.as_str(),
        ] {
            assert_eq!(
                validate_directory(invalid),
                Err(TerminalFrameError::InvalidDirectory)
            );
        }
    }
}
