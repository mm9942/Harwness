//! What every tool with a class needs: one authenticated conversation, its
//! private directories and the two places that hold the owner's decisions.
//! Nothing is cached, so each question reads the current state.

use std::{
    num::NonZeroU64,
    os::fd::AsFd as _,
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};

use harw_fsutil::{ensure_owned_directory, open_dir_at};
use harw_protocol::uia::{
    AssistantChatToolClass, AssistantInstanceRef, AssistantThreadId, CoordinatorRef,
};
use harw_session_host::{
    AssistantAdmission, HostError,
    membership::VerifiedUserMembership,
    record::RecordStore,
    uia_catalog::{PersonalUiaCatalog, PersonalUiaRecord},
    uia_grants::PersonalUiaGrantStore,
};
use jiff::Timestamp;

use crate::{
    admin::membership::Registry,
    personal_uia_grant::{Target, require_delegate_owner},
    personal_uia_provision::{STORE, open_private},
    personal_uia_workbench::setup::{Source, identity},
    session_serve::STATE_DIR_NAME,
    session_serve_remote::personal_uia::load_profile,
};

/// How often and how far apart a question to the grant store is asked.
const GRANT_WAIT: (u32, Duration) = (10, Duration::from_millis(20));

/// Ask the grant store. A question about a right does not wait for its lock and
/// reports a held one like a withdrawn right. The live view of a reply holds the
/// lock for moments, so only a refusal that stays counts. `ask` should answer a
/// readable grant without the right with a value, which ends this at once.
pub(super) fn settled<T>(mut ask: impl FnMut() -> Result<T, HostError>) -> Result<T, HostError> {
    let (tries, pause) = GRANT_WAIT;
    for _ in 1..tries {
        match ask() {
            Err(HostError::Revoked | HostError::Busy(_)) => std::thread::sleep(pause),
            answer => return answer,
        }
    }
    ask()
}

pub(super) struct Context {
    pub(super) source: Source,
    /// The path of `source.directory`.
    pub(super) instance_dir: PathBuf,
    pub(super) record: PersonalUiaRecord,
    pub(super) member: VerifiedUserMembership,
    pub(super) revision: NonZeroU64,
    pub(super) expires_at: Timestamp,
    pub(super) catalog: PersonalUiaCatalog,
    /// Never ask it while a reply is stored, see `When::Storing`. Everywhere
    /// else ask through [`settled`].
    pub(super) grants: PersonalUiaGrantStore,
    /// Only lists the tools, in a process without the session host.
    pub(super) listing: bool,
    /// The conversation of the message. None is the main one.
    pub(super) thread: Option<AssistantThreadId>,
}

impl Context {
    pub(super) fn open(
        home: &Path,
        admission: &AssistantAdmission,
        record: &PersonalUiaRecord,
    ) -> Result<Self, HostError> {
        Self::of(
            home,
            admission.instance().clone(),
            record,
            admission.member().clone(),
            (admission.grant_revision(), admission.expires_at()),
            false,
        )
    }

    /// The same view for the local command that lists the tools of a turn. It
    /// is no admission, so nothing may be called with it. Takes target locks
    /// itself.
    pub(super) fn listing(target: &Target) -> Result<Self, HostError> {
        let record = target.record();
        let grant = target.with_current_catalog(|_, _| target.current_send_grant())?;
        let epoch = RecordStore::new(&target.remote_dir().join("host")).durable_epoch()?;
        let instance = AssistantInstanceRef {
            key: record.instance.clone(),
            coordinator: CoordinatorRef {
                node: record.coordinator_node.clone(),
                key_fingerprint: record.coordinator_key,
                epoch,
            },
        };
        let context = Self::of(
            target.home(),
            instance,
            record,
            target.member().clone(),
            (grant.revision, grant.expires_at),
            true,
        )?;
        if context.source.profile != target.profile_name()
            || context.source.remote != target.remote_dir()
            || context.source.identity != target.directory_identity()?
        {
            return Err(HostError::Revoked);
        }
        Ok(context)
    }

