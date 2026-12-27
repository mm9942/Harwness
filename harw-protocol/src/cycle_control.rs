//! Inert DTOs for reviewed Cycle controls. No SessionPort registration.
//! Transport must cap bytes before allocation and authenticate the caller.
use harw_types::{ContentDigest, WorkId};
use serde::{Deserialize, Serialize};

pub const MAX_CONTROL_BYTES: usize = 2048;

#[derive(Clone, Copy, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum Change {
    Pause {},
    Resume {},
    Cancel {},
    Step {},
    Replace { next_digest: ContentDigest },
}

#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CommandV1 {
    pub request_id: [u8; 16],
    pub work_id: WorkId,
    pub definition_digest: ContentDigest,
    pub definition_revision: u64,
    pub job_revision: u64,
    pub lease_epoch: u64,
    pub checkpoint_epoch: u64,
    pub sequence: u64,
    pub control_revision: u64,
    pub action: Change,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct InvalidCommand;

impl CommandV1 {
    /// # Errors
    /// Malformed, stale-shaped or impossible values. Use the original bounded
    /// bytes at ingress so duplicate JSON fields cannot disappear in a Value.
    pub fn decode(bytes: &[u8]) -> Result<Self, InvalidCommand> {
        if bytes.len() > MAX_CONTROL_BYTES
            || bytes.iter().find(|c| !c.is_ascii_whitespace()) != Some(&b'{')
        {
            return Err(InvalidCommand);
        }
        let value: Self = serde_json::from_slice(bytes).map_err(|_| InvalidCommand)?;
        value.validate()?;
        Ok(value)
    }

    /// # Errors
    /// Invalid request identity, work handle, revision or replacement digest.
    pub fn validate(&self) -> Result<(), InvalidCommand> {
        if self.request_id == [0; 16] || self.definition_revision == 0
            || self.checkpoint_epoch > self.lease_epoch
            || WorkId::try_from_str(self.work_id.as_str()).is_err()
            || matches!(self.action, Change::Replace { next_digest }
                if next_digest == self.definition_digest)
        {
            return Err(InvalidCommand);
        }
        Ok(())
    }

    /// # Errors
    /// Rejects invalid command values or encoding failure. The server must
    /// additionally bind the resulting digest to the authenticated scope.
    pub fn commitment(&self) -> Result<ContentDigest, InvalidCommand> {
        self.validate()?;
        let bytes = serde_json::to_vec(&("harw/cycle/control/v1", self))
            .map_err(|_| InvalidCommand)?;
        Ok(ContentDigest::of(&bytes))
    }
}

#[derive(Clone, Copy, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RunState {
    Pending,
    Ready,
    Running,
    Draining,
    Parked,
    Stepping,
    Blocked,
    Completed,
    Cancelled,
    Failed,
}

#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SnapshotV1 {
    pub work_id: WorkId,
    pub definition_digest: ContentDigest,
    pub definition_revision: u64,
    pub job_revision: u64,
    pub lease_epoch: u64,
    pub checkpoint_epoch: u64,
    pub sequence: u64,
    pub control_revision: u64,
    pub state: RunState,
    pub in_flight: bool,
    pub transitions_used: u32,
    pub verified_criteria: u32,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn example() -> CommandV1 {
        CommandV1 {
            request_id: [1; 16],
            work_id: WorkId::from_str("job-cycle-control"),
            definition_digest: ContentDigest::of(b"reviewed"),
            definition_revision: 1,
            job_revision: 7,
            lease_epoch: 3,
            checkpoint_epoch: 2,
            sequence: 4,
            control_revision: 1,
            action: Change::Pause {},
        }
    }

    #[test]
    fn rejects_unknown_duplicate_and_oversize() -> Result<(), InvalidCommand> {
        let c = example();
        let data = serde_json::to_string(&c).map_err(|_| InvalidCommand)?;
        assert!(CommandV1::decode(data.as_bytes())? == c);
        let injected = data.replace("\"pause\"", "\"pause\",\"grant\":true");
        assert!(CommandV1::decode(injected.as_bytes()).is_err());
        let duplicate = data.replacen('{', "{\"sequence\":4,", 1);
        assert!(CommandV1::decode(duplicate.as_bytes()).is_err());
        assert!(CommandV1::decode(&[b' '; MAX_CONTROL_BYTES + 1]).is_err());
        Ok(())
    }

    #[test]
    fn command_commitment_covers_action() -> Result<(), InvalidCommand> {
        let mut c = example();
        let before = c.commitment()?;
        c.action = Change::Step {};
        assert_ne!(before, c.commitment()?);
        c.action = Change::Replace { next_digest: c.definition_digest };
        assert!(c.validate().is_err());
        Ok(())
    }
}
