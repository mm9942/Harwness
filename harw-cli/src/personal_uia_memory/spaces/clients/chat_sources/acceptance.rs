//! A waiting suggestion can outlive the right to learn from its chat.
//! Revisit only that chat, under the current delivery's existing guards.
//! No rescan ticket, draft text or model participates in this decision.

use std::{os::fd::AsFd, sync::Arc};

use harw_session_host::{
    record::RecordStore, uia_catalog::PersonalUiaCatalog, uia_grants::PersonalUiaGrantStore,
};

use super::super::{Installed, provider};
use super::*;
use crate::personal_uia_sessions::{review_conversations, transcript_root};

pub(super) struct Check {
    expected: ContentDigest,
    seen: bool,
}

impl Check {
    pub(super) fn observe(&mut self, message: ContentDigest, text: &str) -> Result<(), HostError> {
        // Check the whole chat even after the original message was found.
        if ChatReview::excludes_chat(text) {
            return Err(HostError::Revoked);
        }
        self.seen |= message == self.expected;
        Ok(())
    }
}

impl Pass<'_> {
    fn checking(expected: ContentDigest) -> Self {
        let mut pass = Self::new(&|_| Err(HostError::Revoked));
        pass.checking = Some(Check {
            expected,
            seen: false,
        });
        pass
    }

    fn require_seen(self) -> Result<(), HostError> {
        match self.checking {
            Some(check) if check.seen => Ok(()),
            _ => Err(HostError::Revoked),
        }
    }
}

