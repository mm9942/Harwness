//! The only transitions of an assignment, shared by the local command and an
//! approved device. Each one starts from the exact previous state. New terms
//! always end every duty, and no transition can grant one by itself.

use std::num::NonZeroU64;

use super::{
    Assignment, Duty, Grant, HostError, Installation, Principal, Result, State, Terms, denied, now,
};

impl State {
    fn advanced(&self) -> Result<(NonZeroU64, Self)> {
        let revision = self.next_revision()?;
        let mut next = self.clone();
        next.revision = revision.get();
        next.applied = None;
        Ok((revision, next))
    }

    /// `expires_unix` has already been checked against the request time.
    pub fn assigned(
        &self,
        principal: &Principal,
        source: Installation,
        terms: Option<Terms>,
        expires_unix: i64,
    ) -> Result<Self> {
        // Another assistant's assignment is named before its rules matter.
        if let Some(old) = &self.assignment
            && old.live(now())
            && old.principal.assistant.key != principal.assistant.key
            && (old.terms.is_some() || terms.is_some())
        {
            return Err(old.principal.occupied());
        }
        let (revision, mut next) = self.advanced()?;
        let mut principal = principal.clone();
        if let Some(terms) = &terms {
            if !terms.covered.contains(&principal.rule) {
                if principal.scope_key.is_none() {
                    return Err(denied(&format!(
                        "Die führende Regel {} muss Teil der Zuweisung bleiben. Sonst zuerst die Zuweisung beenden.",
                        principal.rule
                    )));
                }
                principal.rule = terms.covered.first().cloned().ok_or(HostError::Revoked)?;
            }
        } else if self
            .assignment
            .as_ref()
            .is_some_and(|a| a.terms.is_some() && a.live(now()))
        {
            return Err(denied(
                "Diese Regel gehört zu einer Zuweisung mit mehreren Regeln. Zuerst die Zuweisung beenden.",
            ));
        } else if principal.scope_key.is_some() {
            return Err(HostError::Revoked);
        }
        next.preferences.reset();
        next.assignment = Some(Assignment {
            principal,
            source,
            revision,
            expires_unix,
            grant: None,
            decisions: Vec::new(),
            execution: None,
            terms,
        });
        Ok(next)
    }

    /// Replaces all duties. A new grant never renews earlier hints.
    pub fn granted(
        &self,
        principal: &Principal,
        duties: &[Duty],
        expires_unix: i64,
        at: i64,
    ) -> Result<Self> {
        let current = self.current(principal)?;
        if expires_unix > current.expires_unix || expires_unix <= at {
            return Err(HostError::Revoked);
        }
        let (revision, mut next) = self.advanced()?;
        let grant = Grant::of(revision, expires_unix, duties);
        match &current.terms {
            None if !grant.duties.is_empty() => {
                return Err(denied(
                    "Diese Aufgabe erfordert eine Zuweisung mit gespeicherten Grenzen.",
                ));
            }
            Some(terms)
                if grant.learn
                    && terms
                        .policy
                        .retain_secs
                        .is_some_and(|keep| expires_unix > at.saturating_add(i64::from(keep))) =>
            {
                return Err(denied(
                    "Eine Lernfreigabe dieser Zuweisung benötigt --expires-at innerhalb der vereinbarten Aufbewahrung.",
                ));
            }
            _ => {}
        }
        next.preferences.reset();
        let assignment = next.edit(principal)?;
        assignment.grant = Some(grant);
        assignment.decisions.clear();
        Ok(next)
    }

    pub fn revoked(&self, principal: &Principal) -> Result<Self> {
        let (_, mut next) = self.advanced()?;
        next.preferences.reset();
        let assignment = next.edit(principal)?;
        assignment.grant = None;
        assignment.decisions.clear();
        Ok(next)
    }

    pub fn unassigned(&self, principal: &Principal) -> Result<Self> {
        let (_, mut next) = self.advanced()?;
        next.edit(principal)?;
        next.preferences.reset();
        next.assignment = None;
        Ok(next)
    }
}

