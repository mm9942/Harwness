use super::super::{MobileOutreachChange as Display, MobileOutreachContact as Contact};
use super::{
    Action, Binding, Command, MobilePersonalUiaVisit, Projection, Status, View, valid_interval,
};
use harw_protocol::uia::{
    AssistantOutreachAction as Policy, AssistantOutreachChange as Change,
    AssistantOutreachContact as Row, AssistantOutreachReply, AssistantOutreachResult as Outcome,
};
use jiff::{SignedDuration, Timestamp};
use std::time::{Duration, Instant};

pub(super) enum Bound {
    View {
        expected: u64,
        checked: Timestamp,
        enabled: bool,
        paused_until: Option<Timestamp>,
        watching: bool,
        can_watch: bool,
        contacts: Vec<Row>,
    },
    Reviewed {
        expected: u64,
        change: Change,
        review: String,
        review_until: Timestamp,
    },
}

pub(super) struct Preview {
    change: Change,
    display: Display,
}

impl From<&Row> for Contact {
    fn from(row: &Row) -> Self {
        Self {
            reference: row.id.chars().take(12).collect(),
            time_zone: row.time_zone.clone(),
            from_minute: row.from_minute,
            until_minute: row.until_minute,
            expires_at: row.expires_at.to_string(),
        }
    }
}

impl Bound {
    pub(super) fn action(self, command: Command) -> Result<Action, Status> {
        let Self::View {
            expected,
            checked,
            enabled,
            paused_until,
            watching,
            can_watch,
            contacts,
        } = self
        else {
            if let (
                Self::Reviewed {
                    expected,
                    change,
                    review,
                    review_until,
                },
                Command::ConfirmOutreach,
            ) = (self, command)
            {
                return Ok(Action::Outreach(
                    Policy::Apply {
                        expected,
                        change,
                        review,
                        review_until,
                    },
                    None,
                ));
            }
            return Err(Status::RefreshRequired);
        };
        let row = |i: u32| contacts.get(i as usize).ok_or(Status::RefreshRequired);
        let (change, display) = match command {
            Command::PreviewWatch if can_watch => (
                Change::Watch { enabled: !watching },
                Display::Watch { enabled: !watching },
            ),
            Command::PreviewQuiet {
                index,
                from_minute,
                until_minute,
            } if enabled => {
                let contact = row(index)?;
                if !contact.extends_quiet_hours(from_minute, until_minute) {
                    return Err(Status::Denied);
                }
                (
                    Change::QuietHours {
                        id: contact.id.clone(),
                        from_minute,
                        until_minute,
                    },
                    Display::QuietHours {
                        contact: contact.into(),
                        from_minute,
                        until_minute,
                    },
                )
            }
            Command::PreviewWithdraw { index } if enabled => {
                let contact = row(index)?;
                (
                    Change::Withdraw {
                        id: contact.id.clone(),
                    },
                    Display::Withdraw {
                        contact: contact.into(),
                    },
                )
            }
            Command::PreviewPause { hours } if enabled && (1..=24).contains(&hours) => {
                let until = checked
                    .checked_add(SignedDuration::from_hours(i64::from(hours)))
                    .map_err(|_| Status::Denied)?;
                if paused_until.is_some_and(|earlier| earlier >= until) {
                    return Err(Status::Denied);
                }
                (
                    Change::Pause { until },
                    Display::Pause {
                        until: until.to_string(),
                    },
                )
            }
            Command::PreviewStop if enabled => (Change::Stop, Display::Stop),
            _ => return Err(Status::Denied),
        };
        Ok(Action::Outreach(
            Policy::Preview {
                expected,
                change: change.clone(),
            },
            Some(Preview { change, display }),
        ))
    }
}

pub(super) struct Watched {
    unread: u32,
    lifetime: u64,
}

