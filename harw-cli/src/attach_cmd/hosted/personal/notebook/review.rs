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
pub(in super::super) enum Scope<'a> {
    Read,
    Create,
    Note(&'a str, u64),
    /// Complete notes. The apply scope names the digest of the host's review.
    FullRead,
    FullCreate,
    FullNote(&'a str, u64),
    FullApply(&'a str, Timestamp),
    /// Links of a research topic. Its ID never names a note.
    TopicLinks(&'a str, u64),
    Suggestion(&'a str),
    SuggestionApproval(&'a str),
    Learning,
    Memory,
    MemoryCreate(&'a str),
    MemoryGet(&'a str, &'a str),
    MemoryRecord(&'a str, &'a str, u64),
    MemorySelection(u64),
    MemoryRight(
        &'a str,
        &'a str,
        u64,
        harw_protocol::uia::AssistantMemoryRight,
    ),
    Planning,
    Goal(&'a str, u64),
    Task(&'a str, u64),
    PlanningApply(&'a str),
    Scheduling,
    ScheduleCreate,
    ScheduleTarget(&'a str, u64),
    ScheduleApply(&'a str),
    ScheduleRuns(&'a str),
    RunSave(&'a str, &'a str),
    Outreach,
    ContactPolicy(u64),
    Contact(&'a str, u64),
    ContactApply(&'a str),
}

impl Scope<'_> {
    pub(in super::super) fn for_action(action: &Action) -> Scope<'_> {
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
pub(in super::super) struct Review {
    sharing: NonZeroU64,
    checked: Timestamp,
    expires: Timestamp,
}

impl Review {
    pub(in super::super) fn new(reply: &Reply) -> Result<Self, String> {
        Self::at(reply.sharing_revision, reply.checked_at, reply.expires_at)
    }

    pub(in super::super) fn at(
        sharing: NonZeroU64,
        checked: Timestamp,
        expires: Timestamp,
    ) -> Result<Self, String> {
        let expires = checked
            .checked_add(MAX_AGE)
            .map_err(|_| CHANGED)?
            .min(expires);
        if checked >= expires {
            return Err(CHANGED.into());
        }
        Ok(Self {
            sharing,
            checked,
            expires,
        })
    }

    pub(in super::super) fn deadline(self, start: Instant) -> Result<Instant, String> {
        projection_deadline(start, self.checked, self.expires)
    }

    pub(in super::super) fn token(self, context: &str, scope: Scope<'_>) -> Result<String, String> {
        let proof = digest(&("harw.cli.notebook.review/v1", context, self, scope))?;
        Ok(format!(
            "{}.{}.{}.{}",
            self.sharing,
            self.checked.as_nanosecond(),
            self.expires.as_nanosecond(),
            proof
        ))
    }

    pub(in super::super) fn verify(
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

pub(in super::super) fn context(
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
    fn shared_numbers_and_matching_ids_never_cross_domains_or_rights() -> TestResult {
        use harw_protocol::uia::AssistantMemoryRight as Right;
        let checked = Timestamp::from_second(10)?;
        let review = Review::at(NonZeroU64::MIN, checked, Timestamp::from_second(30)?)?;
        let scopes = [
            Scope::Read,
            Scope::Note("trip", 1),
            Scope::FullRead,
            Scope::FullCreate,
            Scope::FullNote("trip", 1),
            Scope::FullApply("trip", checked),
            Scope::FullApply("trip", Timestamp::from_second(30)?),
            Scope::TopicLinks("trip", 1),
            Scope::TopicLinks("trip", 2),
            Scope::Suggestion("trip"),
            Scope::SuggestionApproval("trip"),
            Scope::Learning,
            Scope::Memory,
            Scope::MemoryCreate("trip"),
            Scope::MemoryGet("book", "trip"),
            Scope::MemoryRecord("book", "trip", 1),
            Scope::MemorySelection(1),
            Scope::MemoryRight("book", "trip", 1, Right::Read),
            Scope::MemoryRight("book", "trip", 1, Right::Inference),
            Scope::MemoryRight("book", "trip", 1, Right::Outreach),
            Scope::MemoryRight("book", "trip", 2, Right::Outreach),
            Scope::Planning,
            Scope::Goal("trip", 1),
            Scope::Task("trip", 1),
            Scope::PlanningApply("trip"),
            Scope::Scheduling,
            Scope::ScheduleCreate,
            Scope::ScheduleTarget("trip", 1),
            Scope::ScheduleApply("trip"),
            Scope::ScheduleRuns("trip"),
            Scope::ScheduleRuns("home"),
            Scope::RunSave("trip", "work:1"),
            Scope::RunSave("trip", "work:2"),
            Scope::RunSave("home", "work:1"),
            Scope::Outreach,
            Scope::ContactPolicy(1),
            Scope::Contact("trip", 1),
            Scope::ContactApply("trip"),
        ];
        for (i, granted) in scopes.iter().enumerate() {
            let token = review.token("alice", *granted)?;
            for (j, used) in scopes.iter().enumerate() {
                assert_eq!(
                    Review::verify(&token, "alice", *used, checked, Instant::now()).is_ok(),
                    i == j
                );
            }
        }
        Ok(())
    }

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
