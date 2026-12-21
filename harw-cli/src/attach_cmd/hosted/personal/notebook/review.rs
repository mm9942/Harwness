//! A user-visible review checksum identifies one device, host, instance,
//! configuration, grant, notebook share and (for edits) exact source version.
//! It grants no authority. The host enforces the current ACL and edit CAS.

use std::{num::NonZeroU64, time::Instant};

use harwness_sdk::{
    AssistantPermissionsReply, AssistantWorkbenchAction as Action, AssistantWorkbenchReply as Reply,
};
use jiff::{SignedDuration, Timestamp};
use serde::Serialize;

use super::super::{digest, projection_deadline, selection_review};
use super::{CHANGED, Chat};

const MAX_AGE: SignedDuration = SignedDuration::from_secs(90);

#[derive(Clone, Copy, Serialize)]
pub(super) enum Scope<'a> {
    Read,
    Create,
    Note(&'a str, u64),
}

impl Scope<'_> {
    pub(super) fn for_action(action: &Action) -> Scope<'_> {
        match action {
            Action::Save { expected: 0, .. } => Scope::Create,
            Action::Save { id, expected, .. } | Action::Delete { id, expected } => {
                Scope::Note(id, *expected)
            }
            _ => Scope::Read,
        }
    }
}

#[derive(Clone, Copy, Serialize)]
pub(super) struct Review {
    sharing: NonZeroU64,
    checked: Timestamp,
    expires: Timestamp,
}

impl Review {
    pub(super) fn new(reply: &Reply) -> Result<Self, String> {
        let expires = reply
            .checked_at
            .checked_add(MAX_AGE)
            .map_err(|_| CHANGED)?
            .min(reply.expires_at);
        Ok(Self {
            sharing: reply.sharing_revision,
            checked: reply.checked_at,
            expires,
        })
    }

    pub(super) fn deadline(self, start: Instant) -> Result<Instant, String> {
        projection_deadline(start, self.checked, self.expires)
    }

    pub(super) fn token(self, context: &str, scope: Scope<'_>) -> Result<String, String> {
        let proof = digest(&("harw.cli.notebook.review/v1", context, self, scope))?;
        Ok(format!(
            "{}.{}.{}.{}",
            self.sharing,
            self.checked.as_nanosecond(),
            self.expires.as_nanosecond(),
            proof
        ))
    }

    pub(super) fn verify(
        token: &str,
        context: &str,
        scope: Scope<'_>,
        checked: Timestamp,
        started: Instant,
    ) -> Result<(NonZeroU64, Instant), String> {
        if token.len() > 192 {
            return Err(CHANGED.into());
        }
        let mut fields = token.split('.');
        let mut next = || fields.next().ok_or(CHANGED);
        let review = Self {
            sharing: next()?.parse().map_err(|_| CHANGED)?,
            checked: Timestamp::from_nanosecond(next()?.parse().map_err(|_| CHANGED)?)
                .map_err(|_| CHANGED)?,
            expires: Timestamp::from_nanosecond(next()?.parse().map_err(|_| CHANGED)?)
                .map_err(|_| CHANGED)?,
        };
        if review.checked > checked
            || review.expires.duration_since(review.checked) > MAX_AGE
            || review.token(context, scope)? != token
        {
            return Err(CHANGED.into());
        }
        let deadline = projection_deadline(started, checked, review.expires)?;
        Ok((review.sharing, deadline))
    }
}

pub(super) fn context(
    chat: &Chat,
    authority: &AssistantPermissionsReply,
) -> Result<String, String> {
    digest(&(
        "harw.cli.notebook/v1",
        chat.store.binding(),
        selection_review(chat.selected()?)?,
        authority.grant_revision,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    type TestResult = Result<(), Box<dyn std::error::Error>>;

    #[test]
    fn read_and_edit_tickets_are_not_interchangeable_or_portable() -> TestResult {
        let checked = Timestamp::from_second(10)?;
        let expires = Timestamp::from_second(30)?;
        let review = Review {
            sharing: NonZeroU64::MIN,
            checked,
            expires,
        };
        let token = review.token("alice-grant-3", Scope::Note("trip", 2))?;
        let verify = |candidate: &str, context: &str, scope: Scope<'_>, now: Timestamp| {
            Review::verify(candidate, context, scope, now, Instant::now())
        };
        assert_eq!(
            verify(&token, "alice-grant-3", Scope::Note("trip", 2), checked)?.0,
            NonZeroU64::MIN
        );
        for scope in [
            Scope::Read,
            Scope::Create,
            Scope::Note("trip", 3),
            Scope::Note("home", 2),
        ] {
            assert!(verify(&token, "alice-grant-3", scope, checked).is_err());
        }
        for context in ["alice-grant-4", "other-device", "other-uia"] {
            assert!(verify(&token, context, Scope::Note("trip", 2), checked).is_err());
        }
        for time in [Timestamp::UNIX_EPOCH, expires, Timestamp::from_second(31)?] {
            assert!(verify(&token, "alice-grant-3", Scope::Note("trip", 2), time).is_err());
        }
        let changed = token.replacen("1.", "2.", 1);
        assert!(verify(&changed, "alice-grant-3", Scope::Note("trip", 2), checked).is_err());
        let long = Review {
            expires: Timestamp::from_second(101)?,
            ..review
        }
        .token("alice-grant-3", Scope::Create)?;
        assert!(verify(&long, "alice-grant-3", Scope::Create, checked).is_err());
        Ok(())
    }
}