impl MobilePersonalUiaVisit {
    // This opt-in read can happen only in a visible, authenticated owner
    // window. No alert rights, device token, cursor write or background poll.
    pub(super) async fn watched_inbox(
        &self,
        outreach: &AssistantOutreachReply,
        started: Instant,
    ) -> Result<Option<Watched>, Status> {
        if !matches!(
            outreach.result,
            Outcome::View {
                watching: true,
                can_watch: true,
                ..
            }
        ) {
            return Ok(None);
        }
        let budget = valid_interval(outreach.checked_at, outreach.expires_at).min(90_000);
        let deadline = started + Duration::from_millis(budget);
        let inbox = match self
            .exchange_inbox(self.inbox_request(), (false, Some(deadline)))
            .await
        {
            Ok(reply) => reply,
            Err(status @ (Status::Revoked | Status::RefreshRequired | Status::Denied)) => {
                return Err(status);
            }
            Err(_) => return Ok(None),
        };
        if !outreach.watches_inbox(&inbox, inbox.checked_at) || Instant::now() >= deadline {
            return Err(Status::RefreshRequired);
        }
        Ok(Some(Watched {
            unread: inbox.unread_count,
            lifetime: valid_interval(inbox.checked_at, inbox.expires_at),
        }))
    }
}

pub(super) fn project(
    reply: AssistantOutreachReply,
    preview: Option<Preview>,
    inbox: Option<Watched>,
) -> Result<Projection, Status> {
    let checked = reply.checked_at;
    let policy_revision = reply.policy_revision;
    let mut expires = reply.expires_at;
    let (result, next) = match reply.result {
        Outcome::View {
            enabled,
            paused_until,
            watching,
            can_watch,
            contacts,
        } => {
            let visible = contacts.iter().map(Into::into).collect();
            let next = reply.writable.then_some(Binding::Outreach(Bound::View {
                expected: policy_revision,
                checked,
                enabled,
                paused_until,
                watching,
                can_watch,
                contacts,
            }));
            (
                View::Outreach {
                    policy_revision,
                    enabled,
                    paused_until: paused_until.map(|time| time.to_string()),
                    checked_at: checked.to_string(),
                    watching,
                    can_watch,
                    writable: reply.writable,
                    unread: inbox.as_ref().map(|value| value.unread),
                    contacts: visible,
                },
                next,
            )
        }
        Outcome::Review {
            review,
            review_until,
        } => {
            expires = expires.min(review_until);
            let Preview { change, display } = preview.ok_or(Status::Unavailable)?;
            let next = Bound::Reviewed {
                expected: policy_revision,
                change,
                review,
                review_until,
            };
            (
                View::OutreachReview {
                    policy_revision,
                    change: display,
                },
                Some(Binding::Outreach(next)),
            )
        }
        Outcome::Applied { revision } => (
            View::Applied {
                revision,
                replay: false,
            },
            None,
        ),
        Outcome::Conflict => (
            View::Conflict {
                current_revision: None,
            },
            None,
        ),
        Outcome::Protected => (View::Protected, None),
    };
    let lifetime =
        valid_interval(checked, expires).min(inbox.map_or(90_000, |value| value.lifetime));
    Ok(Projection {
        grant: reply.grant_revision,
        sharing: Some(reply.sharing_revision),
        lifetime,
        result,
        next,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    fn policy() -> Bound {
        Bound::View {
            expected: 9,
            checked: Timestamp::UNIX_EPOCH,
            enabled: true,
            paused_until: Timestamp::from_second(7_200).ok(),
            watching: false,
            can_watch: false,
            contacts: vec![Row {
                id: "a".repeat(64),
                time_zone: "UTC".into(),
                from_minute: 1320,
                until_minute: 360,
                expires_at: Timestamp::from_second(50_000).unwrap_or(Timestamp::MAX),
            }],
        }
    }

    #[test]
    fn only_extensions_of_the_exact_night_window_can_be_previewed() {
        let quiet = |from_minute, until_minute| Command::PreviewQuiet {
            index: 0,
            from_minute,
            until_minute,
        };
        assert!(policy().action(quiet(1380, 420)).is_err());
        assert!(policy().action(quiet(1320, 360)).is_err());
        assert!(matches!(policy().action(quiet(1260,420)),
            Ok(Action::Outreach(Policy::Preview {expected:9, change:Change::QuietHours{id,..}},Some(_))) if id=="a".repeat(64)));
        assert!(policy().action(Command::PreviewWatch).is_err());
        assert!(policy().action(Command::PreviewPause { hours: 2 }).is_err());
        assert!(
            policy()
                .action(Command::PreviewPause { hours: 25 })
                .is_err()
        );
        assert!(policy().action(Command::PreviewPause { hours: 3 }).is_ok());
    }
}
