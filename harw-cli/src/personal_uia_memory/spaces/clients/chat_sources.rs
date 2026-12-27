//! Fresh, read-only chat review under the caller's existing delivery guards.
//! Grant reads must be delivery-safe. Never open a Target, start a model,
//! mutate state or log conversation contents here.
use std::{collections::BTreeSet, fs::File, path::Path};

use harw_memory::chat_review::ChatReview;
use harw_protocol::uia::{AssistantSessionRight, AssistantSessionScope, AssistantThreadId};
use harw_session_host::{
    HostError, membership::VerifiedUserMembership, record::HostedSessionRecord,
    uia_catalog::PersonalUiaRecord, uia_grants::SessionAccess,
};
use harw_types::{ContentDigest, SessionId};

use super::super::learning::{ReviewChat, ReviewSource};
use crate::{
    admin::membership::Registry,
    personal_uia_grant::require_delegate_owner,
    personal_uia_persona::learning::{ReviewPermissions, fresh_pairs, session_of},
    personal_uia_provision::{STORE, open_private},
    personal_uia_sessions::Sessions,
    personal_uia_threads,
    personal_uia_workbench::setup::Source,
    session_serve_remote::personal_uia::load_profile,
};

mod acceptance;
pub(super) use acceptance::{require_current, require_page};

/// The text is an unapproved proposal, never a fact. Evidence is stable across
/// repeated scans of unchanged sources and contains no plaintext.
pub(super) struct Proposal {
    pub(super) text: String,
    pub(super) evidence: ContentDigest,
    pub(super) source: ReviewSource,
}

pub(super) struct Collected {
    pub(super) proposals: Vec<Proposal>,
    pub(super) scanned: u32,
    pub(super) skipped: u32,
    pub(super) limited: bool,
    pub(super) existing: u32,
    evidence: ContentDigest,
}

