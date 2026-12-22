//! Named ceilings above the device's own selection, and the pin that holds a
//! conversation to one of them. Both only narrow. Read rights, transfer and
//! disclosure grants are checked separately as before, and no profile changes
//! a model route, a transcript or a grant. Without a pin nothing changes.

use std::collections::BTreeSet;

use harw_memory::routing::federation::MAX_SELECTION;
use harw_protocol::uia::{
    AssistantConversationClass, AssistantMemoryNarrowing, AssistantMemoryPreset,
};

use super::{
    mutations::{Outcome, conflict, increment},
    *,
};

/// Only the hosted conversation recalls without being asked.
pub(super) const AUTOMATIC_RECALL: bool = true;
const MAX_DEFAULTS: usize = 32;
pub(super) const MAX_PINS: usize = 128;

const NO_AUTOMATIC_RECALL: &str =
    "Automatisches Erinnern gibt es nur im gehosteten Gespräch. Es wurde nichts geändert.";
const NOT_STORED: &str = "Ein temporärer Chat wird nicht gespeichert und hat kein festes Profil. \
Starte ihn mit „spaces --memory-mode local temporary“ oder im Modus private.";
const WRONG_CLASS: &str = "Dieses Profil passt nicht zu dieser Art von Gespräch.";
const ONE_CONVERSATION: &str = "Im gehosteten Modus gibt es nur ein Gespräch. Eine Voreinstellung \
hätte dort keine Wirkung. Lege das Profil mit „profile pin“ fest.";
const NO_THREAD: &str = "Im gehosteten Modus gibt es nur ein Gespräch. Lass --thread weg.";
const THREAD_REQUIRED: &str = "Gib mit --thread das lokale Gespräch an.";
const NOT_SELECTED: &str =
    "Nenne nur Speicher, die dieses Gerät ausgewählt hat und die das Profil zulässt.";
const UNCHANGED: &str = "Dieses Profil ist bereits festgelegt.";
const FULL: &str = "Zu viele festgelegte Gesprächsprofile.";

#[derive(Clone, Copy, PartialEq, Eq, Debug, Serialize, ValueEnum)]
#[serde(rename_all = "snake_case")]
pub(super) enum Preset {
    /// Gehostetes Gespräch mit den ausgewählten Speichern seines Assistenten.
    CloudPersonal,
    /// Lokales Gespräch mit eigenen Speichern, eingebundenen Quellen und Fernquellen.
    LocalShared,
    /// Lokales Gespräch nur mit den eigenen Speichern dieses Geräts.
    LocalIndependent,
    /// Getrennter privater Speicher ohne Netzzugriff.
    StrictOffline,
    /// Temporärer Chat ohne Verlauf und Erinnerung. Wird nie festgelegt.
    Temporary,
}

impl From<Preset> for AssistantMemoryPreset {
    fn from(preset: Preset) -> Self {
        match preset {
            Preset::CloudPersonal => Self::CloudPersonal,
            Preset::LocalShared => Self::LocalShared,
            Preset::LocalIndependent => Self::LocalIndependent,
            Preset::StrictOffline => Self::StrictOffline,
            Preset::Temporary => Self::Temporary,
        }
    }
}

impl From<AssistantMemoryPreset> for Preset {
    fn from(preset: AssistantMemoryPreset) -> Self {
        match preset {
            AssistantMemoryPreset::CloudPersonal => Self::CloudPersonal,
            AssistantMemoryPreset::LocalShared => Self::LocalShared,
            AssistantMemoryPreset::LocalIndependent => Self::LocalIndependent,
            AssistantMemoryPreset::StrictOffline => Self::StrictOffline,
            AssistantMemoryPreset::Temporary => Self::Temporary,
        }
    }
}

