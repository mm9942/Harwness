//! Single-line editors for independent schedule and contact previews. None of
//! these editors can submit an Apply or emit a chat message.
use super::{Command, tr};
use harw_protocol::uia::{
    AssistantOutreachAction as Contact, AssistantOutreachChange as Preference,
    AssistantOutreachContact, AssistantScheduleChange as DateChange,
    AssistantSchedulingAction as Schedule,
};

#[derive(Clone)]
pub struct ReminderSource {
    pub note: String,
    pub revision: u64,
    pub review: String,
}

impl Command {
    #[must_use]
    pub fn scheduling() -> Self {
        Self::Scheduling {
            action: Schedule::Inspect { offset: 0 },
            review: None,
            source: None,
        }
    }
    #[must_use]
    pub fn outreach() -> Self {
        Self::Outreach {
            action: Contact::Inspect,
            review: None,
        }
    }
}

#[derive(Clone)]
pub enum TimingEditor {
    Reminder {
        note: String,
        revision: u64,
        review: String,
    },
    Snooze {
        id: String,
        expected: u64,
        review: String,
    },
    Pause {
        expected: u64,
        review: String,
    },
    Quiet {
        contact: AssistantOutreachContact,
        expected: u64,
        review: String,
    },
}

/// Parse a whole local minute. Midnight and zero-padded input are unambiguous.
#[must_use]
pub fn clock_minutes(value: &str) -> Option<u16> {
    let [a, b, b':', c, d] = *value.as_bytes() else {
        return None;
    };
    if ![a, b, c, d].iter().all(u8::is_ascii_digit) {
        return None;
    }
    let hours = (a - b'0') * 10 + (b - b'0');
    let minutes = (c - b'0') * 10 + (d - b'0');
    (hours < 24 && minutes < 60).then_some(u16::from(hours) * 60 + u16::from(minutes))
}

impl TimingEditor {
    pub(super) fn prompt(&self) -> &'static str {
        match self {
            Self::Pause { .. } => tr(
                "personal.outreach_pause_hint",
                "Up to 24 hours · Use a timestamp with UTC offset.",
            ),
            Self::Quiet { .. } => tr(
                "personal.outreach_hours",
                "Quiet hours · HH:MM HH:MM · Enter Review",
            ),
            Self::Reminder { .. } => tr(
                "personal.schedule_hint",
                "Enter a new ID, time zone, due time and expiry separated by spaces. Use timestamps with offsets.",
            ),
            _ => tr(
                "personal.schedule_time",
                "Time with UTC offset · Enter Review",
            ),
        }
    }

    pub(super) fn heading(&self) -> String {
        match self {
            Self::Reminder { note, revision, .. } => format!(
                "{} · {note} · v{revision}\nID UTC YYYY-MM-DDThh:mm:ssZ YYYY-MM-DDThh:mm:ssZ",
                tr("personal.schedule_new", "Remind me about this note")
            ),
            Self::Snooze { id, expected, .. } => format!(
                "{} · {id} · v{expected}",
                tr("personal.schedule_snooze", "Postpone")
            ),
            Self::Quiet { contact, .. } => format!(
                "{} · {} · {} · {:02}:{:02}–{:02}:{:02}",
                tr("personal.outreach_quiet", "Extend quiet hours"),
                contact.id,
                contact.time_zone,
                contact.from_minute / 60,
                contact.from_minute % 60,
                contact.until_minute / 60,
                contact.until_minute % 60
            ),
            Self::Pause { .. } => tr("personal.outreach_pause", "Pause contact until").to_owned(),
        }
    }

    pub(super) fn preview(&self, draft: &str) -> Option<Command> {
        if draft.chars().any(char::is_control) {
            return None;
        }
        let mut words = draft.split_ascii_whitespace();
        let command = match self {
            Self::Reminder {
                note,
                revision,
                review,
            } => {
                let id = words.next()?;
                if id.len() > 80
                    || !id.as_bytes().first()?.is_ascii_alphanumeric()
                    || !id
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
                {
                    return None;
                }
                let time_zone = words.next()?.to_owned();
                let due_at = words.next()?.parse().ok()?;
                let expires_at = words.next()?.parse().ok()?;
                if due_at >= expires_at {
                    return None;
                }
                Command::Scheduling {
                    action: Schedule::Preview {
                        change: DateChange::Remind {
                            id: id.into(),
                            note: note.clone(),
                            note_revision: *revision,
                            due_at,
                            time_zone,
                            expires_at,
                        },
                    },
                    review: Some(review.clone()),
                    source: None,
                }
            }
            Self::Snooze {
                id,
                expected,
                review,
            } => Command::Scheduling {
                action: Schedule::Preview {
                    change: DateChange::Snooze {
                        id: id.clone(),
                        expected: *expected,
                        due_at: words.next()?.parse().ok()?,
                    },
                },
                review: Some(review.clone()),
                source: None,
            },
            Self::Quiet {
                contact,
                expected,
                review,
            } => {
                let from_minute = clock_minutes(words.next()?)?;
                let until_minute = clock_minutes(words.next()?)?;
                if !contact.extends_quiet_hours(from_minute, until_minute) {
                    return None;
                }
                Command::Outreach {
                    action: Contact::Preview {
                        expected: *expected,
                        change: Preference::QuietHours {
                            id: contact.id.clone(),
                            from_minute,
                            until_minute,
                        },
                    },
                    review: Some(review.clone()),
                }
            }
            Self::Pause { expected, review } => Command::Outreach {
                action: Contact::Preview {
                    expected: *expected,
                    change: Preference::Pause {
                        until: words.next()?.parse().ok()?,
                    },
                },
                review: Some(review.clone()),
            },
        };
        words.next().is_none().then_some(command)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn exact_minutes_are_local_and_quiet_windows_can_only_grow() {
        assert_eq!(clock_minutes("00:00"), Some(0));
        assert_eq!(clock_minutes("23:59"), Some(1439));
        for bad in ["12:60", "24:00", "8:00", "12:0", "01_10", "💫:", "0 :0 "] {
            assert_eq!(clock_minutes(bad), None);
        }
        let editor = TimingEditor::Quiet {
            contact: AssistantOutreachContact {
                id: "a".repeat(64),
                time_zone: "UTC".into(),
                from_minute: 1320,
                until_minute: 420,
                expires_at: jiff::Timestamp::MAX,
            },
            expected: 8,
            review: "context".to_owned(),
        };
        for bad in [
            "22:00 07:00",
            "21:00 06:00",
            "08:00 15:00",
            "22:00\n08:00",
            "22:00 08:00 11:15",
        ] {
            assert!(editor.preview(bad).is_none());
        }
        assert!(matches!(
            editor.preview("21:00 08:00"),
            Some(Command::Outreach {
                action: Contact::Preview { expected: 8, .. },
                ..
            })
        ));
    }
    #[test]
    fn reminder_is_preview_only_and_pins_the_selected_note() {
        let editor = TimingEditor::Reminder {
            note: "book".into(),
            revision: 2,
            review: "context".into(),
        };
        for bad in [
            "../bad UTC 2027-01-01T00:00:00Z 2027-01-01T01:00:00Z",
            "id UTC 2027-01-01T01:00:00Z 2027-01-01T00:00:00Z",
            "id UTC now later",
        ] {
            assert!(editor.preview(bad).is_none());
        }
        assert!(
            matches!(editor.preview("id UTC 2027-01-01T00:00:00Z 2027-01-01T01:00:00Z"),
           Some(Command::Scheduling{action:Schedule::Preview{change:DateChange::Remind{note,note_revision:2,..}},..}) if note=="book")
        );
    }
}
