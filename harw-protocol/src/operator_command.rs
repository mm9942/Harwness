//! Wire types for the independently granted human operator command port.

use std::fmt;

use harw_types::NodeId;
use serde::{Deserialize, Serialize};

pub const PATH: &str = "/harw/operator-command/v1";
pub const SUBPROTOCOL: &str = "harw.operator-command.v1";
pub const MAX_CONTROL_BYTES: usize = 32 * 1024;
pub const MAX_PROFILES: usize = 8;
pub const MAX_OUTPUT_BYTES: usize = 64 * 1024;
pub const MAX_BLOCK_BYTES: usize = 4096;
pub const OWNER_HOST_PROFILE: &str = "owner-root";
pub const OWNER_HOST_CWD: &str = "/root";

#[derive(Clone, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct CommandSpec {
    pub node: NodeId,
    pub profile: String,
    pub cwd: String,
    pub argv: Vec<String>,
}

impl fmt::Debug for CommandSpec {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("CommandSpec")
            .field("node", &self.node)
            .field("profile", &self.profile)
            .field("cwd", &self.cwd)
            .field("argc", &self.argv.len())
            .finish()
    }
}

impl CommandSpec {
    pub fn digest(&self) -> Result<[u8; 32], Refusal> {
        if !valid_profile_cwd(&self.profile, &self.cwd) || !valid_argv(&self.argv) {
            return Err(Refusal::Invalid);
        }
        let data = serde_json::to_vec(self).map_err(|_| Refusal::Invalid)?;
        let digest = blake3::derive_key("harw human operator command spec v1", &data);
        Ok(digest)
    }
}

/// Whether an identifier is reserved for an explicitly reviewed host profile.
#[must_use]
pub fn is_owner_host_profile(id: &str) -> bool {
    id == OWNER_HOST_PROFILE || id.starts_with("owner-root-")
}

/// Validate the profile/cwd pair carried by command specs, receipts and status.
#[must_use]
pub fn valid_profile_cwd(profile: &str, cwd: &str) -> bool {
    valid_selector(profile)
        && if is_owner_host_profile(profile) {
            profile != "owner-root-" && cwd == OWNER_HOST_CWD
        } else {
            valid_selector(cwd)
        }
}

pub fn valid_selector(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 64
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
}

pub fn valid_argv(argv: &[String]) -> bool {
    let Some(program) = argv.first() else {
        return false;
    };
    if !(program.starts_with("/usr/bin/") || program.starts_with("/bin/"))
        || program[1..]
            .split('/')
            .any(|piece| matches!(piece, "" | "." | ".."))
    {
        return false;
    }
    argv.len() <= 16
        && argv
            .iter()
            .all(|arg| arg.len() <= 256 && !arg.chars().any(char::is_control))
        && argv.iter().map(String::len).sum::<usize>() <= 512
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Receipt {
    pub request_id: String,
    pub digest: [u8; 32],
}

impl Receipt {
    pub fn is_valid(&self) -> bool {
        self.request_id.len() == 32 && self.request_id.bytes().all(lower_hex)
    }

    pub fn token(&self) -> String {
        use fmt::Write as _;
        let mut token = format!("{}:", self.request_id);
        for byte in self.digest {
            let _ = write!(token, "{byte:02x}");
        }
        token
    }

    pub fn parse(token: &str) -> Result<Self, Refusal> {
        let (request_id, digest_hex) = token.split_once(':').ok_or(Refusal::Invalid)?;
        if digest_hex.len() != 64 || !digest_hex.bytes().all(lower_hex) {
            return Err(Refusal::Invalid);
        }
        let mut digest = [0; 32];
        for (index, byte) in digest.iter_mut().enumerate() {
            let offset = index * 2;
            *byte = u8::from_str_radix(&digest_hex[offset..offset + 2], 16)
                .map_err(|_| Refusal::Invalid)?;
        }
        let receipt = Self {
            request_id: request_id.into(),
            digest,
        };
        receipt
            .is_valid()
            .then_some(receipt)
            .ok_or(Refusal::Invalid)
    }
}

fn lower_hex(byte: u8) -> bool {
    byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte)
}

#[derive(Clone, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ProfileInfo {
    pub id: String,
    pub account: String,
    pub cwd: String,
    pub argv: Vec<String>,
}

impl fmt::Debug for ProfileInfo {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("ProfileInfo")
            .field("id", &self.id)
            .field("account", &self.account)
            .field("cwd", &self.cwd)
            .field("argc", &self.argv.len())
            .finish()
    }
}

impl ProfileInfo {
    pub fn is_valid(&self) -> bool {
        valid_selector(&self.account)
            && (self.account == "root") == is_owner_host_profile(&self.id)
            && valid_profile_cwd(&self.id, &self.cwd)
            && valid_argv(&self.argv)
    }

    pub fn matches(&self, spec: &CommandSpec) -> bool {
        self.id == spec.profile && self.cwd == spec.cwd && self.argv == spec.argv
    }

