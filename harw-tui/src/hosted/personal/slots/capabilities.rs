//! Tools and abilities of the selected assistant, in words. The host decides
//! which tool is listed and why one is missing. The texts only inform: a
//! listed tool was not run and can still be refused or fail.

use std::collections::BTreeMap;

use harw_config::UiLanguage;
use harw_protocol::uia::{
    AssistantCapabilitySurface, AssistantToolAccess, AssistantToolParity, AssistantToolRow,
    AssistantToolUnavailable,
};
use harw_types::{ContentDigest, PermissionTier};

use crate::i18n::{tr_args_for, tr_for};

/// Typed inputs of this function. The driver checks each one against its
/// live selection. All of them only read.
#[derive(Clone)]
pub enum Action {
    Open,
    Page {
        surface: AssistantCapabilitySurface,
        offset: u16,
        /// Names the inventory of the first page.
        inventory: Option<ContentDigest>,
    },
}

/// Name in the access menu.
#[must_use]
pub fn title(language: UiLanguage) -> &'static str {
    tr_for(
        language,
        "uia_capabilities_view.title",
        "Tools and abilities",
    )
}

/// Label of the row that switches to this surface.
#[must_use]
pub fn surface_choice(language: UiLanguage, surface: AssistantCapabilitySurface) -> &'static str {
    let (key, english) = match surface {
        AssistantCapabilitySurface::Conversation => (
            "uia_capabilities_view.choice_conversation",
            "Tools in this conversation",
        ),
        AssistantCapabilitySurface::Work => (
            "uia_capabilities_view.choice_work",
            "Tools in a work session",
        ),
    };
    tr_for(language, key, english)
}

fn heading(language: UiLanguage, surface: AssistantCapabilitySurface) -> &'static str {
    let (key, english) = match surface {
        AssistantCapabilitySurface::Conversation => (
            "uia_capabilities_view.heading_conversation",
            "In this conversation",
        ),
        AssistantCapabilitySurface::Work => {
            ("uia_capabilities_view.heading_work", "In a work session")
        }
    };
    tr_for(language, key, english)
}

/// The place of the reason in the list, and its words.
const fn reason_text(reason: AssistantToolUnavailable) -> (u8, &'static str, &'static str) {
    match reason {
        AssistantToolUnavailable::WorkSessionUnavailable => (
            0,
            "uia_capabilities_view.reason_work_session",
            "No work session is open",
        ),
        AssistantToolUnavailable::ExecutionScopeUnavailable => (
            1,
            "uia_capabilities_view.reason_execution_scope",
            "No area to run in is set",
        ),
        AssistantToolUnavailable::TurnDoesNotAllowTools => (
            2,
            "uia_capabilities_view.reason_turn",
            "Not allowed in this kind of turn",
        ),
        AssistantToolUnavailable::ToolNotAdmitted => (
            3,
            "uia_capabilities_view.reason_tool",
            "Not admitted or not known",
        ),
        AssistantToolUnavailable::OperatorCommandNotAdmitted => (
            4,
            "uia_capabilities_view.reason_command",
            "This command is not admitted",
        ),
        AssistantToolUnavailable::NodeUnreachable => (
            5,
            "uia_capabilities_view.reason_node",
            "The server it needs cannot be reached",
        ),
        AssistantToolUnavailable::FeatureNotOffered => (
            6,
            "uia_capabilities_view.reason_feature",
            "This server lacks the needed function",
        ),
        AssistantToolUnavailable::NotConfigured => (
            7,
            "uia_capabilities_view.reason_not_configured",
            "Not set up",
        ),
        AssistantToolUnavailable::NotGranted => (
            8,
            "uia_capabilities_view.reason_not_granted",
            "No permission was given",
        ),
    }
}

/// Why a tool is missing.
#[must_use]
pub fn reason(language: UiLanguage, reason: AssistantToolUnavailable) -> &'static str {
    let (_, key, english) = reason_text(reason);
    tr_for(language, key, english)
}

