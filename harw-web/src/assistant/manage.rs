//! Trusted-device changes use opaque row handles. No actor, grant, source
//! path, revision, global session or host identity comes from the browser.
use serde::{Deserialize, Serialize};
use serde_json::Value;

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
    /// The own draft goal of this device.
    GoalDraft {},
    Scheduling {
        note: Option<String>,
    },
    /// Reminders and page checks with their own rights. Continues with the
    /// opened note.
    Automation {},
    Outreach {},
    /// Memory shared between assistants. It continues a memory visit whose
    /// connection acknowledged it.
    Shared {},
    SharedSpace {
        handle: String,
    },
    /// Rights on private memory. It continues a memory visit like `Shared`.
    Rights {},
    /// Learning, retention and review of private spaces. It continues a
    /// memory visit like `Shared`.
    SpaceSettings {},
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

/// Neither right implies the other.
#[derive(Clone, Copy, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum SharedRight {
    Read,
    Write,
}

/// Right of a device on private memory. Only writing covers a whole space.
#[derive(Clone, Copy, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum GrantRight {
    Read,
    Inference,
    Outreach,
    Write,
}

/// How new records reach a private space.
#[derive(Clone, Copy, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum MemoryLearning {
    Off,
    Manual,
    ApprovedAutomatic,
}

#[derive(Clone, Copy, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum GoalPriority {
    Low,
    Normal,
    High,
}

#[derive(Clone, Copy, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum SharedPurpose {
    Conversation,
    Lessons,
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
    CreateReminder {
        id: String,
        timing: Value,
    },
    CreateResearch {
        id: String,
        url: String,
        term: String,
        timing: Value,
        notify_changes: bool,
    },
    EditAutomation {
        handle: String,
        timing: Option<Value>,
        note: bool,
        url: Option<String>,
        term: Option<String>,
        notify_changes: Option<bool>,
    },
    ResumeAutomation {
        handle: String,
        expires_at: Option<String>,
    },
    /// One website that the shown topic research waits for.
    DecideWebsite {
        handle: String,
        host: String,
        allow: bool,
    },
    /// One extra run of a shown repeating schedule. The regular date stays.
    RunAutomation {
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
    /// No field can be left out. Null keeps the text or a list as it is, and
    /// null removes the priority or the due date.
    EditGoalDetails {
        handle: String,
        #[serde(deserialize_with = "Option::deserialize")]
        text: Option<String>,
        #[serde(deserialize_with = "Option::deserialize")]
        priority: Option<GoalPriority>,
        #[serde(deserialize_with = "Option::deserialize")]
        due_at: Option<String>,
        #[serde(deserialize_with = "Option::deserialize")]
        criteria: Option<Vec<String>>,
        #[serde(deserialize_with = "Option::deserialize")]
        depends_on: Option<Vec<String>>,
    },
    CreateGoal {
        text: String,
        #[serde(deserialize_with = "Option::deserialize")]
        priority: Option<GoalPriority>,
        #[serde(deserialize_with = "Option::deserialize")]
        due_at: Option<String>,
        criteria: Vec<String>,
        depends_on: Vec<String>,
    },
    /// Makes the shown draft the current goal.
    ActivateGoal {
        handle: String,
    },
    EditTask {
        handle: String,
        text: String,
    },
    BlockTask {
        handle: String,
    },
    ShareCreate {
        space: String,
    },
    ShareGrant {
        space: String,
        recipient: String,
        right: SharedRight,
        purpose: SharedPurpose,
        /// Null lasts until revoked. A missing field must never mean that.
        #[serde(deserialize_with = "Option::deserialize")]
        days: Option<u16>,
    },
    ShareWithdraw {
        handle: String,
    },
    GrantRight {
        /// Row of the rights page.
        handle: String,
        right: GrantRight,
        /// Null is this device, which gets a right until it is withdrawn.
        #[serde(deserialize_with = "Option::deserialize")]
        device: Option<String>,
        /// Null lasts until withdrawn. Only another device can have an end.
        #[serde(deserialize_with = "Option::deserialize")]
        days: Option<u16>,
    },
    WithdrawRight {
        /// One held right of that page.
        handle: String,
    },
    ConfigureSpace {
        /// Row of the settings page.
        handle: String,
        learning: MemoryLearning,
        /// Null keeps every record. A missing field must never mean that.
        #[serde(deserialize_with = "Option::deserialize")]
        retain_days: Option<u16>,
        /// Null never reminds.
        #[serde(deserialize_with = "Option::deserialize")]
        review_days: Option<u16>,
    },
}

