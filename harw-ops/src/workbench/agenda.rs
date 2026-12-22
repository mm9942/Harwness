//! Owner-reviewed personal workbench operations.
//!
//! The encrypted notebook transaction owns the calendar and evidence only.
//! A reservation is an intent, never proof that a job ran. The coordinator
//! hands off every occurrence through TriggerAdmissionStore and JobStore.
//! There is no model, transport, identity lookup or ambient clock here.

use harw_knowledge::workbench::assistant::{Author, NoteRef, Notebook, valid_id, valid_text};
use harw_types::{ContentDigest, DeviceId, WorkId};
use jiff::{SignedDuration, Timestamp, tz::TimeZone};
use serde::{Deserialize, Serialize};

mod evidence;
pub use evidence::{Delta, Gap, Measurement, Observation, SetupHealth, measure};

pub const MAX_SCHEDULES: usize = 128;
pub const MAX_ACTIVE: usize = 32;
pub const MAX_WEB_PER_DAY: usize = 24;
pub const MAX_WEB_BYTES: usize = 256 * 1024;
pub const WEB_TIMEOUT_SECS: u64 = 12;
pub const MAX_REMINDER_BYTES: usize = 4096;
const MAX_HORIZON: SignedDuration = SignedDuration::from_secs(366 * 86400);

