//! An open thread of a dream which the owner accepted. It becomes a note that
//! waits among the proposals of the assistant hosted here, and starts nothing.
//!
//! The command runs as the owner of this home, in a program that may be
//! another one than the gateway. So it asks no network and takes the same
//! locks as the gateway. No text, source or name appears in an error.

use std::{
    io,
    path::{Path, PathBuf},
    sync::Arc,
};

use harw_config::UiLanguage;
use harw_memory::facts::redact;
use harw_operations::OpError;
use harw_ops::dream::{FOLLOW_UP_NOTED, FollowUpSink};
use harw_protocol::uia::{AssistantInstanceRef, AssistantIntentBody, CoordinatorRef};
use harw_session_host::{
    HostError,
    membership::VerifiedUserMembership,
    record::RecordStore,
    uia_catalog::{PersonalUiaCatalog, PersonalUiaRecord},
};
use harw_tui::i18n::tr_for;
use harw_types::ContentDigest;

use super::{Draft, Filed, file, source_of};
use crate::{
    admin::membership::Registry,
    personal_uia_cycle::require_local_writer,
    personal_uia_grant::{Target, require_delegate_owner},
    personal_uia_lifecycle::hosted_here,
    personal_uia_local_access::{LocalAccess, own_home, remote_dir},
    personal_uia_provision::{STORE, open_private},
    session_serve_remote::personal_uia::load_profile,
};

const SOURCE_DOMAIN: &str = "harw.personal-uia.dream-follow-up/v1";

/// A catalog key with its English text.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Message(&'static str, &'static str);

const WAITS: Message = Message(
    "uia_proposals.follow_up_waits",
    "Waits among the assistant's suggestions for your confirmation.",
);
const DECIDED: Message = Message(
    "uia_proposals.follow_up_decided",
    "Was already decided among the assistant's suggestions. Nothing changed.",
);
const UNUSABLE: Message = Message(
    "uia_proposals.follow_up_unusable",
    "This text cannot become a suggestion. It is empty, too long or looks like it contains a secret.",
);
const SEVERAL: Message = Message(
    "uia_proposals.follow_up_several",
    "Several assistants are active here. Allow one of them on this server with harw uia local-access enable and accept again.",
);
const NO_OWNER: Message = Message(
    "uia_proposals.follow_up_no_owner",
    "The assistant has no active owner device that may approve. Nothing was filed.",
);
const FULL: Message = Message(
    "uia_proposals.follow_up_full",
    "The assistant has too many open suggestions. Decide some of them and accept again.",
);
const UNAVAILABLE: Message = Message(
    "uia_proposals.follow_up_unavailable",
    "The assistant's suggestions are not available right now. Accept again later. The same thread is never filed twice.",
);

impl From<HostError> for Message {
    fn from(_: HostError) -> Self {
        UNAVAILABLE
    }
}

impl From<io::Error> for Message {
    fn from(_: io::Error) -> Self {
        UNAVAILABLE
    }
}

/// Files the accepted threads of the profile that is active in `home`.
pub(crate) fn sink(home: &Path) -> Arc<dyn FollowUpSink> {
    Arc::new(Proposals {
        home: home.to_owned(),
    })
}

struct Proposals {
    home: PathBuf,
}

impl FollowUpSink for Proposals {
    fn propose(&self, source: &str, text: &str) -> Result<String, OpError> {
        let language = crate::onboarding::setup_language(&self.home).unwrap_or(UiLanguage::English);
        let show = |message: Message| tr_for(language, message.0, message.1).to_owned();
        let text = text.trim();
        let body = AssistantIntentBody::Note {
            text: text.to_owned(),
        };
        if !body.valid() || redact(text) != text {
            return Err(OpError::InvalidArguments(show(UNUSABLE)));
        }
        match self.file(source, body, ContentDigest::of(text.as_bytes())) {
            Ok(None) => Ok(FOLLOW_UP_NOTED.to_owned()),
            Ok(Some(Filed::Waiting(_))) => Ok(show(WAITS)),
            Ok(Some(Filed::Decided(_))) => Ok(show(DECIDED)),
            Ok(Some(Filed::Full)) => Err(OpError::Execution(show(FULL))),
            Err(message) => Err(OpError::NotAvailable(show(message))),
        }
    }
}