#[derive(Debug, Subcommand, Serialize)]
#[serde(tag = "operation", rename_all = "snake_case")]
pub(super) enum Command {
    /// Mögliche Profile, eigene Voreinstellung und festgelegte Gespräche dieses Geräts.
    List,
    /// Wirksames Profil eines Gesprächs mit Herkunft jedes Speichers.
    Show {
        /// Lokales Gespräch. Entfällt im gehosteten Modus.
        #[arg(long)]
        thread: Option<String>,
    },
    /// Profil für neue lokale Gespräche. Bestehende Gespräche bleiben unverändert.
    Default {
        #[arg(long, value_enum)]
        preset: Preset,
        /// Aktuelle Revision der Voreinstellung, beim ersten Mal 0.
        #[arg(long)]
        expected_revision: u64,
    },
    /// Ein Gespräch auf ein Profil festlegen. Fehlt jede Einschränkung, gilt die Geräteauswahl.
    /// Gemeinsame Speicher zwischen Assistenten sind davon nicht betroffen.
    Pin {
        #[arg(long, value_enum)]
        preset: Preset,
        /// Aktuelle Revision dieses Gesprächsprofils, beim ersten Mal 0.
        #[arg(long)]
        expected_revision: u64,
        /// Lokales Gespräch. Entfällt im gehosteten Modus.
        #[arg(long)]
        thread: Option<String>,
        /// Nur diese ausgewählten Lesequellen. Allein angegeben bleibt das Schreibziel leer.
        #[arg(long = "reads", value_delimiter = ',')]
        read: Vec<String>,
        /// Das ausgewählte Schreibziel beibehalten. Allein angegeben bleiben die Quellen leer.
        #[arg(long = "write-to")]
        write: Option<String>,
        /// In diesem Gespräch keinen der ausgewählten Speicher verwenden.
        #[arg(long, conflicts_with_all = ["read", "write"])]
        no_memory: bool,
        /// Im gehosteten Gespräch auch ohne ausdrückliche Auswahl erinnern. Nur mit
        /// Einträgen, die für das Modell freigegeben sind.
        #[arg(long)]
        automatic_recall: bool,
    },
}

impl Command {
    /// These two also work while the assistant is paused.
    pub(super) fn readonly(&self) -> bool {
        matches!(self, Self::List | Self::Show { .. })
    }
}

/// What a device gives its new local conversations.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct StoredDefault {
    identity: Identity,
    revision: NonZeroU64,
    preset: AssistantMemoryPreset,
    #[serde(default, skip_serializing_if = "model::is_false")]
    automatic_recall: bool,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Pin {
    identity: Identity,
    pub revision: NonZeroU64,
    preset: AssistantMemoryPreset,
    /// None follows the device's selection, also when that changes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub narrowed: Option<AssistantMemoryNarrowing>,
    #[serde(default, skip_serializing_if = "model::is_false")]
    automatic_recall: bool,
    /// None is the canonical conversation.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    thread: Option<String>,
    /// Set by the owner, not by the first question of the thread.
    chosen: bool,
    updated: Timestamp,
}

/// One conversation of one device. The namespace of a hosted store already
/// names the canonical session.
#[derive(Clone, Copy)]
pub(super) enum Conversation<'a> {
    Canonical,
    Thread(&'a str),
}

impl<'a> Conversation<'a> {
    fn named(mode: Mode, thread: Option<&'a str>) -> Result<Self, HostError> {
        match (mode, thread) {
            (Mode::Hosted, None) => Ok(Self::Canonical),
            (Mode::Hosted, Some(_)) => Err(HostError::Denied(NO_THREAD.into())),
            (_, None) => Err(HostError::Denied(THREAD_REQUIRED.into())),
            (_, Some(name)) if valid_fact_name(name) => Ok(Self::Thread(name)),
            _ => Err(unavailable()),
        }
    }

    fn thread(self) -> Option<&'a str> {
        match self {
            Self::Canonical => None,
            Self::Thread(name) => Some(name),
        }
    }

    fn key(self, namespace: &Namespace, identity: &Identity) -> Result<String, HostError> {
        let thread = self.thread();
        Ok(digest(&(
            "uia-space-conversation/v1",
            namespace,
            identity,
            thread,
        ))?
        .to_string())
    }
}

/// What a conversation may use now. It names nothing outside the device's
/// selection and is never a right by itself.
pub(super) struct EffectiveProfile {
    pub preset: AssistantMemoryPreset,
    pub class: AssistantConversationClass,
    /// Revision of the pin, 0 without one.
    pub revision: u64,
    pub pinned: bool,
    pub automatic_recall: bool,
    pub read: Vec<String>,
    pub write: Option<String>,
    /// Whether mounted projects, profiles and remote references may be used.
    pub mounts: bool,
}

impl EffectiveProfile {
    /// Whether this fact and everything it was derived from lie inside.
    pub(super) fn covers(
        &self,
        state: &State,
        selector: &RecordSelector,
    ) -> Result<bool, HostError> {
        let (_, value) = state.live_record(selector)?;
        let origins = value.origins.iter().map(|origin| &origin.selector);
        Ok(std::iter::once(selector)
            .chain(origins)
            .all(|source| self.read.contains(&source.space)))
    }
}

/// Pin that a local question works under, bound into its approval.
#[derive(Serialize)]
pub(super) struct Held {
    preset: AssistantMemoryPreset,
    revision: NonZeroU64,
    /// Whether this question creates the pin.
    new: bool,
}

/// Profile of a conversation before the device's selection applies.
struct Standing<'a> {
    preset: AssistantMemoryPreset,
    automatic_recall: bool,
    pin: Option<&'a Pin>,
}

