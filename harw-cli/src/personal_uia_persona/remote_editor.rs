//! The persona editor for owner devices. Reading needs the device grant.
//! Preview and commit also need the release that the owner gives on the
//! coordinator, see [`release`]. Every value comes from the stored history and
//! the installed definition, and every commit repeats the reviewed preview.

mod release;
#[cfg(test)]
mod tests;

use std::{collections::HashMap, num::NonZeroU64, path::PathBuf, sync::Arc, time::Instant};

use harw_agent_dsl::persona::LearnedField;
use harw_protocol::{
    PortError,
    channel::MAX_ASSISTANT_REVIEW_MESSAGE_BYTES,
    uia::{
        ASSISTANT_PERSONA_HISTORY_PAGE, ASSISTANT_REVIEW_SECS, AssistantInstanceRef,
        AssistantLearnedField, AssistantLearnedValue, AssistantLearningScope,
        AssistantLearningSlot, AssistantPersonaChange, AssistantPersonaDifference,
        AssistantPersonaEditorAction as Action, AssistantPersonaEditorReply as Reply,
        AssistantPersonaEditorRequest as Request, AssistantPersonaEditorResult as Outcome,
        AssistantPersonaFieldRow, AssistantPersonaHistoryRow, AssistantPersonaLearnedDifference,
        AssistantPersonaOrigin, AssistantPersonaRefusal, AssistantPersonaSource,
        AssistantPersonaValue,
    },
};
use harw_runtime::personal_persona::PreferenceValue;
use harw_session_host::{
    AssistantAdmission, AssistantNotebookWitness, AssistantPersonaEditorProvider, SessionHost,
    membership::VerifiedUserMembership,
};
use jiff::SignedDuration;
use serde::Serialize;
use subtle::ConstantTimeEq as _;
use zeroize::Zeroizing;

use super::{
    store::{
        Committed, RequestMark, Transition,
        history::{LearnedChange, Source as Origin, entries, learned_changes},
    },
    *,
};
use crate::{
    personal_uia_grant::{require_delegate_owner, require_permanent_owner},
    personal_uia_memory::installed_profile_base,
    personal_uia_workbench::setup::{Source, identity},
};
pub(crate) use release::{Access, manage};

/// The carrier also needs room for its own envelope.
const MAX_REPLY_BYTES: usize = MAX_ASSISTANT_REVIEW_MESSAGE_BYTES - 4096;

type Projection = (Reply, Box<dyn AssistantNotebookWitness>);

fn digest(value: &impl Serialize) -> Result<ContentDigest, HostError> {
    serde_json::to_vec(value)
        .map(|bytes| ContentDigest::of(&bytes))
        .map_err(|_| HostError::Revoked)
}

struct Fleet {
    sources: HashMap<AssistantInstanceRef, (Source, PathBuf)>,
    /// Only for reviews. A restart ends every open review.
    key: Zeroizing<[u8; 32]>,
}

/// Install the editor for the mounted instances.
pub(crate) fn install(
    host: &SessionHost,
    home: &Path,
    remote: &Path,
    pinned: &File,
    profile: &str,
    instances: impl Iterator<Item = (AssistantInstanceRef, Arc<File>, PathBuf)>,
) -> Result<(), HostError> {
    let identity = identity(pinned)?;
    let mut sources = HashMap::new();
    for (instance, directory, path) in instances {
        let source = Source {
            home: home.to_owned(),
            remote: remote.to_owned(),
            profile: profile.to_owned(),
            identity,
            instance: instance.clone(),
            directory,
        };
        if sources.insert(instance, (source, path)).is_some() {
            return Err(HostError::Revoked);
        }
    }
    let mut key = Zeroizing::new([0; 32]);
    getrandom::fill(&mut key[..]).map_err(|_| HostError::Revoked)?;
    host.install_persistent_uia_persona_editor(Arc::new(Fleet { sources, key }))
}