fn tier(language: UiLanguage, permission: PermissionTier) -> &'static str {
    let (key, english) = match permission {
        PermissionTier::Observer => ("uia_capabilities_view.tier_observer", "read only"),
        PermissionTier::Operator => ("uia_capabilities_view.tier_operator", "operator"),
        PermissionTier::Maintainer => ("uia_capabilities_view.tier_maintainer", "maintainer"),
        PermissionTier::Owner => ("uia_capabilities_view.tier_owner", "owner"),
    };
    tr_for(language, key, english)
}

type Missing<'a> = (u8, Option<&'a str>, Option<&'a str>);

/// The text rows of one page. The host sends the tools sorted by name, and a
/// comparison it did not make is said in words, never counted as zero.
#[must_use]
pub fn page(
    language: UiLanguage,
    surface: AssistantCapabilitySurface,
    offset: u16,
    rows: &[AssistantToolRow],
    more: bool,
    parity: Option<&AssistantToolParity>,
) -> Vec<String> {
    let mut lines = vec![heading(language, surface).to_owned()];
    lines.push(match parity {
        Some(parity) => tr_args_for(
            language,
            "uia_capabilities_view.parity",
            "Compared with the command line: {available} of {baseline} tools.",
            &[
                ("available", &parity.available.to_string()),
                ("baseline", &parity.baseline.to_string()),
            ],
        ),
        None => tr_for(
            language,
            "uia_capabilities_view.parity_unknown",
            "No comparison with the command line was made.",
        )
        .to_owned(),
    });

    let mut direct = Vec::new();
    let mut delegated: BTreeMap<String, Vec<&str>> = BTreeMap::new();
    let mut people: BTreeMap<PermissionTier, Vec<&str>> = BTreeMap::new();
    let mut missing: BTreeMap<Missing<'_>, (AssistantToolUnavailable, Vec<&str>)> = BTreeMap::new();
    for row in rows {
        let name = row.name.as_str();
        match &row.access {
            AssistantToolAccess::Direct {} => direct.push(name),
            AssistantToolAccess::Delegated { roles } => {
                delegated.entry(roles.join(", ")).or_default().push(name);
            }
            AssistantToolAccess::OperatorOnly { permission } => {
                people.entry(*permission).or_default().push(name);
            }
            AssistantToolAccess::Unavailable {
                reason,
                node,
                feature,
            } => {
                let key = (
                    reason_text(*reason).0,
                    node.as_ref().map(|node| node.as_str()),
                    feature.as_deref(),
                );
                let group = missing.entry(key).or_insert((*reason, Vec::new()));
                group.1.push(name);
            }
        }
    }
    if !direct.is_empty() {
        lines.push(tr_args_for(
            language,
            "uia_capabilities_view.direct",
            "Offered to the assistant: {tools}",
            &[("tools", &direct.join(", "))],
        ));
    }
    for (roles, tools) in delegated {
        lines.push(tr_args_for(
            language,
            "uia_capabilities_view.delegated",
            "Only through a worker with the role {roles}: {tools}",
            &[("roles", &roles), ("tools", &tools.join(", "))],
        ));
    }
    for (permission, tools) in people {
        lines.push(tr_args_for(
            language,
            "uia_capabilities_view.operator",
            "Only a person can use these, with the right “{tier}”: {tools}",
            &[
                ("tier", tier(language, permission)),
                ("tools", &tools.join(", ")),
            ],
        ));
    }
    for ((_, node, feature), (why, tools)) in missing {
        let mut line = tr_args_for(
            language,
            "uia_capabilities_view.missing",
            "Missing · {reason}: {tools}",
            &[
                ("reason", reason(language, why)),
                ("tools", &tools.join(", ")),
            ],
        );
        if let Some(node) = node {
            line.push_str(" · ");
            line.push_str(&tr_args_for(
                language,
                "uia_capabilities_view.node",
                "Server: {node}",
                &[("node", node)],
            ));
        }
        if let Some(feature) = feature {
            line.push_str(" · ");
            line.push_str(&tr_args_for(
                language,
                "uia_capabilities_view.feature",
                "Missing function: {feature}",
                &[("feature", feature)],
            ));
        }
        lines.push(line);
    }

    let mut add = |key: &str, english: &'static str| {
        lines.push(tr_for(language, key, english).to_owned());
    };
    if rows.is_empty() {
        add(
            "uia_capabilities_view.empty",
            "The server listed no tool here.",
        );
    }
    if offset > 0 {
        add(
            "uia_capabilities_view.continued",
            "Continued from the page before.",
        );
    }
    if more {
        add(
            "uia_capabilities_view.partial",
            "This is only part of the list.",
        );
    }
    add(
        "uia_capabilities_view.unchecked",
        "Not checked: no tool was run or tested. A listed tool can still be refused or fail.",
    );
    if parity.is_some() {
        add(
            "uia_capabilities_view.unchecked_config",
            "Tools that exist only through configuration, such as MCP, are not part of the comparison.",
        );
    }
    match surface {
        AssistantCapabilitySurface::Conversation => {}
        AssistantCapabilitySurface::Work => add(
            "uia_capabilities_view.unchecked_work",
            "No work session was opened, so no tool of a work session was checked.",
        ),
    }
    add(
        "uia_capabilities_view.informs",
        "This list only informs. It changes and grants nothing.",
    );
    lines
}

