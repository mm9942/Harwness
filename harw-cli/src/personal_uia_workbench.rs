//! Local Owner notebook, deterministic notifications and bounded research.
//!
//! Only host-selected, independently enrolled owners enter this surface. It
//! has no tool registration or model loop. The gateway and manual due pass
//! share admission, recovery, evidence and publication.

mod calendar;
mod commands;
mod diagnosis;
mod jobs;
mod links;
mod planning;
mod research;
mod scheduler;
mod scheduling;
pub(crate) mod setup;
mod store;
mod topics;
mod wake;
mod watches;

use std::{fs::File, num::NonZeroU64, path::Path};

use harw_ops::workbench::agenda::{
    Binding, MAX_WEB_BYTES, MAX_WEB_PER_DAY, Plan, WEB_TIMEOUT_SECS,
};
use harw_protocol::uia::AssistantInstanceRef;
use harw_session_host::{
    HostError,
    membership::VerifiedUserMembership,
    uia_catalog::{PersonalUiaCatalog, PersonalUiaRecord},
    uia_grants::PersonalUiaGrantState,
};
use harw_types::{ContentDigest, DeviceId};
use jiff::Timestamp;
use serde::Serialize;

use crate::{
    cli::GlobalArgs,
    output::Printer,
    personal_uia_cycle::require_local_writer,
    personal_uia_grant::{Target, require_delegate_owner},
};

pub(crate) use commands::NotebookArgs;
#[cfg(test)]
pub(crate) use commands::fixture;
pub(crate) use diagnosis::{
    InvestigationOffer, InvestigationRequest, Investigator, PermittedChecks, Refused, Symptom,
    covers_checks, permitted_checks,
};
#[cfg(test)]
pub(crate) use jobs::reserve_for_restart;
pub(crate) use research::{authorize as authorize_page, check_response as check_page_response};
pub(crate) use scheduler::{RECORDED_AGE, Recorded, RecordedContent, tick, with_recorded};
use store::Session;

enum RejectedChange {
    Conflict,
    Protected,
}

pub(crate) fn run(global: &GlobalArgs, args: NotebookArgs) -> Result<(), String> {
    let home = crate::home::resolve_home(global.home.clone())?;
    if global
        .profile
        .as_deref()
        .is_some_and(|profile| profile != harw_home::active_profile_name(&home))
    {
        return Err("Notizbücher verwenden das vom Gateway ausgewählte Profil.".into());
    }
    let device = DeviceId::try_from_str(&args.device).map_err(|_| "Ungültige Geräte-ID.")?;
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|_| "Lokale Laufzeit nicht verfügbar.")?;
    let target = runtime.block_on(Target::open(&home, &device, Some(&args.instance)))?;
    let value = runtime
        .block_on(commands::execute(&home, &target, args))
        .map_err(|error| error.to_string())?;
    let text = serde_json::to_string_pretty(&value).map_err(|_| "Ausgabe fehlgeschlagen.")?;
    Printer::new(global.output()).value(&text, value)
}

#[derive(Clone, Copy)]
struct Mount<'a> {
    remote: &'a Path,
    instance: &'a AssistantInstanceRef,
}

struct Owner<'a> {
    home: &'a Path,
    dir: &'a File,
    catalog: &'a PersonalUiaCatalog,
    target: &'a Target,
    record: &'a PersonalUiaRecord,
    epoch: NonZeroU64,
    grant: &'a PersonalUiaGrantState,
    scope: ContentDigest,
}

fn notebook_scope(record: &PersonalUiaRecord) -> Result<ContentDigest, HostError> {
    digest(&(
        "harw.personal-uia.notebook.scope/v1",
        &record.instance,
        &record.coordinator_node,
        record.coordinator_key,
        &record.canonical_session,
    ))
}

fn notebook_binding(
    scope: ContentDigest,
    enrollment: u64,
    profile: &str,
    directory: (u64, u64),
    member: &VerifiedUserMembership,
    grant_revision: NonZeroU64,
    expires_at: Timestamp,
) -> Result<Binding, HostError> {
    let digest = digest(&(
        "harw.personal-uia.notebook.owner/v1",
        scope,
        enrollment,
        profile,
        directory,
        &member.device,
        &member.node,
        member.key_fingerprint,
        member.issued_revision,
        grant_revision,
        expires_at,
    ))?;
    Ok(Binding {
        device: member.device.clone(),
        enrollment,
        grant_revision,
        digest,
    })
}

fn standing_approval(
    scope: ContentDigest,
    binding: &Binding,
    plan: &Plan,
) -> Result<ContentDigest, HostError> {
    digest(&(
        "harw.personal-uia.notebook.standing-approval/v1",
        scope,
        binding,
        plan,
        MAX_WEB_BYTES,
        MAX_WEB_PER_DAY,
        WEB_TIMEOUT_SECS,
        "exact-source-no-redirect-no-inference",
    ))
}