pub(super) fn class(mode: Mode) -> AssistantConversationClass {
    match mode {
        Mode::Hosted => AssistantConversationClass::Cloud,
        Mode::Local => AssistantConversationClass::Local,
        Mode::Private => AssistantConversationClass::Private,
    }
}

/// Exactly what a conversation of this kind could use before there were
/// profiles.
fn built_in(mode: Mode) -> AssistantMemoryPreset {
    match mode {
        Mode::Hosted => AssistantMemoryPreset::CloudPersonal,
        Mode::Local => AssistantMemoryPreset::LocalShared,
        Mode::Private => AssistantMemoryPreset::StrictOffline,
    }
}

fn uses_mounts(preset: AssistantMemoryPreset) -> bool {
    matches!(
        preset,
        AssistantMemoryPreset::CloudPersonal | AssistantMemoryPreset::LocalShared
    )
}

/// Whether the host answers a conversation of this kind with memories that
/// nobody named. Local and private ones have nothing that would do it.
fn recalls(mode: Mode) -> bool {
    AUTOMATIC_RECALL && mode == Mode::Hosted
}

/// Whether a conversation of this kind can be pinned like this at all.
pub(super) fn admit(
    mode: Mode,
    preset: AssistantMemoryPreset,
    automatic_recall: bool,
) -> Result<(), HostError> {
    let refusal = if preset == AssistantMemoryPreset::Temporary {
        NOT_STORED
    } else if !preset.allowed_for(class(mode)) {
        WRONG_CLASS
    } else if automatic_recall && !recalls(mode) {
        NO_AUTOMATIC_RECALL
    } else {
        return Ok(());
    };
    Err(HostError::Denied(refusal.into()))
}

impl State {
    /// Read and write names of the device within the pin and the preset.
    fn limited(
        &self,
        identity: &Identity,
        preset: AssistantMemoryPreset,
        narrowed: Option<&AssistantMemoryNarrowing>,
    ) -> Result<(Vec<String>, Option<String>), HostError> {
        let Some(selection) = self.profiles.get(&identity.slot()?) else {
            return Ok((Vec::new(), None));
        };
        let read = selection
            .read
            .iter()
            .filter(|name| narrowed.is_none_or(|limit| limit.read.contains(name)))
            .filter(|name| self.below(preset, name))
            .cloned()
            .collect();
        let write = selection
            .write
            .as_ref()
            .filter(|name| narrowed.is_none_or(|limit| limit.write.as_ref() == Some(*name)))
            .filter(|name| self.below(preset, name))
            .cloned();
        Ok((read, write))
    }

    fn below(&self, preset: AssistantMemoryPreset, space: &str) -> bool {
        self.spaces
            .get(space)
            .is_some_and(|space| uses_mounts(preset) || space.external.is_none())
    }

    pub(super) fn pin(
        &self,
        identity: &Identity,
        conversation: Conversation<'_>,
    ) -> Result<Option<&Pin>, HostError> {
        Ok(self
            .pins
            .get(&conversation.key(&self.namespace, identity)?))
    }

