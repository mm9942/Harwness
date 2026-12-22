//! Resolve exactly one selected source, its active Persona and their current
//! processing destination. Never hold these locks across a provider call.

use std::{fs::File, path::Path, sync::Arc};

use harw_runtime::{
    personal_persona::PersonalPersonaOverrides, personal_recall::processor_route_for_config,
};
use harw_session_host::{HostError, uia_catalog::PersonalUiaRecord};
use harw_types::{ContentDigest, PermissionTier};
use jiff::Timestamp;

use super::{
    digest, owner,
    policy::{Authorization, Topic},
};
use crate::{
    personal_uia_cycle::require_local_writer,
    personal_uia_grant::{Target, active_device},
    personal_uia_memory::{
        PERSONA_DISCLOSURE_SLOT, RecallDirectory, installed_persona_base, with_outreach_fact,
    },
    personal_uia_persona::{current, disclosure_digest, with_current_snapshot},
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

pub(super) fn catalog_digest(record: &PersonalUiaRecord) -> Result<ContentDigest, HostError> {
    digest(&("harw.personal-uia.outreach-catalog/v1", record))
}
