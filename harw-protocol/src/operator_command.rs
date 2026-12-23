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
/// Longest shell expression in UTF-8 bytes.
pub const MAX_EXPRESSION_BYTES: usize = 4096;
pub const MAX_EXPRESSION_CWDS: usize = 8;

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

/// Whether a text can be the single argument after the interpreter's `-c`.
/// A leading `-` or `+` would be parsed there as a further shell option.
#[must_use]
pub fn valid_expression(expression: &str) -> bool {
    expression.len() <= MAX_EXPRESSION_BYTES
        && !expression.trim().is_empty()
        && !expression.starts_with(['-', '+'])
        && !expression
            .chars()
            .any(|ch| ch.is_control() && !matches!(ch, '\n' | '\t'))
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

/// One profile that runs a reviewed shell expression with a fixed interpreter.
/// It has its own launcher, grant and fingerprint domain, never those of an
/// argv profile.
#[derive(Clone, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ExpressionProfile {
    pub id: String,
    pub account: String,
    /// Working directory selectors the user may choose from. For an isolated
    /// account every selector starts a fresh private workspace. The owner host
    /// accepts only `/root`.
    pub cwds: Vec<String>,
    /// Fixed argument vector that ends in `-c`. The expression follows it as
    /// exactly one further argument.
    pub interpreter: Vec<String>,
}

impl fmt::Debug for ExpressionProfile {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("ExpressionProfile")
            .field("id", &self.id)
            .field("account", &self.account)
            .field("cwds", &self.cwds)
            .field("argc", &self.interpreter.len())
            .finish()
    }
}

impl ExpressionProfile {
    pub fn is_valid(&self) -> bool {
        valid_selector(&self.account)
            && (self.account == "root") == is_owner_host_profile(&self.id)
            && (1..=MAX_EXPRESSION_CWDS).contains(&self.cwds.len())
            && self.cwds.iter().enumerate().all(|(index, cwd)| {
                valid_profile_cwd(&self.id, cwd) && !self.cwds[..index].contains(cwd)
            })
            && valid_argv(&self.interpreter)
            && self.interpreter.len() >= 2
            && self.interpreter.last().is_some_and(|last| last == "-c")
    }

    /// The fingerprint also binds the account, interpreter and choices that
    /// the user reviewed.
    pub fn matches(&self, spec: &ExpressionSpec) -> bool {
        self.id == spec.profile
            && self.cwds.contains(&spec.cwd)
            && self.fingerprint() == Ok(spec.profile_fingerprint)
    }

    pub fn fingerprint(&self) -> Result<[u8; 32], Refusal> {
        if !self.is_valid() {
            return Err(Refusal::Invalid);
        }
        let data = serde_json::to_vec(self).map_err(|_| Refusal::Invalid)?;
        let domain = if is_owner_host_profile(&self.id) {
            "harw owner host shell expression operator command launcher profile v1"
        } else {
            "harw shell expression operator command launcher profile v1"
        };
        Ok(blake3::derive_key(domain, &data))
    }

    /// Bind one expression to this reviewed profile on one node.
    pub fn spec(
        &self,
        node: NodeId,
        cwd: String,
        expression: String,
    ) -> Result<ExpressionSpec, Refusal> {
        if !self.cwds.contains(&cwd) || !valid_expression(&expression) {
            return Err(Refusal::Invalid);
        }
        Ok(ExpressionSpec {
            node,
            profile: self.id.clone(),
            cwd,
            profile_fingerprint: self.fingerprint()?,
            expression,
        })
    }
}

#[derive(Clone, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ExpressionSpec {
    pub node: NodeId,
    pub profile: String,
    pub cwd: String,
    pub profile_fingerprint: [u8; 32],
    pub expression: String,
}

impl fmt::Debug for ExpressionSpec {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("ExpressionSpec")
            .field("node", &self.node)
            .field("profile", &self.profile)
            .field("cwd", &self.cwd)
            .field("expression_len", &self.expression.len())
            .finish()
    }
}