impl AssistantPersonaEditorProvider for Fleet {
    fn execute(
        &self,
        admission: &AssistantAdmission,
        record: &PersonalUiaRecord,
        request: &Request,
        attached: &dyn Fn() -> bool,
    ) -> Result<Projection, HostError> {
        let (source, path) = self
            .sources
            .get(admission.instance())
            .ok_or(HostError::NotFound)?;
        let visit = Visit {
            source: source.clone(),
            record: record.clone(),
            member: admission.member().clone(),
            revision: admission.grant_revision(),
            expires_at: admission.expires_at(),
        };
        visit.execute(path, &self.key, request, attached)
    }
}

/// One device with its exact grant on one mounted instance.
struct Visit {
    source: Source,
    record: PersonalUiaRecord,
    member: VerifiedUserMembership,
    revision: NonZeroU64,
    expires_at: Timestamp,
}

impl Visit {
    fn current(&self) -> Result<(), HostError> {
        let source = &self.source;
        let instance = &source.instance;
        if !self.record.is_active()
            || !self.record.lifecycle.visible_at(instance.coordinator.epoch)
            || self.record.instance != instance.key
            || self.record.coordinator_node != instance.coordinator.node
            || self.record.coordinator_key != instance.coordinator.key_fingerprint
            || !crate::personal_uia_lifecycle::hosted_here(&source.home, &self.record)
            || Timestamp::now() >= self.expires_at
        {
            return Err(HostError::Revoked);
        }
        source.current()?;
        require_delegate_owner(&source.remote, &self.member)
            .and_then(|()| require_permanent_owner(&source.remote, &self.member, self.expires_at))
            .map_err(|_| HostError::Revoked)
    }

    fn released(&self, binding: ContentDigest) -> bool {
        release::held(
            &self.source.directory,
            &self.member.device,
            binding,
            Timestamp::now(),
        )
        .unwrap_or(false)
    }

    fn execute(
        self,
        path: &Path,
        key: &[u8; 32],
        request: &Request,
        attached: &dyn Fn() -> bool,
    ) -> Result<Projection, HostError> {
        request.validate().map_err(|_| HostError::Revoked)?;
        if !attached()
            || request.instance != self.source.instance
            || request.grant_revision != self.revision
            || request.definition != self.record.definition
            || request.config_revision != self.record.config_revision
        {
            return Err(HostError::Revoked);
        }
        self.current()?;
        let started = Instant::now();
        let now = Timestamp::now();
        let until = now
            .checked_add(SignedDuration::from_secs(ASSISTANT_REVIEW_SECS))
            .map_err(|_| HostError::Revoked)?
            .min(self.expires_at);
        let source = &self.source;
        let binding = release::Holder {
            profile: &source.profile,
            remote: source.identity,
            directory: identity(&source.directory)?,
            record: &self.record,
            member: &self.member,
            revision: self.revision,
            expires_at: self.expires_at,
        }
        .binding()?;
        let writable = self.released(binding);
        let (base, _) = installed_profile_base(&source.home, &source.profile, &self.record)?;
        let editor = Editor {
            base: &base,
            directory: &source.directory,
            path,
            record: &self.record,
            member: &self.member,
            binding,
            writable,
            epoch: source.instance.coordinator.epoch,
            key,
            now,
            until,
        };
        let live = || {
            attached()
                && self.current().is_ok()
                && self.released(binding)
                && fresh(started, now, until)
        };
        let (result, snapshot) = editor.run(&request.action, &live)?;
        let reply = bounded(Reply {
            instance: request.instance.clone(),
            definition: request.definition.clone(),
            config_revision: request.config_revision,
            grant_revision: self.revision,
            persona_revision: snapshot.revision,
            checked_at: now,
            expires_at: until,
            writable,
            result,
        })?;
        reply
            .validate_for(request)
            .map_err(|_| HostError::Revoked)?;
        if !attached() || self.current().is_err() || !fresh(started, now, until) {
            return Err(HostError::Revoked);
        }
        let witness = Witness {
            visit: self,
            snapshot,
            released: writable.then_some(binding),
            started,
            checked: now,
            until,
        };
        Ok((reply, Box::new(witness)))
    }
}