impl Owner<'_> {
    fn binding(&self, enrollment: u64) -> Result<Binding, HostError> {
        notebook_binding(
            self.scope,
            enrollment,
            self.target.profile_name(),
            self.target.directory_identity()?,
            self.target.member(),
            self.grant.revision,
            self.grant.expires_at,
        )
    }

    fn enrollment(&self, session: &Session<'_>) -> Result<Binding, HostError> {
        let selected = session
            .state
            .enrolled
            .iter()
            .find(|row| row.device == self.target.member().device)
            .ok_or_else(|| {
                denied("Notizbuch für dieses Owner-Gerät zuerst mit enable freigeben.")
            })?;
        let current = self.binding(selected.enrollment)?;
        if &current != selected {
            return Err(HostError::Revoked);
        }
        Ok(current)
    }

    fn approval(&self, binding: &Binding, plan: &Plan) -> Result<ContentDigest, HostError> {
        standing_approval(self.scope, binding, plan)
    }

    fn require_live(&self, deadline: Timestamp) -> Result<(), HostError> {
        if Timestamp::now() >= deadline.min(self.grant.expires_at)
            || harw_home::active_profile_name(self.home) != self.target.profile_name()
            || !self.record.is_active()
        {
            return Err(HostError::Revoked);
        }
        Ok(())
    }
}

/// Lock order matches the other local Owner operations. No network await
/// takes place inside these guards. A stale gateway mount can never resume
/// a job on a new coordinator, owner directory or enrollment.
fn with_owner<R>(
    home: &Path,
    target: &Target,
    mount: Option<Mount<'_>>,
    operation: impl FnOnce(&Owner<'_>, &mut Session<'_>) -> Result<R, HostError>,
) -> Result<R, HostError> {
    authorized_owner(home, target, mount, |owner| {
        let mut session = Session::open(owner.dir, owner.scope)?;
        operation(owner, &mut session)
    })
}

/// Read effective access for the local capability inventory. No lock,
/// key, notebook or enrollment is created by a status request.
pub(crate) fn enabled_for(home: &Path, target: &Target) -> Result<bool, HostError> {
    authorized_owner(home, target, None, |owner| {
        let Some(session) = Session::existing(owner.dir, owner.scope)? else {
            return Ok(false);
        };
        match owner.enrollment(&session) {
            Ok(_) => Ok(true),
            Err(HostError::Denied(_) | HostError::Revoked) => Ok(false),
            Err(error) => Err(error),
        }
    })
}