    /// The pin, or the device's default for a new thread. A thread that
    /// already has turns keeps the behaviour it started with.
    fn standing(
        &self,
        identity: &Identity,
        conversation: Conversation<'_>,
    ) -> Result<Standing<'_>, HostError> {
        if let Some(pin) = self.pin(identity, conversation)? {
            return Ok(Standing {
                preset: pin.preset,
                automatic_recall: pin.automatic_recall,
                pin: Some(pin),
            });
        }
        let default = match conversation {
            Conversation::Thread(name) if !self.has_turns(name) => {
                self.presets.get(&identity.slot()?)
            }
            _ => None,
        };
        Ok(Standing {
            preset: default.map_or(built_in(self.namespace.mode), |row| row.preset),
            automatic_recall: default.is_some_and(|row| row.automatic_recall),
            pin: None,
        })
    }

    /// The device's selection within the pin and the preset. No selection is
    /// an empty profile. Callers still check every right and grant.
    pub(super) fn effective(
        &self,
        context: &Context<'_>,
        conversation: Conversation<'_>,
    ) -> Result<EffectiveProfile, HostError> {
        let standing = self.standing(&context.identity, conversation)?;
        let narrowed = standing.pin.and_then(|pin| pin.narrowed.as_ref());
        let (read, write) = self.limited(&context.identity, standing.preset, narrowed)?;
        Ok(EffectiveProfile {
            preset: standing.preset,
            class: class(self.namespace.mode),
            revision: standing.pin.map_or(0, |pin| pin.revision.get()),
            pinned: standing.pin.is_some(),
            automatic_recall: recalls(self.namespace.mode) && standing.automatic_recall,
            read,
            write,
            mounts: uses_mounts(standing.preset),
        })
    }

    /// Pin the thread of a question in the same commit as its turn. Preview
    /// and commit call this on the same state and get the same answer.
    pub(super) fn hold_thread(
        &mut self,
        context: &Context<'_>,
        thread: &str,
    ) -> Result<Held, HostError> {
        let conversation = Conversation::Thread(thread);
        let standing = self.standing(&context.identity, conversation)?;
        let (preset, automatic_recall) = (standing.preset, standing.automatic_recall);
        if let Some(pin) = standing.pin {
            return Ok(Held {
                preset,
                revision: pin.revision,
                new: false,
            });
        }
        self.make_pin_room()?;
        let key = conversation.key(&self.namespace, &context.identity)?;
        self.pins.insert(
            key,
            Pin {
                identity: context.identity.clone(),
                revision: NonZeroU64::MIN,
                preset,
                narrowed: None,
                automatic_recall,
                thread: Some(thread.to_owned()),
                chosen: false,
                updated: context.now,
            },
        );
        Ok(Held {
            preset,
            revision: NonZeroU64::MIN,
            new: true,
        })
    }

    /// Drops at most the oldest pin that no owner chose and no turn uses.
    /// Forgetting turns alone never loosens a thread.
    fn make_pin_room(&mut self) -> Result<(), HostError> {
        if self.pins.len() < MAX_PINS {
            return Ok(());
        }
        let unused = self
            .pins
            .iter()
            .filter(|(_, pin)| {
                !pin.chosen
                    && pin
                        .thread
                        .as_deref()
                        .is_some_and(|thread| !self.has_turns(thread))
            })
            .min_by_key(|(_, pin)| pin.updated)
            .map(|(key, _)| key.clone())
            .ok_or_else(|| HostError::Busy(FULL.into()))?;
        self.pins.remove(&unused);
        Ok(())
    }

    pub(super) fn change_profile(
        &mut self,
        context: &Context<'_>,
        command: &Command,
    ) -> Result<Outcome, HostError> {
        let mode = self.namespace.mode;
        let (revision, mut details) = match command {
            Command::List | Command::Show { .. } => return Err(unavailable()),
            Command::Default {
                preset,
                expected_revision,
            } => {
                if mode == Mode::Hosted {
                    return Err(HostError::Denied(ONE_CONVERSATION.into()));
                }
                let preset = (*preset).into();
                admit(mode, preset, false)?;
                let slot = context.identity.slot()?;
                let current = self.presets.get(&slot);
                if current.map_or(0, |row| row.revision.get()) != *expected_revision {
                    return Err(conflict());
                }
                if current.is_some_and(|row| row.preset == preset) {
                    return Err(HostError::Denied(UNCHANGED.into()));
                }
                if current.is_none() && self.presets.len() >= MAX_DEFAULTS {
                    return Err(HostError::Busy(FULL.into()));
                }
                let previous = current.map_or(built_in(mode), |row| row.preset);
                let revision = increment(*expected_revision)?;
                self.presets.insert(
                    slot,
                    StoredDefault {
                        identity: context.identity.clone(),
                        revision,
                        preset,
                        automatic_recall: false,
                    },
                );
                let (read, write) = self.limited(&context.identity, preset, None)?;
                (
                    revision,
                    json!({
                        "applies_to": "new_conversations", "existing_conversations_unchanged": true,
                        "previous_preset": previous, "preset": preset, "read": read, "write": write,
                        "mounts": uses_mounts(preset), "automatic_recall": false,
                    }),
                )
            }
            Command::Pin {
                preset,
                expected_revision,
                thread,
                read,
                write,
                no_memory,
                automatic_recall,
            } => {
                let conversation = Conversation::named(mode, thread.as_deref())?;
                let preset = (*preset).into();
                admit(mode, preset, *automatic_recall)?;
                let narrowed = (*no_memory || !read.is_empty() || write.is_some()).then(|| {
                    AssistantMemoryNarrowing {
                        read: read.clone(),
                        write: write.clone(),
                    }
                });
                let current = self.pin(&context.identity, conversation)?;
                if current.map_or(0, |pin| pin.revision.get()) != *expected_revision {
                    return Err(conflict());
                }
                if current.is_some_and(|pin| {
                    pin.chosen
                        && pin.preset == preset
                        && pin.narrowed == narrowed
                        && pin.automatic_recall == *automatic_recall
                }) {
                    return Err(HostError::Denied(UNCHANGED.into()));
                }
                let new = current.is_none();
                // Exactly what stays after the limits, so nothing is dropped
                // silently and no name is added.
                if let Some(limit) = &narrowed {
                    let (reads, target) = self.limited(&context.identity, preset, Some(limit))?;
                    if limit.read.len() != reads.len() || limit.write != target {
                        return Err(HostError::Denied(NOT_SELECTED.into()));
                    }
                }
                let before = self.effective(context, conversation)?.preset;
                if new {
                    self.make_pin_room()?;
                }
                let revision = increment(*expected_revision)?;
                self.pins.insert(
                    conversation.key(&self.namespace, &context.identity)?,
                    Pin {
                        identity: context.identity.clone(),
                        revision,
                        preset,
                        narrowed,
                        automatic_recall: *automatic_recall,
                        thread: conversation.thread().map(str::to_owned),
                        chosen: true,
                        updated: context.now,
                    },
                );
                let after = self.effective(context, conversation)?;
                (
                    revision,
                    json!({
                        "applies_to": "conversation", "thread": thread,
                        "previous_preset": before, "preset": after.preset,
                        "read": after.read, "write": after.write, "mounts": after.mounts,
                        "automatic_recall": after.automatic_recall,
                    }),
                )
            }
        };
        details["profile_revision"] = json!(revision);
        for unchanged in [
            "grants_unchanged",
            "model_route_unchanged",
            "transcript_unchanged",
        ] {
            details[unchanged] = json!(true);
        }
        Ok(Outcome {
            record_revision: Some(revision),
            deadline: Timestamp::MAX,
            details,
        })
    }

    pub(super) fn view_profile(
        &self,
        context: &Context<'_>,
        command: &Command,
    ) -> Result<Value, HostError> {
        let mode = self.namespace.mode;
        match command {
            Command::List => {
                let default = self.presets.get(&context.identity.slot()?);
                let presets: Vec<Value> = AssistantMemoryPreset::ALL
                    .into_iter()
                    .filter(|preset| preset.allowed_for(class(mode)))
                    .map(|preset| {
                        if preset == AssistantMemoryPreset::Temporary {
                            return json!({
                                "preset": preset, "pinnable": false, "command": "temporary",
                                "history": false, "memory": false,
                            });
                        }
                        json!({"preset": preset, "pinnable": true, "mounts": uses_mounts(preset)})
                    })
                    .collect();
                let pins: Vec<Value> = self
                    .pins
                    .values()
                    .filter(|pin| pin.identity == context.identity)
                    .map(|pin| {
                        json!({
                            "thread": pin.thread, "preset": pin.preset, "revision": pin.revision,
                            "narrowed": pin.narrowed, "chosen": pin.chosen, "updated": pin.updated,
                        })
                    })
                    .collect();
                Ok(json!({
                    "mode": mode, "class": class(mode), "presets": presets,
                    "built_in": built_in(mode), "default": default.map(|row| row.preset),
                    "default_revision": default.map_or(0, |row| row.revision.get()),
                    "pins": pins, "automatic_recall_available": recalls(mode),
                }))
            }
            Command::Show { thread } => {
                let conversation = Conversation::named(mode, thread.as_deref())?;
                let profile = self.effective(context, conversation)?;
                let narrowed = self
                    .pin(&context.identity, conversation)?
                    .and_then(|pin| pin.narrowed.as_ref());
                let selection = self.profiles.get(&context.identity.slot()?);
                let names: BTreeSet<&String> = profile.read.iter().chain(&profile.write).collect();
                let sources: Vec<Value> = names
                    .into_iter()
                    .filter_map(|name| Some((name, self.spaces.get(name)?)))
                    .map(|(name, space)| {
                        let source = space
                            .external
                            .as_ref()
                            .map_or_else(|| json!({"kind": "own"}), mounts::Root::label);
                        json!({
                            "space": name, "source": source, "shared": space.shared,
                            "online": space.online, "read_only": space.external.is_some(),
                        })
                    })
                    .collect();
                Ok(json!({
                    "mode": mode, "class": profile.class, "thread": thread,
                    "preset": profile.preset, "pinned": profile.pinned,
                    "revision": profile.revision, "narrowed": narrowed,
                    "selection_revision": selection.map_or(0, |row| row.revision.get()),
                    "read": profile.read, "write": profile.write, "sources": sources,
                    "mounts": profile.mounts, "automatic_recall": profile.automatic_recall,
                    "automatic_recall_available": recalls(mode),
                    "separate_grants_required": true,
                }))
            }
            Command::Default { .. } | Command::Pin { .. } => Err(unavailable()),
        }
    }

    /// Structural only. A narrowed name whose space is gone no longer counts,
    /// but must not make the store unreadable.
    pub(super) fn valid_profiles(&self) -> bool {
        let namespace = &self.namespace;
        if namespace.shared {
            return self.presets.is_empty() && self.pins.is_empty();
        }
        let hosted = namespace.mode == Mode::Hosted;
        let fits = |preset: AssistantMemoryPreset, revision: NonZeroU64| {
            preset != AssistantMemoryPreset::Temporary
                && preset.allowed_for(class(namespace.mode))
                && revision.get() <= self.revision
        };
        self.presets.len() <= MAX_DEFAULTS
            && (!hosted || self.presets.is_empty())
            && self.presets.iter().all(|(slot, row)| {
                row.identity.slot().is_ok_and(|expected| slot == &expected)
                    && fits(row.preset, row.revision)
            })
            && self.pins.len() <= MAX_PINS
            && self.pins.iter().all(|(key, pin)| {
                let conversation = match &pin.thread {
                    Some(name) => Conversation::Thread(name),
                    None => Conversation::Canonical,
                };
                hosted == pin.thread.is_none()
                    && pin.thread.as_deref().is_none_or(valid_fact_name)
                    && conversation
                        .key(namespace, &pin.identity)
                        .is_ok_and(|expected| key == &expected)
                    && fits(pin.preset, pin.revision)
                    && pin.narrowed.as_ref().is_none_or(|limit| {
                        limit.read.len() <= MAX_SELECTION
                            && limit.read.iter().collect::<BTreeSet<_>>().len() == limit.read.len()
                            && limit
                                .read
                                .iter()
                                .chain(&limit.write)
                                .all(|name| valid_fact_name(name))
                    })
            })
    }
}