fn fresh(started: Instant, checked: Timestamp, until: Timestamp) -> bool {
    let now = Timestamp::now();
    checked <= now
        && now < until
        && SignedDuration::try_from(started.elapsed())
            .is_ok_and(|age| age < until.duration_since(checked))
}

struct Witness {
    visit: Visit,
    /// The state after a commit, never the one before it.
    snapshot: Snapshot,
    /// Set when the reply told the device that it may write.
    released: Option<ContentDigest>,
    started: Instant,
    checked: Timestamp,
    until: Timestamp,
}

impl AssistantNotebookWitness for Witness {
    fn while_current(
        &self,
        transmit: &mut dyn FnMut() -> Result<(), PortError>,
    ) -> Result<(), PortError> {
        let visit = &self.visit;
        store::with_current_snapshot(
            &visit.source.directory,
            &visit.record,
            &self.snapshot,
            || {
                visit.current()?;
                if self
                    .released
                    .is_some_and(|binding| !visit.released(binding))
                    || !fresh(self.started, self.checked, self.until)
                {
                    return Err(HostError::Revoked);
                }
                Ok(transmit())
            },
        )
        .map_err(|_| PortError::Revoked)?
    }
}

/// Fit the reply into one message. Only a history can continue on a next page.
fn bounded(mut reply: Reply) -> Result<Reply, HostError> {
    loop {
        let bytes = Zeroizing::new(serde_json::to_vec(&reply).map_err(|_| HostError::Revoked)?);
        if bytes.len() <= MAX_REPLY_BYTES {
            return Ok(reply);
        }
        match &mut reply.result {
            Outcome::History { rows, next_before } if rows.len() > 1 => {
                rows.pop();
                *next_before = rows
                    .last()
                    .map(|row| row.revision)
                    .filter(|revision| *revision > 0);
            }
            Outcome::Review { .. } => {
                reply.result = Outcome::Refused {
                    reason: AssistantPersonaRefusal::TooLarge,
                    field: None,
                };
            }
            _ => return Err(HostError::Revoked),
        }
    }
}

/// The editing itself. Its caller has checked the device and its grant, and
/// `writable` tells whether the owner released the editor for it.
struct Editor<'a> {
    base: &'a PersonalPersonaProjection,
    directory: &'a File,
    path: &'a Path,
    record: &'a PersonalUiaRecord,
    member: &'a VerifiedUserMembership,
    binding: ContentDigest,
    writable: bool,
    epoch: NonZeroU64,
    key: &'a [u8; 32],
    now: Timestamp,
    until: Timestamp,
}

