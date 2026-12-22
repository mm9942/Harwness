//! Read-only pages over the committed journal. A row explains one stored
//! revision; it carries no authority to restore it.

use std::{
    collections::{BTreeMap, BTreeSet},
    num::NonZeroU64,
};

use harw_config::UiLanguage;
use harw_protocol::uia::{AssistantInstanceId, DefinitionRef};
use harw_runtime::personal_persona::{
    PreferenceField, PreferenceScope, PreferenceValue, ScopedPreference,
};
use harw_tui::i18n::{tr_args_for, tr_for};
use serde_json::{Map, Value, json};

use super::*;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(in crate::personal_uia_persona) enum Source {
    Installed,
    OwnerEdit,
    Import,
    Learned,
    /// `learning forget`. An entry without a recorded source can also be an
    /// `inherit` edit of a field that only had a learned value.
    LearnedRemoved,
    Restore,
    /// An older entry that recorded no source and whose differences do not
    /// tell it.
    Unknown,
}

/// An absent value is inherited from the installed definition.
#[derive(Serialize)]
struct Change {
    field: String,
    previous: Option<Value>,
    current: Option<Value>,
}

#[derive(Serialize)]
pub(in crate::personal_uia_persona) struct LearnedChange {
    pub(in crate::personal_uia_persona) field: PreferenceField,
    pub(in crate::personal_uia_persona) scope: PreferenceScope,
    pub(in crate::personal_uia_persona) previous: Option<PreferenceValue>,
    pub(in crate::personal_uia_persona) current: Option<PreferenceValue>,
}

#[derive(Serialize)]
pub(in crate::personal_uia_persona) struct Entry {
    pub(in crate::personal_uia_persona) revision: u64,
    pub(in crate::personal_uia_persona) source: Source,
    pub(in crate::personal_uia_persona) restored_revision: Option<u64>,
    /// Absent when the journal holds no time for this revision.
    pub(in crate::personal_uia_persona) recorded_at: Option<Timestamp>,
    pub(in crate::personal_uia_persona) receipt: Option<ContentDigest>,
    changes: Vec<Change>,
    pub(in crate::personal_uia_persona) learned_changes: Vec<LearnedChange>,
    /// The learned value was removed later and is never reconstructed here.
    pub(in crate::personal_uia_persona) learned_value_forgotten: bool,
}

#[derive(Serialize)]
pub(crate) struct Page {
    state: &'static str,
    instance: AssistantInstanceId,
    definition: DefinitionRef,
    config_revision: NonZeroU64,
    persona_revision: u64,
    revisions: Vec<Entry>,
    next_before: Option<u64>,
}

/// The few fields of a check that explain a learned revision.
#[derive(Deserialize)]
struct LearnedCheck {
    id: ContentDigest,
    before: u64,
    after: u64,
    checked_at: Timestamp,
}

#[derive(Deserialize)]
struct LearningView {
    checks: Vec<LearnedCheck>,
}

pub(in crate::personal_uia_persona) fn page(
    instance: &File,
    record: &PersonalUiaRecord,
    before: Option<u64>,
    limit: usize,
) -> Result<Page, HostError> {
    let ledger = load(instance, record)?;
    let (revisions, next_before) = entries(&ledger, before, limit)?;
    Ok(Page {
        state: "history",
        instance: record.instance.instance_id.clone(),
        definition: record.definition.clone(),
        config_revision: record.config_revision,
        persona_revision: ledger.revision(),
        revisions,
        next_before,
    })
}

/// Newest first and strictly older than `before`. Revision zero is the
/// installed definition and remains a valid restore target.
pub(in crate::personal_uia_persona) fn entries(
    ledger: &Ledger,
    before: Option<u64>,
    limit: usize,
) -> Result<(Vec<Entry>, Option<u64>), HostError> {
    let head = ledger.revision() + 1;
    let end = before.map_or(head, |before| before.min(head));
    let applied = applied_checks(ledger)?;
    let rows = (0..end)
        .rev()
        .take(limit)
        .map(|revision| entry(ledger, &applied, revision))
        .collect::<Result<Vec<_>, _>>()?;
    let next_before = rows
        .last()
        .map(|row| row.revision)
        .filter(|revision| *revision > 0);
    Ok((rows, next_before))
}