#[cfg(test)]
pub(super) mod tests {
    use clap::Parser as _;

    use super::{super::tests::Fixture, *};
    use crate::cli::Cli;

    type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

    pub(in super::super) fn mounted(identity: &Identity) -> TestResult<mounts::Root> {
        Ok(serde_json::from_value(json!({
            "source": {"source": "profile", "profile": "fixture"},
            "identity": identity, "directory": [1, 2],
        }))?)
    }

    fn pin(
        preset: Preset,
        expected_revision: u64,
        thread: Option<&str>,
        read: &[&str],
        write: Option<&str>,
    ) -> Action {
        Action::Profile(Command::Pin {
            preset,
            expected_revision,
            thread: thread.map(str::to_owned),
            read: read.iter().map(|name| (*name).to_owned()).collect(),
            write: write.map(str::to_owned),
            no_memory: false,
            automatic_recall: false,
        })
    }

    fn default(preset: Preset, expected_revision: u64) -> Action {
        Action::Profile(Command::Default {
            preset,
            expected_revision,
        })
    }

    fn selected(mode: Mode) -> TestResult<Fixture> {
        let f = Fixture::new(mode)?;
        for space in ["a", "b", "c"] {
            f.create(space)?;
        }
        f.select(&["a", "b"], "b", 0)?;
        Ok(f)
    }