/// Caller supplies live, separately granted session access. Its `current`
/// callback must recheck the same owner, grant revision, expiry, instance,
/// session access and the effective hosted memory profile. Project chats,
/// excluded conversations and excluded messages are filtered here.
pub(super) fn collect(
    source: &Source,
    record: &PersonalUiaRecord,
    member: &VerifiedUserMembership,
    sessions: Option<(&Sessions<'_>, &SessionAccess)>,
    known: &dyn Fn(&str) -> Result<bool, HostError>,
    current: &dyn Fn() -> Result<(), HostError>,
) -> Result<Collected, HostError> {
    collect_mode(source, record, member, sessions, known, current, false)
}

/// Separate owner-confirmed mode. Its broader sentence filter and four-page
/// ceiling never change the normal scan's consent or selection.
pub(super) fn collect_broad(
    source: &Source,
    record: &PersonalUiaRecord,
    member: &VerifiedUserMembership,
    sessions: Option<(&Sessions<'_>, &SessionAccess)>,
    known: &dyn Fn(&str) -> Result<bool, HostError>,
    current: &dyn Fn() -> Result<(), HostError>,
) -> Result<Collected, HostError> {
    collect_mode(source, record, member, sessions, known, current, true)
}

fn collect_mode(
    source: &Source,
    record: &PersonalUiaRecord,
    member: &VerifiedUserMembership,
    sessions: Option<(&Sessions<'_>, &SessionAccess)>,
    known: &dyn Fn(&str) -> Result<bool, HostError>,
    current: &dyn Fn() -> Result<(), HostError>,
    broad: bool,
) -> Result<Collected, HostError> {
    current()?;
    source.current()?;
    if !record.is_active()
        || record.instance != source.instance.key
        || record.instance.scope.user_id != member.user_id
        || record.instance.scope.tenant != member.tenant
    {
        return Err(HostError::Revoked);
    }
    let mut pass = Pass::new(known);
    pass.broad = broad;
    let dir = source.directory.as_ref();
    let permissions = ReviewPermissions::read(dir)?;
    // Excluding the main conversation closes learning everywhere for this
    // assistant, including imported ordinary-session observations.
    if !permissions.allows(&record.canonical_session) {
        return pass.finish();
    }
    let remote = open_private(&source.remote)?;
    let roster = load_profile(&remote)?;
    let slot = roster.slot(&record.instance).ok_or(HostError::Revoked)?;
    let instance = source
        .remote
        .join(STORE)
        .join(slot.relative_root(&record.instance)?);
    let mut threads = vec![None];
    for id in personal_uia_threads::all_ids(dir, &record.instance)? {
        // Project IDs are not ordinary named conversations.
        let thread = AssistantThreadId::parse(id.as_str()).map_err(|_| HostError::Revoked)?;
        if thread.project_part().is_none() {
            threads.push(Some(thread));
        }
    }
    for thread in threads {
        current()?;
        let session = match session_of(dir, record, thread.as_ref()) {
            Ok(session) => session,
            Err(_) => {
                pass.skipped = pass.skipped.saturating_add(1);
                pass.limited = true;
                continue;
            }
        };
        if !permissions.allows(&session) {
            pass.skipped = pass.skipped.saturating_add(1);
            continue;
        }
        match personal(
            dir,
            &instance,
            record,
            thread.as_ref(),
            &session,
            &permissions,
        ) {
            Ok((rows, limited)) => {
                pass.limited |= limited;
                let mut chat = pass.chat();
                for row in rows {
                    pass.observe(
                        &mut chat,
                        &session,
                        row.sequence,
                        pair_identity(&row)?,
                        &row.asked,
                    )?;
                }
                pass.complete_from(&session, chat, ReviewChat::Assistant { thread });
            }
            Err(_) => {
                pass.skipped = pass.skipped.saturating_add(1);
                pass.limited = true;
            }
        }
    }
    match sessions.filter(|(_, access)| has_history(access)) {
        Some((sessions, access)) => {
            let registry = Registry::open(source.remote.clone()).map_err(|_| HostError::Revoked)?;
            let owner = |row: &HostedSessionRecord| owned(source, member, &registry, row);
            pass.ordinary(
                sessions,
                &access.scope,
                &owner,
                &|id| permissions.allows(id),
                current,
            )?;
        }
        None => pass.limited = true,
    }
    current()?;
    source.current()?;
    if ReviewPermissions::read(dir)? != permissions {
        return Err(HostError::Revoked);
    }
    pass.finish()
}

fn owned(
    source: &Source,
    member: &VerifiedUserMembership,
    registry: &Registry,
    row: &HostedSessionRecord,
) -> bool {
    let Some(device) = row
        .owner_principal
        .strip_prefix("device:")
        .and_then(|id| harw_types::DeviceId::try_from_str(id).ok())
    else {
        return false;
    };
    let Ok(creator) = registry.owner_provisioning_membership(&device) else {
        return false;
    };
    creator.user_id == member.user_id
        && creator.tenant == member.tenant
        && require_delegate_owner(&source.remote, &creator).is_ok()
        && Sessions::review_owner(row, &creator)
}

fn pair_identity(
    pair: &crate::personal_uia_persona::learning::MarkedTurn,
) -> Result<ContentDigest, HostError> {
    super::digest(&(&pair.user, &pair.assistant, pair.digest))
}

fn has_history(access: &SessionAccess) -> bool {
    access.valid()
        && access
            .rights
            .contains(&AssistantSessionRight::ObserveMetadata)
        && access.rights.contains(&AssistantSessionRight::ReadHistory)
}

fn personal(
    dir: &File,
    instance: &Path,
    record: &PersonalUiaRecord,
    thread: Option<&AssistantThreadId>,
    session: &SessionId,
    permissions: &ReviewPermissions,
) -> Result<(Vec<crate::personal_uia_persona::learning::MarkedTurn>, bool), HostError> {
    fresh_pairs(
        dir,
        instance,
        record,
        thread,
        session,
        |message| permissions.allows_message(thread, message),
        usize::MAX,
    )
}

impl Collected {
    /// A changed source, an excluded turn, or a changed ordering invalidates
    /// the indexes that the model selected.
    pub(super) fn require_same(&self, now: &Self) -> Result<(), HostError> {
        if now.evidence != self.evidence
            || now.scanned != self.scanned
            || now.skipped != self.skipped
            || now.limited != self.limited
            || now.existing != self.existing
            || !self
                .proposals
                .iter()
                .map(|p| p.evidence)
                .eq(now.proposals.iter().map(|p| p.evidence))
        {
            return Err(HostError::Revoked);
        }
        Ok(())
    }
}

/// Keep only a prompt-sized pool. Rank within a conversation comes first,
/// so every chat's first choice precedes another chat's second choice. A
/// stable conversation hash avoids always privileging the first listed chat.
const SHORTLIST: usize = 24;

struct Ranked {
    text: String,
    key: String,
    position: usize,
    chat: [u8; 32],
    source: ReviewSource,
}

impl Ranked {
    fn priority(&self) -> (usize, [u8; 32], &str) {
        (self.position, self.chat, &self.key)
    }
}

struct Pass<'a> {
    known: &'a dyn Fn(&str) -> Result<bool, HostError>,
    pool: Vec<Ranked>,
    existing: BTreeSet<String>,
    sources: blake3::Hasher,
    scanned: u32,
    skipped: u32,
    limited: bool,
    checking: Option<acceptance::Check>,
    broad: bool,
}

impl<'a> Pass<'a> {
    fn new(known: &'a dyn Fn(&str) -> Result<bool, HostError>) -> Self {
        Self {
            known,
            pool: Vec::new(),
            existing: BTreeSet::new(),
            sources: blake3::Hasher::new(),
            scanned: 0,
            skipped: 0,
            limited: false,
            checking: None,
            broad: false,
        }
    }

    fn chat(&self) -> ChatReview {
        let chat = ChatReview::default();
        if self.broad { chat.broader() } else { chat }
    }

    fn ordinary(
        &mut self,
        sessions: &Sessions<'_>,
        scope: &AssistantSessionScope,
        owner: &dyn Fn(&HostedSessionRecord) -> bool,
        allows: &dyn Fn(&SessionId) -> bool,
        current: &dyn Fn() -> Result<(), HostError>,
    ) -> Result<(), HostError> {
        let review = sessions.review_sessions(scope, owner)?;
        self.skipped = self.skipped.saturating_add(review.unavailable);
        self.limited |= review.unavailable > 0;
        for session in review.ids {
            current()?;
            if !allows(&session) {
                self.skipped = self.skipped.saturating_add(1);
                continue;
            }
            let Ok(rows) = sessions.review_texts(&session, usize::MAX, owner) else {
                self.skipped = self.skipped.saturating_add(1);
                self.limited = true;
                continue;
            };
            let mut chat = self.chat();
            for (sequence, text) in rows {
                self.observe(
                    &mut chat,
                    &session,
                    sequence,
                    ContentDigest::of(text.as_bytes()),
                    &text,
                )?;
            }
            self.complete(&session, chat);
        }
        Ok(())
    }

    fn observe(
        &mut self,
        chat: &mut ChatReview,
        session: &SessionId,
        sequence: u64,
        digest: ContentDigest,
        text: &str,
    ) -> Result<(), HostError> {
        let source =
            serde_json::to_vec(&(session, sequence, digest)).map_err(|_| HostError::Revoked)?;
        let message = ContentDigest::of(&source);
        if let Some(check) = &mut self.checking {
            return check.observe(message, text);
        }
        self.sources.update(&(source.len() as u64).to_le_bytes());
        self.sources.update(&source);
        // Even a chat-wide exclusion keeps all authorized source evidence,
        // so changing a later text still invalidates an in-flight review.
        chat.try_observe_from(text, Some(message), self.known)
    }

    fn complete(&mut self, session: &SessionId, chat: ChatReview) {
        self.complete_from(session, chat, ReviewChat::Ordinary);
    }

    fn complete_from(&mut self, session: &SessionId, chat: ChatReview, kind: ReviewChat) {
        if chat.suppressed() {
            self.skipped = self.skipped.saturating_add(1);
            return;
        }
        self.scanned = self.scanned.saturating_add(1);
        self.existing.extend(chat.existing().map(str::to_owned));
        self.limited |= chat.limited();
        let conversation = *blake3::hash(session.as_str().as_bytes()).as_bytes();
        for (position, (text, message)) in chat.finish_with_sources().enumerate() {
            let Some(message) = message else {
                self.limited = true;
                continue;
            };
            let candidate = Ranked {
                key: ChatReview::key(&text),
                text,
                position,
                chat: conversation,
                source: ReviewSource {
                    session: session.clone(),
                    chat: kind.clone(),
                    message,
                },
            };
            if let Some(known) = self.pool.iter_mut().find(|row| row.key == candidate.key) {
                if candidate.priority() < known.priority() {
                    *known = candidate;
                }
                continue;
            }
            self.pool.push(candidate);
            self.pool.sort_by(|a, b| a.priority().cmp(&b.priority()));
            if self.pool.len() > SHORTLIST * if self.broad { 4 } else { 1 } {
                self.pool.pop();
                self.limited = true;
            }
        }
    }

    fn finish(mut self) -> Result<Collected, HostError> {
        let evidence = ContentDigest::of(self.sources.finalize().as_bytes());
        self.pool.sort_by(|a, b| a.priority().cmp(&b.priority()));
        let (mut texts, sources): (Vec<_>, Vec<_>) = self
            .pool
            .into_iter()
            .map(|row| (row.text, row.source))
            .unzip();
        // Different chats can contribute a larger combined encoding than
        // either local shortlist. Respect the shared model prompt limit.
        while !texts.is_empty()
            && if self.broad {
                super::chat_model::pages(&texts).is_none()
            } else {
                !super::chat_model::fits_page(&texts)
            }
        {
            texts.pop();
            self.limited = true;
        }
        let proposals = texts
            .into_iter()
            .zip(sources)
            .map(|(text, source)| {
                let bytes =
                    serde_json::to_vec(&("cloud-chat-proposal/v2", evidence, &text, &source));
                bytes
                    .map(|bytes| Proposal {
                        text,
                        source,
                        evidence: ContentDigest::of(&bytes),
                    })
                    .map_err(|_| HostError::Revoked)
            })
            .collect::<Result<Vec<_>, _>>()?;
        Ok(Collected {
            proposals,
            evidence,
            scanned: self.scanned,
            skipped: self.skipped,
            limited: self.limited,
            existing: u32::try_from(self.existing.len()).unwrap_or(u32::MAX),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::personal_uia_sessions::fixture::{Host, TestResult, id, text};
    use harw_protocol::HostedState;
    use harw_session_store::{RecordKind, meta};

    #[test]
    fn a_damaged_chat_is_skipped_and_a_project_move_invalidates_the_model_selection() -> TestResult
    {
        let host = Host::new()?;
        for (chat, statement) in [
            ("one", "I prefer mint tea."),
            ("two", "I prefer mint tea."),
            ("damaged", "I prefer coffee."),
        ] {
            host.save(chat, HostedState::Closed, |_| {})?;
            host.append(chat, 0, RecordKind::Item, text("user_message", statement))?;
        }
        let (one, two) = (id("one")?, id("two")?);
        meta::set_project(&host.transcripts, &two, None, None, Some("project"))?;
        let damaged = id("damaged")?;
        meta::set_project(&host.transcripts, &damaged, None, None, None)?;
        std::fs::write(meta::meta_path(&host.transcripts, &damaged), b"{")?;
        let read = || {
            let mut pass = Pass::new(&|_| Ok(false));
            pass.ordinary(
                &host.sessions(),
                &AssistantSessionScope::All {},
                &|_| true,
                &|_| true,
                &|| Ok(()),
            )?;
            pass.finish()
        };
        let selected = read()?;
        assert_eq!(
            (selected.scanned, selected.skipped, selected.limited),
            (1, 1, true)
        );
        assert_eq!(selected.proposals.len(), 1);
        assert_eq!(selected.proposals[0].text, "I prefer mint tea.");
        selected.require_same(&read()?)?;

        // The text and all counts stay the same, but its source changed.
        // Neither the old model admission nor its reply may be reused.
        meta::set_project(&host.transcripts, &one, None, None, Some("project"))?;
        meta::set_project(&host.transcripts, &two, None, None, None)?;
        let changed = read()?;
        assert_eq!(changed.proposals[0].text, selected.proposals[0].text);
        assert_eq!(
            (changed.scanned, changed.skipped, changed.limited),
            (1, 1, true)
        );
        assert!(matches!(
            selected.require_same(&changed),
            Err(HostError::Revoked)
        ));
        Ok(())
    }

    fn add_chat(pass: &mut Pass<'_>, id: &str, texts: &[String]) -> Result<(), HostError> {
        let session = SessionId::try_from_str(id).map_err(|_| HostError::Revoked)?;
        let mut chat = pass.chat();
        for (sequence, text) in texts.iter().enumerate() {
            pass.observe(
                &mut chat,
                &session,
                sequence as u64,
                ContentDigest::of(text.as_bytes()),
                text,
            )?;
        }
        pass.complete(&session, chat);
        Ok(())
    }

    #[test]
    fn suppressing_one_chat_keeps_other_chats_and_all_evidence() -> Result<(), HostError> {
        let make = |last: &str| {
            let mut pass = Pass::new(&|_| Ok(false));
            add_chat(
                &mut pass,
                "suppressed",
                &[
                    "I prefer mint tea.".into(),
                    "Do not learn from this chat.".into(),
                    last.into(),
                ],
            )?;
            add_chat(&mut pass, "allowed", &["I prefer jasmine tea.".into()])?;
            pass.finish()
        };
        let result = make("I prefer green tea.")?;
        assert_eq!(result.scanned, 1);
        assert_eq!(result.skipped, 1);
        assert_eq!(
            result
                .proposals
                .iter()
                .map(|p| p.text.as_str())
                .collect::<Vec<_>>(),
            ["I prefer jasmine tea."]
        );
        assert!(result.evidence != make("I prefer black tea.")?.evidence);
        Ok(())
    }

    #[test]
    fn saved_shortlist_is_excluded_before_the_next_shortlist_fills() -> Result<(), HostError> {
        let statements: Vec<String> = (0..60)
            .map(|i| format!("I prefer tea blend {i:02}."))
            .collect();
        let mut first = Pass::new(&|_| Ok(false));
        add_chat(&mut first, "all-statements", &statements)?;
        let first = first.finish()?;
        assert_eq!(first.proposals.len(), SHORTLIST);
        let saved: Vec<String> = first.proposals.into_iter().map(|p| p.text).collect();
        let known = |text: &str| Ok(saved.iter().any(|entry| entry == text));
        let mut second = Pass::new(&known);
        add_chat(&mut second, "all-statements", &statements)?;
        let second = second.finish()?;
        assert_eq!(second.existing, SHORTLIST as u32);
        assert_eq!(second.proposals.len(), SHORTLIST);
        assert!(second.proposals.iter().all(|p| !saved.contains(&p.text)));
        let saved: Vec<String> = saved
            .into_iter()
            .chain(second.proposals.into_iter().map(|p| p.text))
            .collect();
        let known = |text: &str| Ok(saved.iter().any(|entry| entry == text));
        let mut third = Pass::new(&known);
        add_chat(&mut third, "all-statements", &statements)?;
        let third = third.finish()?;
        assert_eq!(third.existing, 48);
        assert_eq!(third.proposals.len(), 12);
        assert!(third.proposals.iter().all(|p| !saved.contains(&p.text)));
        Ok(())
    }

    #[test]
    fn ranking_gives_a_quiet_chat_room_beside_a_large_chat() -> Result<(), HostError> {
        let mut pass = Pass::new(&|_| Ok(false));
        let busy: Vec<String> = (0..60)
            .map(|i| format!("I prefer tea blend {i:02}."))
            .collect();
        add_chat(&mut pass, "busy", &busy)?;
        add_chat(&mut pass, "quiet", &["I prefer shaded gardens.".into()])?;
        let result = pass.finish()?;
        assert_eq!(result.proposals.len(), SHORTLIST);
        assert!(
            result
                .proposals
                .iter()
                .any(|p| p.text == "I prefer shaded gardens.")
        );
        Ok(())
    }

    #[test]
    fn existing_and_new_wording_are_unique_across_chats() -> Result<(), HostError> {
        let saved = ["I prefer green tea.", "I PREFER GREEN TEA!"];
        let known = |text: &str| {
            Ok(saved
                .iter()
                .any(|entry| ChatReview::key(entry) == ChatReview::key(text)))
        };
        let mut pass = Pass::new(&known);
        add_chat(
            &mut pass,
            "first",
            &["I prefer green tea.".into(), "I prefer mint tea.".into()],
        )?;
        add_chat(
            &mut pass,
            "second",
            &["I PREFER GREEN TEA!".into(), "I PREFER MINT TEA!".into()],
        )?;
        let result = pass.finish()?;
        assert_eq!(result.existing, 1);
        assert_eq!(result.proposals.len(), 1);
        assert_eq!(
            ChatReview::key(&result.proposals[0].text),
            "i prefer mint tea"
        );
        Ok(())
    }

    #[test]
    fn broader_mode_has_four_bounded_pages_and_keeps_source_proofs() -> Result<(), HostError> {
        let statements: Vec<String> = (0..120)
            .map(|i| format!("For my projects I use Kotlin module{i:03}."))
            .collect();
        let mut broad = Pass::new(&|_| Ok(false));
        broad.broad = true;
        add_chat(&mut broad, "broad", &statements)?;
        let broad = broad.finish()?;
        assert_eq!(broad.proposals.len(), 96);
        assert!(broad.limited);
        let texts: Vec<String> = broad.proposals.iter().map(|p| p.text.clone()).collect();
        let pages = super::super::chat_model::pages(&texts).ok_or(HostError::Revoked)?;
        assert_eq!(pages.len(), 4);
        assert_eq!(pages.first().map(|p| p.start), Some(0));
        assert_eq!(pages.last().map(|p| p.end), Some(texts.len()));
        for page in pages {
            assert!(page.len() <= 24);
            assert!(super::super::chat_model::fits_page(&texts[page]));
        }
        assert!(
            broad
                .proposals
                .iter()
                .all(|p| p.source.session.as_str() == "broad")
        );
        let mut normal = Pass::new(&|_| Ok(false));
        add_chat(&mut normal, "broad", &statements)?;
        assert!(normal.finish()?.proposals.is_empty());
        Ok(())
    }

    #[test]
    fn broader_mode_still_excludes_known_and_suppressed_chats() -> Result<(), HostError> {
        let known = |text: &str| Ok(text == "For my projects I use Kotlin.");
        let mut pass = Pass::new(&known);
        pass.broad = true;
        add_chat(
            &mut pass,
            "suppressed",
            &[
                "For my projects I use Rust.".into(),
                "Do not learn from this chat.".into(),
            ],
        )?;
        add_chat(
            &mut pass,
            "allowed",
            &[
                "For my projects I use Kotlin.".into(),
                "My keyboard layout is Dvorak.".into(),
            ],
        )?;
        let result = pass.finish()?;
        assert_eq!(result.existing, 1);
        assert_eq!((result.scanned, result.skipped), (1, 1));
        assert_eq!(result.proposals.len(), 1);
        assert_eq!(result.proposals[0].text, "My keyboard layout is Dvorak.");
        Ok(())
    }

    #[test]
    fn metadata_and_history_are_independent_requirements() {
        let access = |rights| SessionAccess {
            rights,
            scope: AssistantSessionScope::All {},
        };
        assert!(!has_history(&access(vec![
            AssistantSessionRight::ObserveMetadata
        ])));
        assert!(!has_history(&access(vec![
            AssistantSessionRight::ReadHistory
        ])));
        assert!(has_history(&access(vec![
            AssistantSessionRight::ObserveMetadata,
            AssistantSessionRight::ReadHistory
        ])));
    }

    #[test]
    fn evidence_includes_sources_beyond_the_old_global_turn_cap() -> Result<(), HostError> {
        let session = SessionId::try_from_str("review-test").map_err(|_| HostError::Revoked)?;
        let make = |count| {
            let mut pass = Pass::new(&|_| Ok(false));
            let mut chat = pass.chat();
            for sequence in 0..count {
                pass.observe(
                    &mut chat,
                    &session,
                    sequence,
                    ContentDigest::of(b"owner"),
                    "owner",
                )?;
            }
            pass.complete(&session, chat);
            pass.finish()
        };
        assert!(make(512)?.evidence != make(600)?.evidence);
        assert!(make(600)?.evidence == make(600)?.evidence);
        Ok(())
    }

    #[test]
    fn evidence_is_stable_and_bound_to_source_position() -> Result<(), HostError> {
        let session = SessionId::try_from_str("review-test").map_err(|_| HostError::Revoked)?;
        let make = |sequence| {
            let mut pass = Pass::new(&|_| Ok(false));
            let mut chat = pass.chat();
            pass.observe(
                &mut chat,
                &session,
                sequence,
                ContentDigest::of(b"owner"),
                "owner",
            )?;
            pass.complete(&session, chat);
            pass.finish()
        };
        assert!(make(1)?.evidence == make(1)?.evidence);
        assert!(make(1)?.evidence != make(2)?.evidence);
        Ok(())
    }
}