impl Proposals {
    /// None means that this profile has no assistant.
    fn file(
        &self,
        source: &str,
        body: AssistantIntentBody,
        digest: ContentDigest,
    ) -> Result<Option<Filed>, Message> {
        let home = self.home.as_path();
        let profile = harw_home::active_profile_name(home);
        let remote_dir = remote_dir(home, &profile).map_err(|_| UNAVAILABLE)?;
        if missing(&remote_dir) || missing(&remote_dir.join(STORE)) {
            return Ok(None);
        }
        if !own_home(home) {
            return Err(UNAVAILABLE);
        }
        let Some(record) = assistant(home, &remote_dir, &profile)? else {
            return Ok(None);
        };
        let member = owner_device(&remote_dir, &record)?;
        let epoch = RecordStore::new(&remote_dir.join("host")).durable_epoch()?;
        let instance = AssistantInstanceRef {
            key: record.instance.clone(),
            coordinator: CoordinatorRef {
                node: record.coordinator_node.clone(),
                key_fingerprint: record.coordinator_key,
                epoch,
            },
        };
        let target =
            Target::open_mounted(home, &member.device, &instance).map_err(|_| UNAVAILABLE)?;
        if target.remote_dir() != remote_dir.as_path()
            || target.member() != &member
            || target.record() != &record
        {
            return Err(UNAVAILABLE);
        }
        let filed =
            target.with_current_work_directory_at_live_epoch(|dir, _, record, current| {
                if current != epoch
                    || !record.lifecycle.visible_at(epoch)
                    || !hosted_here(home, record)
                {
                    return Err(HostError::Revoked);
                }
                require_delegate_owner(target.remote_dir(), target.member())?;
                require_local_writer(&target)?;
                let source = source_of(SOURCE_DOMAIN, &record.instance, source)?;
                let draft = Draft {
                    body,
                    question: None,
                    candidates: Vec::new(),
                };
                // The locks around this hold everything it rests on.
                file(dir, &record.instance, &source, draft, digest, || true)
            })?;
        Ok(Some(filed))
    }
}

fn missing(path: &Path) -> bool {
    matches!(path.symlink_metadata(), Err(error) if error.kind() == io::ErrorKind::NotFound)
}

/// The only assistant hosted here. Among several it is the one whose
/// conversation the owner opened on this server.
fn assistant(
    home: &Path,
    remote_dir: &Path,
    profile: &str,
) -> Result<Option<PersonalUiaRecord>, Message> {
    let index = load_profile(&open_private(remote_dir)?)?;
    let catalog = open_private(&remote_dir.join(STORE).join("catalog"))?;
    let catalog = PersonalUiaCatalog::from_directory(catalog)?;
    let mut hosted = Vec::new();
    let mut paused = false;
    for (key, _) in index.entries() {
        if let Some(record) = catalog.read(key)?
            && hosted_here(home, &record)
        {
            if record.is_active() {
                hosted.push(record);
            } else {
                paused = true;
            }
        }
    }
    // A paused assistant is not the same as none.
    if hosted.is_empty() && paused {
        return Err(UNAVAILABLE);
    }
    if hosted.len() < 2 {
        return Ok(hosted.pop());
    }
    let chosen = LocalAccess::stored(remote_dir, profile)
        .and_then(|access| access.map_or(Ok(None), |access| access.verified()))
        .ok()
        .flatten()
        .ok_or(SEVERAL)?;
    let record = hosted
        .into_iter()
        .find(|record| record.instance == chosen.proof.instance);
    record.map(Some).ok_or(SEVERAL)
}

/// A device that could also confirm the proposal.
fn owner_device(
    remote_dir: &Path,
    record: &PersonalUiaRecord,
) -> Result<VerifiedUserMembership, Message> {
    let registry = Registry::open(remote_dir.to_owned()).map_err(|_| UNAVAILABLE)?;
    let scope = &record.instance.scope;
    registry
        .access_members()?
        .into_iter()
        .filter(|row| !row.ended)
        .filter_map(|row| row.member)
        .find(|member| {
            member.tenant == scope.tenant
                && member.user_id == scope.user_id
                && require_delegate_owner(remote_dir, member).is_ok()
        })
        .ok_or(NO_OWNER)
}

#[cfg(test)]
mod tests {
    use std::fs;

    use harw_protocol::uia::AssistantIntentQuestion;
    use harw_types::ItemId;

    use super::super::{
        propose,
        storage::{FILE, MAX_PER_MESSAGE, Phase, Writer, read},
    };
    use super::*;
    use crate::personal_uia_policy::tests::{TestResult, instance};

    const SOURCE: &str = "dream:work-1/p6";

    /// Moves the fixture to where a gateway keeps it. The root is the home.
    fn hosted() -> TestResult<(tempfile::TempDir, PathBuf)> {
        let (root, remote, _) = instance()?;
        let profile = harw_home::active_profile_name(root.path());
        let place = remote_dir(root.path(), &profile)?;
        fs::create_dir_all(place.parent().ok_or("no parent")?)?;
        fs::rename(remote, &place)?;
        Ok((root, place))
    }

