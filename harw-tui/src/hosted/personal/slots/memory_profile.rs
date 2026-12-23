//! What the conversation may use from the memories of this device, in words.
//! The host computes everything shown here. An unknown value stays a word of
//! its own, and nothing in this module is a right.

use crate::i18n::{tr_args_for, tr_for};
use harw_config::UiLanguage;
use harw_protocol::uia::{
    AssistantMemoryDisclosure as Disclosure, AssistantMemoryNarrowing,
    AssistantMemoryPreset as Preset, AssistantMemoryProcessor,
    AssistantMemoryProfileSource, AssistantMemoryProfileView, AssistantMemoryRetention as Retention,
    AssistantMemorySourceKind as Kind, AssistantMemorySourceResidence as Residence,
    AssistantMemoryTranscript, AssistantTranscriptResidence as Transcript,
};

/// Typed inputs of this function. The driver checks each one against its
/// live selection.
#[derive(Clone)]
pub enum Action {
    Open,
}

/// How a conversation relates to the selection of its device.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Reach {
    /// Also when the device changes its selection.
    Device,
    Narrowed,
    Nothing,
}

/// Name in the access menu.
#[must_use]
pub fn title(language: UiLanguage) -> &'static str {
    tr_for(language, "uia_memory_profile.title", "Memory profile")
}

/// A partial reply leaves out hidden names, so an empty list proves nothing.
#[must_use]
pub fn reach(narrowed: Option<&AssistantMemoryNarrowing>, partial: bool) -> Reach {
    match narrowed {
        None => Reach::Device,
        Some(limit) if limit.read.is_empty() && limit.write.is_none() && !partial => {
            Reach::Nothing
        }
        Some(_) => Reach::Narrowed,
    }
}

fn rule(language: UiLanguage, reach: Reach) -> &'static str {
    let (key, english) = match reach {
        Reach::Device => (
            "uia_memory_profile.follow",
            "Follows the memory selection of this device, also when you change it.",
        ),
        Reach::Narrowed => (
            "uia_memory_profile.only",
            "Uses only the memories you keep here.",
        ),
        Reach::Nothing => (
            "uia_memory_profile.none",
            "This conversation uses no selected memory.",
        ),
    };
    tr_for(language, key, english)
}

/// Short text for the presence line.
#[must_use]
pub fn header(language: UiLanguage, view: &AssistantMemoryProfileView, partial: bool) -> String {
    let (key, english) = match reach(view.narrowed.as_ref(), partial) {
        _ if partial => ("uia_memory_profile.head_partial", "Memory · partly visible"),
        Reach::Device => ("uia_memory_profile.head_follow", "Memory · device selection"),
        Reach::Nothing => ("uia_memory_profile.head_none", "Memory · none"),
        Reach::Narrowed => {
            let target = view.write.iter().filter(|name| !view.read.contains(name));
            let count = view.read.len() + target.count();
            return tr_args_for(
                language,
                "uia_memory_profile.head_count",
                "Memory · {count} sources",
                &[("count", &count.to_string())],
            );
        }
    };
    tr_for(language, key, english).to_owned()
}

/// What a choice does and what it does not touch.
#[must_use]
pub fn effect(language: UiLanguage, narrowed: Option<&AssistantMemoryNarrowing>) -> Vec<String> {
    let mut rows = vec![rule(language, reach(narrowed, false)).to_owned()];
    if narrowed.is_some() {
        rows.push(add_again(language).to_owned());
    }
    rows.push(
        tr_for(
            language,
            "uia_memory_profile.limits",
            "Applies only to this device. Permissions, model and history stay unchanged.",
        )
        .to_owned(),
    );
    rows.push(shared_limit(language).to_owned());
    rows
}

#[must_use]
pub fn add_again(language: UiLanguage) -> &'static str {
    tr_for(
        language,
        "uia_memory_profile.add_again",
        "To add a memory again, first follow the device selection.",
    )
}

fn shared_limit(language: UiLanguage) -> &'static str {
    tr_for(
        language,
        "uia_memory_profile.shared_limit",
        "Memories shared between assistants are not affected. An approved entry from there can still be used when you name it.",
    )
}