impl Editor<'_> {
    fn run(
        &self,
        action: &Action,
        live: &dyn Fn() -> bool,
    ) -> Result<(Outcome, Snapshot), HostError> {
        let ledger = store::peek(self.directory, self.record)?;
        let current = ledger.current();
        let outcome = match action {
            Action::Show {} => self.view(&ledger)?,
            Action::History { before } => self.history(&ledger, *before)?,
            Action::Export {} => self.export(&ledger),
            Action::ShowLearning {} => self.learning(&ledger),
            Action::Preview { .. } | Action::Apply { .. } if !self.writable => {
                Outcome::Protected {}
            }
            Action::Preview { expected, change } => self.preview(&ledger, *expected, change)?,
            Action::Apply {
                expected,
                change,
                review,
                review_until,
                request_id,
                share_name,
            } => {
                let apply = Apply {
                    expected: *expected,
                    change,
                    review,
                    review_until: *review_until,
                    request_id,
                    share_name: *share_name,
                };
                return self.apply(&ledger, &apply, live);
            }
        };
        Ok((outcome, current))
    }

    fn view(&self, ledger: &store::Ledger) -> Result<Outcome, HostError> {
        let snapshot = ledger.current();
        let owner = snapshot.fields.owner();
        // Owner values for one language have rows of their own and must not
        // look like inherited general values.
        let general = PersonalPersonaOverrides::try_from(PersonaFields {
            by_language: BTreeMap::new(),
            ..owner.clone()
        })
        .map_err(|_| HostError::Revoked)?;
        let learned = general
            .clone()
            .with_preferences(snapshot.fields.preferences().to_vec());
        let at = |fields: &PersonalPersonaOverrides, scope| {
            self.base
                .at(fields, scope, self.now)
                .map_err(|_| HostError::Revoked)
        };
        let (plain, effective) = (
            at(&general, PreferenceScope::Converse)?,
            at(&learned, PreferenceScope::Converse)?,
        );
        let mut fields = effective.fields().clone();
        // A learned working style applies only to planning and drafting.
        for scope in [PreferenceScope::Plan, PreferenceScope::Draft] {
            if fields.working_style.is_none() {
                fields
                    .working_style
                    .clone_from(&at(&learned, scope)?.fields().working_style);
            }
        }
        let age = effective.age_anchor();
        let inherited = values(plain.fields(), age)?;
        let shown = values(&fields, age)?;
        let mut rows = Vec::new();
        for (field, language, own) in owner_values(owner, ledger.anniversary_at(snapshot.revision))?
        {
            let value_in = |values: &[FieldValue]| {
                values
                    .iter()
                    .find(|(known, _)| *known == field)
                    .and_then(|(_, value)| value.clone())
            };
            let (origin, value) = match own {
                Some(value) => (AssistantPersonaOrigin::Owner, Some(value)),
                None => match value_in(&shown) {
                    None => (AssistantPersonaOrigin::Unset, None),
                    value if value == value_in(&inherited) => {
                        (AssistantPersonaOrigin::Inherited, value)
                    }
                    value => (AssistantPersonaOrigin::Learned, value),
                },
            };
            rows.push(AssistantPersonaFieldRow {
                field,
                language,
                origin,
                value,
            });
        }
        Ok(Outcome::View {
            fields: rows,
            created_at: self.record.created_at.filter(|time| *time <= self.now),
            age_years: match age {
                Some(PersonaAge::Fixed { years }) => Some(*years),
                Some(age) => calendar::civil(age, self.now).and_then(|date| age.age_on(date)),
                None => None,
            },
            next_anniversary: age.and_then(|age| transfer::next_anniversary_to_wire(age, self.now)),
        })
    }

    fn history(&self, ledger: &store::Ledger, before: Option<u64>) -> Result<Outcome, HostError> {
        let (entries, next_before) = entries(ledger, before, ASSISTANT_PERSONA_HISTORY_PAGE)?;
        let rows = entries
            .into_iter()
            .map(|entry| {
                let changes = match entry.revision.checked_sub(1) {
                    None => Vec::new(),
                    Some(previous) => {
                        let at = |revision| {
                            let fields = ledger.fields_at(revision).ok_or(HostError::Revoked)?;
                            Ok::<_, HostError>((fields, ledger.anniversary_at(revision)))
                        };
                        let (old, new) = (at(previous)?, at(entry.revision)?);
                        differences((old.0.owner(), old.1), (new.0.owner(), new.1))?
                    }
                };
                Ok(AssistantPersonaHistoryRow {
                    revision: entry.revision,
                    source: match entry.source {
                        Origin::Installed => AssistantPersonaSource::Installed,
                        Origin::OwnerEdit => AssistantPersonaSource::OwnerEdit,
                        Origin::Import => AssistantPersonaSource::Import,
                        Origin::Learned => AssistantPersonaSource::Learned,
                        Origin::LearnedRemoved => AssistantPersonaSource::LearnedRemoved,
                        Origin::Restore => AssistantPersonaSource::Restore,
                        Origin::Unknown => AssistantPersonaSource::Unknown,
                    },
                    restored_revision: entry.restored_revision,
                    // A clock that went back must not show a time to come.
                    recorded_at: entry.recorded_at.filter(|time| *time <= self.now),
                    receipt: entry.receipt,
                    changes,
                    learned_changes: learned_rows(&entry.learned_changes),
                    learned_value_forgotten: entry.learned_value_forgotten,
                })
            })
            .collect::<Result<Vec<_>, HostError>>()?;
        Ok(Outcome::History { rows, next_before })
    }

    fn export(&self, ledger: &store::Ledger) -> Outcome {
        let snapshot = ledger.current();
        let wish = ledger.anniversary_at(snapshot.revision);
        match transfer::export(self.base, &snapshot.fields, wish, self.now) {
            Ok(exported) => Outcome::Exported {
                digest: ContentDigest::of(exported.toml.as_bytes()),
                toml: exported.toml,
            },
            Err(refusal) => refused(refusal),
        }
    }

    /// The learning rule of the owner and what can be chosen. Changes nothing.
    fn learning(&self, ledger: &store::Ledger) -> Outcome {
        let snapshot = ledger.current();
        Outcome::Learning {
            chosen: snapshot
                .fields
                .owner()
                .learning_choice
                .as_ref()
                .map(learning::remote::learning_to_wire),
            inherited: learning::remote::learning_to_wire(&self.base.learning_rule()),
            enabled: self.base.learning_enabled(),
            selectable: self
                .base
                .selectable_learning()
                .into_iter()
                .map(|field| match field {
                    LearnedField::CommunicationStyle => AssistantLearnedField::CommunicationStyle,
                    LearnedField::Interests => AssistantLearnedField::Interests,
                })
                .collect(),
        }
    }

    /// Compute the candidate again from the stored state. `Err` holds the
    /// answer when there is nothing to review.
    fn candidate(
        &self,
        ledger: &store::Ledger,
        expected: u64,
        change: &AssistantPersonaChange,
    ) -> Result<Result<Prepared, Outcome>, HostError> {
        if expected != ledger.revision() {
            return Ok(Err(Outcome::Conflict {}));
        }
        if let AssistantPersonaChange::Learning { choice } = change
            && learning::remote::learning_from_wire(choice.clone())
                .is_some_and(|choice| !self.base.admits_learning_choice(&choice))
        {
            return Ok(Err(Outcome::Refused {
                reason: AssistantPersonaRefusal::NotSupported,
                field: None,
            }));
        }
        let prepared = edit(change)
            .map_err(PrepareError::from)
            .and_then(|edit| prepare(self.base, ledger, edit, self.now));
        match prepared {
            Ok(prepared) if prepared.changed => Ok(Ok(prepared)),
            Ok(_) => Ok(Err(Outcome::Unchanged {})),
            Err(PrepareError::Refused(refusal)) => Ok(Err(refused(refusal))),
            Err(PrepareError::Host(error)) => Err(error),
        }
    }

    fn preview(
        &self,
        ledger: &store::Ledger,
        expected: u64,
        change: &AssistantPersonaChange,
    ) -> Result<Outcome, HostError> {
        let prepared = match self.candidate(ledger, expected, change)? {
            Ok(prepared) => prepared,
            Err(outcome) => return Ok(outcome),
        };
        let previous = ledger.current();
        if matches!(change, AssistantPersonaChange::Learning { .. }) {
            let rule = |fields: &PersonalPersonaOverrides| {
                learning::remote::learning_to_wire(&self.base.governed_by(fields).learning_rule())
            };
            return Ok(Outcome::LearningReview {
                review: self.review(ledger, &prepared, change, self.until)?,
                review_until: self.until,
                previous: rule(&previous.fields),
                next: rule(&prepared.fields),
                inherits: prepared.fields.owner().learning_choice.is_none(),
            });
        }
        let wish = ledger.anniversary_at(previous.revision);
        let (unmapped, unmapped_more) = transfer::unmapped_rows(&prepared.unmapped);
        Ok(Outcome::Review {
            review: self.review(ledger, &prepared, change, self.until)?,
            review_until: self.until,
            changes: differences(
                (previous.fields.owner(), wish),
                (prepared.fields.owner(), prepared.anniversary),
            )?,
            learned_changes: learned_rows(&learned_changes(&previous.fields, &prepared.fields)),
            name_becomes_visible: prepared.name_changes,
            unmapped,
            unmapped_more,
        })
    }

    /// Only this process can create a review, and it covers the exact
    /// transition, the release of the device and the end of the review.
    fn review(
        &self,
        ledger: &store::Ledger,
        prepared: &Prepared,
        change: &AssistantPersonaChange,
        until: Timestamp,
    ) -> Result<String, HostError> {
        let previous = ledger.current();
        let bytes = Zeroizing::new(
            serde_json::to_vec(&(
                "harw.personal-uia.persona-editor.review/v1",
                (self.binding, self.epoch),
                (
                    &previous,
                    previous.fields.preferences(),
                    ledger.anniversary_at(previous.revision),
                ),
                (
                    &prepared.fields,
                    prepared.fields.preferences(),
                    prepared.anniversary,
                ),
                (prepared.source, prepared.restored),
                change,
                prepared.name_changes,
                until,
            ))
            .map_err(|_| HostError::Revoked)?,
        );
        Ok(blake3::keyed_hash(self.key, &bytes).to_hex().to_string())
    }

    fn apply(
        &self,
        ledger: &store::Ledger,
        request: &Apply<'_>,
        live: &dyn Fn() -> bool,
    ) -> Result<(Outcome, Snapshot), HostError> {
        let previous = ledger.current();
        let mark = RequestMark {
            id: digest(&(
                "harw.personal-uia.persona-editor.request/v1",
                &self.record.instance,
                &self.member.device,
                self.member.key_fingerprint,
                request.request_id,
            ))?,
            content: digest(&(
                request.expected,
                request.change,
                request.review,
                request.review_until,
                request.share_name,
            ))?,
        };
        if let Some(Committed {
            revision,
            receipt,
            content,
        }) = ledger.committed(mark.id)
        {
            // One request ID names one change for ever.
            if content != mark.content {
                return Err(HostError::Revoked);
            }
            let outcome = Outcome::Applied {
                revision,
                receipt,
                replayed: true,
            };
            return Ok((outcome, previous));
        }
        let prepared = match self.candidate(ledger, request.expected, request.change)? {
            Ok(prepared) => prepared,
            Err(outcome) => return Ok((outcome, previous)),
        };
        let latest = self
            .now
            .checked_add(SignedDuration::from_secs(ASSISTANT_REVIEW_SECS))
            .map_err(|_| HostError::Revoked)?;
        let review = self.review(ledger, &prepared, request.change, request.review_until)?;
        if request.review_until <= self.now
            || request.review_until > latest
            || !bool::from(request.review.as_bytes().ct_eq(review.as_bytes()))
        {
            return Err(HostError::Revoked);
        }
        if prepared.name_changes && !request.share_name {
            let outcome = Outcome::Refused {
                reason: AssistantPersonaRefusal::InvalidValue,
                field: Some(AssistantPersonaField::Name),
            };
            return Ok((outcome, previous));
        }
        let wish = ledger.anniversary_at(previous.revision);
        let receipt = digest(&(
            "harw.personal-uia.persona-editor.receipt/v1",
            (self.binding, mark),
            (&previous, previous.fields.preferences(), wish),
            (
                &prepared.fields,
                prepared.fields.preferences(),
                prepared.anniversary,
            ),
            (prepared.source, prepared.restored),
        ))?;
        // An uncertain write is an error here and is never repeated. The
        // request ID finds its result later.
        let stored = store::append_transition(
            self.directory,
            self.path,
            self.record,
            (&previous, wish),
            Transition {
                fields: prepared.fields,
                anniversary: prepared.anniversary,
                receipt,
                restored_revision: prepared.restored,
                source: prepared.source,
                request: Some(mark),
            },
            &|| live() && Timestamp::now() < request.review_until,
        )?;
        let outcome = Outcome::Applied {
            revision: stored.revision,
            receipt,
            replayed: false,
        };
        Ok((outcome, stored))
    }
}