    fn question(text: &str) -> Draft {
        Draft {
            body: AssistantIntentBody::Remind {
                text: text.to_owned(),
                due_at: None,
                time_zone: "Europe/Berlin".into(),
                repeat: None,
            },
            question: Some(AssistantIntentQuestion::Time),
            candidates: Vec::new(),
        }
    }

    #[test]
    fn the_same_thread_of_the_same_assistant_has_one_source() -> TestResult {
        let (_root, _, record) = instance()?;
        let mut other = record.instance.clone();
        other.scope.user_id = "u_20000000000000000000000000000000".into();
        let first = source_of(SOURCE_DOMAIN, &record.instance, SOURCE)?;
        assert!(first == source_of(SOURCE_DOMAIN, &record.instance, SOURCE)?);
        assert!(first != source_of(SOURCE_DOMAIN, &record.instance, "dream:work-1/p7")?);
        assert!(first != source_of(SOURCE_DOMAIN, &other, SOURCE)?);
        Ok(())
    }

    #[test]
    fn a_profile_without_an_assistant_only_notes_the_thread() -> TestResult {
        let home = tempfile::tempdir()?;
        let sink = sink(home.path());
        assert_eq!(sink.propose(SOURCE, "Check the deploy")?, FOLLOW_UP_NOTED);
        assert_eq!(fs::read_dir(home.path())?.count(), 0);
        Ok(())
    }

    #[test]
    fn an_unusable_text_is_refused_without_naming_it() -> TestResult {
        let home = tempfile::tempdir()?;
        let sink = sink(home.path());
        let long = "x".repeat(8 * 1024);
        for text in [" \n", "key = sk-abcdefghijklmnopqrstuvwxyz", long.as_str()] {
            let refused = sink.propose(SOURCE, text);
            let Err(OpError::InvalidArguments(shown)) = refused else {
                return Err("the text was taken".into());
            };
            assert_eq!(shown, UNUSABLE.1);
        }
        Ok(())
    }

    #[test]
    fn an_assistant_without_an_owner_device_leaves_the_thread_open() -> TestResult {
        let (root, remote) = hosted()?;
        let refused = sink(root.path()).propose(SOURCE, "Check the deploy");
        assert!(matches!(refused, Err(OpError::NotAvailable(_))));
        assert!(!remote.join(STORE).join(FILE).exists());
        Ok(())
    }

    #[test]
    fn a_reminder_without_a_time_waits_with_its_question() -> TestResult {
        let (_root, remote, record) = instance()?;
        let (dir, key) = (open_private(&remote.join(STORE))?, &record.instance);
        let (message, digest) = (ItemId::new(), ContentDigest::of(b"message"));
        let put = |draft| file(&dir, key, &message, draft, digest, || true);

        let Filed::Waiting(id) = put(question("Buy seeds"))? else {
            return Err("not filed".into());
        };
        let journal = read(&dir, key)?;
        let row = journal.row(&id).ok_or("no row")?;
        assert!(row.phase == Phase::NeedsAnswer && row.message == message);
        assert_eq!(row.question, Some(AssistantIntentQuestion::Time));
        assert!(row.body == question("Buy seeds").body);
        // A repeated call finds it and writes nothing.
        assert_eq!(put(question("Buy seeds"))?, Filed::Waiting(id.clone()));
        assert!(read(&dir, key)? == journal);

        // What the owner dismissed stays dismissed.
        let writer = Writer::begin(&dir, key)?;
        let mut journal = writer.read()?;
        let mut row = journal.row(&id).ok_or("no row")?.clone();
        row.phase = Phase::Dismissed;
        row.question = None;
        journal.put(row)?;
        writer.save(&journal, || true)?;
        drop(writer);
        assert_eq!(put(question("Buy seeds"))?, Filed::Decided(id));
        assert!(read(&dir, key)? == journal);

        for number in 1..MAX_PER_MESSAGE {
            let filed = put(question(&format!("Reminder {number}")))?;
            assert!(matches!(filed, Filed::Waiting(_)));
        }
        assert_eq!(put(question("One more"))?, Filed::Full);
        Ok(())
    }

    #[test]
    fn an_incomplete_proposal_needs_its_question() -> TestResult {
        let (_root, remote, record) = instance()?;
        let (dir, key) = (open_private(&remote.join(STORE))?, &record.instance);
        let (message, digest) = (ItemId::new(), ContentDigest::of(b"message"));
        let body = question("Buy seeds").body;
        let silent = Draft {
            question: None,
            ..question("Buy seeds")
        };
        assert!(file(&dir, key, &message, silent, digest, || true).is_err());
        assert!(propose(&dir, key, &message, body, digest, || true).is_err());
        // Without the right at the last moment nothing is stored.
        let late = file(&dir, key, &message, question("Buy seeds"), digest, || false);
        assert!(late.is_err());
        assert!(read(&dir, key)?.rows.is_empty());
        Ok(())
    }
}