    fn of(
        home: &Path,
        instance: AssistantInstanceRef,
        record: &PersonalUiaRecord,
        member: VerifiedUserMembership,
        (revision, expires_at): (NonZeroU64, Timestamp),
        listing: bool,
    ) -> Result<Self, HostError> {
        if instance.key != record.instance {
            return Err(HostError::Revoked);
        }
        let profile = harw_home::active_profile_name(home);
        let remote = harw_home::profile_dir(home, &profile)
            .map_err(|_| HostError::Revoked)?
            .join(STATE_DIR_NAME)
            .join("remote");
        let directory = open_private(&remote)?;
        let slot = load_profile(&directory)?
            .slot(&instance.key)
            .ok_or(HostError::Revoked)?;
        let state = open_dir_at(directory.as_fd(), Path::new(STORE))?;
        ensure_owned_directory(&state)?;
        let root = slot.open_root(&state, &instance.key)?;
        let store = remote.join(STORE);
        let membership = Arc::new(Registry::open(remote.clone()).map_err(|_| HostError::Revoked)?);
        let grants = PersonalUiaGrantStore::from_directory(
            open_dir_at(root.as_fd(), Path::new("grants"))?,
            instance.clone(),
            membership,
        )?
        .with_floor(open_private(&store.join("catalog"))?)?;
        Ok(Self {
            instance_dir: store.join(slot.relative_root(&instance.key)?),
            catalog: PersonalUiaCatalog::open(&store.join("catalog"))?,
            source: Source {
                home: home.to_owned(),
                identity: identity(&directory)?,
                remote,
                profile,
                instance,
                directory: Arc::new(root),
            },
            record: record.clone(),
            member,
            revision,
            expires_at,
            grants,
            listing,
            thread: None,
        })
    }

    /// Whether this is still the same assistant on this host. Reads files
    /// only, so it also runs while a reply is stored.
    pub(super) fn current(&self) -> Result<(), HostError> {
        let (record, instance) = (&self.record, &self.source.instance);
        if !record.is_active()
            || !record.lifecycle.visible_at(instance.coordinator.epoch)
            || record.instance != instance.key
            || record.coordinator_node != instance.coordinator.node
            || record.coordinator_key != instance.coordinator.key_fingerprint
            || self.catalog.read(&record.instance)?.as_ref() != Some(record)
            || !crate::personal_uia_lifecycle::hosted_here(&self.source.home, record)
            || Timestamp::now() >= self.expires_at
        {
            return Err(HostError::Revoked);
        }
        self.source.current()
    }

    /// Whether the owner enables this class now. Settings that cannot be read
    /// enable nothing.
    pub(super) fn allows(&self, class: AssistantChatToolClass) -> bool {
        self.current().is_ok()
            && crate::personal_uia_chat_settings::current(&self.source.directory, &self.record)
                .is_ok_and(|settings| settings.allows_tool(class))
    }

    /// Sessions and new work belong only to an approving device of the owner.
    pub(super) fn owner(&self) -> Result<(), HostError> {
        require_delegate_owner(&self.source.remote, &self.member)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_held_lock_is_no_withdrawn_right() {
        for held in [HostError::Revoked, HostError::Busy("held".into())] {
            let mut asked = 0;
            let answer = settled(|| {
                asked += 1;
                if asked < 3 {
                    Err(held.clone())
                } else {
                    Ok(asked)
                }
            });
            assert_eq!(answer, Ok(3));
        }
    }

    #[test]
    fn a_refusal_that_stays_is_final_and_others_end_at_once() {
        for (error, times) in [
            (HostError::Revoked, GRANT_WAIT.0),
            (HostError::NotFound, 1),
            (HostError::Denied("no".into()), 1),
        ] {
            let mut asked = 0;
            let answer: Result<(), HostError> = settled(|| {
                asked += 1;
                Err(error.clone())
            });
            assert_eq!((answer, asked), (Err(error), times));
        }
        // A readable grant without the right.
        let mut asked = 0;
        let answer: Result<Option<()>, HostError> = settled(|| {
            asked += 1;
            Ok(None)
        });
        assert_eq!((answer, asked), (Ok(None), 1));
    }
}