/// Applied checks by the revision they created. Receipts for checks without a
/// field change do not belong to a Persona revision.
fn applied_checks(ledger: &Ledger) -> Result<BTreeMap<u64, LearnedCheck>, HostError> {
    let view: LearningView = serde_json::to_value(&ledger.learning)
        .and_then(serde_json::from_value)
        .map_err(|_| unavailable())?;
    Ok(view
        .checks
        .into_iter()
        .filter(|check| check.after > check.before)
        .map(|check| (check.after, check))
        .collect())
}

fn entry(
    ledger: &Ledger,
    applied: &BTreeMap<u64, LearnedCheck>,
    revision: u64,
) -> Result<Entry, HostError> {
    let Some(predecessor) = revision.checked_sub(1) else {
        return Ok(Entry {
            revision,
            source: Source::Installed,
            restored_revision: None,
            recorded_at: None,
            receipt: None,
            changes: Vec::new(),
            learned_changes: Vec::new(),
            learned_value_forgotten: false,
        });
    };
    let stored = usize::try_from(predecessor)
        .ok()
        .and_then(|index| ledger.entries.get(index))
        .ok_or_else(unavailable)?;
    let previous = ledger.fields_at(predecessor).ok_or_else(unavailable)?;
    let current = ledger.fields_at(revision).ok_or_else(unavailable)?;
    let mut changes = owner_changes(&previous, &current)?;
    // The wish is not part of the Persona fields but of the same revision.
    let (old_wish, new_wish) = (
        ledger.anniversary_at(predecessor),
        ledger.anniversary_at(revision),
    );
    if old_wish != new_wish {
        changes.push(Change {
            field: "anniversary".to_owned(),
            previous: old_wish.map(|wish| json!(wish)),
            current: new_wish.map(|wish| json!(wish)),
        });
    }
    let learned_changes = learned_changes(&previous, &current);
    let check = applied.get(&revision);
    let source = match stored.source {
        _ if stored.restored_revision.is_some() => Source::Restore,
        Some(Recorded::OwnerEdit) => Source::OwnerEdit,
        Some(Recorded::Import) => Source::Import,
        Some(Recorded::Learned) => Source::Learned,
        Some(Recorded::LearnedRemoved) => Source::LearnedRemoved,
        None if check.is_some() => Source::Learned,
        None if !changes.is_empty() => Source::OwnerEdit,
        None if !learned_changes.is_empty()
            && learned_changes.iter().all(|row| row.current.is_none()) =>
        {
            Source::LearnedRemoved
        }
        None => Source::Unknown,
    };
    Ok(Entry {
        revision,
        source,
        restored_revision: stored.restored_revision,
        recorded_at: stored.recorded_at.or(check.map(|check| check.checked_at)),
        receipt: Some(stored.receipt),
        changes,
        learned_changes,
        learned_value_forgotten: source == Source::Learned
            && check.is_some_and(|check| {
                current
                    .preferences()
                    .iter()
                    .all(|row| row.source != check.id)
            }),
    })
}

fn owner_changes(
    previous: &PersonalPersonaOverrides,
    current: &PersonalPersonaOverrides,
) -> Result<Vec<Change>, HostError> {
    let previous = owner_values(previous)?;
    let current = owner_values(current)?;
    let fields: BTreeSet<_> = previous.keys().chain(current.keys()).collect();
    Ok(fields
        .into_iter()
        .filter(|field| previous.get(*field) != current.get(*field))
        .map(|field| Change {
            field: field.clone(),
            previous: previous.get(field).cloned(),
            current: current.get(field).cloned(),
        })
        .collect())
}

/// Inherited fields are absent, so an explicit empty list stays visible.
fn owner_values(fields: &PersonalPersonaOverrides) -> Result<Map<String, Value>, HostError> {
    match serde_json::to_value(fields.owner()) {
        Ok(Value::Object(values)) => Ok(values),
        _ => Err(unavailable()),
    }
}

/// Same value with new evidence is no difference.
pub(in crate::personal_uia_persona) fn learned_changes(
    previous: &PersonalPersonaOverrides,
    current: &PersonalPersonaOverrides,
) -> Vec<LearnedChange> {
    let previous = learned_values(previous);
    let current = learned_values(current);
    let slots: BTreeSet<_> = previous.keys().chain(current.keys()).copied().collect();
    slots
        .into_iter()
        .map(|slot| LearnedChange {
            field: slot.1,
            scope: slot.0,
            previous: previous.get(&slot).map(|row| row.value),
            current: current.get(&slot).map(|row| row.value),
        })
        .filter(|row| row.previous != row.current)
        .collect()
}

