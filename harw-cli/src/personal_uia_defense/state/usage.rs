//! Counters for work the assistant starts itself and for optional messages.
//! They live in their own file, so a run changes neither the revision of the
//! assignment nor a pending preview. Mandatory High and Critical alerts and
//! human tickets never read this file and never wait for these limits.

use std::num::NonZeroU64;

use harw_protocol::uia::AssistantQuietHours;
use harw_types::ImpactSeverity;
use jiff::{Timestamp, tz::TimeZone};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::{Assignment, HostError, Locked, Result, Terms, denied, files, storage};

/// Work or a message that is about to start.
pub(in crate::personal_uia_defense) enum Charge {
    /// Holds its place until `until`, so that a crash needs no cleanup.
    Run { tokens: u32, until: i64 },
    Contact { severity: ImpactSeverity },
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Usage {
    version: u8,
    /// Assignment revision of the counters.
    revision: NonZeroU64,
    runs: u16,
    /// Reserved in full before a run and never refunded.
    tokens: u32,
    active: Vec<i64>,
    last_run: Option<i64>,
    last_contact: Option<i64>,
}

impl Usage {
    /// New terms start new counters. Running work and the last times stay.
    fn at_revision(stored: Option<Self>, revision: NonZeroU64) -> Result<Self> {
        let Some(mut usage) = stored else {
            return Ok(Self {
                version: 1,
                revision,
                runs: 0,
                tokens: 0,
                active: Vec::new(),
                last_run: None,
                last_contact: None,
            });
        };
        if usage.version != 1 {
            return Err(storage());
        }
        if usage.revision > revision {
            return Err(HostError::Revoked);
        }
        if usage.revision < revision {
            usage.revision = revision;
            usage.runs = 0;
            usage.tokens = 0;
        }
        Ok(usage)
    }

    /// The counters after `charge`, or a refusal.
    fn charged(mut self, terms: &Terms, grant_end: i64, charge: &Charge, at: i64) -> Result<Self> {
        let policy = &terms.policy;
        match charge {
            Charge::Run { tokens, until } => {
                self.active.retain(|end| *end > at);
                let tokens = self
                    .tokens
                    .checked_add(*tokens)
                    .filter(|sum| *sum <= policy.max_tokens)
                    .ok_or_else(|| denied("Das Token-Budget dieser Zuweisung reicht nicht aus."))?;
                if *until <= at || *until > grant_end {
                    return Err(HostError::Revoked);
                }
                if self.runs >= policy.max_runs
                    || self.active.len() >= usize::from(policy.concurrency)
                    || !elapsed(self.last_run, policy.cadence_secs, at)
                {
                    return Err(denied(
                        "Mindestabstand oder Höchstzahl der Läufe dieser Zuweisung erreicht.",
                    ));
                }
                self.runs += 1;
                self.tokens = tokens;
                self.active.push(*until);
                self.last_run = Some(at);
            }
            Charge::Contact { severity } => {
                let contact = &policy.contact;
                if *severity < contact.severity_floor
                    || !elapsed(self.last_contact, contact.min_interval_secs, at)
                    || contact
                        .quiet
                        .as_ref()
                        .map(|hours| quiet(hours, at))
                        .transpose()?
                        .unwrap_or(false)
                {
                    return Err(denied(
                        "Die Kontaktregeln erlauben jetzt keinen freiwilligen Hinweis.",
                    ));
                }
                self.last_contact = Some(at);
            }
        }
        Ok(self)
    }
}

/// A time in the future is a changed clock and refuses.
fn elapsed(last: Option<i64>, seconds: u32, at: i64) -> bool {
    last.is_none_or(|last| {
        last <= at
            && at
                .checked_sub(last)
                .is_some_and(|age| age >= i64::from(seconds))
    })
}

// Convert the actual instant to local time. Repeated local minutes are both
// quiet. The window includes its first minute and ends before the last one.
fn quiet(hours: &AssistantQuietHours, at: i64) -> Result<bool> {
    let zone = TimeZone::get(&hours.time_zone).map_err(|_| HostError::Revoked)?;
    let instant = Timestamp::from_second(at).map_err(|_| HostError::Revoked)?;
    let local = zone.to_datetime(instant).time();
    let minute = (local.hour() as u16) * 60 + local.minute() as u16;
    Ok(if hours.from_minute < hours.until_minute {
        (hours.from_minute..hours.until_minute).contains(&minute)
    } else {
        minute >= hours.from_minute || minute < hours.until_minute
    })
}

impl Locked<'_> {
    fn usage_name(&self) -> Result<String> {
        Ok(format!("dod-usage-{}.json", self.principal.id()?))
    }

