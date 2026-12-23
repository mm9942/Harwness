//! Data section with accepted lessons from earlier work, for a message that
//! plans or drafts. It needs the owner's standing approval to name the lessons.
//! An older approval names only persona fields and discloses none.

use std::{fs::File, sync::Arc};

use harw_core::{
    state_store::{StateStoreError, StateStoreResult},
    turn_loop::PersonalTurnPurpose,
};
use harw_local_host::personal_uia::PersonalForegroundMessage;
use harw_runtime::{
    PersonalUiaComposer, personal_data::PersonalDataSection,
    personal_recall::processor_route_for_config,
};
use harw_session_host::{
    AssistantAdmission, AssistantTurnTarget, HostConnection, HostError,
    uia_catalog::PersonalUiaRecord,
};
use harw_session_store::{JobStore, SessionStoreError};
use jiff::Timestamp;

use super::{Preparation, Submission};
use crate::{
    personal_uia_grant::open_child,
    personal_uia_memory::{RecallDirectory, StandingPersona},
    personal_uia_persona::{
        Snapshot,
        learning::lessons::{Recalled, approved_fields, recall},
    },
    personal_uia_provision::{STORE, open_private},
    personal_uia_recall::ProcessorRoutePolicy,
    session_serve_remote::{personal_uia::load_profile, remote_state_dir_for_profile},
};

/// An error here would refuse the owner's whole turn, so there is none.
pub(super) fn prepare(
    submission: &Submission,
    composer: &PersonalUiaComposer,
    connection: &Arc<HostConnection>,
    admission: &AssistantAdmission,
    message: &PersonalForegroundMessage,
) -> Option<Preparation> {
    if !uses_lessons(message.purpose) {
        return None;
    }
    let binding = composer.binding();
    let turn = Turn {
        // Without this route the turn cannot carry any data section.
        route: composer.recall_processor_route()?.to_owned(),
        target: AssistantTurnTarget {
            instance: binding.instance.clone(),
            canonical_session: binding.canonical_session.clone(),
            definition: binding.definition.clone(),
            config_revision: binding.config_revision,
            model_route: submission.record.model_route.clone()?,
            expected_head: message.expected_head,
        },
        record: submission.record.clone(),
        directory: submission.recall_directory.clone(),
        processor: Arc::clone(&submission.processor),
        connection: Arc::clone(connection),
        admission: admission.clone(),
        purpose: message.purpose,
    };
    let text = message.text.clone();
    Some(Box::new(move || Ok(turn.open(&text).and_then(section))))
}

fn uses_lessons(purpose: PersonalTurnPurpose) -> bool {
    match purpose {
        PersonalTurnPurpose::Plan | PersonalTurnPurpose::Draft => true,
        PersonalTurnPurpose::Converse
        | PersonalTurnPurpose::Explain
        | PersonalTurnPurpose::ExploreIdea
        | PersonalTurnPurpose::Setup => false,
    }
}

/// One message with everything that binds its approval.
struct Turn {
    record: PersonalUiaRecord,
    directory: RecallDirectory,
    processor: Arc<ProcessorRoutePolicy>,
    connection: Arc<HostConnection>,
    admission: AssistantAdmission,
    target: AssistantTurnTarget,
    /// The processor route to which the composer of this turn is bound.
    route: String,
    purpose: PersonalTurnPurpose,
}

impl Turn {
    /// None without an approval, without a fitting lesson and when anything
    /// cannot be read.
    fn open(self, message: &str) -> Option<Lessons> {
        self.require_route().ok()?;
        let instance = self.instance().ok()?;
        let jobs = self.jobs().ok()?;
        let device = &self.admission.member().device;
        let (approval, recalled) = self
            .with_sender(|| {
                // Without this approval the journal is not even opened.
                let approval = self
                    .directory
                    .with_current_standing(device, |row| self.require_permission(row))?;
                let purpose = self.purpose.into();
                let recalled = recall(&instance, &jobs, &self.record, purpose, message)?;
                Ok((approval, recalled))
            })
            .ok()?;
        let recalled = recalled?;
        // Never the owner's read, which could migrate an older journal.
        let persona = crate::personal_uia_persona::peek(&instance, &self.record).ok()?;
        Some(Lessons {
            turn: self,
            instance,
            jobs,
            persona,
            approval,
            recalled,
        })
    }

    fn with_sender<T>(
        &self,
        effect: impl FnOnce() -> Result<T, HostError>,
    ) -> Result<T, HostError> {
        self.connection.with_current_persistent_uia_send_target(
            &self.admission,
            &self.target,
            effect,
        )
    }

    fn require_permission(&self, row: &StandingPersona) -> Result<(), HostError> {
        let config = self.processor.load()?;
        if row.permits_installed(
            &self.record,
            self.admission.member(),
            &config,
            &self.route,
            self.purpose.into(),
            &approved_fields(),
        ) {
            Ok(())
        } else {
            Err(HostError::Revoked)
        }
    }

    /// The installed configuration must still lead to the approved processor.
    fn require_route(&self) -> Result<(), HostError> {
        let route = &self.target.model_route;
        let config = self.processor.load()?;
        let current = processor_route_for_config(
            &config,
            &route.provider,
            &route.model,
            self.record.config_revision,
        )
        .map_err(|_| HostError::Revoked)?;
        if current == self.route {
            Ok(())
        } else {
            Err(HostError::Revoked)
        }
    }