fn learned_values(
    fields: &PersonalPersonaOverrides,
) -> BTreeMap<(PreferenceScope, PreferenceField), ScopedPreference> {
    fields
        .preferences()
        .iter()
        .map(|row| ((row.scope, row.value.field()), *row))
        .collect()
}

impl Page {
    pub(crate) fn text(&self, language: UiLanguage) -> String {
        let mut lines = vec![tr_args_for(
            language,
            "personal.persona_history_title",
            "Persona history for {instance}, current revision {revision}",
            &[
                ("instance", self.instance.as_str()),
                ("revision", &self.persona_revision.to_string()),
            ],
        )];
        for entry in &self.revisions {
            entry.text(language, &mut lines);
        }
        if let Some(before) = self.next_before {
            lines.push(tr_args_for(
                language,
                "personal.persona_history_older",
                "For older revisions, use --before {revision}",
                &[("revision", &before.to_string())],
            ));
        }
        lines.join("\n")
    }
}

impl Entry {
    fn text(&self, language: UiLanguage, lines: &mut Vec<String>) {
        lines.push(self.source_text(language));
        if self.source == Source::Installed {
            return;
        }
        let time = match self.recorded_at {
            Some(time) => tr_args_for(
                language,
                "personal.persona_history_time",
                "Time: {time}",
                &[("time", &time.to_string())],
            ),
            None => tr_for(
                language,
                "personal.persona_history_time_unknown",
                "Time: not recorded",
            )
            .to_owned(),
        };
        lines.push(format!("  {time}"));
        if let Some(receipt) = self.receipt {
            let receipt = tr_args_for(
                language,
                "personal.persona_history_receipt",
                "Receipt: {receipt}",
                &[("receipt", &receipt.to_string())],
            );
            lines.push(format!("  {receipt}"));
        }
        let inherited = tr_for(language, "personal.persona_history_inherited", "inherited");
        for change in &self.changes {
            lines.push(format!(
                "  {}: {} → {}",
                change.field,
                shown(change.previous.as_ref(), inherited),
                shown(change.current.as_ref(), inherited),
            ));
        }
        let not_set = tr_for(language, "personal.persona_history_not_set", "not set");
        for change in &self.learned_changes {
            lines.push(format!(
                "  {} [{}]: {} → {}",
                json!(change.field).as_str().unwrap_or_default(),
                json!(change.scope).as_str().unwrap_or_default(),
                shown(change.previous.map(|value| json!(value)).as_ref(), not_set),
                shown(change.current.map(|value| json!(value)).as_ref(), not_set),
            ));
        }
        if self.changes.is_empty() && self.learned_changes.is_empty() {
            let unchanged = tr_for(
                language,
                "personal.persona_history_unchanged",
                "No stored field differences",
            );
            lines.push(format!("  {unchanged}"));
        }
        if self.learned_value_forgotten {
            let forgotten = tr_for(
                language,
                "personal.persona_history_forgotten",
                "The learned value was removed and is no longer stored",
            );
            lines.push(format!("  {forgotten}"));
        }
    }

    fn source_text(&self, language: UiLanguage) -> String {
        let (key, english) = match self.source {
            Source::Installed => (
                "personal.persona_history_installed",
                "Revision {revision}: installed definition",
            ),
            Source::OwnerEdit => (
                "personal.persona_history_owner_edit",
                "Revision {revision}: owner edit",
            ),
            Source::Import => (
                "personal.persona_history_import",
                "Revision {revision}: import",
            ),
            Source::Learned => (
                "personal.persona_history_learned",
                "Revision {revision}: learned preference",
            ),
            Source::LearnedRemoved => (
                "personal.persona_history_learned_removed",
                "Revision {revision}: learned preference removed",
            ),
            Source::Restore => (
                "personal.persona_history_restore",
                "Revision {revision}: restored from revision {source}",
            ),
            Source::Unknown => (
                "personal.persona_history_unknown",
                "Revision {revision}: source not recorded",
            ),
        };
        let revision = self.revision.to_string();
        let restored = self.restored_revision.map(|source| source.to_string());
        let mut args = vec![("revision", revision.as_str())];
        if let Some(restored) = &restored {
            args.push(("source", restored));
        }
        tr_args_for(language, key, english, &args)
    }
}

/// Compact JSON keeps text, lists and empty values distinguishable.
fn shown(value: Option<&Value>, absent: &str) -> String {
    value.map_or_else(|| absent.to_owned(), Value::to_string)
}