/// Only for a host that did not offer the function on this connection. A
/// refused request does not prove that.
#[must_use]
pub fn older(language: UiLanguage) -> &'static str {
    tr_for(
        language,
        "uia_memory_profile.older",
        "This server is older and cannot limit memory per conversation. The selected sources apply.",
    )
}

fn unknown(language: UiLanguage) -> &'static str {
    tr_for(language, "uia_memory_profile.unknown", "unknown")
}

fn preset(language: UiLanguage, preset: Preset) -> &'static str {
    let (key, english) = match preset {
        Preset::CloudPersonal => (
            "uia_memory_profile.preset_cloud",
            "Hosted conversation with the selected memories of its assistant",
        ),
        Preset::LocalShared => (
            "uia_memory_profile.preset_shared",
            "Local conversation with its own memories and connected sources",
        ),
        Preset::LocalIndependent => (
            "uia_memory_profile.preset_independent",
            "Local conversation with only the memories of this device",
        ),
        Preset::StrictOffline => (
            "uia_memory_profile.preset_offline",
            "Separate private memory without network use",
        ),
        Preset::Temporary => (
            "uia_memory_profile.preset_temporary",
            "Temporary conversation that is not stored",
        ),
    };
    tr_for(language, key, english)
}

fn processor(language: UiLanguage, processor: Option<&AssistantMemoryProcessor>) -> String {
    let Some(processor) = processor else {
        return unknown(language).to_owned();
    };
    let (key, english) = match processor.remote {
        Some(true) => ("uia_memory_profile.model_remote", "text leaves the server"),
        Some(false) => ("uia_memory_profile.model_local", "runs on the server"),
        None => ("uia_memory_profile.model_place_unknown", "location unknown"),
    };
    format!(
        "{} / {} · {}",
        processor.provider,
        processor.model,
        tr_for(language, key, english)
    )
}

fn source(
    language: UiLanguage,
    view: &AssistantMemoryProfileView,
    row: &AssistantMemoryProfileSource,
) -> String {
    let mut parts = vec![row.space.clone()];
    let mut add = |(key, english): (&str, &'static str)| {
        parts.push(tr_for(language, key, english).to_owned());
    };
    add(match row.kind {
        Kind::Personal => ("uia_memory_profile.kind_personal", "personal"),
        Kind::Shared => ("uia_memory_profile.kind_shared", "shared with devices"),
        Kind::Project => ("uia_memory_profile.kind_project", "project, read only"),
    });
    add(match row.residence {
        Residence::Host => ("uia_memory_profile.at_host", "on the server"),
        Residence::Device => ("uia_memory_profile.at_device", "on this device"),
        Residence::Remote => ("uia_memory_profile.at_remote", "on another host"),
    });
    add(if row.online {
        ("uia_memory_profile.online", "available")
    } else {
        ("uia_memory_profile.offline", "offline")
    });
    add(match row.locked {
        Some(true) => ("uia_memory_profile.locked", "locked"),
        Some(false) => ("uia_memory_profile.unlocked", "unlocked"),
        None => ("uia_memory_profile.lock_unknown", "lock state unknown"),
    });
    let reads = view.read.contains(&row.space);
    let writes = view.write.as_ref() == Some(&row.space);
    if reads {
        add(("uia_memory_profile.mark_read", "is read"));
    }
    if writes {
        add(("uia_memory_profile.mark_write", "receives new entries"));
    }
    if !reads && !writes {
        add(("uia_memory_profile.mark_unused", "not used here"));
    }
    parts.push(match row.verified_at {
        Some(time) => tr_args_for(
            language,
            "uia_memory_profile.checked",
            "checked {time}",
            &[("time", &time.to_string())],
        ),
        None => tr_for(
            language,
            "uia_memory_profile.checked_unknown",
            "last check unknown",
        )
        .to_owned(),
    });
    parts.join(" · ")
}