/// Only a digest of a host-resolved enrollment and a stable device ID.
/// The host independently holds the live authority for every operation.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Binding {
    pub device: DeviceId,
    pub enrollment: u64,
    pub grant_revision: std::num::NonZeroU64,
    pub digest: ContentDigest,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum Action {
    /// Notify with exactly the body of the reviewed note.
    Reminder,
    /// One explicitly requested, owner-authored anniversary notification.
    /// The host revalidates the private calendar and contact policy at use.
    PersonaAnniversary {
        calendar_year: i32,
        anchor: ContentDigest,
        persona_revision: u64,
        quiet_from: jiff::civil::Time,
        quiet_until: jiff::civil::Time,
    },
    /// Local status of an explicitly handed-off bootstrap receipt. Never
    /// contacts a provider, starts services or performs repairs.
    SetupHealth {
        receipt: ContentDigest,
        interval_seconds: u32,
        max_runs: u16,
        notify_changes: bool,
    },
    /// Exact URL, single GET, no redirects, no inference or discovered targets.
    /// The term is matched locally and never leaves the coordinator.
    Research {
        url: String,
        term: String,
        /// Commitment to a verified completed turn for a single owner-reviewed
        /// check. Omitting it preserves the exact recurring approval bytes.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        source_turn: Option<ContentDigest>,
        interval_seconds: u32,
        max_runs: u16,
        notify_changes: bool,
    },
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Plan {
    pub id: WorkId,
    pub source: NoteRef,
    pub action: Action,
    /// An unambiguous UTC instant, also the fixed-interval anchor. The zone
    /// also determines the approved local day of an anniversary. A DST
    /// change never duplicates or skips an occurrence.
    pub due_at: Timestamp,
    pub timezone: String,
    pub expires_at: Timestamp,
}

impl Plan {
    pub fn validate(
        &self,
        notes: &Notebook,
        now: Timestamp,
        grant_expiry: Timestamp,
    ) -> Result<(), &'static str> {
        if !valid_id(&self.id) || !valid_id(&self.source.id) {
            return Err("Ungültige Termin- oder Notiz-ID.");
        }
        let source = notes
            .resolve(&self.source)
            .ok_or("Die Notizrevision ist nicht mehr aktiv.")?;
        if !valid_text(&self.timezone, 80, false)
            || TimeZone::get(&self.timezone).is_err()
            || self.expires_at <= now
            || self.due_at >= self.expires_at
            || self.expires_at > grant_expiry
            || self.expires_at.duration_since(now) > MAX_HORIZON
            || now.duration_since(self.due_at) > SignedDuration::from_secs(86400)
        {
            return Err("Zeitzone, Termin oder Freigabefrist ist ungültig.");
        }
        match &self.action {
            Action::Reminder | Action::PersonaAnniversary { .. }
                if source.text.len() > MAX_REMINDER_BYTES =>
            {
                return Err("Die bestätigte Erinnerung darf höchstens 4096 Bytes enthalten.");
            }
            Action::SetupHealth {
                receipt,
                interval_seconds,
                max_runs,
                ..
            } => {
                if self.source.id.as_str() != format!("setup-{receipt}")
                    || self.source.revision != 1
                    || !notes.get(&self.source.id).is_some_and(|note| {
                        note.current.author == (Author::Setup { receipt: *receipt })
                    })
                    || !(3600..=90 * 86400).contains(interval_seconds)
                    || !(2..=32).contains(max_runs)
                {
                    return Err(
                        "Lokale Prüfung benötigt den unveränderten Übergabebeleg, mindestens eine Stunde Abstand und 2 bis 32 Läufe.",
                    );
                }
            }
            Action::Research {
                url,
                term,
                source_turn,
                interval_seconds,
                max_runs,
                notify_changes,
            } => {
                let valid_budget = if source_turn.is_some() {
                    *max_runs == 1 && *interval_seconds == 0 && !*notify_changes
                } else {
                    (300..=90 * 86400).contains(interval_seconds) && (2..=64).contains(max_runs)
                };
                if !valid_text(url, 2048, false)
                    || !valid_text(term, 128, false)
                    || term.trim() != term
                    || !valid_budget
                {
                    return Err(
                        "Recherche erfordert einen Suchbegriff und entweder einen einzelnen Gesprächsauftrag oder 2 bis 64 Prüfungen mit 300 bis 7776000 Sekunden Abstand.",
                    );
                }
            }
            Action::PersonaAnniversary {
                calendar_year,
                quiet_from,
                quiet_until,
                ..
            } => {
                let zone = TimeZone::get(&self.timezone).map_err(|_| "Ungültige Zeitzone.")?;
                let local = zone.to_datetime(self.due_at);
                let from = *quiet_from;
                let until = *quiet_until;
                let quiet = if from < until {
                    (from..until).contains(&local.time())
                } else {
                    local.time() >= from || local.time() < until
                };
                if !(1..=9999).contains(calendar_year)
                    || i32::from(local.year()) != *calendar_year
                    || local.date() != zone.to_datetime(self.expires_at).date()
                    || quiet
                    || [from, until]
                        .iter()
                        .any(|time| time.second() != 0 || time.subsec_nanosecond() != 0)
                    || !notes
                        .get(&self.source.id)
                        .is_some_and(|note| note.current.author == Author::Owner)
                {
                    return Err(
                        "Für den Jahrestag werden eine eigene Notiz und ein Termin außerhalb der Ruhezeit am bestätigten Tag benötigt.",
                    );
                }
            }
            Action::Reminder => {}
        }
        Ok(())
    }

    #[must_use]
    pub fn research(&self) -> bool {
        matches!(self.action, Action::Research { .. })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Status {
    Scheduled,
    Paused,
    Cancelled,
    Finished,
    Expired,
    SourceChanged,
    Revoked,
}

impl Status {
    #[must_use]
    pub fn active(self) -> bool {
        matches!(self, Self::Scheduled | Self::Paused)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Reservation {
    pub due_at: Timestamp,
    pub reserved_at: Timestamp,
    pub revision: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Notification {
    None,
    Pending,
    Published,
    Withdrawn,
    Suppressed,
}

/// Historical evidence with a link to the authoritative completed occurrence.
/// Failures never replace the last comparable measurement.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Run {
    pub work_id: WorkId,
    pub reservation: Reservation,
    pub completed_at: Timestamp,
    pub observation: Observation,
    pub compared_with: Option<WorkId>,
    pub delta: Option<Delta>,
    /// Publication to the durable inbox is independent of handset delivery.
    pub inbox: Notification,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Entry {
    pub plan: Plan,
    pub binding: Binding,
    pub approval: ContentDigest,
    pub approved_at: Timestamp,
    pub revision: u64,
    pub status: Status,
    pub next_due: Option<Timestamp>,
    pub reservation: Option<Reservation>,
    pub runs: Vec<Run>,
}

#[derive(Clone, Copy)]
pub enum Control {
    Pause,
    Resume,
    Cancel,
    Snooze(Timestamp),
}

impl Entry {
    #[must_use]
    pub fn due(&self, now: Timestamp) -> bool {
        self.status == Status::Scheduled && self.next_due.is_some_and(|due| due <= now)
    }

    #[must_use]
    pub fn wake(&self) -> Option<Timestamp> {
        let publication = self
            .runs
            .iter()
            .find(|run| run.inbox == Notification::Pending)
            .map(|run| run.completed_at);
        let execution = self.next_due.filter(|_| self.status == Status::Scheduled);
        publication.into_iter().chain(execution).min()
    }

    pub fn suppress_pending(&mut self) {
        for run in &mut self.runs {
            if run.inbox == Notification::Pending {
                run.inbox = Notification::Suppressed;
            }
        }
    }

    /// The caller fences any active JobStore record before invalidating an
    /// in-flight reservation. Terminal schedules cannot be resurrected.
    pub fn stop(&mut self, status: Status) {
        if self.status.active() && !status.active() {
            self.status = status;
            self.next_due = None;
            self.reservation = None;
            self.revision = self.revision.saturating_add(1);
        }
    }

    pub fn control(
        &mut self,
        expected: u64,
        control: Control,
        now: Timestamp,
    ) -> Result<(), &'static str> {
        if expected != self.revision || !self.status.active() {
            return Err("Der Termin wurde geändert oder ist beendet.");
        }
        if matches!(control, Control::Cancel) {
            self.stop(Status::Cancelled);
            return Ok(());
        }
        if self.reservation.is_some() || now >= self.plan.expires_at {
            return Err("Der Termin wird bereits verarbeitet oder ist abgelaufen.");
        }
        match control {
            Control::Pause if self.status == Status::Scheduled => self.status = Status::Paused,
            Control::Resume if self.status == Status::Paused => self.status = Status::Scheduled,
            Control::Snooze(at)
                if matches!(self.plan.action, Action::Reminder)
                    && at > now
                    && at < self.plan.expires_at
                    && self.next_due.is_some_and(|due| at > due) =>
            {
                self.next_due = Some(at);
            }
            _ => return Err("Unzulässige Terminänderung."),
        }
        self.revision = self.revision.saturating_add(1);
        Ok(())
    }

    /// Apply one authenticated result. The subsequent due time is the first
    /// scheduled anchor strictly after completion, never completion + interval.
    pub fn finish(
        &mut self,
        reservation: Reservation,
        work_id: WorkId,
        completed_at: Timestamp,
        observation: Observation,
        now: Timestamp,
    ) -> Result<&Run, &'static str> {
        if self.status != Status::Scheduled
            || self.reservation != Some(reservation)
            || self.revision != reservation.revision
            || self.next_due != Some(reservation.due_at)
            || completed_at < reservation.reserved_at
            || completed_at > now
            || now >= self.plan.expires_at
            || self.runs.iter().any(|row| row.work_id == work_id)
        {
            return Err("Die Terminbestätigung ist veraltet.");
        }
        let (compared_with, delta, inbox) = match (&self.plan.action, &observation) {
            (Action::Reminder | Action::PersonaAnniversary { .. }, Observation::Reminder) => {
                (None, None, true)
            }
            (
                Action::SetupHealth {
                    receipt,
                    notify_changes,
                    ..
                },
                Observation::Setup(snapshot),
            ) if &snapshot.receipt == receipt
                && snapshot.observed_at >= reservation.reserved_at
                && snapshot.observed_at <= completed_at =>
            {
                let previous = self
                    .runs
                    .iter()
                    .rev()
                    .find_map(|run| match &run.observation {
                        Observation::Setup(value) => Some((&run.work_id, value)),
                        _ => None,
                    });
                let change = snapshot.delta(previous.map(|(_, v)| v));
                (
                    previous.map(|(work, _)| work.clone()),
                    Some(change),
                    *notify_changes && change.material(),
                )
            }
            (
                Action::Research {
                    url,
                    notify_changes,
                    ..
                },
                Observation::Measured(measurement),
            ) if &measurement.url == url
                && measurement.observed_at >= reservation.reserved_at
                && measurement.observed_at <= completed_at =>
            {
                let previous = self
                    .runs
                    .iter()
                    .rev()
                    .find_map(|run| match &run.observation {
                        Observation::Measured(value) => Some((&run.work_id, value)),
                        _ => None,
                    });
                let change = measurement.delta(previous.map(|(_, m)| m));
                (
                    previous.map(|(work, _)| work.clone()),
                    Some(change),
                    *notify_changes && change.material(),
                )
            }
            (_, Observation::Unavailable(_)) => (None, None, false),
            _ => return Err("Die Beobachtung gehört nicht zum genehmigten Termin."),
        };
        let pause = matches!(
            observation,
            Observation::Unavailable(
                Gap::Refused | Gap::Redirect | Gap::Untrusted | Gap::Interrupted
            )
        );
        self.runs.push(Run {
            work_id,
            reservation,
            completed_at,
            observation,
            compared_with,
            delta,
            inbox: if inbox {
                Notification::Pending
            } else {
                Notification::None
            },
        });
        self.reservation = None;
        self.revision = self.revision.saturating_add(1);
        self.next_due = match &self.plan.action {
            Action::SetupHealth {
                interval_seconds,
                max_runs,
                ..
            }
            | Action::Research {
                interval_seconds,
                max_runs,
                ..
            } if self.runs.len() < usize::from(*max_runs) => {
                next_anchor(reservation.due_at, now, *interval_seconds)
                    .filter(|next| *next < self.plan.expires_at)
            }
            _ => None,
        };
        if self.next_due.is_none() {
            self.status = Status::Finished;
        } else if pause {
            self.status = Status::Paused;
        }
        self.runs.last().ok_or("Fehlender Ergebnisbeleg.")
    }
}

fn next_anchor(anchor: Timestamp, now: Timestamp, interval_seconds: u32) -> Option<Timestamp> {
    let interval = i64::from(interval_seconds);
    let elapsed = now.duration_since(anchor).as_secs();
    let slots = elapsed.checked_div(interval)?.checked_add(1)?;
    anchor
        .checked_add(SignedDuration::from_secs(interval.checked_mul(slots)?))
        .ok()
}

#[derive(Clone, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Agenda {
    pub entries: Vec<Entry>,
    // Independent of the mutable rows. Cancelling an admitted check cannot
    // refund its charge, even if a process died before recording the result.
    web_reservations: Vec<Timestamp>,
}

impl Agenda {
    #[must_use]
    pub fn find(&self, id: &WorkId) -> Option<&Entry> {
        self.entries.iter().find(|row| &row.plan.id == id)
    }

    pub fn find_mut(&mut self, id: &WorkId) -> Option<&mut Entry> {
        self.entries.iter_mut().find(|row| &row.plan.id == id)
    }

    /// The logical occurrence belongs to the entire instance. A second
    /// device or a changed anchor cannot replay a consumed year.
    #[must_use]
    pub fn has_anniversary(&self, year: i32) -> bool {
        self.entries.iter().any(|entry| {
            matches!(&entry.plan.action, Action::PersonaAnniversary { calendar_year, .. } if *calendar_year == year)
                && (entry.status.active() || entry.reservation.is_some() || !entry.runs.is_empty())
        })
    }

    /// Return false for the same reviewed command after an uncertain ACK.
    /// Neither the next anchor nor consumed budgets are reset by a replay.
    pub fn register(
        &mut self,
        plan: Plan,
        notes: &Notebook,
        binding: Binding,
        approval: ContentDigest,
        now: Timestamp,
        grant_expiry: Timestamp,
    ) -> Result<bool, &'static str> {
        if let Some(previous) = self.find(&plan.id) {
            return if previous.plan == plan
                && previous.binding == binding
                && previous.approval == approval
            {
                Ok(false)
            } else {
                Err("Diese Termin-ID ist bereits vergeben.")
            };
        }
        plan.validate(notes, now, grant_expiry)?;
        if let Action::PersonaAnniversary { calendar_year, .. } = &plan.action
            && self.has_anniversary(*calendar_year)
        {
            return Err("Für diesen Jahrestag besteht bereits ein Termin oder ein Ergebnis.");
        }
        if self.entries.len() >= MAX_SCHEDULES
            || self
                .entries
                .iter()
                .filter(|row| row.status.active())
                .count()
                >= MAX_ACTIVE
        {
            return Err("Die Terminobergrenze dieses Notizbuchs wurde erreicht.");
        }
        self.entries.push(Entry {
            next_due: Some(plan.due_at),
            plan,
            binding,
            approval,
            approved_at: now,
            revision: 1,
            status: Status::Scheduled,
            reservation: None,
            runs: Vec::new(),
        });
        Ok(true)
    }

    /// Reserve before any external work. A lost worker still consumes the
    /// slot. Rolling 24-hour accounting includes in-flight reservations.
    pub fn reserve(
        &mut self,
        id: &WorkId,
        binding: &Binding,
        notes: &Notebook,
        now: Timestamp,
    ) -> Result<Option<Reservation>, &'static str> {
        let row = self.find(id).ok_or("Termin nicht gefunden.")?;
        if &row.binding != binding
            || now >= row.plan.expires_at
            || notes.resolve(&row.plan.source).is_none()
        {
            return Err("Die Terminfreigabe ist nicht mehr aktuell.");
        }
        if !row.due(now) || now < row.approved_at {
            return Ok(None);
        }
        if let Some(reservation) = row.reservation {
            return Ok((now >= reservation.reserved_at).then_some(reservation));
        }
        let reservation = Reservation {
            due_at: row.next_due.ok_or("Termin ohne Zeitpunkt.")?,
            reserved_at: now,
            revision: row.revision,
        };
        if row.plan.research() {
            if self.entries.iter().any(|other| {
                other.plan.research()
                    && other.reservation.is_some_and(|active| {
                        now.duration_since(active.reserved_at) < SignedDuration::from_secs(60)
                    })
            }) {
                return Ok(None);
            }
            self.web_reservations
                .retain(|at| now.duration_since(*at) < SignedDuration::from_secs(86400));
            if self.web_reservations.len() >= MAX_WEB_PER_DAY {
                return Ok(None);
            }
            self.web_reservations.push(now);
        }
        self.find_mut(id)
            .ok_or("Termin nicht gefunden.")?
            .reservation = Some(reservation);
        Ok(Some(reservation))
    }
}

#[cfg(test)]
mod tests;