struct Apply<'a> {
    expected: u64,
    change: &'a AssistantPersonaChange,
    review: &'a str,
    review_until: Timestamp,
    request_id: &'a str,
    share_name: bool,
}

fn edit(change: &AssistantPersonaChange) -> Result<Edit, Refusal> {
    Ok(match change.clone() {
        AssistantPersonaChange::Edit { fields } => {
            Edit::Change(transfer::changes_from_wire(fields)?)
        }
        AssistantPersonaChange::Restore { revision } => Edit::Restore(revision),
        AssistantPersonaChange::Learning { choice } => {
            Edit::Learning(learning::remote::learning_from_wire(choice))
        }
        AssistantPersonaChange::ImportToml { text } => Edit::Import(Import::Toml(text)),
        AssistantPersonaChange::ImportMarkdown {
            identity,
            personality,
            user,
        } => Edit::Import(Import::Markdown {
            identity,
            personality,
            user,
        }),
    })
}

fn refused(refusal: Refusal) -> Outcome {
    Outcome::Refused {
        reason: match refusal.reason {
            Reason::InvalidValue => AssistantPersonaRefusal::InvalidValue,
            Reason::PrivateData => AssistantPersonaRefusal::PrivateData,
            Reason::LooksLikeInstruction => AssistantPersonaRefusal::LooksLikeInstruction,
            Reason::AgeOutsideCalendar => AssistantPersonaRefusal::AgeOutsideCalendar,
            Reason::UnsupportedImport => AssistantPersonaRefusal::UnsupportedImport,
            Reason::TooLarge => AssistantPersonaRefusal::TooLarge,
        },
        field: refusal.field,
    }
}