fn authorized_owner<R>(
    home: &Path,
    target: &Target,
    mount: Option<Mount<'_>>,
    operation: impl FnOnce(&Owner<'_>) -> Result<R, HostError>,
) -> Result<R, HostError> {
    target.with_current_work_directory_at_live_epoch(|dir, catalog, record, epoch| {
        if !record.is_active()
            || mount.is_some_and(|expected| {
                target.remote_dir() != expected.remote
                    || record.instance != expected.instance.key
                    || record.coordinator_node != expected.instance.coordinator.node
                    || record.coordinator_key != expected.instance.coordinator.key_fingerprint
                    || epoch != expected.instance.coordinator.epoch
            })
        {
            return Err(HostError::Revoked);
        }
        require_local_writer(target)?;
        require_delegate_owner(target.remote_dir(), target.member())?;
        let grant = target.current_send_grant()?;
        target.with_current_work_grant(epoch, grant.revision, grant.expires_at, || {
            // Stable through a gateway restart or model switch. The exact
            // epoch, active lifecycle and grant are checked at each effect.
            let scope = notebook_scope(record)?;
            let owner = Owner {
                home,
                dir,
                catalog,
                target,
                record,
                epoch,
                grant: &grant,
                scope,
            };
            owner.require_live(grant.expires_at)?;
            let output = operation(&owner)?;
            owner.require_live(grant.expires_at)?;
            Ok(output)
        })
    })
}

fn digest(value: &impl Serialize) -> Result<ContentDigest, HostError> {
    let bytes = serde_json::to_vec(value).map_err(|_| unavailable())?;
    Ok(ContentDigest::of(&bytes))
}

fn denied(message: &str) -> HostError {
    HostError::Denied(message.to_owned())
}

fn unavailable() -> HostError {
    HostError::Storage("Das Notizbuch oder sein geprüfter Arbeitsbeleg ist nicht verfügbar.".into())
}

/// A handoff carries the operator-approved minimum summary only. The local
/// receipt is an opaque reference and cannot be redeemed for access.
pub(crate) fn setup_summary(source: ContentDigest) -> String {
    format!(
        "Die lokale Ersteinrichtung wurde geprüft. Speicher im lokalen Profil. Anbieter und Verbindung separat prüfen.\nBeleg {source}"
    )
}

fn setup_content(source: ContentDigest) -> harw_knowledge::workbench::assistant::NoteContent {
    harw_knowledge::workbench::assistant::NoteContent {
        title: Some("Lokale Einrichtung".to_owned()),
        text: setup_summary(source),
        tags: vec!["setup".into(), "shared-status".into()],
        checklist: Vec::new(),
    }
}

/// Anchor the second approval to the existing enrollment, owner, epoch and
/// record revision. Returning from a successful write requires reading the
/// exact note back through custody. Replays never revive a deleted note.
pub(crate) fn setup_handoff(
    home: &Path,
    target: &Target,
    transfer: impl Into<setup::Transfer>,
    approval: Option<(ContentDigest, Timestamp)>,
    current: impl Fn() -> bool,
) -> Result<ContentDigest, HostError> {
    use harw_knowledge::workbench::assistant::{Author, NoteChange};
    let transfer = transfer.into();
    let source = transfer.0;
    let id =
        harw_types::WorkId::try_from_str(&format!("setup-{source}")).map_err(|_| unavailable())?;
    let content = setup_content(source);
    let proof = authorized_owner(home, target, None, |owner| {
        let mut session = Session::existing(owner.dir, owner.scope)?.ok_or(HostError::Revoked)?;
        let binding = owner.enrollment(&session)?;
        let proof = digest(&(
            "harw.personal-uia.setup-handoff/v1",
            &binding,
            owner.record,
            owner.epoch,
            &id,
            &content,
        ))?;
        let (proof, pending) = transfer.approval(proof, owner, &binding)?;
        let Some((expected, until)) = approval else {
            return Ok(proof);
        };
        let until = transfer
            .1
            .as_ref()
            .map_or(until, |item| until.min(item.expires_at()));
        owner.require_live(until)?;
        if expected != proof || !current() {
            return Err(HostError::Revoked);
        }
        let receipt = session
            .state
            .notes
            .apply(
                &id,
                0,
                NoteChange::Create {
                    author: Author::Setup { receipt: source },
                    content: content.clone(),
                },
                Timestamp::now(),
            )
            .map_err(|_| unavailable())?;
        // A fresh transfer may add a separately approved comparison to
        // the latest immutable note. It cannot revive a previous handoff.
        if (pending.is_some() || transfer.2)
            && setup::latest(&session.state).map(|(_, id)| id) != Some(source)
        {
            return Err(HostError::Revoked);
        }
        let share = transfer.2 && !session.state.setup_steps.contains(&binding.digest);
        if !receipt.replay
            || share
            || (pending.is_some() && pending != session.state.setup_proposal)
        {
            // A replay that only adds the share keeps an existing proposal.
            if !receipt.replay || pending.is_some() {
                session.state.setup_proposal = pending;
            }
            if share {
                session.state.setup_steps.push(binding.digest);
            }
            owner.require_live(until)?;
            if !current() {
                return Err(HostError::Revoked);
            }
            session.save_guarded(until.min(owner.grant.expires_at), None, &current)?;
        }
        Ok(proof)
    })?;
    if let Some((_, until)) = approval {
        verify_setup_handoff(home, target, transfer, proof, until)?;
        if !current() {
            return Err(HostError::Revoked);
        }
    }
    Ok(proof)
}

/// Read-only reconciliation after a process exited between the notebook
/// commit and recording the local receipt. Never recreate a missing note.
pub(crate) fn verify_setup_handoff(
    home: &Path,
    target: &Target,
    transfer: impl Into<setup::Transfer>,
    proof: ContentDigest,
    until: Timestamp,
) -> Result<(), HostError> {
    use harw_knowledge::workbench::assistant::Author;

    let transfer = transfer.into();
    let source = transfer.0;
    authorized_owner(home, target, None, |owner| {
        owner.require_live(until)?;
        let session = Session::existing(owner.dir, owner.scope)?.ok_or(HostError::Revoked)?;
        let binding = owner.enrollment(&session)?;
        let id = harw_types::WorkId::try_from_str(&format!("setup-{source}"))
            .map_err(|_| unavailable())?;
        let content = setup_content(source);
        let readback = digest(&(
            "harw.personal-uia.setup-handoff/v1",
            &binding,
            owner.record,
            owner.epoch,
            &id,
            &content,
        ))?;
        let (readback, pending) = transfer.approval(readback, owner, &binding)?;
        let note = session.state.notes.get(&id).ok_or(HostError::Revoked)?;
        if readback != proof
            || (pending.is_some() && pending != session.state.setup_proposal)
            || (transfer.2 && !session.state.setup_steps.contains(&binding.digest))
            || note.current.revision != 1
            || note.current.content.as_ref() != Some(&content)
            || note.current.author != (Author::Setup { receipt: source })
        {
            return Err(HostError::Revoked);
        }
        owner.require_live(until)
    })
}