impl ManagedChange {
    /// Source selection, rights, changes to shared records and destructive
    /// actions need a second, exact confirmation from the enrolled local operator.
    #[must_use]
    pub fn needs_device(&self) -> bool {
        !matches!(
            self,
            Self::Learn { .. }
                | Self::EditTask { .. }
                | Self::EditGoal { .. }
                | Self::EditGoalDetails { .. }
                | Self::CreateGoal { .. }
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

    #[test]
    fn automation_changes_always_need_the_device() {
        let parse = |change: serde_json::Value| {
            serde_json::from_value::<ManagementCommand>(
                json!({"kind":"run_automation","handle":"known"}),
                json!({"op":"apply", "review":"once", "change":change}),
            )
        };
        for change in [
            json!({"kind":"create_reminder","id":"r","timing":{"kind":"once"}}),
            json!({"kind":"create_research","id":"r","url":"https://example.org/","term":"t",
                "timing":{"kind":"interval"},"notify_changes":true}),
            json!({"kind":"edit_automation","handle":"known","timing":null,"note":false,
                "url":null,"term":"t","notify_changes":null}),
            json!({"kind":"resume_automation","handle":"known","expires_at":null}),
        ] {
            assert!(parse(change.clone()).is_ok_and(|op| op.needs_device()));
            for extra in ["expected", "source"] {
                let mut foreign = change.clone();
                foreign[extra] = json!("foreign");
                assert!(parse(foreign).is_err());
            }
        }
        assert!(
            serde_json::from_value::<ManagementCommand>(json!({"op":"automation"}))
                .is_ok_and(|op| !op.needs_device())
        );
        // The browser never names the note.
        let named = json!({"op":"automation","note":"known"});
        assert!(serde_json::from_value::<ManagementCommand>(named).is_err());
    }

    #[test]
    fn shared_memory_changes_need_the_device_and_an_explicit_duration() {
        let parse = |change: serde_json::Value| {
            serde_json::from_value::<ManagementCommand>(
                json!({"op":"apply", "review":"once", "change":change}),
            )
        };
        let grant = json!({"kind":"share_grant","space":"known","recipient":"known",
            "right":"read","purpose":"conversation","days":null});
        for change in [
            json!({"kind":"share_create","space":"house"}),
            json!({"kind":"share_withdraw","handle":"known"}),
            grant.clone(),
        ] {
            assert!(parse(change).is_ok_and(|op| op.needs_device()));
        }
        let mut limited = grant.clone();
        limited["days"] = json!(7);
        assert!(matches!(
            parse(limited),
            Ok(ManagementCommand::Apply {
                change: ManagedChange::ShareGrant { days: Some(7), .. },
                ..
            })
        ));
        let mut open = grant.clone();
        if let Some(fields) = open.as_object_mut() {
            fields.remove("days");
        }
        assert!(parse(open).is_err());
        for extra in ["expires_at", "proof", "instance"] {
            let mut change = grant.clone();
            change[extra] = json!("foreign");
            assert!(parse(change).is_err());
        }
        for read in [
            json!({"op":"shared"}),
            json!({"op":"shared_space","handle":"known"}),
        ] {
            assert!(
                serde_json::from_value::<ManagementCommand>(read)
                    .is_ok_and(|op| !op.needs_device())
            );
        }
    }

    #[test]
    fn rights_need_the_device_and_name_every_choice() {
        let parse = |change: serde_json::Value| {
            serde_json::from_value::<ManagementCommand>(
                json!({"op":"apply", "review":"once", "change":change}),
            )
        };
        let own = json!({"kind":"grant_right","handle":"known","right":"inference",
            "device":null,"days":null});
        let mut other = own.clone();
        other["device"] = json!("known");
        other["days"] = json!(7);
        for change in [
            own.clone(),
            other,
            json!({"kind":"withdraw_right","handle":"known"}),
        ] {
            assert!(parse(change).is_ok_and(|op| op.needs_device()));
        }
        for missing in ["device", "days", "right"] {
            let mut open = own.clone();
            if let Some(fields) = open.as_object_mut() {
                fields.remove(missing);
            }
            assert!(parse(open).is_err());
        }
        for extra in ["expires_at", "proof", "acknowledged", "space"] {
            let mut change = own.clone();
            change[extra] = json!("foreign");
            assert!(parse(change).is_err());
        }
        assert!(
            serde_json::from_value::<ManagementCommand>(json!({"op":"rights"}))
                .is_ok_and(|op| !op.needs_device())
        );
    }

    #[test]
    fn goal_changes_name_every_value_and_only_an_activation_needs_the_device() {
        let parse = |change: serde_json::Value| {
            serde_json::from_value::<ManagementCommand>(
                json!({"op":"apply", "review":"once", "change":change}),
            )
        };
        let edit = json!({"kind":"edit_goal_details","handle":"known","text":null,
            "priority":null,"due_at":null,"criteria":null,"depends_on":null});
        let create = json!({"kind":"create_goal","text":"Plant a garden","priority":"high",
            "due_at":null,"criteria":[],"depends_on":[]});
        for change in [edit, create] {
            assert!(parse(change.clone()).is_ok_and(|op| !op.needs_device()));
            let names: Vec<_> = change
                .as_object()
                .into_iter()
                .flat_map(|fields| fields.keys().cloned())
                .collect();
            for missing in names {
                let mut open = change.clone();
                if let Some(fields) = open.as_object_mut() {
                    fields.remove(&missing);
                }
                assert!(parse(open).is_err(), "{missing}");
            }
            for extra in ["expected", "replaces", "revision", "id"] {
                let mut foreign = change.clone();
                foreign[extra] = json!("foreign");
                assert!(parse(foreign).is_err());
            }
        }
        let activate = json!({"kind":"activate_goal","handle":"known"});
        assert!(parse(activate.clone()).is_ok_and(|op| op.needs_device()));
        for extra in ["expected", "replaces", "revision", "id"] {
            let mut foreign = activate.clone();
            foreign[extra] = json!("foreign");
            assert!(parse(foreign).is_err());
        }
        assert!(
            serde_json::from_value::<ManagementCommand>(json!({"op":"goal_draft"}))
                .is_ok_and(|op| !op.needs_device())
        );
    }

    #[test]
    fn settings_need_the_device_and_name_every_value() {
        let parse = |change: serde_json::Value| {
            serde_json::from_value::<ManagementCommand>(
                json!({"op":"apply", "review":"once", "change":change}),
            )
        };
        let change = json!({"kind":"configure_space","handle":"known",
            "learning":"approved_automatic","retain_days":null,"review_days":30});
        assert!(parse(change.clone()).is_ok_and(|op| op.needs_device()));
        for missing in ["handle", "learning", "retain_days", "review_days"] {
            let mut open = change.clone();
            if let Some(fields) = open.as_object_mut() {
                fields.remove(missing);
            }
            assert!(parse(open).is_err());
        }
        for extra in ["space", "expected", "revision", "removes", "proof"] {
            let mut foreign = change.clone();
            foreign[extra] = json!("foreign");
            assert!(parse(foreign).is_err());
        }
        assert!(
            serde_json::from_value::<ManagementCommand>(json!({"op":"space_settings"}))
                .is_ok_and(|op| !op.needs_device())
        );
    }
}