#[cfg(test)]
mod tests {
    use harw_ops::dod_assignment::DodFinding;
    use harw_session_host::uia_catalog::PersonalUiaState;
    use harw_types::ContentDigest;

    use super::super::{Action, Locked, fixture, unlimited};
    use super::*;
    use crate::personal_uia_defense::tests::occurrence;

    type TestResult = std::result::Result<(), Box<dyn std::error::Error>>;

    #[test]
    fn new_terms_end_every_duty_and_new_duties_need_terms() -> TestResult {
        let principal = fixture::principal("assistant-a", "exec")?;
        let at = now();
        let end = at + 600;
        let plain = fixture::assigned(&principal, None, end)?;
        plain.granted(&principal, &[Duty::Orient, Duty::Learn], end, at)?;
        let notify = [Duty::Notify];
        assert!(plain.granted(&principal, &notify, end, at).is_err());
        assert!(plain.granted(&principal, &[], end + 1, at).is_err());

        let wide = plain.assigned(
            &principal,
            fixture::source()?,
            Some(fixture::terms(&["exec"], &["egress"])?),
            end,
        )?;
        let duties = [Duty::Notify, Duty::Recover, Duty::Custody];
        let granted = wide.granted(&principal, &duties, end, at)?;
        granted.validate(&principal.slot()?)?;
        let current = granted.current(&principal)?;
        let grant = current.grant.as_ref().ok_or("grant")?;
        assert!(grant.all() == [Duty::Recover, Duty::Notify, Duty::Custody]);
        assert!(!grant.has(Duty::Orient) && !grant.has(Duty::Diagnose));

        let again = granted.assigned(
            &principal,
            fixture::source()?,
            Some(fixture::terms(&["exec"], &[])?),
            end,
        )?;
        assert_eq!(again.revision, granted.revision + 1);
        assert!(again.current(&principal)?.grant.is_none());
        let revoked = granted.revoked(&principal)?;
        assert!(revoked.current(&principal)?.grant.is_none());
        assert!(granted.unassigned(&principal)?.assignment.is_none());
        // A single rule cannot silently replace the live wider assignment.
        assert!(
            granted
                .assigned(&principal, fixture::source()?, None, end)
                .is_err()
        );
        let other = fixture::principal("assistant-b", "exec")?;
        assert!(granted.revoked(&other).is_err());
        assert!(matches!(
            granted.assigned(&other, fixture::source()?, None, end),
            Err(HostError::Denied(reason)) if reason.contains("assistant-a")
        ));
        // Also if the requested rules leave out the other leading rule.
        assert!(matches!(
            granted.assigned(
                &other,
                fixture::source()?,
                Some(fixture::terms(&["egress-flow"], &[])?),
                end
            ),
            Err(HostError::Denied(reason)) if reason.contains("assistant-a")
        ));
        Ok(())
    }

    #[test]
    fn learning_ends_within_the_agreed_retention() -> TestResult {
        let principal = fixture::principal("assistant-a", "exec")?;
        let at = now();
        let end = at + 7200;
        let mut terms = fixture::terms(&["exec"], &[])?;
        terms.policy.retain_secs = Some(3600);
        let state = fixture::assigned(&principal, Some(terms), end)?;
        let learn = [Duty::Learn];
        assert!(state.granted(&principal, &learn, at + 3601, at).is_err());
        state.granted(&principal, &learn, at + 3600, at)?;
        state.granted(&principal, &[Duty::Orient], end, at)?;

        // Without an end the owner has to choose one for learning.
        let mut terms = fixture::terms(&["exec"], &[])?;
        terms.policy.retain_secs = Some(3600);
        let state = fixture::assigned(&principal, Some(terms), unlimited())?;
        assert!(matches!(
            state.granted(&principal, &learn, unlimited(), at),
            Err(HostError::Denied(reason)) if reason.contains("--expires-at")
        ));
        state.granted(&principal, &learn, at + 3600, at)?;
        state.granted(&principal, &[Duty::Orient], unlimited(), at)?;
        Ok(())
    }