type FieldValue = (AssistantPersonaField, Option<AssistantPersonaValue>);

/// Every general field except the anniversary wish. The age comes separately,
/// because a projection holds only the years.
fn values(fields: &PersonaFields, age: Option<&PersonaAge>) -> Result<Vec<FieldValue>, HostError> {
    use AssistantPersonaField as F;
    let text = |value: &Option<String>| {
        value
            .clone()
            .map(|text| AssistantPersonaValue::Text { text })
    };
    let labels = |value: &Option<Vec<String>>| {
        value
            .clone()
            .map(|labels| AssistantPersonaValue::Labels { labels })
    };
    let age = age
        .map(|age| transfer::age_to_wire(age).ok_or(HostError::Revoked))
        .transpose()?
        .map(|age| AssistantPersonaValue::Age { age });
    let initiative = fields
        .initiative
        .map(|initiative| AssistantPersonaValue::Initiative {
            initiative: transfer::initiative_to_wire(initiative),
        });
    Ok(vec![
        (F::Name, text(&fields.name)),
        (F::SelfDescription, text(&fields.self_description)),
        (F::Gender, text(&fields.gender)),
        (F::Pronouns, labels(&fields.pronouns)),
        (F::FormOfAddress, text(&fields.form_of_address)),
        (F::UserFormOfAddress, text(&fields.user_form_of_address)),
        (F::Language, text(&fields.language)),
        (F::Age, age),
        (F::Traits, labels(&fields.traits)),
        (F::Humor, text(&fields.humor)),
        (F::CommunicationStyle, text(&fields.communication_style)),
        (F::WorkingStyle, text(&fields.working_style)),
        (F::Interests, labels(&fields.interests)),
        (F::RelationshipStyle, text(&fields.relationship_style)),
        (F::Initiative, initiative),
    ])
}