    fn counted(&self, assignment: &Assignment) -> Result<Usage> {
        Usage::at_revision(
            files::load(self.remote, &self.usage_name()?)?,
            assignment.revision,
        )
    }

    /// None if an assignment without limits permits the run as before.
    fn after(&self, charge: &Charge, at: i64) -> Result<Option<Usage>> {
        let assignment = self.current.current(&self.principal)?;
        let Some(terms) = &assignment.terms else {
            return match charge {
                Charge::Run { .. } => Ok(None),
                Charge::Contact { .. } => Err(HostError::Revoked),
            };
        };
        let grant = assignment.permitted(&self.principal, None, at)?;
        self.counted(assignment)?
            .charged(terms, grant.expires_unix, charge, at)
            .map(Some)
    }

    /// Whether `charge` would fit now. Reserves and writes nothing.
    pub fn room(&self, charge: &Charge, at: i64) -> Result<()> {
        self.after(charge, at).map(|_| ())
    }

    /// Reserve before the effect. A failed effect keeps its reservation.
    pub fn charge(&self, charge: &Charge, at: i64) -> Result<()> {
        if self.current.current(&self.principal)?.terms.is_none() {
            return self.room(charge, at);
        }
        let name = self.usage_name()?;
        let _lock = files::exclusive(self.remote, &name)?;
        match self.after(charge, at)? {
            Some(usage) => files::save(self.remote, &name, &usage),
            None => Ok(()),
        }
    }