    #[test]
    fn no_pin_is_the_selection_and_a_pin_only_narrows_it() -> TestResult {
        let f = selected(Mode::Hosted)?;
        let context = f.context(false);
        let now = |f: &Fixture| f.state()?.effective(&context, Conversation::Canonical);
        let open = now(&f)?;
        assert!(!open.pinned && open.revision == 0 && open.mounts);
        assert_eq!(open.preset, AssistantMemoryPreset::CloudPersonal);
        assert_eq!(open.read, ["a", "b"]);
        assert_eq!(open.write.as_deref(), Some("b"));

        // `c` exists but is not selected, `a` is no write target.
        let cloud = Preset::CloudPersonal;
        for (read, write) in [(&["a", "c"][..], None), (&["a"][..], Some("a"))] {
            assert!(f.prepare(pin(cloud, 0, None, read, write), None).is_err());
        }
        let done = f.change("pin", pin(cloud, 0, None, &["a"], None), None)?;
        assert_eq!(done["record_revision"], 1);
        assert_eq!(done["details"]["read"], json!(["a"]));
        assert_eq!(done["details"]["write"], Value::Null);
        assert_eq!(done["details"]["grants_unchanged"], true);
        assert!(matches!(
            f.prepare(pin(cloud, 0, None, &["b"], None), None),
            Err(HostError::Busy(_))
        ));
        let held = now(&f)?;
        assert!(held.pinned && held.revision == 1 && held.write.is_none());
        assert_eq!(held.read, ["a"]);
        // A new selection cannot reach past the pin, and the pin not past it.
        f.select(&["b"], "b", 1)?;
        assert!(now(&f)?.read.is_empty());
        // Without a limit the conversation follows the selection again.
        f.change("open", pin(cloud, 1, None, &[], None), None)?;
        assert_eq!(now(&f)?.read, ["b"]);
        assert!(f.prepare(pin(cloud, 2, None, &[], None), None).is_err());
        Ok(())
    }