type OwnerValue = (
    AssistantPersonaField,
    Option<String>,
    Option<AssistantPersonaValue>,
);

/// Each general field, set or not, and then every value for one language.
fn owner_values(
    owner: &PersonaFields,
    wish: Option<AnniversaryPreference>,
) -> Result<Vec<OwnerValue>, HostError> {
    use AssistantPersonaField as F;
    let mut rows: Vec<OwnerValue> = values(owner, owner.age.as_ref())?
        .into_iter()
        .map(|(field, value)| (field, None, value))
        .collect();
    let wish = wish.map(|wish| AssistantPersonaValue::Anniversary {
        anniversary: transfer::anniversary_to_wire(wish),
    });
    rows.push((F::Anniversary, None, wish));
    for (tag, entry) in &owner.by_language {
        let text = |value: &Option<String>| {
            value
                .clone()
                .map(|text| AssistantPersonaValue::Text { text })
        };
        let pronouns = (!entry.pronouns.is_empty()).then(|| AssistantPersonaValue::Labels {
            labels: entry.pronouns.clone(),
        });
        for (field, value) in [
            (F::Pronouns, pronouns),
            (F::FormOfAddress, text(&entry.form_of_address)),
            (F::UserFormOfAddress, text(&entry.user_form_of_address)),
        ] {
            if value.is_some() {
                rows.push((field, Some(tag.clone()), value));
            }
        }
    }
    Ok(rows)
}