    pub fn fingerprint(&self) -> Result<[u8; 32], Refusal> {
        if !self.is_valid() {
            return Err(Refusal::Invalid);
        }
        let data = serde_json::to_vec(self).map_err(|_| Refusal::Invalid)?;
        let domain = if is_owner_host_profile(&self.id) {
            "harw owner host fixed operator command launcher profile v1"
        } else {
            "harw fixed operator command launcher profile v1"
        };
        Ok(blake3::derive_key(domain, &data))
    }
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum CommandState {
    Pending,
    Running,
    Cancelling,
    Exited,
    Cancelled,
    Revoked,
    TimedOut,
    Refused,
    OutcomeUnknown,
}

impl CommandState {
    pub fn is_final(self) -> bool {
        !matches!(self, Self::Pending | Self::Running | Self::Cancelling)
    }
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct CommandStatus {
    pub receipt: Receipt,
    pub profile: String,
    pub cwd: String,
    pub state: CommandState,
    pub exit_code: Option<i32>,
    pub signal: Option<i32>,
    pub stdout_bytes: u64,
    pub stderr_bytes: u64,
    pub stdout_truncated: bool,
    pub stderr_truncated: bool,
}

impl CommandStatus {
    pub fn is_valid(&self) -> bool {
        self.receipt.is_valid()
            && valid_profile_cwd(&self.profile, &self.cwd)
            && self.stdout_bytes <= MAX_OUTPUT_BYTES as u64
            && self.stderr_bytes <= MAX_OUTPUT_BYTES as u64
            && match (self.state, self.exit_code, self.signal) {
                (CommandState::Exited, None, None) => false,
                (_, None, None) => true,
                (
                    CommandState::Exited
                    | CommandState::Cancelled
                    | CommandState::Revoked
                    | CommandState::TimedOut,
                    Some(code),
                    None,
                ) => (0..=255).contains(&code),
                (
                    CommandState::Exited
                    | CommandState::Cancelled
                    | CommandState::Revoked
                    | CommandState::TimedOut,
                    None,
                    Some(signal),
                ) => (1..=127).contains(&signal),
                _ => false,
            }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Channel {
    Stdout,
    Stderr,
}

pub struct OutputBlock {
    pub channel: Channel,
    pub offset: u64,
    pub bytes: Vec<u8>,
}

impl fmt::Debug for OutputBlock {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("OutputBlock")
            .field("channel", &self.channel)
            .field("offset", &self.offset)
            .field("len", &self.bytes.len())
            .finish()
    }
}

impl OutputBlock {
    pub fn end(&self) -> Option<u64> {
        self.offset
            .checked_add(self.bytes.len() as u64)
            .filter(|end| {
                !self.bytes.is_empty()
                    && self.bytes.len() <= MAX_BLOCK_BYTES
                    && *end <= MAX_OUTPUT_BYTES as u64
            })
    }

    pub fn encode(self) -> Result<Vec<u8>, Refusal> {
        self.end().ok_or(Refusal::Invalid)?;
        let mut frame = Vec::with_capacity(9 + self.bytes.len());
        frame.push(match self.channel {
            Channel::Stdout => 0,
            Channel::Stderr => 1,
        });
        frame.extend_from_slice(&self.offset.to_be_bytes());
        frame.extend_from_slice(&self.bytes);
        Ok(frame)
    }

    pub fn decode(frame: &[u8]) -> Result<Self, Refusal> {
        if !(10..=MAX_BLOCK_BYTES + 9).contains(&frame.len()) {
            return Err(Refusal::Invalid);
        }
        let channel = match frame[0] {
            0 => Channel::Stdout,
            1 => Channel::Stderr,
            _ => return Err(Refusal::Invalid),
        };
        let offset = u64::from_be_bytes(frame[1..9].try_into().map_err(|_| Refusal::Invalid)?);
        let block = Self {
            channel,
            offset,
            bytes: frame[9..].to_vec(),
        };
        block.end().ok_or(Refusal::Invalid)?;
        Ok(block)
    }
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Refusal {
    Denied,
    Unavailable,
    Invalid,
    Conflict,
    Busy,
    NotFound,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum Client {
    Hello,
    Submit { spec: CommandSpec, receipt: Receipt },
    FleetPrepareV1 { profile: String, request_id: String },
    FleetCommitV1 { nonce: [u8; 32] },
    Status { receipt: Receipt },
    Cancel { receipt: Receipt },
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum Server {
    Ready {
        profiles: Vec<ProfileInfo>,
    },
    FleetOfferV1 {
        offer: crate::fleet_process::ProcessOffer,
    },
    Submitted {
        status: CommandStatus,
        streaming: bool,
    },
    Status {
        status: CommandStatus,
    },
    Finished {
        status: CommandStatus,
    },
    Error {
        code: Refusal,
    },
}

pub fn decode<T: serde::de::DeserializeOwned>(bytes: &[u8]) -> Result<T, Refusal> {
    if bytes.len() > MAX_CONTROL_BYTES {
        return Err(Refusal::Invalid);
    }
    serde_json::from_slice(bytes).map_err(|_| Refusal::Invalid)
}