    #[test]
    fn only_an_assignment_until_revoked_carries_a_lasting_grant() -> TestResult {
        let principal = fixture::principal("assistant-a", "exec")?;
        let slot = principal.slot()?;
        let at = now();
        let duties = [Duty::Orient, Duty::Learn];
        let permanent = fixture::assigned(&principal, None, unlimited())?;
        assert!(permanent.current(&principal)?.permanent());
        assert!(permanent.current(&principal)?.grant.is_none());
        for end in [unlimited(), at + 600] {
            let granted = permanent.granted(&principal, &duties, end, at)?;
            granted.validate(&slot)?;
            let grant = granted.current(&principal)?.grant.as_ref().ok_or("grant")?;
            assert_eq!(grant.expires_unix, end);
        }

        let end = at + 172_800;
        let timed = fixture::assigned(&principal, None, end)?;
        assert!(!timed.current(&principal)?.permanent());
        assert!(timed.granted(&principal, &duties, unlimited(), at).is_err());
        let granted = timed.granted(&principal, &duties, end, at)?;
        granted.validate(&slot)?;
        assert_eq!(granted.current(&principal)?.expires_unix, end);
        Ok(())
    }

    #[test]
    fn only_an_assignment_until_revoked_outlives_a_new_start() -> TestResult {
        let mut principal = fixture::principal("assistant-a", "exec")?;
        principal.assistant.coordinator.epoch = fixture::revision(5)?;
        let instance = |epoch| -> std::result::Result<_, Box<dyn std::error::Error>> {
            let mut instance = principal.assistant.clone();
            instance.coordinator.epoch = fixture::revision(epoch)?;
            Ok(instance)
        };
        let state = fixture::assigned(&principal, None, unlimited())?;
        let permanent = state.current(&principal)?;
        assert!(permanent.serves(&instance(5)?) && permanent.serves(&instance(9)?));
        assert!(!permanent.serves(&instance(4)?));
        let mut other = instance(9)?;
        other.key = fixture::principal("assistant-b", "exec")?.assistant.key;
        assert!(!permanent.serves(&other));
        let mut other = instance(9)?;
        other.coordinator.node = harw_types::NodeId::try_from_str("other-node")?;
        assert!(!permanent.serves(&other));
        let mut other = instance(9)?;
        other.coordinator.key_fingerprint = [9; 32];
        assert!(!permanent.serves(&other));

        let state = fixture::assigned(&principal, None, now() + 600)?;
        let timed = state.current(&principal)?;
        assert!(timed.serves(&instance(5)?));
        assert!(!timed.serves(&instance(4)?) && !timed.serves(&instance(9)?));

        // A new assignment starts at the live epoch, never at the earlier one.
        let temp = tempfile::tempdir()?;
        let directory = std::fs::File::open(temp.path())?;
        let mut locked = Locked::at(
            &directory,
            principal.clone(),
            State::empty(),
            principal.slot()?,
            "exec".to_owned(),
        );
        assert!(locked.renewed() == principal);
        locked.live = fixture::revision(9)?;
        assert!(locked.renewed().assistant == instance(9)?);
        assert!(locked.principal == principal);
        Ok(())
    }