    #[test]
    fn a_conversation_never_leaves_its_class() -> TestResult {
        let hosted = selected(Mode::Hosted)?;
        for preset in [
            Preset::LocalShared,
            Preset::LocalIndependent,
            Preset::StrictOffline,
            Preset::Temporary,
        ] {
            assert!(
                hosted
                    .prepare(pin(preset, 0, None, &[], None), None)
                    .is_err()
            );
        }
        assert!(
            hosted
                .prepare(default(Preset::CloudPersonal, 0), None)
                .is_err()
        );
        let thread = pin(Preset::CloudPersonal, 0, Some("home"), &[], None);
        assert!(hosted.prepare(thread, None).is_err());

        let private = selected(Mode::Private)?;
        for (preset, thread) in [
            (Preset::LocalShared, Some("home")),
            (Preset::CloudPersonal, Some("home")),
            (Preset::StrictOffline, None),
        ] {
            assert!(
                private
                    .prepare(pin(preset, 0, thread, &[], None), None)
                    .is_err()
            );
        }
        let offline = pin(Preset::StrictOffline, 0, Some("home"), &[], None);
        assert!(private.prepare(offline, None).is_ok());
        assert!(admit(Mode::Local, AssistantMemoryPreset::LocalShared, true).is_err());
        assert!(admit(Mode::Private, AssistantMemoryPreset::StrictOffline, true).is_err());
        assert!(admit(Mode::Hosted, AssistantMemoryPreset::CloudPersonal, true).is_ok());
        Ok(())
    }

    #[test]
    fn a_hosted_pin_switches_automatic_recall_on_and_the_next_one_off() -> TestResult {
        let f = selected(Mode::Hosted)?;
        let context = f.context(false);
        let shown = || -> TestResult<(bool, Value)> {
            let state = f.state()?;
            Ok((
                state
                    .effective(&context, Conversation::Canonical)?
                    .automatic_recall,
                state.view_profile(&context, &Command::Show { thread: None })?,
            ))
        };
        for (step, on) in [("on", true), ("off", false)] {
            let mut action = pin(Preset::CloudPersonal, u64::from(!on), None, &[], None);
            if let Action::Profile(Command::Pin {
                automatic_recall, ..
            }) = &mut action
            {
                *automatic_recall = on;
            }
            // Without a pin, and after each change, the switch is what it says.
            assert_eq!(shown()?.0, !on);
            let done = f.change(step, action, None)?;
            assert_eq!(done["details"]["automatic_recall"], on);
            let (effective, view) = shown()?;
            assert_eq!(effective, on);
            assert_eq!(view["automatic_recall"], on);
            assert_eq!(view["automatic_recall_available"], true);
        }
        let local = selected(Mode::Local)?;
        let listed = local
            .state()?
            .view_profile(&local.context(false), &Command::List)?;
        assert_eq!(listed["automatic_recall_available"], false);
        Ok(())
    }

    #[test]
    fn a_default_reaches_only_new_threads_and_hides_mounts() -> TestResult {
        let f = selected(Mode::Local)?;
        f.change("default", default(Preset::LocalIndependent, 0), None)?;
        assert!(matches!(
            f.prepare(default(Preset::LocalShared, 0), None),
            Err(HostError::Busy(_))
        ));
        let context = f.context(false);
        let mut state = f.state()?;
        let root = mounted(&context.identity)?;
        state.spaces.get_mut("a").ok_or("space")?.external = Some(root);
        state.turns.insert(
            "old".into(),
            inference::fixture_turn("started", context.now)?,
        );

        let started = state.effective(&context, Conversation::Thread("started"))?;
        assert_eq!(started.preset, AssistantMemoryPreset::LocalShared);
        assert_eq!(started.read, ["a", "b"]);
        let new = state.effective(&context, Conversation::Thread("new"))?;
        assert_eq!(new.preset, AssistantMemoryPreset::LocalIndependent);
        assert!(!new.mounts);
        assert_eq!(new.read, ["b"]);

        // The first question holds what the thread has at that moment.
        for (thread, preset) in [("started", "local_shared"), ("new", "local_independent")] {
            for new in [true, false] {
                assert_eq!(
                    json!(state.hold_thread(&context, thread)?),
                    json!({"preset": preset, "revision": 1, "new": new})
                );
            }
        }
        state.presets.clear();
        let new = state.effective(&context, Conversation::Thread("new"))?;
        assert_eq!(new.preset, AssistantMemoryPreset::LocalIndependent);
        Ok(())
    }

    #[test]
    fn another_device_sees_no_pin_of_this_one() -> TestResult {
        let f = selected(Mode::Hosted)?;
        f.change(
            "pin",
            pin(Preset::CloudPersonal, 0, None, &["a"], None),
            None,
        )?;
        let mut identity = json!(f.context(false).identity);
        identity["device"] = json!("other-device");
        let other = Context {
            identity: serde_json::from_value(identity)?,
            ..f.context(false)
        };
        let state = f.state()?;
        let own = state.view_profile(&f.context(false), &Command::List)?;
        assert_eq!(own["pins"].as_array().map(Vec::len), Some(1));
        assert_eq!(
            state.view_profile(&other, &Command::List)?["pins"],
            json!([])
        );
        let shown = state.view_profile(&other, &Command::Show { thread: None })?;
        assert_eq!(shown["pinned"], false);
        assert_eq!(shown["read"], json!([]));
        Ok(())
    }