pub(crate) type OwnerLayer<'a> = (&'a PersonaFields, Option<AnniversaryPreference>);

pub(crate) fn differences(
    previous: OwnerLayer<'_>,
    current: OwnerLayer<'_>,
) -> Result<Vec<AssistantPersonaDifference>, HostError> {
    let same_language = |one: &Option<String>, other: &Option<String>| match (one, other) {
        (Some(one), Some(other)) => one.eq_ignore_ascii_case(other),
        (None, None) => true,
        _ => false,
    };
    let mut current = owner_values(current.0, current.1)?;
    let mut rows = Vec::new();
    for (field, language, previous) in owner_values(previous.0, previous.1)? {
        let next = current
            .iter()
            .position(|(known, tag, _)| *known == field && same_language(tag, &language))
            .and_then(|index| current.remove(index).2);
        if previous != next {
            rows.push(AssistantPersonaDifference {
                field,
                language,
                previous,
                current: next,
            });
        }
    }
    // Only languages that the previous layer did not have are left.
    rows.extend(
        current
            .into_iter()
            .map(|(field, language, current)| AssistantPersonaDifference {
                field,
                language,
                previous: None,
                current,
            }),
    );
    Ok(rows)
}

fn learned_rows(changes: &[LearnedChange]) -> Vec<AssistantPersonaLearnedDifference> {
    changes
        .iter()
        .map(|change| AssistantPersonaLearnedDifference {
            slot: AssistantLearningSlot {
                field: match change.field {
                    PreferenceField::CommunicationStyle => {
                        AssistantLearnedField::CommunicationStyle
                    }
                    PreferenceField::Interests => AssistantLearnedField::Interests,
                    PreferenceField::SelfDescription => AssistantLearnedField::SelfDescription,
                    PreferenceField::WorkingStyle => AssistantLearnedField::WorkingStyle,
                },
                scope: match change.scope {
                    PreferenceScope::Instance => AssistantLearningScope::Instance,
                    PreferenceScope::Converse => AssistantLearningScope::Converse,
                    PreferenceScope::Explain => AssistantLearningScope::Explain,
                    PreferenceScope::ExploreIdea => AssistantLearningScope::ExploreIdea,
                    PreferenceScope::Draft => AssistantLearningScope::Draft,
                    PreferenceScope::Plan => AssistantLearningScope::Plan,
                },
            },
            previous: change.previous.map(learned_value),
            current: change.current.map(learned_value),
        })
        .collect()
}

fn learned_value(value: PreferenceValue) -> AssistantLearnedValue {
    match value {
        PreferenceValue::Concise => AssistantLearnedValue::Concise,
        PreferenceValue::Detailed => AssistantLearnedValue::Detailed,
        PreferenceValue::Conversational => AssistantLearnedValue::Conversational,
        PreferenceValue::Formal => AssistantLearnedValue::Formal,
        PreferenceValue::Music => AssistantLearnedValue::Music,
        PreferenceValue::Science => AssistantLearnedValue::Science,
        PreferenceValue::Literature => AssistantLearnedValue::Literature,
        PreferenceValue::Art => AssistantLearnedValue::Art,
        PreferenceValue::VerifiedCheckpoint => AssistantLearnedValue::VerifiedCheckpoint,
        PreferenceValue::EvidenceFirst => AssistantLearnedValue::EvidenceFirst,
        PreferenceValue::AttemptAware => AssistantLearnedValue::AttemptAware,
    }
}
