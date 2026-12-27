//! A waiting suggestion can outlive the right to learn from its chat.
//! Revisit only that chat, under the current delivery's existing guards.
//! No rescan ticket, draft text or model participates in this decision.

use std::{os::fd::AsFd, sync::Arc};

use harw_session_host::{
    record::RecordStore, uia_catalog::PersonalUiaCatalog, uia_grants::PersonalUiaGrantStore,
};

use super::super::{Context, Installed, provider};
use super::*;
use crate::personal_uia_sessions::{review_conversations, transcript_root};

pub(super) struct Check {
    missing: Vec<ContentDigest>,
}

impl Check {
    pub(super) fn observe(&mut self, message: ContentDigest, text: &str) -> Result<(), HostError> {
        // Check the whole chat even after the original message was found.
        if ChatReview::excludes_chat(text) {
            return Err(HostError::Revoked);
        }
        self.missing.retain(|expected| *expected != message);
        Ok(())
    }
}

impl Pass<'_> {
    fn checking(expected: impl IntoIterator<Item = ContentDigest>) -> Self {
        let mut pass = Self::new(&|_| Err(HostError::Revoked));
        pass.checking = Some(Check {
            missing: expected.into_iter().collect(),
        });
        pass
    }

    fn require_seen(self) -> Result<(), HostError> {
        match self.checking {
            Some(check) if check.missing.is_empty() => Ok(()),
            _ => Err(HostError::Revoked),
        }
    }
}

pub(in super::super) fn require_current(
    source: &Source,
    context: &Installed<'_, '_>,
    origin: &ReviewSource,
) -> Result<(), HostError> {
    require_page(source, context, std::slice::from_ref(origin))
}

/// Revisit a distinct source chat once per publication, even if several
/// displayed excerpts came from it. A matching message in a different
/// session or private thread is never evidence for this group.
pub(in super::super) fn require_page(
    source: &Source,
    context: &Context<'_>,
    page: &[ReviewSource],
) -> Result<(), HostError> {
    if page.is_empty() {
        return Ok(());
    }
    let context = context.installed()?;
    let permissions = ReviewPermissions::read(&source.directory)?;
    for (index, origin) in page.iter().enumerate() {
        let same =
            |other: &ReviewSource| other.session == origin.session && other.chat == origin.chat;
        if page[..index].iter().any(same) {
            continue;
        }
        let expected = page[index..]
            .iter()
            .filter(|row| same(row))
            .map(|row| row.message);
        let pass = Pass::checking(expected);
        require_chat(source, &context, origin, &permissions, pass)?;
    }
    if ReviewPermissions::read(&source.directory)? != permissions {
        return Err(HostError::Revoked);
    }
    provider::current(source, context.catalog, context.member)
}

fn require_chat(
    source: &Source,
    context: &Installed<'_, '_>,
    origin: &ReviewSource,
    permissions: &ReviewPermissions,
    mut pass: Pass<'_>,
) -> Result<(), HostError> {
    let record = context.catalog;
    let member = context.member;
    provider::current(source, record, member)?;
    let dir = source.directory.as_ref();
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
                permissions,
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
    pass.require_seen()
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
        let mut pass = Pass::checking([source.message]);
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
    fn a_page_requires_every_original_message_even_if_the_first_still_exists() -> TestResult {
        let one = ContentDigest::of(b"first");
        let two = ContentDigest::of(b"second");
        let mut check = Check {
            missing: vec![one, two],
        };
        check.observe(one, "I prefer mint tea.")?;
        check.observe(one, "I prefer mint tea.")?;
        assert_eq!(check.missing, [two]);
        check.observe(two, "I prefer quiet rooms.")?;
        assert!(check.missing.is_empty());
        Ok(())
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
            let mut pass = Pass::checking([source.message]);
            let mut chat = pass.chat();
            pass.observe(&mut chat, &session, sequence, digest, wording)?;
            assert_eq!(pass.require_seen().is_ok(), valid);
        }
        Ok(())
    }
}