fn transcript(language: UiLanguage, transcript: AssistantMemoryTranscript) -> String {
    let (key, english) = match transcript.residence {
        Transcript::Host => ("uia_memory_profile.at_host", "on the server"),
        Transcript::Device => ("uia_memory_profile.at_device", "on this device"),
        Transcript::Transient => (
            "uia_memory_profile.history_transient",
            "only until the program ends",
        ),
    };
    let (shared, other) = if transcript.synced {
        (
            "uia_memory_profile.synced",
            "also visible on your other devices",
        )
    } else {
        (
            "uia_memory_profile.not_synced",
            "not visible on your other devices",
        )
    };
    format!(
        "{} · {}",
        tr_for(language, key, english),
        tr_for(language, shared, other)
    )
}

fn switch(language: UiLanguage, value: Option<bool>) -> &'static str {
    match value {
        Some(true) => tr_for(language, "uia_memory_profile.on", "on"),
        Some(false) => tr_for(language, "uia_memory_profile.off", "off"),
        None => unknown(language),
    }
}

/// The whole profile, one fact in each row.
#[must_use]
pub fn summary(
    language: UiLanguage,
    view: &AssistantMemoryProfileView,
    partial: bool,
) -> Vec<String> {
    let line =
        |key: &str, english: &str, value: &str| tr_args_for(language, key, english, &[("value", value)]);
    let nothing = tr_for(language, "uia_memory_profile.nothing", "none");
    let reads = if view.read.is_empty() {
        nothing.to_owned()
    } else {
        view.read.join(", ")
    };
    let recall = if view.automatic_recall_available {
        switch(language, Some(view.automatic_recall))
    } else {
        tr_for(
            language,
            "uia_memory_profile.off_unavailable",
            "off, not available",
        )
    };
    let mut rows = vec![rule(language, reach(view.narrowed.as_ref(), partial)).to_owned()];
    if partial {
        rows.push(
            tr_for(
                language,
                "uia_memory_profile.partial",
                "The profile uses memories this device may not see.",
            )
            .to_owned(),
        );
    }
    rows.extend([
        line(
            "uia_memory_profile.profile",
            "Profile: {value}",
            preset(language, view.preset),
        ),
        line(
            "uia_memory_profile.host",
            "Runs on: {value}",
            &view.runtime_node,
        ),
        line(
            "uia_memory_profile.model",
            "Model: {value}",
            &processor(language, view.processor.as_ref()),
        ),
        line("uia_memory_profile.reads", "Reads: {value}", &reads),
        line(
            "uia_memory_profile.writes",
            "New entries go to: {value}",
            view.write.as_deref().unwrap_or(nothing),
        ),
    ]);
    rows.extend(view.sources.iter().map(|row| source(language, view, row)));
    rows.push(line(
        "uia_memory_profile.history",
        "History: {value}",
        &transcript(language, view.transcript),
    ));
    let (key, english) = match view.disclosure {
        Disclosure::None => (
            "uia_memory_profile.disclosure_none",
            "No memory goes to a model.",
        ),
        Disclosure::PerApproval => (
            "uia_memory_profile.disclosure_approval",
            "A model receives a memory only with its own approval.",
        ),
    };
    rows.push(tr_for(language, key, english).to_owned());
    rows.push(match view.retention {
        Retention::Unknown => tr_for(
            language,
            "uia_memory_profile.keep_unknown",
            "It is unknown how long the assistant's own memories are kept.",
        )
        .to_owned(),
        Retention::UntilDeleted => tr_for(
            language,
            "uia_memory_profile.keep_until",
            "The assistant's own memories are kept until you delete them.",
        )
        .to_owned(),
        Retention::Days { days } => tr_args_for(
            language,
            "uia_memory_profile.keep_days",
            "The assistant's own memories are kept for {days} days.",
            &[("days", &days.to_string())],
        ),
    });
    rows.push(line(
        "uia_memory_profile.learns",
        "Learns your preferences: {value}",
        switch(language, view.capture),
    ));
    rows.push(line(
        "uia_memory_profile.recall",
        "Uses memories without being asked: {value}",
        recall,
    ));
    rows.push(shared_limit(language).to_owned());
    rows
}

#[cfg(test)]
mod tests {
    use super::*;
    use harw_protocol::uia::AssistantConversationClass;
    use std::collections::BTreeMap;

    const CATALOG: &str = include_str!("../../../locales/assistant/uia_memory_profile.json");