    /// Counters for the owner. Null without stored limits.
    pub fn usage(&self, at: i64) -> Result<Value> {
        let assignment = self.current.current(&self.principal)?;
        let Some(terms) = &assignment.terms else {
            return Ok(Value::Null);
        };
        let usage = self.counted(assignment)?;
        Ok(json!({
            "runs":usage.runs, "max_runs":terms.policy.max_runs,
            "tokens":usage.tokens, "max_tokens":terms.policy.max_tokens,
            "active":usage.active.iter().filter(|end| **end > at).count(),
            "concurrency":terms.policy.concurrency,
            "last_run_unix":usage.last_run, "last_contact_unix":usage.last_contact,
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::super::{Duty, fixture};
    use super::*;
    use std::fs::File;

    type TestResult<T = ()> = std::result::Result<T, Box<dyn std::error::Error>>;

    const AT: i64 = 1_000_000;

    fn locked(directory: &File, terms: Option<Terms>) -> TestResult<Locked<'_>> {
        let principal = fixture::principal("assistant-a", "exec")?;
        let current = fixture::assigned(&principal, terms, AT + 80_000)?.granted(
            &principal,
            &[Duty::Orient],
            AT + 80_000,
            AT,
        )?;
        let name = principal.slot()?;
        let rule = principal.rule.clone();
        Ok(Locked::at(directory, principal, current, name, rule))
    }

    fn run(tokens: u32, until: i64) -> Charge {
        Charge::Run { tokens, until }
    }

    #[test]
    fn runs_keep_cadence_number_tokens_and_places() -> TestResult {
        let temp = tempfile::tempdir()?;
        let directory = File::open(temp.path())?;
        let mut locked = locked(&directory, Some(fixture::terms(&["exec"], &[])?))?;
        locked.room(&run(600, AT + 10), AT)?;
        locked.room(&run(600, AT + 10), AT)?;
        assert_eq!(locked.usage(AT)?["runs"], 0);
        assert!(locked.charge(&run(1001, AT + 10), AT).is_err());
        assert!(locked.charge(&run(0, AT), AT).is_err());
        assert!(locked.charge(&run(0, AT + 80_001), AT).is_err());

        locked.charge(&run(600, AT + 400), AT)?;
        assert!(locked.room(&run(0, AT + 310), AT + 299).is_err());
        // The cadence has passed, but the first run still holds its place.
        assert!(locked.room(&run(0, AT + 310), AT + 300).is_err());
        assert!(locked.room(&run(401, AT + 510), AT + 500).is_err());
        assert!(locked.room(&run(0, AT + 10), AT - 1).is_err());
        locked.charge(&run(400, AT + 510), AT + 500)?;
        assert!(locked.room(&run(0, AT + 9010), AT + 9000).is_err());
        assert_eq!(locked.usage(AT + 500)?["tokens"], 1000);

        // New terms start new counters, but not a new cadence.
        let revision = fixture::revision(5)?;
        let assignment = locked.current.assignment.as_mut().ok_or("assignment")?;
        assignment.revision = revision;
        assert!(locked.room(&run(0, AT + 610), AT + 600).is_err());
        locked.charge(&run(1000, AT + 810), AT + 800)?;
        let assignment = locked.current.assignment.as_mut().ok_or("assignment")?;
        assignment.revision = NonZeroU64::MIN;
        assert!(locked.room(&run(0, AT + 9010), AT + 9000).is_err());
        assert!(locked.usage(AT + 9000).is_err());
        Ok(())
    }

    #[test]
    fn optional_messages_keep_floor_and_interval() -> TestResult {
        let temp = tempfile::tempdir()?;
        let directory = File::open(temp.path())?;
        let locked = locked(&directory, Some(fixture::terms(&["exec"], &[])?))?;
        let contact = |severity| Charge::Contact { severity };
        assert!(locked.charge(&contact(ImpactSeverity::Low), AT).is_err());
        locked.charge(&contact(ImpactSeverity::Medium), AT)?;
        let high = contact(ImpactSeverity::High);
        assert!(locked.room(&high, AT + 599).is_err());
        locked.room(&high, AT + 600)?;
        assert!(locked.room(&high, AT - 1).is_err());
        Ok(())
    }

    #[test]
    fn a_quiet_window_may_span_midnight() -> TestResult {
        let hours = |from_minute, until_minute| AssistantQuietHours {
            time_zone: "UTC".into(),
            from_minute,
            until_minute,
        };
        let night = hours(22 * 60, 7 * 60);
        for (minute, expected) in [
            (22 * 60 - 1, false),
            (22 * 60, true),
            (0, true),
            (7 * 60 - 1, true),
            (7 * 60, false),
        ] {
            assert_eq!(quiet(&night, minute * 60)?, expected, "{minute}");
        }
        let noon = hours(12 * 60, 13 * 60);
        assert!(quiet(&noon, 12 * 3600)? && !quiet(&noon, 13 * 3600)?);

        let temp = tempfile::tempdir()?;
        let directory = File::open(temp.path())?;
        let mut terms = fixture::terms(&["exec"], &[])?;
        // AT is 13:46 UTC.
        terms.policy.contact.quiet = Some(hours(13 * 60, 14 * 60));
        let locked = locked(&directory, Some(terms))?;
        let charge = Charge::Contact {
            severity: ImpactSeverity::Critical,
        };
        assert!(locked.room(&charge, AT).is_err());
        locked.room(&charge, AT + 3600)?;
        Ok(())
    }

    #[test]
    fn a_single_rule_keeps_its_runs_and_has_no_messages() -> TestResult {
        let temp = tempfile::tempdir()?;
        let directory = File::open(temp.path())?;
        let locked = locked(&directory, None)?;
        locked.charge(&run(0, AT + 12), AT)?;
        locked.charge(&run(0, AT + 12), AT)?;
        assert!(!temp.path().join(locked.usage_name()?).exists());
        assert!(locked.usage(AT)?.is_null());
        let charge = Charge::Contact {
            severity: ImpactSeverity::Critical,
        };
        assert!(locked.room(&charge, AT).is_err());
        Ok(())
    }
}
