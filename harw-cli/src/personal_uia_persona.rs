//! Explicit owner review of instance-local descriptive Persona changes.

mod store;

use std::{fs::File, io::Read, path::Path};

pub(crate) use store::Snapshot;

use harw_runtime::personal_persona::PersonalPersonaOverrides;
use harw_session_host::{HostError, uia_catalog::PersonalUiaRecord};
use harw_types::ContentDigest;
use serde::Deserialize;
use serde_json::{Value, json};

use crate::{personal_uia_grant::Target, personal_uia_memory::installed_persona_base};

const MAX_PATCH_BYTES: usize = 8 * 1024;

pub(crate) fn current(instance: &File, record: &PersonalUiaRecord) -> Result<Snapshot, HostError> {
    store::current(instance, record)
}

pub(crate) fn with_current_snapshot<T>(
    instance: &File,
    record: &PersonalUiaRecord,
    expected: &Snapshot,
    action: impl FnOnce() -> Result<T, HostError>,
) -> Result<T, HostError> {
    store::with_current_snapshot(instance, record, expected, action)
}

/// Bind disclosure to the monotone revision as well as the exact rendered bytes.
/// Legacy approvals describe only revision zero and retain their existing digest.
pub(crate) fn disclosure_digest(revision: u64, projection: ContentDigest) -> ContentDigest {
    if revision == 0 {
        return projection;
    }
    let mut bytes = b"harw.personal-uia.effective-persona-disclosure/v1\0".to_vec();
    bytes.extend_from_slice(&revision.to_be_bytes());
    bytes.extend_from_slice(projection.to_string().as_bytes());
    ContentDigest::of(&bytes)
}

pub(crate) enum Edit {
    Show,
    Change(Changes),
    Restore(u64),
}

/// Missing members leave their current override unchanged. Unknown fields fail.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Changes {
    #[serde(default)]
    name: Field,
    #[serde(default)]
    self_description: Field,
    #[serde(default)]
    communication_style: Field,
}

#[derive(Default, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Field {
    #[default]
    #[serde(skip)]
    Unchanged,
    Inherit,
    Set(String),
}

impl Field {
    fn resolve(self, previous: Option<&str>) -> Option<String> {
        match self {
            Self::Unchanged => previous.map(str::to_owned),
            Self::Inherit => None,
            Self::Set(value) => Some(value),
        }
    }
}

impl Changes {
    fn apply(
        self,
        previous: &PersonalPersonaOverrides,
    ) -> Result<PersonalPersonaOverrides, HostError> {
        PersonalPersonaOverrides::new(
            self.name.resolve(previous.name()),
            self.self_description.resolve(previous.self_description()),
            self.communication_style
                .resolve(previous.communication_style()),
        )
        .map_err(|_| HostError::Protocol("Ungültige beschreibende Persona-Felder.".into()))
    }
}

impl Edit {
    pub(crate) fn read_patch(path: &Path) -> Result<Self, String> {
        let file = File::open(path).map_err(|_| "Persona-Patch konnte nicht gelesen werden.")?;
        let mut bytes = Vec::new();
        file.take((MAX_PATCH_BYTES + 1) as u64)
            .read_to_end(&mut bytes)
            .map_err(|_| "Persona-Patch konnte nicht gelesen werden.")?;
        if bytes.len() > MAX_PATCH_BYTES {
            return Err("Persona-Patch ist zu groß.".into());
        }
        serde_json::from_slice(&bytes)
            .map(Self::Change)
            .map_err(|_| "Persona-Patch enthält unbekannte oder ungültige Felder.".into())
    }
}

