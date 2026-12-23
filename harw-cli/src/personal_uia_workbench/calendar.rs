//! An anniversary is an opt-in single occurrence. The proof binds the
//! original fictional calendar, never an inferred birthday or creation time.

use harw_agent_dsl::persona::{PersonaAge, PersonaDate};
use harw_ops::workbench::agenda::{Action, Plan, QuietHours};
use harw_session_host::HostError;
use jiff::Timestamp;

use super::{Owner, denied, digest};
use crate::{
    personal_uia_memory::installed_persona_base,
    personal_uia_outreach::CalendarContact,
    personal_uia_persona::{
        Snapshot,
        calendar::{civil, zone},
        current, with_current_snapshot,
    },
};

fn resolve(owner: &Owner<'_>) -> Result<(Snapshot, Option<PersonaAge>), HostError> {
    let (definition, _) = installed_persona_base(owner.home, owner.target, owner.record)?;
    let snapshot = current(owner.dir, owner.record)?;
    let active = definition
        .with_owner_overrides(&snapshot.fields)
        .map_err(|_| HostError::Revoked)?;
    Ok((snapshot, active.age_anchor().cloned()))
}

fn anniversary(
    age: &PersonaAge,
    timezone: &str,
    due: Timestamp,
    expiry: Timestamp,
) -> Option<PersonaDate> {
    let date = civil(age, due)?;
    if zone(age)? != timezone
        || due >= expiry
        || age.anniversary_in(date.date().year())? != date
        || civil(age, expiry)? != date
    {
        return None;
    }
    Some(date)
}

/// Two local times. The engine checks full minutes and a non-empty window.
pub(super) fn quiet_hours(from: &str, until: &str) -> Result<QuietHours, HostError> {
    Ok(QuietHours {
        from: from
            .parse()
            .map_err(|_| denied("Ruhebeginn als HH:MM angeben."))?,
        until: until
            .parse()
            .map_err(|_| denied("Ruheende als HH:MM angeben."))?,
    })
}

pub(super) fn approval(
    owner: &Owner<'_>,
    timezone: &str,
    due: Timestamp,
    expiry: Timestamp,
    quiet_from: &str,
    quiet_until: &str,
) -> Result<(Snapshot, Action), HostError> {
    let (snapshot, age) = resolve(owner)?;
    let age = age.ok_or_else(|| denied("Die Persona hat keinen Altersanker."))?;
    let date = anniversary(&age, timezone, due, expiry).ok_or_else(|| {
        denied("Zeitzone und beide Zeitpunkte müssen zum selben Persona-Jahrestag gehören.")
    })?;
    let quiet = quiet_hours(quiet_from, quiet_until)?;
    let action = Action::PersonaAnniversary {
        calendar_year: date.date().year(),
        anchor: digest(&(
            "harw.persona-anniversary/v1",
            &owner.record.definition,
            &age,
        ))?,
        persona_revision: snapshot.revision,
        quiet_from: quiet.from,
        quiet_until: quiet.until,
    };
    Ok((snapshot, action))
}

/// Called inside live notebook, member, session and authority guards. Keep
/// both persona and contact-policy locks through the atomic inbox write.
/// Ordinary reminders do not consult either source.
pub(super) fn with_permission<T>(
    owner: &Owner<'_>,
    plan: &Plan,
    run: impl FnOnce(Timestamp) -> Result<T, HostError>,
) -> Result<Option<T>, HostError> {
    let Action::PersonaAnniversary {
        calendar_year,
        anchor,
        persona_revision,
        quiet_from,
        quiet_until,
    } = &plan.action
    else {
        return run(plan.expires_at).map(Some);
    };
    let (snapshot, age) = resolve(owner)?;
    let Some(age) = age else {
        return Ok(None);
    };
    let date = anniversary(&age, &plan.timezone, plan.due_at, plan.expires_at);
    if snapshot.revision != *persona_revision
        || digest(&(
            "harw.persona-anniversary/v1",
            &owner.record.definition,
            &age,
        ))? != *anchor
        || date.is_none_or(|date| date.date().year() != *calendar_year)
        || civil(&age, Timestamp::now()) != date
    {
        return Ok(None);
    }
    let contact = CalendarContact {
        zone: &plan.timezone,
        quiet_from: *quiet_from,
        quiet_until: *quiet_until,
        due: plan.due_at,
        expires: plan.expires_at,
    };
    with_current_snapshot(owner.dir, owner.record, &snapshot, || {
        contact.with_permission(owner.dir, owner.record, run)
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use harw_agent_dsl::persona::LeapDay;

    #[test]
    fn rechecks_the_reviewed_civil_day_and_never_uses_an_inferred_birthday()
    -> Result<(), Box<dyn std::error::Error>> {
        let due = "2025-02-28T23:15:00Z".parse()?;
        let expiry = "2025-03-01T22:59:59Z".parse()?;
        let local = "Europe/Berlin";
        let age = PersonaAge::BirthDate {
            birth_date: PersonaDate::parse("2000-02-29")?,
            timezone: local.to_owned(),
            leap_day: LeapDay::March1,
        };
        assert_eq!(
            anniversary(&age, local, due, expiry),
            Some(PersonaDate::parse("2025-03-01")?)
        );
        assert!(anniversary(&age, "UTC", due, expiry).is_none());
        assert!(anniversary(&age, local, due, "2025-03-01T23:00:00Z".parse()?).is_none());
        assert!(anniversary(&age, local, "2025-02-28T22:59:00Z".parse()?, expiry).is_none());
        assert!(anniversary(&PersonaAge::Fixed { years: 40 }, local, due, expiry).is_none());
        assert!(anniversary(&PersonaAge::Unspecified {}, local, due, expiry).is_none());
        Ok(())
    }
}