    #[test]
    fn a_full_table_drops_only_an_unused_pin_nobody_chose() -> TestResult {
        let f = selected(Mode::Local)?;
        let context = f.context(false);
        let mut state = f.state()?;
        for index in 0..MAX_PINS {
            state.hold_thread(&context, &format!("t{index}"))?;
        }
        let key = |thread: &str| {
            Conversation::Thread(thread).key(&f.state()?.namespace, &context.identity)
        };
        for pin in state.pins.values_mut() {
            pin.chosen = !matches!(pin.thread.as_deref(), Some("t5" | "t6"));
        }
        state
            .turns
            .insert("turn".into(), inference::fixture_turn("t5", context.now)?);
        state.hold_thread(&context, "more")?;
        assert_eq!(state.pins.len(), MAX_PINS);
        assert!(state.pins.contains_key(&key("t5")?));
        assert!(!state.pins.contains_key(&key("t6")?));

        state
            .turns
            .insert("next".into(), inference::fixture_turn("more", context.now)?);
        assert!(matches!(
            state.hold_thread(&context, "last"),
            Err(HostError::Busy(_))
        ));
        assert_eq!(state.pins.len(), MAX_PINS);
        Ok(())
    }

    #[test]
    fn older_stores_keep_their_bytes_and_names() -> TestResult {
        let f = selected(Mode::Hosted)?;
        let context = f.context(false);
        let bytes = serde_json::to_vec(&f.state()?)?;
        let stored: Value = serde_json::from_slice(&bytes)?;
        assert!(stored.get("pins").is_none() && stored.get("presets").is_none());
        let state: State = serde_json::from_slice(&bytes)?;
        assert!(state.valid(&f.namespace()?));
        assert_eq!(serde_json::to_vec(&state)?, bytes);

        // The digest input as every existing store was named with it.
        let catalog = context.catalog;
        let id = digest(&(
            "uia-space-namespace/v1",
            &catalog.instance,
            &catalog.coordinator_node,
            catalog.coordinator_key,
            &catalog.canonical_session,
            Mode::Hosted,
            None::<Identity>,
        ))?;
        assert!(Namespace::hosted(catalog)? == f.namespace()?);
        assert_eq!(json!(f.namespace()?)["id"], json!(id));
        Ok(())
    }

    #[test]
    fn a_misplaced_pin_makes_a_store_invalid() -> TestResult {
        let f = selected(Mode::Hosted)?;
        let context = f.context(false);
        f.change("pin", pin(Preset::CloudPersonal, 0, None, &[], None), None)?;
        let mut state = f.state()?;
        assert!(state.valid(&f.namespace()?));
        // A space that is gone does not make the store unreadable.
        for pin in state.pins.values_mut() {
            pin.narrowed = Some(AssistantMemoryNarrowing {
                read: vec!["removed".into()],
                write: None,
            });
        }
        assert!(state.valid_profiles());
        assert!(
            state
                .effective(&context, Conversation::Canonical)?
                .read
                .is_empty()
        );
        for pin in state.pins.values_mut() {
            pin.preset = AssistantMemoryPreset::StrictOffline;
        }
        assert!(!state.valid_profiles());

        let mut shared = State::new(&Namespace::shared(context.catalog, context.member)?);
        assert!(shared.valid_profiles());
        shared.pins = f.state()?.pins;
        assert!(!shared.valid_profiles());
        Ok(())
    }

    #[test]
    fn the_command_line_names_a_pin_completely() {
        let parse = |tail: &[&str]| {
            let base = [
                "harw", "uia", "memory", "--device", "device-a", "spaces", "profile",
            ];
            Cli::try_parse_from([base.as_slice(), tail].concat())
        };
        assert!(parse(&["list"]).is_ok());
        assert!(parse(&["show", "--thread", "home"]).is_ok());
        let pin = [
            "pin",
            "--preset",
            "local-shared",
            "--expected-revision",
            "0",
            "--thread",
            "home",
        ];
        assert!(parse(&pin).is_ok());
        let limited = [pin.as_slice(), &["--reads", "a,b", "--write-to", "b"]].concat();
        assert!(parse(&limited).is_ok());
        assert!(parse(&[pin.as_slice(), &["--no-memory"]].concat()).is_ok());
        assert!(parse(&[limited.as_slice(), &["--no-memory"]].concat()).is_err());
        assert!(parse(&["pin", "--preset", "local-shared"]).is_err());
    }
}
