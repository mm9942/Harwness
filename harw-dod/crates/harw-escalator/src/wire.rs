use std::io::{self, BufRead, BufReader, Read, Write};
use std::os::unix::net::UnixStream;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize, de::DeserializeOwned};

pub const APPROVER_SOCKET: &str = "/run/harw-escalator/approver.sock";
const MAX_FRAME: u64 = 4096;
pub const TIMEOUT: Duration = Duration::from_secs(90);

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Action {
    #[default]
    Freeze,
    Thaw,
    IsolateNetwork,
    LiftIsolation,
    KillProcessTree,
}

impl Action {
    pub fn is_freeze(&self) -> bool {
        *self == Self::Freeze
    }
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Review {
    pub spool_id: String,
    #[serde(default, skip_serializing_if = "Action::is_freeze")]
    pub action: Action,
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OriginalFreeze {
    pub approval_digest: String,
    pub nonce: String,
    pub thaw_at: jiff::Timestamp,
}

/// The recorded isolation a lift refers to. Its receipt may be unknown.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OriginalIsolation {
    pub approval_digest: String,
    pub nonce: String,
    pub issued_at: jiff::Timestamp,
    pub receipt: Outcome,
    /// False only when the exact isolated cgroup no longer exists.
    pub target_present: bool,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Proposal {
    pub digest: String,
    pub finding: String,
    pub record_digest: String,
    pub rule: String,
    pub severity: String,
    pub cgroup: String,
    pub kernel_id: u64,
    pub hold_secs: u32,
    pub expires_at: i64,
    #[serde(default, skip_serializing_if = "Action::is_freeze")]
    pub action: Action,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub original: Option<OriginalFreeze>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub original_isolation: Option<OriginalIsolation>,
}

impl Proposal {
    /// The exact phrase a human types in addition to the short digest. It names
    /// the kernel ID, so a phrase typed for another target never matches.
    pub fn acknowledgement(&self) -> Option<String> {
        match self.action {
            Action::KillProcessTree => Some(format!("end {} permanently", self.kernel_id)),
            Action::IsolateNetwork => Some(format!("cut {} connections", self.kernel_id)),
            Action::Freeze | Action::Thaw | Action::LiftIsolation => None,
        }
    }
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Confirmation {
    pub digest: String,
    pub typed_short_digest: String,
    /// What the human typed at the separate second prompt.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub irreversible_ack: Option<String>,
}

#[derive(Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum ReviewResponse {
    Proposal { proposal: Proposal },
    Receipt { outcome: Outcome },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Outcome {
    Denied,
    ObservedFrozen,
    ObservedThawed,
    RecordedExecution,
    RecordedFailure,
    NoEffect,
    Unresolved,
    RetiredUnresolved,
    ObservedIsolated,
    ObservedIsolationLifted,
    ObservedProcessesGone,
}

pub fn read_before(stream: &UnixStream, deadline: Instant) -> impl BufRead + '_ {
    BufReader::new(DeadlineRead { stream, deadline })
}

struct DeadlineRead<'a> {
    stream: &'a UnixStream,
    deadline: Instant,
}

impl Read for DeadlineRead<'_> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let remaining = self.deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "approval deadline expired",
            ));
        }
        self.stream.set_read_timeout(Some(remaining))?;
        self.stream.read(buf)
    }
}

pub fn read_frame<T: DeserializeOwned>(input: &mut impl BufRead) -> io::Result<T> {
    let mut bytes = Vec::new();
    input.take(MAX_FRAME + 1).read_until(b'\n', &mut bytes)?;
    if bytes.len() as u64 > MAX_FRAME || bytes.last() != Some(&b'\n') {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "invalid approval frame",
        ));
    }
    serde_json::from_slice(&bytes).map_err(io::Error::other)
}

pub fn write_frame(output: &mut impl Write, value: &impl Serialize) -> io::Result<()> {
    let mut bytes = serde_json::to_vec(value)?;
    if bytes.len() as u64 >= MAX_FRAME {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "approval frame exceeds limit",
        ));
    }
    bytes.push(b'\n');
    output.write_all(&bytes)
}

pub fn bind_timeouts(stream: &UnixStream) -> io::Result<()> {
    stream.set_read_timeout(Some(TIMEOUT))?;
    stream.set_write_timeout(Some(Duration::from_secs(3)))
}