impl ExpressionSpec {
    pub fn digest(&self) -> Result<[u8; 32], Refusal> {
        if !valid_profile_cwd(&self.profile, &self.cwd) || !valid_expression(&self.expression) {
            return Err(Refusal::Invalid);
        }
        let data = serde_json::to_vec(self).map_err(|_| Refusal::Invalid)?;
        Ok(blake3::derive_key(
            "harw human operator shell expression spec v1",
            &data,
        ))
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

/// Opening frame of a client. An older service reads it as `Client::Hello`,
/// which ignores further fields, so unknown fields are accepted here too.
#[derive(Clone, Copy, Debug, Default, Deserialize, Serialize)]
pub struct Hello {
    #[serde(rename = "type")]
    kind: HelloKind,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub shell_expressions: bool,
}

impl Hello {
    /// Ask the service to also announce its shell expression profiles.
    #[must_use]
    pub fn with_shell_expressions() -> Self {
        Self {
            shell_expressions: true,
            ..Self::default()
        }
    }
}

#[derive(Clone, Copy, Debug, Default, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
enum HelloKind {
    #[default]
    Hello,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum Client {
    Hello,
    Submit {
        spec: CommandSpec,
        receipt: Receipt,
    },
    SubmitExpressionV1 {
        spec: ExpressionSpec,
        receipt: Receipt,
    },
    FleetPrepareV1 {
        profile: String,
        request_id: String,
    },
    FleetCommitV1 {
        nonce: [u8; 32],
    },
    Status {
        receipt: Receipt,
    },
    Cancel {
        receipt: Receipt,
    },
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum Server {
    Ready {
        profiles: Vec<ProfileInfo>,
    },
    /// Replaces `Ready` only for a client whose hello asked for it. An older
    /// client would refuse the frame and lose its fixed commands too.
    ExpressionReadyV1 {
        profiles: Vec<ProfileInfo>,
        expressions: Vec<ExpressionProfile>,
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

#[cfg(test)]
mod tests {
    use super::*;

    fn node(id: &str) -> NodeId {
        NodeId::try_from_str(id).expect("valid fixture node")
    }

    fn profile() -> ExpressionProfile {
        ExpressionProfile {
            id: "shell".into(),
            account: "harw_shell".into(),
            cwds: vec!["scratch".into(), "reports".into()],
            interpreter: vec!["/usr/bin/bash".into(), "--noprofile".into(), "-c".into()],
        }
    }

    fn spec(expression: &str) -> Result<ExpressionSpec, Refusal> {
        profile().spec(node("command-node"), "scratch".into(), expression.into())
    }

    #[test]
    fn hello_with_the_expression_request_stays_a_hello_for_an_older_service() {
        let asked = serde_json::to_vec(&Hello::with_shell_expressions()).expect("hello");
        assert!(matches!(decode::<Client>(&asked), Ok(Client::Hello)));
        assert!(
            decode::<Hello>(&asked)
                .expect("current service")
                .shell_expressions
        );
        let plain = serde_json::to_vec(&Client::Hello).expect("older hello");
        assert_eq!(plain, br#"{"type":"hello"}"#);
        assert_eq!(
            serde_json::to_vec(&Hello::default()).expect("plain hello"),
            plain
        );
        assert!(
            !decode::<Hello>(&plain)
                .expect("older client")
                .shell_expressions
        );
        assert!(decode::<Hello>(br#"{"type":"status","shell_expressions":true}"#).is_err());
        assert!(decode::<Hello>(br#"{"shell_expressions":true}"#).is_err());
    }

    #[test]
    fn expression_and_argv_never_share_a_digest_or_fingerprint() {
        let expression = profile();
        let fixed = ProfileInfo {
            id: expression.id.clone(),
            account: expression.account.clone(),
            cwd: "scratch".into(),
            argv: expression.interpreter.clone(),
        };
        assert_ne!(
            expression.fingerprint().expect("expression profile"),
            fixed.fingerprint().expect("argv profile")
        );
        let command = CommandSpec {
            node: node("command-node"),
            profile: fixed.id,
            cwd: fixed.cwd,
            argv: vec!["/usr/bin/bash".into(), "-c".into(), "id".into()],
        };
        let expression = spec("id").expect("valid expression");
        assert_ne!(
            expression.digest().expect("expression digest"),
            command.digest().expect("argv digest")
        );
    }

    #[test]
    fn every_reviewed_field_changes_the_expression_digest() {
        let original = spec("uname -a | wc -c").expect("valid expression");
        let digest = original.digest().expect("valid digest");
        for changed in [
            ExpressionSpec {
                node: node("other-node"),
                ..original.clone()
            },
            ExpressionSpec {
                profile: "other".into(),
                ..original.clone()
            },
            ExpressionSpec {
                cwd: "reports".into(),
                ..original.clone()
            },
            ExpressionSpec {
                profile_fingerprint: [1; 32],
                ..original.clone()
            },
            ExpressionSpec {
                expression: "uname -a | wc -c ".into(),
                ..original.clone()
            },
        ] {
            assert_ne!(changed.digest().expect("valid change"), digest);
        }
        assert!(profile().matches(&original));
        for changed in [
            ExpressionProfile {
                account: "other".into(),
                ..profile()
            },
            ExpressionProfile {
                interpreter: vec!["/usr/bin/dash".into(), "-c".into()],
                ..profile()
            },
            ExpressionProfile {
                cwds: vec!["scratch".into()],
                ..profile()
            },
        ] {
            assert!(!changed.matches(&original));
        }
    }

    #[test]
    fn expression_text_is_bounded_and_cannot_become_a_shell_option() {
        assert!(valid_expression(&"a".repeat(MAX_EXPRESSION_BYTES)));
        assert!(!valid_expression(&"a".repeat(MAX_EXPRESSION_BYTES + 1)));
        assert!(valid_expression("for i in 1 2; do\n\techo \"$i\"\ndone"));
        for refused in [
            "", " \n\t", "a\0b", "a\u{1b}[2J", "a\rb", "-x id", "+x id",
        ] {
            assert!(!valid_expression(refused), "{refused:?}");
            assert_eq!(spec(refused), Err(Refusal::Invalid));
        }
        assert_eq!(
            profile().spec(node("command-node"), "other".into(), "id".into()),
            Err(Refusal::Invalid)
        );
    }

    #[test]
    fn expression_profile_needs_a_command_interpreter_and_distinct_choices() {
        assert!(profile().is_valid());
        let owner = ExpressionProfile {
            id: "owner-root-shell".into(),
            account: "root".into(),
            cwds: vec![OWNER_HOST_CWD.into()],
            ..profile()
        };
        assert!(owner.is_valid());
        for refused in [
            ExpressionProfile {
                interpreter: vec!["/usr/bin/bash".into()],
                ..profile()
            },
            ExpressionProfile {
                interpreter: vec!["/usr/bin/bash".into(), "-c".into(), "-x".into()],
                ..profile()
            },
            ExpressionProfile {
                interpreter: vec!["bash".into(), "-c".into()],
                ..profile()
            },
            ExpressionProfile {
                cwds: Vec::new(),
                ..profile()
            },
            ExpressionProfile {
                cwds: vec!["scratch".into(), "scratch".into()],
                ..profile()
            },
            ExpressionProfile {
                cwds: (0..=MAX_EXPRESSION_CWDS)
                    .map(|index| format!("work-{index}"))
                    .collect(),
                ..profile()
            },
            ExpressionProfile {
                account: "root".into(),
                ..profile()
            },
            ExpressionProfile {
                account: "harw_shell".into(),
                ..owner.clone()
            },
            ExpressionProfile {
                cwds: vec!["scratch".into()],
                ..owner
            },
        ] {
            assert_eq!(refused.fingerprint(), Err(Refusal::Invalid), "{refused:?}");
        }
    }

    #[test]
    fn debug_output_hides_the_expression() {
        let spec = spec("echo private-marker").expect("valid expression");
        let receipt = Receipt {
            request_id: "0".repeat(32),
            digest: spec.digest().expect("digest"),
        };
        let text = format!("{:?}", Client::SubmitExpressionV1 { spec, receipt });
        assert!(text.contains("expression_len: 19"));
        assert!(!text.contains("private-marker"));
    }
}
