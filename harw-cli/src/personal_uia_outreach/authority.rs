//! Resolve exactly one selected source, its active Persona and their current
//! processing destination. Never hold these locks across a provider call.
//! An optional security message has its own guard, without model or Persona.

use std::{fs::File, num::NonZeroU64, path::Path, sync::Arc};

use harw_protocol::uia::AssistantBackgroundMode;
use harw_runtime::{
    personal_persona::PersonalPersonaOverrides, personal_recall::processor_route_for_config,
};
use harw_session_host::{
    HostError, SessionHost,
    uia_catalog::{PersonalUiaCatalog, PersonalUiaRecord},
    uia_grants::PersonalUiaGrantState,
};
use harw_types::{ContentDigest, PermissionTier};
use jiff::Timestamp;

use super::{
    digest, owner,
    policy::{Authorization, Basis, Outbox, Topic},
    storage,
};
use crate::{
    personal_uia_cycle::require_local_writer,
    personal_uia_grant::{Target, active_device},
    personal_uia_lifecycle::hosted_here,
    personal_uia_memory::{
        OutreachFact, PERSONA_DISCLOSURE_SLOT, RecallDirectory, installed_persona_base,
        outreach_fact_stands, with_outreach_fact,
    },
    personal_uia_persona::{current, disclosure_digest, with_current_snapshot},
    personal_uia_policy,
    personal_uia_workbench::setup::{Source, identity},
};

pub(super) fn require_owner(target: &Target) -> Result<(), HostError> {
    if active_device(target.remote_dir(), target.member())?.tier != PermissionTier::Owner {
        return Err(HostError::Denied(
            "Die Kontaktregel erfordert ein aktives Owner-Gerät.".into(),
        ));
    }
    require_local_writer(target)
}

pub(super) struct Evidence<'a> {
    pub authorization: Authorization,
    pub persona: &'a PersonalPersonaOverrides,
    pub text: &'a str,
}

/// The target operation already holds membership, the stable coordinator epoch
/// and exact catalog. The memory authority holds the live read/send grant and
/// selected space through the nested Persona and contact policy guards.
pub(super) fn with_evidence<T>(
    home: &Path,
    target: &Target,
    directory: &File,
    record: &PersonalUiaRecord,
    topic: &Topic,
    effect: impl FnOnce(Evidence<'_>) -> Result<T, HostError>,
) -> Result<T, HostError> {
    require_owner(target)?;
    if !topic.valid()
        || !record.is_active()
        || record != target.record()
        || harw_home::active_profile_name(home) != target.profile_name()
    {
        return Err(HostError::Revoked);
    }
    let member = target.member();
    let route = record.model_route.as_ref().ok_or(HostError::Revoked)?;
    let (base, config) = installed_persona_base(home, target, record)?;
    let processor = processor_route_for_config(
        &config,
        &route.provider,
        &route.model,
        record.config_revision,
    )
    .map_err(|_| HostError::Revoked)?;
    let persona = current(directory, record)?;
    let projection = base
        .with_owner_overrides(&persona.fields)
        .map_err(|_| HostError::Revoked)?;
    if projection.fields().initiative == Some(harw_agent_dsl::persona::Initiative::Reactive) {
        return Err(HostError::Denied(
            "Die aktive Persona ist auf Antworten beschränkt.".into(),
        ));
    }
    let persona_digest = projection.digest().map_err(|_| HostError::Revoked)?;
    let disclosed = disclosure_digest(persona.revision, persona_digest);
    let disclosures = RecallDirectory::new(target.instance_dir(), Arc::new(directory.try_clone()?));
    with_outreach_fact(
        home,
        target,
        directory,
        record,
        &topic.space,
        &topic.fact,
        |text,
         fact_revision,
         fact_digest,
         fact_expiry,
         fact_grant_revision,
         authorized_processor| {
            if authorized_processor != processor {
                return Err(HostError::Revoked);
            }
            let send = target.current_send_grant()?;
            with_current_snapshot(directory, record, &persona, || {
                let mut output = None;
                disclosures.with_current_disclosure(
                    &member.device,
                    PERSONA_DISCLOSURE_SLOT,
                    |grant| {
                        if grant.fact_digest != disclosed
                            || !grant.permits(
                                record,
                                member,
                                send.revision,
                                send.expires_at,
                                &processor,
                                Timestamp::now(),
                            )
                            || text.trim().is_empty()
                            || text.len() > 4096
                            || harw_home::active_profile_name(home) != target.profile_name()
                        {
                            return Err(HostError::Revoked);
                        }
                        let expires_at = grant.expires_at.min(send.expires_at).min(fact_expiry);
                        if Timestamp::now() >= expires_at {
                            return Err(HostError::Revoked);
                        }
                        let authorization = Authorization {
                            topic: topic.clone(),
                            device: member.device.clone(),
                            owner: owner(record, member)?,
                            instance: digest(&record.instance)?,
                            send_revision: send.revision,
                            send_expires_at: send.expires_at,
                            catalog: catalog_digest(record)?,
                            definition_revision: record.definition.revision,
                            config_revision: record.config_revision,
                            processor,
                            persona_revision: persona.revision,
                            persona_digest,
                            persona_grant_revision: grant.revision,
                            fact_revision,
                            fact_digest,
                            fact_grant_revision,
                            expires_at,
                        };
                        output = Some(effect(Evidence {
                            authorization,
                            persona: &persona.fields,
                            text,
                        })?);
                        Ok(())
                    },
                )?;
                output.ok_or(HostError::Revoked)
            })
        },
    )
}

/// The end of the rights to the second topic of a connection, None for every
/// other reason. The caller is inside [`with_evidence`] and so already holds
/// the send grant.
pub(super) fn partner_stands(
    home: &Path,
    target: &Target,
    directory: &File,
    record: &PersonalUiaRecord,
    authorization: &Authorization,
    basis: &Basis,
) -> Result<Option<Timestamp>, HostError> {
    let Basis::Connection {
        other,
        fact_revision,
        fact_digest,
        fact_grant_revision,
    } = basis
    else {
        return Ok(None);
    };
    outreach_fact_stands(
        home,
        target.remote_dir(),
        directory,
        record,
        target.member(),
        (authorization.send_revision, authorization.send_expires_at),
        &OutreachFact {
            space: &other.space,
            fact: &other.fact,
            revision: *fact_revision,
            digest: *fact_digest,
            grant_revision: *fact_grant_revision,
            processor: &authorization.processor,
        },
    )
    .map(Some)
}

/// What one optional security message may use while every guard is held.
pub(super) struct SecurityWriter<'a> {
    pub dir: &'a File,
    pub catalog: &'a PersonalUiaCatalog,
    pub record: &'a PersonalUiaRecord,
    pub epoch: NonZeroU64,
    pub grant: PersonalUiaGrantState,
}

