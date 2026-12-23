//! Single-line editors for independent schedule and contact previews. None of
//! these editors can submit an Apply or emit a chat message.
use super::{Command, tr};
use harw_protocol::uia::{
    AssistantAutomationAccess, AssistantAutomationAction as Automation,
    AssistantAutomationChange as AutomationChange, AssistantAutomationEdit,
    AssistantAutomationKind as Kind, AssistantAutomationRow, AssistantAutomationSource,
    AssistantAutomationStatus, AssistantAutomationTiming, AssistantOutreachAction as Contact,
    AssistantOutreachChange as Preference, AssistantOutreachContact, AssistantRecurrence,
    AssistantRecurrenceEnd, AssistantRecurrenceRule, AssistantScheduleChange as DateChange,
    AssistantSchedulingAction as Schedule, AssistantWeekday as Weekday,
};
use harw_types::ContentDigest;
use jiff::Timestamp;

/// Spread of a new background check with a calendar rule.
const RESEARCH_JITTER_SECS: u32 = 300;
/// Input names of the weekdays, in the order of a stored rule.
const WEEK: [(&str, Weekday); 7] = [
    ("mon", Weekday::Monday),
    ("tue", Weekday::Tuesday),
    ("wed", Weekday::Wednesday),
    ("thu", Weekday::Thursday),
    ("fri", Weekday::Friday),
    ("sat", Weekday::Saturday),
    ("sun", Weekday::Sunday),
];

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
    /// Reminders and standing checks with their own remote right.
    #[must_use]
    pub fn automation() -> Self {
        Self::Automation {
            action: Automation::Page { offset: 0 },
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
    AutomationReminder {
        note: String,
        revision: u64,
        review: String,
    },
    AutomationResearch {
        note: String,
        revision: u64,
        review: String,
    },
    AutomationEdit {
        id: String,
        expected: u64,
        research: bool,
        /// Spread for a new calendar rule. Always zero for a reminder.
        jitter: u32,
        /// The opened note as `(id, revision)`, if it can replace the source.
        source: Option<(String, u64)>,
        review: String,
    },
    AutomationResume {
        id: String,
        expected: u64,
        review: String,
    },
}

/// The host applies the same shape to every schedule ID.
fn schedule_id(value: &str) -> Option<String> {
    (value.len() <= 80
        && value.as_bytes().first()?.is_ascii_alphanumeric()
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-')))
    .then(|| value.to_owned())
}

/// The remaining words. Repeated spaces have no meaning in a search term.
fn rest<'a>(words: &mut impl Iterator<Item = &'a str>) -> Option<String> {
    let text = words.collect::<Vec<_>>().join(" ");
    (1..=128).contains(&text.len()).then_some(text)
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
    /// One timing in the shared form of the terminal and the command line:
    /// `once DUE EXPIRES`, `every:SECONDS FIRST xRUNS EXPIRES` or
    /// `daily|mon,fri|monthly:15 HH:MM xRUNS|YYYY-MM-DD EXPIRES`. Only a
    /// reminder runs once and only research has a fixed interval. A calendar
    /// rule starts now. The host checks all dates against its own clock.
    #[must_use]
    pub fn timing<'a>(
        time_zone: &str,
        words: &mut impl Iterator<Item = &'a str>,
        research: bool,
        jitter: u32,
    ) -> Option<AssistantAutomationTiming> {
        let runs = |word: &str| word.strip_prefix('x')?.parse::<u16>().ok();
        let time_zone = time_zone.to_owned();
        let rule = words.next()?;
        if rule == "once" {
            let due_at = words.next()?.parse::<Timestamp>().ok()?;
            let expires_at = words.next()?.parse::<Timestamp>().ok()?;
            return (!research && due_at < expires_at).then_some(AssistantAutomationTiming::Once {
                due_at,
                time_zone,
                expires_at,
            });
        }
        if let Some(seconds) = rule.strip_prefix("every:") {
            let seconds = seconds.parse::<u32>().ok()?;
            let first_due = words.next()?.parse::<Timestamp>().ok()?;
            let max_runs = runs(words.next()?)?;
            let expires_at = words.next()?.parse::<Timestamp>().ok()?;
            return (research
                && (300..=7_776_000).contains(&seconds)
                && (2..=64).contains(&max_runs)
                && first_due < expires_at)
                .then_some(AssistantAutomationTiming::Interval {
                    first_due,
                    time_zone,
                    seconds,
                    max_runs,
                    expires_at,
                });
        }
        let rule = if rule == "daily" {
            AssistantRecurrenceRule::Daily {}
        } else if let Some(day) = rule.strip_prefix("monthly:") {
            let day = day
                .parse::<u8>()
                .ok()
                .filter(|day| (1..=31).contains(day))?;
            AssistantRecurrenceRule::MonthDay { day }
        } else {
            let days = rule
                .split(',')
                .map(|name| WEEK.iter().find(|(day, _)| *day == name).map(|row| row.1))
                .collect::<Option<Vec<_>>>()?;
            // One rule has exactly one form.
            if !days.is_sorted_by(|a, b| (*a as u8) < (*b as u8)) {
                return None;
            }
            AssistantRecurrenceRule::Weekdays { days }
        };
        let wall_minute = clock_minutes(words.next()?)?;
        let end = words.next()?;
        let end = if end.starts_with('x') {
            AssistantRecurrenceEnd::Count {
                runs: runs(end).filter(|runs| (2..=366).contains(runs))?,
            }
        } else {
            AssistantRecurrenceEnd::Until {
                date: end.parse().ok()?,
            }
        };
        let starts_at = Timestamp::now();
        let expires_at = words.next()?.parse::<Timestamp>().ok()?;
        (starts_at < expires_at).then_some(AssistantAutomationTiming::Calendar {
            recurrence: AssistantRecurrence {
                time_zone,
                rule,
                wall_minute,
                end,
                jitter_seconds: if research { jitter } else { 0 },
            },
            starts_at,
            expires_at,
        })
    }

    /// An exact page address. The host compares the normalized form, in which
    /// a host name alone ends with a slash.
    #[must_use]
    pub fn page_url(value: &str) -> Option<String> {
        let rest = value.strip_prefix("https://")?;
        if rest.is_empty()
            || value.len() > 2047
            || value.contains(['?', '#', '\\', '@'])
            || !value.bytes().all(|b| b.is_ascii_graphic())
        {
            return None;
        }
        Some(if rest.contains('/') {
            value.to_owned()
        } else {
            format!("{value}/")
        })
    }

    /// Whether this row can be asked for one more run beside its regular dates.
    /// Only the host knows whether a regular run would remain afterwards.
    #[must_use]
    pub fn can_run_now(row: &AssistantAutomationRow, access: &AssistantAutomationAccess) -> bool {
        let managed = match row.kind {
            Kind::Research | Kind::Survey => access.research,
            _ => access.reminders,
        };
        managed
            && !row.busy
            && row.status == AssistantAutomationStatus::Scheduled
            && !matches!(row.timing, AssistantAutomationTiming::Once { .. })
    }

    /// The same schedule revision always gives the same ID. Every retry, also
    /// after reopening the view or from another client, therefore names the
    /// same run. An accepted request raises the revision, so a later run gets
    /// a new ID.
    #[must_use]
    pub fn run_request(id: &str, expected: u64) -> String {
        let source = format!("harw.client.run-now/v1\0{id}\0{expected}");
        let digest = ContentDigest::of(source.as_bytes()).to_string();
        format!("run-{}", digest.get(..32).unwrap_or(&digest))
    }

    /// One more run of exactly the shown revision.
    #[must_use]
    pub fn run_now(row: &AssistantAutomationRow) -> AutomationChange {
        AutomationChange::RunNow {
            id: row.id.clone(),
            expected: row.revision,
            request: Self::run_request(&row.id, row.revision),
        }
    }

    /// Longest accepted draft in bytes.
    pub(super) const fn limit(&self) -> usize {
        match self {
            Self::AutomationResearch { .. } | Self::AutomationEdit { .. } => 2560,
            _ => 320,
        }
    }

    pub(super) fn prompt(&self) -> &'static str {
        match self {
            Self::AutomationReminder { .. } => tr(
                "personal.automation_remind_hint",
                "New ID, time zone and timing · Enter Review",
            ),
            Self::AutomationResearch { .. } => tr(
                "personal.automation_research_hint",
                "New ID, time zone, timing, page and search term · Enter Review",
            ),
            Self::AutomationEdit { .. } => tr(
                "personal.automation_edit_hint",
                "Change exactly one part · Enter Review",
            ),
            Self::AutomationResume { .. } => tr(
                "personal.automation_end_hint",
                "New end with UTC offset · Enter Review",
            ),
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
            Self::AutomationReminder { note, revision, .. } => format!(
                "{} · {note} · v{revision}\n\
                 ID ZONE once DUE EXPIRES\n\
                 ID ZONE daily|mon,fri|monthly:15 HH:MM xRUNS|YYYY-MM-DD EXPIRES",
                tr("personal.automation_remind", "New reminder with timing")
            ),
            Self::AutomationResearch { note, revision, .. } => format!(
                "{} · {note} · v{revision}\n\
                 ID ZONE every:SECONDS FIRST xRUNS EXPIRES notify|quiet URL TERM\n\
                 ID ZONE daily|mon,fri|monthly:15 HH:MM xRUNS|YYYY-MM-DD EXPIRES notify|quiet URL TERM",
                tr("personal.automation_research", "New page check")
            ),
            Self::AutomationEdit {
                id,
                expected,
                research,
                source,
                ..
            } => {
                let mut heading = format!(
                    "{} · {id} · v{expected}\ntime ZONE ",
                    tr("personal.automation_edit", "Edit")
                );
                heading.push_str(if *research {
                    "every:SECONDS FIRST xRUNS EXPIRES"
                } else {
                    "once DUE EXPIRES"
                });
                heading.push_str(
                    "\ntime ZONE daily|mon,fri|monthly:15 HH:MM xRUNS|YYYY-MM-DD EXPIRES",
                );
                if *research {
                    heading.push_str("\nurl URL\nterm TERM\nnotify on|off");
                }
                if let Some((note, revision)) = source {
                    heading.push_str(&format!("\nnote · {note} · v{revision}"));
                }
                heading
            }
            Self::AutomationResume { id, expected, .. } => format!(
                "{} · {id} · v{expected}\nYYYY-MM-DDThh:mm:ssZ",
                tr("personal.automation_extend", "Resume with a new end")
            ),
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
                let id = schedule_id(words.next()?)?;
                let time_zone = words.next()?.to_owned();
                let due_at = words.next()?.parse().ok()?;
                let expires_at = words.next()?.parse().ok()?;
                if due_at >= expires_at {
                    return None;
                }
                Command::Scheduling {
                    action: Schedule::Preview {
                        change: DateChange::Remind {
                            id,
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
            Self::AutomationReminder {
                note,
                revision,
                review,
            } => automation(
                AutomationChange::CreateReminder {
                    id: schedule_id(words.next()?)?,
                    source: AssistantAutomationSource {
                        note: note.clone(),
                        revision: *revision,
                    },
                    timing: Self::timing(words.next()?, &mut words, false, 0)?,
                },
                review,
            ),
            Self::AutomationResearch {
                note,
                revision,
                review,
            } => {
                let id = schedule_id(words.next()?)?;
                let timing = Self::timing(words.next()?, &mut words, true, RESEARCH_JITTER_SECS)?;
                let notify_changes = match words.next()? {
                    "notify" => true,
                    "quiet" => false,
                    _ => return None,
                };
                automation(
                    AutomationChange::CreateResearch {
                        id,
                        source: AssistantAutomationSource {
                            note: note.clone(),
                            revision: *revision,
                        },
                        url: Self::page_url(words.next()?)?,
                        term: rest(&mut words)?,
                        timing,
                        notify_changes,
                    },
                    review,
                )
            }
            Self::AutomationEdit {
                id,
                expected,
                research,
                jitter,
                source,
                review,
            } => {
                let mut edit = AssistantAutomationEdit {
                    timing: None,
                    source: None,
                    url: None,
                    term: None,
                    notify_changes: None,
                };
                match words.next()? {
                    "time" => {
                        edit.timing =
                            Some(Self::timing(words.next()?, &mut words, *research, *jitter)?);
                    }
                    "note" => {
                        let (note, revision) = source.as_ref()?;
                        edit.source = Some(AssistantAutomationSource {
                            note: note.clone(),
                            revision: *revision,
                        });
                    }
                    "url" if *research => edit.url = Some(Self::page_url(words.next()?)?),
                    "term" if *research => edit.term = Some(rest(&mut words)?),
                    "notify" if *research => {
                        edit.notify_changes = Some(match words.next()? {
                            "on" => true,
                            "off" => false,
                            _ => return None,
                        });
                    }
                    _ => return None,
                }
                automation(
                    AutomationChange::Edit {
                        id: id.clone(),
                        expected: *expected,
                        edit,
                    },
                    review,
                )
            }
            Self::AutomationResume {
                id,
                expected,
                review,
            } => automation(
                AutomationChange::Resume {
                    id: id.clone(),
                    expected: *expected,
                    expires_at: Some(words.next()?.parse().ok()?),
                },
                review,
            ),
        };
        words.next().is_none().then_some(command)
    }
}

/// Every editor ends with a server preview. None of them can apply a change.
fn automation(change: AutomationChange, review: &str) -> Command {
    Command::Automation {
        action: Automation::Preview { change },
        review: Some(review.to_owned()),
        source: None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const END: &str = "2199-01-01T00:00:00Z";

    fn parsed(text: &str, research: bool) -> Option<AssistantAutomationTiming> {
        let mut words = text.split_ascii_whitespace();
        let timing = TimingEditor::timing("UTC", &mut words, research, 300)?;
        words.next().is_none().then_some(timing)
    }

    #[test]
    fn one_timing_has_exactly_one_form() {
        for (good, research) in [
            ("once 2198-01-01T00:00:00Z", false),
            ("every:300 2198-01-01T00:00:00Z x64", true),
            ("daily 08:00 x2", false),
            ("daily 08:00 x2", true),
            ("mon,fri 23:59 2198-12-31", false),
            ("monthly:31 00:00 x366", false),
        ] {
            assert!(
                parsed(&format!("{good} {END}"), research).is_some(),
                "{good}"
            );
        }
        for (bad, research) in [
            ("once 2198-01-01T00:00:00Z", true),
            ("every:300 2198-01-01T00:00:00Z x64", false),
            ("every:299 2198-01-01T00:00:00Z x64", true),
            ("every:300 2198-01-01T00:00:00Z x65", true),
            ("every:300 2198-01-01T00:00:00Z 64", true),
            ("fri,mon 08:00 x2", false),
            ("mon,mon 08:00 x2", false),
            ("mon, 08:00 x2", false),
            ("monthly:32 08:00 x2", false),
            ("monthly:0 08:00 x2", false),
            ("daily 8:00 x2", false),
            ("daily 08:00 x1", false),
            ("daily 08:00 x367", false),
            ("daily 08:00 2198-13-01", false),
            ("weekly 08:00 x2", false),
        ] {
            assert!(parsed(&format!("{bad} {END}"), research).is_none(), "{bad}");
        }
        assert!(parsed("daily 08:00 x2", false).is_none());
        assert!(parsed("daily 08:00 x2 2001-01-01T00:00:00Z", false).is_none());
    }

    #[test]
    fn only_a_background_check_has_a_spread() {
        for (research, expected) in [(false, 0), (true, 300)] {
            assert!(matches!(
                parsed(&format!("daily 08:00 x2 {END}"), research),
                Some(AssistantAutomationTiming::Calendar { recurrence, .. })
                    if recurrence.jitter_seconds == expected
            ));
        }
    }

    #[test]
    fn automation_editors_only_preview_the_selected_schedule() {
        let research = TimingEditor::AutomationResearch {
            note: "book".into(),
            revision: 2,
            review: "context".into(),
        };
        let line = format!("id UTC daily 08:00 x2 {END} quiet https://example.org two words");
        assert!(matches!(
            research.preview(&line),
            Some(Command::Automation {
                action: Automation::Preview {
                    change: AutomationChange::CreateResearch { url, term, notify_changes: false, .. },
                },
                source: None,
                ..
            }) if url == "https://example.org/" && term == "two words"
        ));
        for bad in [
            format!("id UTC daily 08:00 x2 {END} quiet https://example.org"),
            format!("id UTC daily 08:00 x2 {END} quiet http://example.org term"),
            format!("id UTC daily 08:00 x2 {END} quiet https://example.org/?q=a term"),
            format!("id UTC daily 08:00 x2 {END} loud https://example.org term"),
            format!("../id UTC daily 08:00 x2 {END} quiet https://example.org term"),
        ] {
            assert!(research.preview(&bad).is_none(), "{bad}");
        }
        let editor = |research, source| TimingEditor::AutomationEdit {
            id: "one".into(),
            expected: 3,
            research,
            jitter: 0,
            source,
            review: "context".into(),
        };
        for line in ["url https://example.org/", "term word", "notify off"] {
            assert!(editor(true, None).preview(line).is_some());
            assert!(editor(false, None).preview(line).is_none());
        }
        assert!(editor(false, None).preview("note").is_none());
        assert!(
            editor(false, Some(("book".into(), 2)))
                .preview("note")
                .is_some()
        );
        assert!(editor(true, None).preview("notify off now").is_none());
        let resume = TimingEditor::AutomationResume {
            id: "one".into(),
            expected: 3,
            review: "context".into(),
        };
        assert!(resume.preview("").is_none());
        assert!(matches!(
            resume.preview(END),
            Some(Command::Automation {
                action: Automation::Preview {
                    change: AutomationChange::Resume {
                        expected: 3,
                        expires_at: Some(_),
                        ..
                    },
                },
                ..
            })
        ));
    }

    fn row(kind: Kind) -> AssistantAutomationRow {
        AssistantAutomationRow {
            id: "watch".into(),
            revision: 3,
            kind,
            status: AssistantAutomationStatus::Scheduled,
            timing: AssistantAutomationTiming::Interval {
                first_due: Timestamp::UNIX_EPOCH,
                time_zone: "UTC".into(),
                seconds: 300,
                max_runs: 4,
                expires_at: Timestamp::MAX,
            },
            next_due: None,
            runs: 0,
            last_run_at: None,
            last_change: None,
            skipped: None,
            source: None,
            url: None,
            term: None,
            notify_changes: None,
            busy: false,
            can_edit: false,
            can_resume: false,
            pending_domains: Vec::new(),
        }
    }

    #[test]
    fn a_requested_run_keeps_its_id_until_the_schedule_changes() {
        let request = TimingEditor::run_request("watch", 3);
        assert_eq!(request, TimingEditor::run_request("watch", 3));
        assert_ne!(request, TimingEditor::run_request("watch", 4));
        assert_ne!(request, TimingEditor::run_request("watch3", 3));
        assert_eq!(request.len(), 36);
        assert!(schedule_id(&request).is_some());
        assert!(matches!(
            TimingEditor::run_now(&row(Kind::Research)),
            AutomationChange::RunNow { id, expected: 3, request: named }
                if id == "watch" && named == request
        ));
    }

    #[test]
    fn only_an_idle_repeating_schedule_with_its_own_right_can_run_now() {
        let access = |reminders, research| AssistantAutomationAccess {
            reminders,
            research,
            save_results: false,
        };
        for kind in [Kind::Research, Kind::Survey] {
            assert!(TimingEditor::can_run_now(&row(kind), &access(false, true)));
            assert!(!TimingEditor::can_run_now(&row(kind), &access(true, false)));
        }
        for kind in [Kind::Reminder, Kind::Briefing] {
            assert!(TimingEditor::can_run_now(&row(kind), &access(true, false)));
            assert!(!TimingEditor::can_run_now(&row(kind), &access(false, true)));
        }
        let mut busy = row(Kind::Research);
        busy.busy = true;
        let mut paused = row(Kind::Research);
        paused.status = AssistantAutomationStatus::Paused;
        let mut once = row(Kind::Reminder);
        once.timing = AssistantAutomationTiming::Once {
            due_at: Timestamp::UNIX_EPOCH,
            time_zone: "UTC".into(),
            expires_at: Timestamp::MAX,
        };
        for other in [busy, paused, once] {
            assert!(!TimingEditor::can_run_now(&other, &access(true, true)));
        }
    }

    #[test]
    fn only_lines_with_an_address_are_longer() {
        let resume = TimingEditor::AutomationResume {
            id: "one".into(),
            expected: 3,
            review: "context".into(),
        };
        let research = TimingEditor::AutomationResearch {
            note: "book".into(),
            revision: 2,
            review: "context".into(),
        };
        assert_eq!(resume.limit(), 320);
        assert_eq!(research.limit(), 2560);
    }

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