    /// The private directory of the assistant. A missing one is never created.
    fn instance(&self) -> Result<File, HostError> {
        let home = &self.processor.spec().home;
        let profile = harw_home::active_profile_name(home);
        let remote =
            remote_state_dir_for_profile(home, &profile).map_err(|_| HostError::NotFound)?;
        let remote = open_private(&remote)?;
        let key = &self.record.instance;
        let slot = load_profile(&remote)?
            .slot(key)
            .ok_or(HostError::NotFound)?;
        slot.open_root(&open_child(&remote, STORE)?, key)
    }

    fn jobs(&self) -> Result<JobStore, HostError> {
        let home = &self.processor.spec().home;
        let profile = harw_home::active_profile_name(home);
        let profile = harw_home::profile_dir(home, &profile).map_err(|_| HostError::NotFound)?;
        Ok(JobStore::new(&profile))
    }
}

/// The lessons of one turn with the exact state that permits them.
struct Lessons {
    turn: Turn,
    instance: File,
    jobs: JobStore,
    persona: Snapshot,
    approval: StandingPersona,
    recalled: Recalled,
}

impl Lessons {
    /// Hold the Persona revision and the approval through one effect. The
    /// caller already holds current sender authority.
    fn with_exact(&self, effect: impl FnOnce() -> Result<(), HostError>) -> Result<(), HostError> {
        let turn = &self.turn;
        turn.require_route()?;
        turn.directory.revalidate_standing_persona(
            &turn.record,
            &self.persona,
            &self.approval,
            |row| {
                turn.require_permission(row)?;
                self.recalled
                    .require_current(&self.instance, &self.jobs, &turn.record)?;
                effect()
            },
        )
    }

    fn is_current(&self) -> bool {
        self.turn.with_sender(|| self.with_exact(|| Ok(()))).is_ok()
    }
}

/// A section that is already withdrawn would refuse the turn, so it is left out.
fn section(lessons: Lessons) -> Option<PersonalDataSection> {
    if !lessons.is_current() {
        return None;
    }
    let end = lessons.recalled.valid_until().unwrap_or(Timestamp::MAX);
    let expires_at = lessons.turn.admission.expires_at().min(end);
    let body = lessons.recalled.body().to_owned();
    let lessons = Arc::new(lessons);
    let held = Arc::clone(&lessons);
    Some(PersonalDataSection {
        name: "lessons",
        body,
        current: Arc::new(move || lessons.is_current()),
        // The writer already holds sender admission. This takes only shared
        // locks without waiting, in the order of the persona gate. That gate
        // runs inside and takes the same shared locks again, so neither can
        // block or refuse the other.
        commit: Arc::new(move |append| append_held(|effect| held.with_exact(effect), append)),
        expires_at,
    })
}

/// Append only inside `hold`. A denied check never appends, and a failed append
/// keeps its own error.
fn append_held(
    hold: impl FnOnce(&mut dyn FnMut() -> Result<(), HostError>) -> Result<(), HostError>,
    append: &mut dyn FnMut() -> StateStoreResult<()>,
) -> StateStoreResult<()> {
    let mut appended = Err(reply_denied());
    hold(&mut || {
        appended = append();
        Ok(())
    })
    .map_err(|_| reply_denied())?;
    appended
}

fn reply_denied() -> StateStoreError {
    SessionStoreError::Io(std::io::Error::new(
        std::io::ErrorKind::PermissionDenied,
        "personal lesson disclosure unavailable",
    ))
    .into()
}

#[cfg(test)]
mod tests {
    use std::io::ErrorKind;

    use super::*;

    #[test]
    fn only_planning_and_drafting_use_lessons() {
        for (purpose, used) in [
            (PersonalTurnPurpose::Plan, true),
            (PersonalTurnPurpose::Draft, true),
            (PersonalTurnPurpose::Converse, false),
            (PersonalTurnPurpose::Explain, false),
            (PersonalTurnPurpose::ExploreIdea, false),
            (PersonalTurnPurpose::Setup, false),
        ] {
            assert_eq!(uses_lessons(purpose), used, "{purpose:?}");
        }
    }

    #[test]
    fn a_reply_is_stored_only_while_the_approval_is_held() {
        let kind = |result: StateStoreResult<()>| match result {
            Err(StateStoreError::SessionStore(SessionStoreError::Io(error))) => Some(error.kind()),
            _ => None,
        };
        let mut stored = 0;
        let mut append = || -> StateStoreResult<()> {
            stored += 1;
            Ok(())
        };
        assert!(append_held(|effect| effect(), &mut append).is_ok());
        let denied = append_held(|_| Err(HostError::Revoked), &mut append);
        assert_eq!(kind(denied), Some(ErrorKind::PermissionDenied));
        // A check that skips its effect stored nothing either.
        let skipped = append_held(|_| Ok(()), &mut append);
        assert_eq!(kind(skipped), Some(ErrorKind::PermissionDenied));
        assert_eq!(stored, 1);

        let mut full = || -> StateStoreResult<()> {
            Err(SessionStoreError::Io(ErrorKind::StorageFull.into()).into())
        };
        let failed = append_held(|effect| effect(), &mut full);
        assert_eq!(kind(failed), Some(ErrorKind::StorageFull));
    }
}