/// The row that reads the next page.
#[must_use]
pub fn more(language: UiLanguage) -> &'static str {
    tr_for(language, "uia_capabilities_view.more", "More tools")
}

/// Shown instead of a page of a list that is no longer current.
#[must_use]
pub fn changed(language: UiLanguage) -> &'static str {
    tr_for(
        language,
        "uia_capabilities_view.changed",
        "The list changed meanwhile. Nothing is shown from the old one. Start again.",
    )
}

#[must_use]
pub fn again(language: UiLanguage) -> &'static str {
    tr_for(language, "uia_capabilities_view.again", "Start again")
}

#[must_use]
pub fn not_offered(language: UiLanguage) -> &'static str {
    tr_for(
        language,
        "uia_capabilities_view.not_offered",
        "This server does not offer the list of tools to this device.",
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use harw_types::NodeId;
    use std::collections::BTreeSet;

    type Catalog = BTreeMap<String, BTreeMap<String, String>>;

    const ENGLISH: UiLanguage = UiLanguage::English;

    const REASONS: [AssistantToolUnavailable; 9] = [
        AssistantToolUnavailable::WorkSessionUnavailable,
        AssistantToolUnavailable::ExecutionScopeUnavailable,
        AssistantToolUnavailable::TurnDoesNotAllowTools,
        AssistantToolUnavailable::ToolNotAdmitted,
        AssistantToolUnavailable::OperatorCommandNotAdmitted,
        AssistantToolUnavailable::NodeUnreachable,
        AssistantToolUnavailable::FeatureNotOffered,
        AssistantToolUnavailable::NotConfigured,
        AssistantToolUnavailable::NotGranted,
    ];

    fn catalog() -> serde_json::Result<Catalog> {
        serde_json::from_str(include_str!("../../../locales/uia_capabilities_view.json"))
    }

    /// Every key of this catalog in the source with the English text that
    /// follows it.
    fn used() -> BTreeMap<&'static str, &'static str> {
        include_str!("capabilities.rs")
            .split("\"uia_capabilities_view.")
            .skip(1)
            .filter_map(|rest| {
                let (name, rest) = rest.split_once('"')?;
                let rest = rest.trim_start_matches(|c: char| c == ',' || c.is_whitespace());
                let (english, _) = rest.strip_prefix('"')?.split_once('"')?;
                Some((name, english))
            })
            .filter(|(name, _)| {
                !name.is_empty() && name.bytes().all(|c| c.is_ascii_lowercase() || c == b'_')
            })
            .collect()
    }

    fn arguments(text: &str) -> BTreeSet<&str> {
        text.split('{')
            .skip(1)
            .filter_map(|part| Some(part.split_once('}')?.0))
            .collect()
    }

    fn row(name: &str, access: AssistantToolAccess) -> AssistantToolRow {
        AssistantToolRow {
            name: name.to_owned(),
            access,
            baseline: None,
        }
    }

    fn unavailable(
        reason: AssistantToolUnavailable,
        node: Option<NodeId>,
        feature: Option<&str>,
    ) -> AssistantToolAccess {
        AssistantToolAccess::Unavailable {
            reason,
            node,
            feature: feature.map(str::to_owned),
        }
    }

    #[test]
    fn the_english_text_is_the_one_of_the_catalog() -> serde_json::Result<()> {
        let catalog = catalog()?;
        let used = used();
        assert_eq!(used.len(), catalog.len());
        for (name, english) in used {
            let texts = catalog.get(&format!("uia_capabilities_view.{name}"));
            let known = texts.and_then(|texts| texts.get("en"));
            assert_eq!(known.map(String::as_str), Some(english), "{name}");
        }
        Ok(())
    }

    #[test]
    fn every_language_has_every_text_with_the_same_arguments() -> serde_json::Result<()> {
        let codes: BTreeSet<_> = UiLanguage::ALL.map(UiLanguage::as_str).into();
        for (key, texts) in catalog()? {
            let known: BTreeSet<_> = texts.keys().map(String::as_str).collect();
            assert_eq!(known, codes, "{key}");
            let wanted = texts.get("en").map(|text| arguments(text));
            for (code, text) in &texts {
                assert!(!text.trim().is_empty(), "{key} {code}");
                assert_eq!(Some(arguments(text)), wanted, "{key} {code}");
            }
        }
        Ok(())
    }

    #[test]
    fn every_reason_has_its_own_words() {
        let words: BTreeSet<_> = REASONS.map(|why| reason(ENGLISH, why)).into();
        assert_eq!(words.len(), REASONS.len());
    }

    #[test]
    fn an_unknown_comparison_is_not_a_count_of_zero() {
        let surface = AssistantCapabilitySurface::Conversation;
        let unknown = page(ENGLISH, surface, 0, &[], false, None);
        assert_eq!(
            unknown,
            [
                "In this conversation",
                "No comparison with the command line was made.",
                "The server listed no tool here.",
                "Not checked: no tool was run or tested. A listed tool can still be refused or fail.",
                "This list only informs. It changes and grants nothing.",
            ]
        );
        let none = AssistantToolParity {
            baseline: 4,
            available: 0,
        };
        let known = page(ENGLISH, surface, 0, &[], false, Some(&none));
        assert!(
            known
                .iter()
                .any(|line| line == "Compared with the command line: 0 of 4 tools.")
        );
        assert!(known.iter().any(|line| line.contains("such as MCP")));
    }

    #[test]
    fn tools_are_grouped_and_a_missing_one_says_why() -> Result<(), Box<dyn std::error::Error>> {
        let node = NodeId::try_from_str("node-2")?;
        let granted = AssistantToolUnavailable::NotGranted;
        let rows = [
            row("a", AssistantToolAccess::Direct {}),
            row("b", unavailable(granted, None, None)),
            row(
                "c",
                unavailable(
                    AssistantToolUnavailable::NodeUnreachable,
                    Some(node),
                    Some("assistant.x.v1"),
                ),
            ),
            row("d", AssistantToolAccess::Direct {}),
            row("e", unavailable(granted, None, None)),
            row(
                "f",
                AssistantToolAccess::Delegated {
                    roles: vec!["worker".to_owned()],
                },
            ),
            row(
                "g",
                AssistantToolAccess::OperatorOnly {
                    permission: PermissionTier::Owner,
                },
            ),
        ];
        let lines = page(
            ENGLISH,
            AssistantCapabilitySurface::Work,
            100,
            &rows,
            true,
            None,
        );
        assert_eq!(
            lines,
            [
                "In a work session",
                "No comparison with the command line was made.",
                "Offered to the assistant: a, d",
                "Only through a worker with the role worker: f",
                "Only a person can use these, with the right “owner”: g",
                "Missing · The server it needs cannot be reached: c · Server: node-2 · Missing function: assistant.x.v1",
                "Missing · No permission was given: b, e",
                "Continued from the page before.",
                "This is only part of the list.",
                "Not checked: no tool was run or tested. A listed tool can still be refused or fail.",
                "No work session was opened, so no tool of a work session was checked.",
                "This list only informs. It changes and grants nothing.",
            ]
        );
        Ok(())
    }
}