/// Hold the exact Owner device, instance, epoch, catalog and send grant for one
/// security message. None while the owner paused contact or background work.
/// The switch for conversational openings does not count here.
pub(super) fn with_security_writer<T>(
    host: &SessionHost,
    source: &Source,
    target: &Target,
    effect: impl FnOnce(&SecurityWriter<'_>) -> Result<T, HostError>,
) -> Result<Option<T>, HostError> {
    let Source {
        home,
        remote,
        instance,
        directory,
        ..
    } = source;
    target.with_current_work_directory_at_live_epoch(|dir, catalog, record, epoch| {
        if target.remote_dir() != remote.as_path()
            || target.directory_identity()? != source.identity
            || epoch != instance.coordinator.epoch
            || !host.admits_owner_epoch(epoch)
            || record.instance != instance.key
            || record.coordinator_node != instance.coordinator.node
            || record.coordinator_key != instance.coordinator.key_fingerprint
            || !record.is_active()
            || !record.lifecycle.visible_at(epoch)
            || !hosted_here(home, record)
            || harw_home::active_profile_name(home) != target.profile_name()
            || identity(dir)? != identity(directory)?
        {
            return Err(HostError::Revoked);
        }
        require_owner(target)?;
        // An unreadable pause is an error, so nothing is sent.
        if !personal_uia_policy::current(catalog, record).runs(AssistantBackgroundMode::Observe)
            || storage::read::<Outbox>(dir, &record.instance)?.paused(Timestamp::now())
        {
            return Ok(None);
        }
        let grant = target.current_send_grant()?;
        let (revision, expires_at) = (grant.revision, grant.expires_at);
        let writer = SecurityWriter {
            dir,
            catalog,
            record,
            epoch,
            grant,
        };
        target
            .with_current_work_grant(epoch, revision, expires_at, || effect(&writer))
            .map(Some)
    })
}

pub(super) fn catalog_digest(record: &PersonalUiaRecord) -> Result<ContentDigest, HostError> {
    digest(&("harw.personal-uia.outreach-catalog/v1", record))
}