pub(crate) fn apply(
    home: &Path,
    target: &Target,
    action: Edit,
    allow_discover_readership: bool,
    confirmation: Option<&str>,
) -> Result<Value, String> {
    target
        .with_current_work_directory(move |directory, record| {
            let (base, _) = installed_persona_base(home, target, record)?;
            let previous = store::current(directory, record)?;
            let current = base
                .with_owner_overrides(&previous.fields)
                .map_err(|_| HostError::Revoked)?;
            let (next_fields, restored) = match action {
                Edit::Show => {
                    return Ok(json!({
                        "state": "current", "instance": record.instance.instance_id,
                        "definition": record.definition, "config_revision": record.config_revision,
                        "persona_revision": previous.revision, "projection": current,
                    }));
                }
                Edit::Change(fields) => (fields.apply(&previous.fields)?, None),
                Edit::Restore(revision) => {
                    if revision >= previous.revision {
                        return Err(HostError::NotFound);
                    }
                    (
                        store::fields_at(directory, record, revision)?,
                        Some(revision),
                    )
                }
            };
            let next = base
                .with_owner_overrides(&next_fields)
                .map_err(|_| HostError::Protocol("Ungültige effektive Persona.".into()))?;
            let name_changes = current.name() != next.name();
            let changed = next_fields != previous.fields || restored.is_some();
            if confirmation.is_some() && name_changes && !allow_discover_readership {
                return Err(HostError::Denied(
                    "Bestätige die Leserschaft des Namens mit --allow-discover-readership.".into(),
                ));
            }
            let token = review_token(
                target,
                record,
                &previous,
                &next_fields,
                restored,
                allow_discover_readership,
            )?;
            let revision = match confirmation {
                Some(used) if used != token.to_string() => return Err(HostError::Revoked),
                Some(_) if changed => {
                    store::append(
                        directory,
                        &target.instance_dir(),
                        record,
                        &previous,
                        next_fields,
                        token,
                        restored,
                    )?
                    .revision
                }
                _ => previous.revision,
            };
            let state = match (confirmation, changed) {
                (None, _) => "preview",
                (Some(_), true) => "stored",
                (Some(_), false) => "unchanged",
            };
            Ok(json!({
                "state": state, "instance": record.instance.instance_id,
                "definition": record.definition, "config_revision": record.config_revision,
                "persona_revision": revision, "previous_persona_revision": previous.revision,
                "restore_source": restored, "name_visible_to_discover": name_changes,
                "previous": current, "proposed": next,
                "confirmation": confirmation.is_none().then_some(token),
            }))
        })
        .map_err(|error| error.to_string())
}

fn review_token(
    target: &Target,
    record: &PersonalUiaRecord,
    previous: &store::Snapshot,
    fields: &PersonalPersonaOverrides,
    restored: Option<u64>,
    allow_discover_readership: bool,
) -> Result<ContentDigest, HostError> {
    let member = target.member();
    let bytes = serde_json::to_vec(&(
        "harw.personal-uia.persona-edit/v1",
        target.profile_name(),
        target.directory_identity()?,
        &member.device,
        &member.node,
        member.key_fingerprint,
        member.issued_revision,
        record,
        previous,
        fields,
        restored,
        allow_discover_readership,
    ))
    .map_err(|_| HostError::Storage("Persona-Bestätigung konnte nicht erzeugt werden.".into()))?;
    Ok(ContentDigest::of(&bytes))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn identical_restored_content_cannot_reuse_an_old_grant() {
        let content = ContentDigest::of(b"the same effective data");
        assert!(disclosure_digest(0, content) == content);
        assert!(disclosure_digest(1, content) != disclosure_digest(2, content));
        assert!(disclosure_digest(2, content) != disclosure_digest(0, content));
    }

    #[test]
    fn only_descriptive_fields_can_change() -> Result<(), Box<dyn std::error::Error>> {
        let original =
            PersonalPersonaOverrides::new(Some("Old".to_owned()), None, Some("direct".to_owned()))?;
        let edit: Changes =
            serde_json::from_str(r#"{"name":{"set":"New"},"communication_style":"inherit"}"#)?;
        let updated = edit.apply(&original)?;
        assert_eq!(updated.name(), Some("New"));
        assert_eq!(updated.communication_style(), None);
        assert!(serde_json::from_str::<Changes>(r#"{"role":{"set":"worker"}}"#).is_err());
        let unsafe_name: Changes = serde_json::from_str(r#"{"name":{"set":"Bad\u202e"}}"#)?;
        assert!(unsafe_name.apply(&original).is_err());
        Ok(())
    }
}