    fn view() -> AssistantMemoryProfileView {
        AssistantMemoryProfileView {
            preset: Preset::CloudPersonal,
            class: AssistantConversationClass::Cloud,
            revision: 0,
            pinned: false,
            automatic_recall: false,
            automatic_recall_available: false,
            narrowed: None,
            selection_revision: 2,
            read: vec!["ideas".into(), "house".into()],
            write: Some("notes".into()),
            sources: vec![AssistantMemoryProfileSource {
                space: "ideas".into(),
                kind: Kind::Personal,
                residence: Residence::Host,
                online: true,
                writable: false,
                locked: None,
                verified_at: None,
            }],
            runtime_node: "gateway".into(),
            processor: None,
            transcript: AssistantMemoryTranscript {
                residence: Transcript::Host,
                synced: true,
            },
            disclosure: Disclosure::PerApproval,
            retention: Retention::Unknown,
            capture: None,
            allowed_presets: vec![Preset::CloudPersonal],
            can_change: true,
        }
    }

    fn limit(read: &[&str], write: Option<&str>) -> Option<AssistantMemoryNarrowing> {
        Some(AssistantMemoryNarrowing {
            read: read.iter().map(|name| (*name).to_owned()).collect(),
            write: write.map(str::to_owned),
        })
    }

    #[test]
    fn unknown_values_are_words_and_never_a_no() {
        let shown = summary(UiLanguage::English, &view(), false).join("\n");
        for text in [
            "Model: unknown",
            "lock state unknown",
            "last check unknown",
            "It is unknown how long",
            "Learns your preferences: unknown",
            "Uses memories without being asked: off, not available",
        ] {
            assert!(shown.contains(text), "{text}");
        }
        let mut known = view();
        known.processor = AssistantMemoryProcessor::shown("cloud", "large", None);
        known.capture = Some(false);
        known.automatic_recall_available = true;
        let shown = summary(UiLanguage::English, &known, false).join("\n");
        assert!(shown.contains("cloud / large · location unknown"));
        assert!(shown.contains("Learns your preferences: off"));
        assert!(shown.contains("without being asked: off") && !shown.contains("not available"));
    }

    #[test]
    fn the_header_names_the_reach_and_a_hidden_part_is_never_nothing() {
        let text = |narrowed, partial| {
            let mut view = view();
            view.narrowed = narrowed;
            header(UiLanguage::English, &view, partial)
        };
        assert_eq!(text(None, false), "Memory · device selection");
        assert_eq!(
            text(limit(&["ideas", "house"], Some("notes")), false),
            "Memory · 3 sources"
        );
        assert_eq!(text(limit(&[], None), false), "Memory · none");
        assert_eq!(text(limit(&[], None), true), "Memory · partly visible");
        assert_eq!(reach(limit(&[], None).as_ref(), true), Reach::Narrowed);
    }

    #[test]
    fn every_choice_says_what_it_leaves_alone() {
        for narrowed in [None, limit(&["ideas"], None), limit(&[], None)] {
            let rows = effect(UiLanguage::English, narrowed.as_ref()).join("\n");
            assert!(rows.contains("only to this device"));
            assert!(rows.contains("shared between assistants are not affected"));
            assert_eq!(rows.contains("To add a memory again"), narrowed.is_some());
        }
    }

    /// A key missing from the catalogs would silently stay English.
    #[test]
    fn every_text_exists_in_ten_languages() -> Result<(), serde_json::Error> {
        let catalog: BTreeMap<String, BTreeMap<String, String>> = serde_json::from_str(CATALOG)?;
        for (key, texts) in &catalog {
            assert_eq!(texts.len(), 10, "{key}");
        }
        let used = include_str!("memory_profile.rs")
            .split("\"uia_memory_profile.")
            .skip(1)
            .filter_map(|rest| rest.split_once('"'))
            .map(|(name, _)| name)
            .filter(|name| name.bytes().all(|c| c.is_ascii_lowercase() || c == b'_'));
        for name in used.filter(|name| !name.is_empty()) {
            assert!(
                catalog.contains_key(&format!("uia_memory_profile.{name}")),
                "{name}"
            );
        }
        Ok(())
    }
}