    #[test]
    fn a_stopped_assistant_can_only_lose_its_duties() -> TestResult {
        let record = fixture::record()?;
        let member = fixture::member()?;
        let principal = Principal::bind(&record, &member, NonZeroU64::MIN, "exec")?;
        let slot = principal.slot()?;
        let at = now();
        let duties = [Duty::Orient, Duty::Learn];
        let state = fixture::assigned(&principal, None, unlimited())?.granted(
            &principal,
            &duties,
            unlimited(),
            at,
        )?;
        let stored = state.current(&principal)?;
        let live = fixture::revision(9)?;
        for lifecycle in [
            PersonalUiaState::Paused,
            PersonalUiaState::Retired,
            PersonalUiaState::Released {
                recipient: ContentDigest::of(b"recipient"),
                checkpoint: ContentDigest::of(b"checkpoint"),
                released_at: NonZeroU64::MIN,
            },
        ] {
            let mut stopped = record.clone();
            stopped.lifecycle.state = lifecycle;
            stopped.config_revision = fixture::revision(2)?;
            assert!(Principal::bind(&stopped, &member, live, "exec").is_err());
            assert!(stored.rebind(&stopped, &member, live).is_err());

            let named = stored.named_for(&stopped, &member, live)?;
            assert!(named != principal && named.id()? == principal.id()?);
            assert!(state.current(&named).is_err());
            let read = Action::Observe(occurrence());
            assert!(stored.authorize(&named, &read, at).is_err());
            let finding = DodFinding {
                rule: "exec",
                sensor: None,
            };
            assert!(stored.authorize_duty(&named, None, &finding, at).is_err());
            assert!(state.granted(&named, &duties, unlimited(), at).is_err());

            let revoked = state.revoked(&named)?;
            revoked.validate(&slot)?;
            let kept = revoked.assignment.as_ref().ok_or("assignment")?;
            assert!(kept.principal == principal && kept.grant.is_none());
            let ended = state.unassigned(&named)?;
            ended.validate(&slot)?;
            assert!(ended.assignment.is_none());

            stopped.instance = fixture::principal("assistant-b", "exec")?.assistant.key;
            let other = stored.named_for(&stopped, &member, live)?;
            assert!(state.revoked(&other).is_err() && state.unassigned(&other).is_err());
        }
        Ok(())
    }

    #[test]
    fn an_assignment_taken_back_while_paused_frees_its_rules() -> TestResult {
        let temp = tempfile::tempdir()?;
        let directory = std::fs::File::open(temp.path())?;
        let mut record = fixture::record()?;
        let member = fixture::member()?;
        let principal = Principal::bind(&record, &member, NonZeroU64::MIN, "exec")?;
        let terms = || fixture::terms(&["exec"], &["egress"]);
        let state = fixture::put(&directory, &principal, Some(terms()?), unlimited())?;
        let next = fixture::principal("assistant-b", "exec")?;
        assert!(fixture::put(&directory, &next, Some(terms()?), unlimited()).is_err());

        record.lifecycle.state = PersonalUiaState::Paused;
        record.config_revision = fixture::revision(2)?;
        let live = fixture::revision(9)?;
        let named = state
            .current(&principal)?
            .named_for(&record, &member, live)?;
        let ended = state.unassigned(&named)?;
        Locked::at(&directory, named, state, principal.slot()?, "exec".to_owned()).store(&ended)?;
        fixture::put(&directory, &next, Some(terms()?), unlimited())?;
        Ok(())
    }

    #[test]
    fn the_leading_rule_stays_or_moves_with_a_stable_id() -> TestResult {
        let mut principal = fixture::principal("assistant-a", "exec")?;
        let end = now() + 600;
        let terms = fixture::terms(&["exec", "egress-flow"], &[])?;
        let kept = fixture::assigned(&principal, Some(terms), end)?;
        assert!(kept.current(&principal).is_ok());
        let without = fixture::terms(&[], &["egress"])?;
        assert!(matches!(
            fixture::prepared(&principal, &without, end),
            Err(HostError::Denied(reason)) if reason.contains("exec")
        ));

        principal.scope_key = Some(ContentDigest::of(b"key"));
        let id = principal.id()?;
        let moved = fixture::prepared(&principal, &without, end)?;
        let leading = &moved.assignment.as_ref().ok_or("assignment")?.principal;
        assert_eq!(leading.rule, "egress-flow");
        assert_eq!(leading.id()?, id);
        moved.validate(&principal.slot()?)?;
        assert!(fixture::assigned(&principal, None, end).is_err());
        Ok(())
    }
}
