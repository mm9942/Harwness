//! Reminder bodies stay on the owner host. Input contains only an exact note
//! reference, dates or one bounded change to an approved contact preference.
use super::{CHANGED, Contact, DateChange, Preference, Schedule, Timestamp};
use clap::{Args, Subcommand};
use harw_tui::hosted::personal::clock_minutes;

#[derive(Debug, Args)]
pub(in super::super) struct Scheduling {
    #[command(subcommand)]
    action: ScheduleAction,
}

#[derive(Debug, Args)]
pub(in super::super) struct Outreach {
    #[command(subcommand)]
    action: ContactAction,
}

#[derive(Debug, Args)]
pub(super) struct Check {
    /// Wert für diese Zeile oder die aktuelle Vorschau.
    #[arg(long)]
    review: String,
    /// Zusammen mit --until die exakt geprüfte Änderung bestätigen.
    #[arg(long, requires = "until")]
    confirm: Option<String>,
    #[arg(long, requires = "confirm")]
    until: Option<String>,
}

pub(super) fn timestamp(value: &str) -> Result<Timestamp, String> {
    value
        .parse()
        .map_err(|_| "Zeitpunkt mit UTC-Versatz in RFC 3339 angeben.".to_owned())
}

impl Check {
    pub(super) fn approved(self) -> Result<(String, Option<(String, Timestamp)>), String> {
        Ok((
            self.review,
            match (self.confirm, self.until) {
                (None, None) => None,
                (Some(proof), Some(until)) => Some((proof, timestamp(&until)?)),
                _ => return Err(CHANGED.into()),
            },
        ))
    }
}

#[derive(Debug, Args)]
struct Target {
    #[arg(long)]
    id: String,
    #[arg(long)]
    revision: u64,
    #[command(flatten)]
    check: Check,
}

#[derive(Debug, Subcommand)]
enum ScheduleAction {
    /// Freigegebene Termine einschließlich zurzeit gesperrter Einträge.
    Inspect {
        #[arg(long, default_value_t = 0)]
        offset: u16,
        #[arg(long)]
        review: Option<String>,
    },
    /// Einmalige Erinnerung aus der angegebenen unveränderten eigenen Notiz.
    Remind {
        #[arg(long)]
        id: String,
        #[arg(long)]
        note: String,
        #[arg(long)]
        note_revision: u64,
        #[arg(long)]
        time_zone: String,
        #[arg(long)]
        due_at: String,
        #[arg(long)]
        expires_at: String,
        #[command(flatten)]
        check: Check,
    },
    /// Aktiven Termin pausieren.
    Pause(Target),
    /// Aktiven oder pausierten Termin stornieren.
    Cancel(Target),
    /// Eine einmalige Erinnerung auf einen späteren Zeitpunkt verschieben.
    Snooze {
        #[command(flatten)]
        target: Target,
        #[arg(long)]
        due_at: String,
    },
}

impl Scheduling {
    pub(in super::super) fn command(self) -> Result<(Schedule, Option<String>), String> {
        use ScheduleAction as A;
        let (change, check) = match self.action {
            A::Inspect { offset, review } => return Ok((Schedule::Inspect { offset }, review)),
            A::Remind {
                id,
                note,
                note_revision,
                time_zone,
                due_at,
                expires_at,
                check,
            } => (
                DateChange::Remind {
                    id,
                    note,
                    note_revision,
                    time_zone,
                    due_at: timestamp(&due_at)?,
                    expires_at: timestamp(&expires_at)?,
                },
                check,
            ),
            A::Pause(t) => (
                DateChange::Pause {
                    id: t.id,
                    expected: t.revision,
                },
                t.check,
            ),
            A::Cancel(t) => (
                DateChange::Cancel {
                    id: t.id,
                    expected: t.revision,
                },
                t.check,
            ),
            A::Snooze { target: t, due_at } => (
                DateChange::Snooze {
                    id: t.id,
                    expected: t.revision,
                    due_at: timestamp(&due_at)?,
                },
                t.check,
            ),
        };
        let (token, approval) = check.approved()?;
        let action = match approval {
            None => Schedule::Preview { change },
            Some((review, review_until)) => Schedule::Apply {
                change,
                review,
                review_until,
            },
        };
        Ok((action, Some(token)))
    }
}

#[derive(Debug, Args)]
struct Policy {
    /// Exakte Revision der Kontaktregeln.
    #[arg(long)]
    revision: u64,
    #[command(flatten)]
    check: Check,
}

#[derive(Debug, Subcommand)]
enum ContactAction {
    /// Kontaktregeln und Lesestandsanzeige dieses Geräts prüfen.
    Inspect,
    /// Ungelesene Nachrichten im Vordergrund anzeigen oder ausblenden.
    Watch {
        #[arg(long,action=clap::ArgAction::Set,required=true)]
        enabled: bool,
        #[command(flatten)]
        policy: Policy,
    },
    /// Ruhezeit in der bisherigen Zeitzone ausdehnen.
    QuietHours {
        #[arg(long, value_name = "HH:MM")]
        from: String,
        #[arg(long, value_name = "HH:MM")]
        to: String,
        #[command(flatten)]
        target: Target,
    },
    /// Die gewählte Kontaktmöglichkeit zurückziehen.
    Withdraw(Target),
    /// Initiativen bis zu 24 Stunden pausieren.
    Pause {
        #[arg(long)]
        pause_until: String,
        #[command(flatten)]
        policy: Policy,
    },
    /// Initiativen bis zur erneuten lokalen Einwilligung ausschalten.
    Stop(Policy),
}

impl Outreach {
    pub(in super::super) fn command(self) -> Result<(Contact, Option<String>), String> {
        use ContactAction as A;
        let minutes = |s: &str| clock_minutes(s).ok_or("Uhrzeit im Format HH:MM angeben.");
        let (change, expected, check) = match self.action {
            A::Inspect => return Ok((Contact::Inspect, None)),
            A::Watch { enabled, policy } => {
                (Preference::Watch { enabled }, policy.revision, policy.check)
            }
            A::QuietHours {
                from,
                to,
                target: t,
            } => (
                Preference::QuietHours {
                    id: t.id,
                    from_minute: minutes(&from)?,
                    until_minute: minutes(&to)?,
                },
                t.revision,
                t.check,
            ),
            A::Withdraw(t) => (Preference::Withdraw { id: t.id }, t.revision, t.check),
            A::Pause {
                pause_until,
                policy,
            } => (
                Preference::Pause {
                    until: timestamp(&pause_until)?,
                },
                policy.revision,
                policy.check,
            ),
            A::Stop(p) => (Preference::Stop, p.revision, p.check),
        };
        let (token, approval) = check.approved()?;
        let action = match approval {
            None => Contact::Preview { expected, change },
            Some((review, review_until)) => Contact::Apply {
                expected,
                change,
                review,
                review_until,
            },
        };
        Ok((action, Some(token)))
    }
}
