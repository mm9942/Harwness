//! Trusted-device changes use opaque row handles. No actor, grant, source
//! path, revision, global session or host identity comes from the browser.
use serde::{Deserialize, Serialize};

#[derive(Deserialize)]
#[serde(tag = "op", rename_all = "snake_case", deny_unknown_fields)]
pub enum ManagementCommand {
    Learning {},
    Memory {},
    Search {
        query: String,
    },
    Fact {
        handle: String,
    },
    Planning {},
    Scheduling {
        note: Option<String>,
    },
    Outreach {},
    More {
        cursor: String,
    },
    Preview {
        change: ManagedChange,
    },
    Apply {
        review: String,
        change: ManagedChange,
    },
}

#[derive(Clone, Copy, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum MemoryRight {
    Read,
    Inference,
    Outreach,
}

#[derive(Deserialize, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum ManagedChange {
    Learn {
        proposal: String,
        accept: bool,
    },
    Select {
        read: Vec<String>,
        write: Option<String>,
    },
    Create {
        source: String,
        fact: String,
        text: String,
    },
    Correct {
        handle: String,
        text: String,
    },
    Forget {
        handle: String,
    },
    Revoke {
        handle: String,
        right: MemoryRight,
    },
    Remind {
        id: String,
        due_at: String,
        time_zone: String,
        expires_at: String,
    },
    Snooze {
        handle: String,
        due_at: String,
    },
    PauseSchedule {
        handle: String,
    },
    CancelSchedule {
        handle: String,
    },
    WatchInbox {
        enabled: bool,
    },
    QuietHours {
        handle: String,
        from_minute: u16,
        until_minute: u16,
    },
    WithdrawContact {
        handle: String,
    },
    PauseOutreach {
        until: String,
    },
    StopOutreach {},
    EditGoal {
        handle: String,
        text: String,
    },
    BlockGoal {
        handle: String,
    },
    EditTask {
        handle: String,
        text: String,
    },
    BlockTask {
        handle: String,
    },
}

impl ManagedChange {
    /// Source selection, changes to shared records and destructive actions
    /// need a second, exact confirmation from the enrolled local operator.
    #[must_use]
    pub fn needs_device(&self) -> bool {
        !matches!(
            self,
            Self::Learn { .. }
                | Self::EditTask { .. }
                | Self::EditGoal { .. }
                | Self::Snooze { .. }
                | Self::WatchInbox { enabled: false }
                | Self::QuietHours { .. }
                | Self::PauseOutreach { .. }
        )
    }
}

impl ManagementCommand {
    #[must_use]
    pub fn needs_device(&self) -> bool {
        matches!(self, Self::Apply { change, .. } if change.needs_device())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn only_observed_handles_are_accepted_without_actor_or_cas_override() {
        let confirmation = |change| json!({"op":"apply", "review":"once", "change":change});
        for extra in [
            "session",
            "device",
            "user",
            "grant_revision",
            "expected",
            "processor",
        ] {
            let mut change = json!({"kind":"forget","handle":"known"});
            change[extra] = json!("foreign");
            assert!(serde_json::from_value::<ManagementCommand>(confirmation(change)).is_err());
        }
        let block = confirmation(json!({"kind":"block_task","handle":"known"}));
        assert!(
            serde_json::from_value::<ManagementCommand>(block).is_ok_and(|op| op.needs_device())
        );
        for proposal in [
            json!({"kind":"watch_inbox","enabled":true}),
            json!({"kind":"stop_outreach"}),
            json!({"kind":"cancel_schedule","handle":"known"}),
            json!({"kind":"remind","id":"r","due_at":"utc","expires_at":"utc","time_zone":"UTC"}),
        ] {
            assert!(
                serde_json::from_value::<ManagementCommand>(confirmation(proposal))
                    .is_ok_and(|op| op.needs_device())
            );
        }
        let edit = confirmation(json!({"kind":"edit_task","handle":"known","text":"exact"}));
        assert!(
            serde_json::from_value::<ManagementCommand>(edit).is_ok_and(|op| !op.needs_device())
        );
    }
}