pub(in super::super) fn require_current(
    source: &Source,
    context: &Installed<'_, '_>,
    origin: &ReviewSource,
) -> Result<(), HostError> {
    let record = context.catalog;
    let member = context.member;
    provider::current(source, record, member)?;
    let dir = source.directory.as_ref();
    let permissions = ReviewPermissions::read(dir)?;
    if !permissions.allows(&record.canonical_session) || !permissions.allows(&origin.session) {
        return Err(HostError::Revoked);
    }
    let floor = open_private(&source.remote.join(STORE).join("catalog"))?;
    let catalog = PersonalUiaCatalog::from_directory(floor.try_clone()?)?;
    if catalog.read_for_coordinator(&source.instance)?.as_ref() != Some(record)
        || !catalog.policy(record)?.settings.memory_capture
    {
        return Err(HostError::Revoked);
    }
    let mut pass = Pass::checking(origin.message);
    match &origin.chat {
        ReviewChat::Assistant { thread } => {
            if thread
                .as_ref()
                .is_some_and(|id| id.project_part().is_some())
            {
                return Err(HostError::Revoked);
            }
            let roster = load_profile(&open_private(&source.remote)?)?;
            let slot = roster.slot(&record.instance).ok_or(HostError::Revoked)?;
            let instance = source
                .remote
                .join(STORE)
                .join(slot.relative_root(&record.instance)?);
            let (rows, _) = personal(
                dir,
                &instance,
                record,
                thread.as_ref(),
                &origin.session,
                &permissions,
            )?;
            let mut chat = pass.chat();
            for row in rows {
                pass.observe(
                    &mut chat,
                    &origin.session,
                    row.sequence,
                    pair_identity(&row)?,
                    &row.asked,
                )?;
            }
        }
        ReviewChat::Ordinary => {
            let grant = context.device_grant.ok_or(HostError::Revoked)?;
            let registry =
                Arc::new(Registry::open(source.remote.clone()).map_err(|_| HostError::Revoked)?);
            // session_access uses a delivery-safe read of this exact grant.
            let grants = PersonalUiaGrantStore::from_directory(
                harw_fsutil::open_dir_at(dir.as_fd(), Path::new("grants"))?,
                source.instance.clone(),
                registry.clone(),
            )?
            .with_floor(floor)?;
            let current = || {
                grants
                    .session_access(member, grant.0, grant.1, record)?
                    .filter(|access| has_history(access) && access.scope.covers(&origin.session))
                    .map(|_| ())
                    .ok_or(HostError::Revoked)
            };
            current()?;
            let root = transcript_root(&source.home, &source.remote)?;
            let sessions = Sessions {
                records: RecordStore::new(&source.remote.join("host")),
                transcripts: &root,
                epoch: Some(source.instance.coordinator.epoch.get()),
                tenant: &member.tenant,
                own: review_conversations(&open_private(&source.remote)?, &catalog)?,
            };
            pass.ordinary(
                &sessions,
                &AssistantSessionScope::Selected {
                    sessions: vec![origin.session.clone()],
                },
                &|row| owned(source, member, &registry, row),
                &|session| permissions.allows(session),
                &current,
            )?;
            current()?;
        }
    }
    pass.require_seen()?;
    if ReviewPermissions::read(dir)? != permissions {
        return Err(HostError::Revoked);
    }
    provider::current(source, record, member)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::personal_uia_sessions::fixture::{Host, TestResult, id, text};
    use harw_protocol::HostedState;
    use harw_session_store::{RecordKind, meta};

    fn check(
        host: &Host,
        source: &ReviewSource,
        owner: bool,
        permitted: bool,
    ) -> Result<(), HostError> {
        let mut pass = Pass::checking(source.message);
        pass.ordinary(
            &host.sessions(),
            &AssistantSessionScope::Selected {
                sessions: vec![source.session.clone()],
            },
            &|_| owner,
            &|_| permitted,
            &|| Ok(()),
        )?;
        pass.require_seen()
    }

    #[test]
    fn same_words_in_another_chat_do_not_replace_a_withdrawn_source() -> TestResult {
        let host = Host::new()?;
        for chat in ["one", "two"] {
            host.save(chat, HostedState::Closed, |_| {})?;
            host.append(
                chat,
                0,
                RecordKind::Item,
                text("user_message", "I prefer mint tea."),
            )?;
        }
        let mut pass = Pass::new(&|_| Ok(false));
        pass.ordinary(
            &host.sessions(),
            &AssistantSessionScope::Selected {
                sessions: vec![id("one")?],
            },
            &|_| true,
            &|_| true,
            &|| Ok(()),
        )?;
        let selected = pass.finish()?;
        let source = &selected.proposals[0].source;
        check(&host, source, true, true)?;
        assert!(check(&host, source, false, true).is_err());
        assert!(check(&host, source, true, false).is_err());
        let mut redirected = source.clone();
        redirected.session = id("two")?;
        assert!(check(&host, &redirected, true, true).is_err());
        host.append(
            "one",
            1,
            RecordKind::Item,
            text("user_message", "I also like coffee."),
        )?;
        check(&host, source, true, true)?;
        meta::set_project(
            &host.transcripts,
            &source.session,
            None,
            None,
            Some("private"),
        )?;
        assert!(check(&host, source, true, true).is_err());
        meta::set_project(&host.transcripts, &source.session, None, None, None)?;
        check(&host, source, true, true)?;
        host.append(
            "one",
            2,
            RecordKind::Item,
            text("user_message", "Don't save anything from this chat."),
        )?;
        assert!(check(&host, source, true, true).is_err());
        Ok(())
    }

    #[test]
    fn only_the_original_position_and_message_match() -> TestResult {
        let session = id("source")?;
        let wording = "I prefer mint tea.";
        let original = ContentDigest::of(wording.as_bytes());
        let mut first = Pass::new(&|_| Ok(false));
        let mut chat = first.chat();
        first.observe(&mut chat, &session, 5, original, wording)?;
        first.complete(&session, chat);
        let source = first.finish()?.proposals[0].source.clone();
        for (sequence, digest, valid) in [
            (5, original, true),
            (6, original, false),
            (5, ContentDigest::of(b"replacement"), false),
        ] {
            let mut pass = Pass::checking(source.message);
            let mut chat = pass.chat();
            pass.observe(&mut chat, &session, sequence, digest, wording)?;
            assert_eq!(pass.require_seen().is_ok(), valid);
        }
        Ok(())
    }
}
