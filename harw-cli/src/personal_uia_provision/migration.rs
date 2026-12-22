//! What the move of an assistant to another content of its own definition
//! would change. The installed files show only the new content, so a private
//! copy of the shown facts is kept for every definition that an assistant
//! still uses. The copy holds no instructions, only a digest of them, and it
//! gives no right. Without a copy the old content is unknown, which is never
//! the same as unchanged.

use std::{collections::BTreeSet, fs::File, os::fd::AsFd as _, path::Path};

use harw_agent_dsl::{
    executable::ExecutableAgentIr, persona::PersonaDefinition, roles::AgentRoleId,
};
use harw_fsutil::open_dir_at;
use harw_protocol::uia::{
    AssistantPersonaDifference, AssistantPolicyDifference, AssistantProvisioningPreview as Preview,
    DefinitionRef,
};
use harw_registry_defaults::ConfigAgents;
use harw_runtime::personal_persona::{PersonaFields, PersonalPersonaProjection};
use harw_session_host::{HostError, uia_catalog::PersonalUiaCatalog};
use harw_types::ContentDigest;
use serde::{Deserialize, Serialize};

use super::{
    STORE,
    files::{self, Stored, unreadable},
    installed_definition, load_profile, require_private_directory,
};
use crate::personal_uia_persona::remote_editor::differences;

/// Never start this name with a prefix that blocks a retirement.
const FILE: &str = "provisioning-definitions-v1.json";
const VERSION: u8 = 1;
const ROWS: usize = 160;

// Same limits as the protocol.
const TOOLS: usize = 64;
const TOOL_NAME_BYTES: usize = 128;
const VALUE_CHARS: usize = 256;
const PERSONA_ROWS: usize = 112;

const UNKNOWN: &str = "unknown";
/// Shown facts of a definition in the order of a review. The names are stable
/// labels, which every client translates itself.
const FACTS: [&str; 13] = [
    "reasoning_effort",
    "max_depth",
    "max_tokens",
    "max_tool_calls",
    "max_wall_seconds",
    "effort_cap",
    "skills",
    "delegation_targets",
    "forbidden_tools",
    "learning",
    "evolution",
    "reflection",
    "instructions",
];

/// The facts of one definition content that a review shows.
#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Known {
    digest: ContentDigest,
    persona: PersonaFields,
    /// Only facts that the definition states.
    policy: Vec<(String, String)>,
    tools: Vec<String>,
}

impl Known {
    /// None if the definition is not installed or cannot serve an assistant.
    pub(super) fn of(installed: &ConfigAgents, id: &str) -> Option<Self> {
        let (definition, _) = installed_definition(installed, id).ok()?;
        let executable = installed.executable_agents.get(id)?;
        let projection =
            PersonalPersonaProjection::from_catalog_definition(&definition, executable).ok()?;
        let mut persona = projection.fields().clone();
        persona.age = projection.age_anchor().cloned();
        persona.by_language = executable
            .persona()
            .map(|persona| persona.sections().by_language.clone())
            .unwrap_or_default();
        let (tools, _) = sorted(executable.tool_surface().admitted());
        Some(Self {
            digest: definition.digest,
            persona,
            policy: facts(executable)?
                .into_iter()
                .filter_map(|(name, value)| Some((name.to_owned(), value?)))
                .collect(),
            tools,
        })
    }

    fn fact(&self, name: &str) -> Option<&str> {
        self.policy
            .iter()
            .find_map(|(known, value)| (known == name).then_some(value.as_str()))
    }
}

/// None only if a fact cannot be written down.
fn facts(executable: &ExecutableAgentIr) -> Option<[(&'static str, Option<String>); FACTS.len()]> {
    let spawn = executable.spawn_contract();
    let budget = spawn.budget();
    let sections = executable.persona().map(PersonaDefinition::sections);
    let learning = sections.and_then(|sections| sections.learning.as_ref());
    let evolution = sections.and_then(|sections| sections.evolution.as_ref());
    let reflection = sections
        .map(|sections| &sections.reflection)
        .filter(|rows| !rows.is_empty());
    let [
        effort,
        depth,
        tokens,
        calls,
        wall,
        cap,
        skills,
        targets,
        forbidden,
        learning_name,
        evolution_name,
        reflection_name,
        instructions,
    ] = FACTS;
    Some([
        (effort, executable.reasoning_effort().and_then(single)),
        (depth, spawn.max_depth().map(|value| value.to_string())),
        (
            tokens,
            budget
                .and_then(|budget| budget.max_tokens())
                .map(|value| value.to_string()),
        ),
        (
            calls,
            budget
                .and_then(|budget| budget.max_tool_calls())
                .map(|value| value.to_string()),
        ),
        (
            wall,
            budget
                .and_then(|budget| budget.max_wall_secs())
                .map(|value| value.to_string()),
        ),
        (
            cap,
            budget
                .and_then(|budget| budget.effort_cap())
                .and_then(single),
        ),
        (skills, list(executable.skills())),
        (
            targets,
            // No filter and an empty one are different statements.
            spawn
                .delegation_targets()
                .map(|names| list(names).unwrap_or_else(|| "[]".to_owned())),
        ),
        (forbidden, list(executable.tool_surface().forbidden())),
        (learning_name, learning.map(compact).transpose().ok()?),
        (evolution_name, evolution.map(compact).transpose().ok()?),
        (reflection_name, reflection.map(compact).transpose().ok()?),
        (
            instructions,
            Some(short(ContentDigest::of(
                executable.specialization().as_bytes(),
            ))),
        ),
    ])
}

/// One line that a reply can carry, without hidden or direction characters.
fn plain(text: &str) -> bool {
    !text.is_empty()
        && text.trim() == text
        && text.chars().count() <= VALUE_CHARS
        && !text.chars().any(|ch| {
            ch.is_control()
                || matches!(
                    ch,
                    '\u{061c}' | '\u{200e}'..='\u{200f}' | '\u{2028}'..='\u{202e}'
                        | '\u{2066}'..='\u{206f}'
                )
        })
}

fn short(digest: ContentDigest) -> String {
    digest.to_string().chars().take(12).collect()
}

/// The text itself, or the number of its parts with a digest of the text, so
/// that two different values never look equal.
fn bounded(text: String, parts: usize) -> String {
    if plain(&text) {
        text
    } else {
        format!("{parts} ({})", short(ContentDigest::of(text.as_bytes())))
    }
}

fn single(text: &str) -> Option<String> {
    (!text.is_empty()).then(|| bounded(text.to_owned(), 1))
}

/// The order and a repetition carry no meaning in these lists.
fn sorted(names: &[String]) -> (Vec<String>, String) {
    let names: Vec<_> = names
        .iter()
        .collect::<BTreeSet<_>>()
        .into_iter()
        .cloned()
        .collect();
    let joined = names.join(", ");
    (names, joined)
}

/// None for an empty list.
fn list(names: &[String]) -> Option<String> {
    let (names, joined) = sorted(names);
    (!names.is_empty()).then(|| bounded(joined, names.len()))
}

fn compact(value: &impl Serialize) -> Result<String, HostError> {
    serde_json::to_string(value)
        .map(|text| bounded(text, 1))
        .map_err(|_| unreadable())
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Rows {
    version: u8,
    rows: Vec<Known>,
}

impl Rows {
    fn load(remote: &File) -> Result<Stored<Self>, HostError> {
        let data = match files::inspect::<Self>(remote, FILE)? {
            Stored::Read(data) => data,
            other => return Ok(other),
        };
        let valid = data.version == VERSION
            && data.rows.len() <= ROWS
            && data
                .rows
                .iter()
                .enumerate()
                .all(|(index, row)| !data.rows[..index].iter().any(|o| o.digest == row.digest));
        Ok(if valid {
            Stored::Read(data)
        } else {
            Stored::Damaged
        })
    }
}

/// None means that the old content is unknown, also if the copy cannot be read.
pub(super) fn known(remote: &File, digest: ContentDigest) -> Option<Known> {
    let Stored::Read(data) = Rows::load(remote).ok()? else {
        return None;
    };
    data.rows.into_iter().find(|row| row.digest == digest)
}

/// Keep the facts of every installed definition, so that a later review can
/// name the differences. A copy is dropped only if its definition is neither
/// installed nor used by an assistant.
pub(super) fn remember(remote: &File, installed: &ConfigAgents) -> Result<(), HostError> {
    let current = installed
        .executable_agents
        .iter()
        .filter(|(_, agent)| agent.role() == AgentRoleId::UserInterface)
        .filter_map(|(id, _)| Known::of(installed, id))
        .collect();
    // Assistants that cannot be read could still use any of the copies.
    keep(remote, current, used(remote).ok().as_ref())
}

/// Damaged content is replaced by the installed definitions and still
/// reported. The lost copies stay unknown.
fn keep(
    remote: &File,
    mut current: Vec<Known>,
    used: Option<&BTreeSet<ContentDigest>>,
) -> Result<(), HostError> {
    let _lock = files::exclusive(remote, FILE)?;
    let (earlier, damaged) = match Rows::load(remote)? {
        Stored::Missing => (Vec::new(), false),
        Stored::Damaged => (Vec::new(), true),
        Stored::Read(data) => (data.rows, false),
    };
    current.sort_unstable_by_key(|row| row.digest);
    current.dedup_by_key(|row| row.digest);
    let mut rows: Vec<Known> = earlier
        .iter()
        .filter(|row| {
            used.is_none_or(|used| used.contains(&row.digest))
                && !current.iter().any(|new| new.digest == row.digest)
        })
        .cloned()
        .collect();
    if rows.len() > ROWS {
        return Err(unreadable());
    }
    rows.extend(current);
    rows.truncate(ROWS);
    if !damaged && rows == earlier {
        return Ok(());
    }
    let data = Rows {
        version: VERSION,
        rows,
    };
    files::save(remote, FILE, &data, || true)?;
    if damaged {
        return Err(unreadable());
    }
    Ok(())
}

/// The definition of every stored assistant, whoever owns it.
fn used(remote: &File) -> Result<BTreeSet<ContentDigest>, HostError> {
    let profile = load_profile(remote)?;
    if profile.entries().next().is_none() {
        return Ok(BTreeSet::new());
    }
    let state = open_dir_at(remote.as_fd(), Path::new(STORE))?;
    require_private_directory(&state)?;
    let catalog =
        PersonalUiaCatalog::from_directory(open_dir_at(state.as_fd(), Path::new("catalog"))?)?;
    profile
        .entries()
        .map(|(key, _)| {
            catalog
                .read(key)?
                .map(|record| record.definition.digest)
                .ok_or(HostError::Revoked)
        })
        .collect()
}

fn row(name: &str, previous: Option<String>, current: Option<String>) -> AssistantPolicyDifference {
    AssistantPolicyDifference {
        name: name.to_owned(),
        previous,
        current,
    }
}

/// Same rule as the protocol. Another name, for example a pattern, is only
/// counted.
fn tool_name(name: &str) -> bool {
    (1..=TOOL_NAME_BYTES).contains(&name.len())
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.' | b':' | b'/'))
}

/// The tools of `one` that `other` lacks, and how many are not listed.
fn beyond(one: &[String], other: &[String]) -> (Vec<String>, usize) {
    let more: Vec<_> = one.iter().filter(|name| !other.contains(name)).collect();
    let shown: Vec<_> = more
        .iter()
        .filter(|name| tool_name(name))
        .take(TOOLS)
        .map(|name| (*name).clone())
        .collect();
    let left = more.len() - shown.len();
    (shown, left)
}

/// The exact differences as far as they are known. The whole preview stays
/// within `limit` bytes, and whatever is left out is counted.
pub(super) fn preview(
    (from, to): (&DefinitionRef, &DefinitionRef),
    (old, new): (Option<&Known>, &Known),
    (disclosures_ended, grants_ended): (u16, u16),
    limit: usize,
) -> Result<Preview, HostError> {
    let fact = |known: &Known, name: &str| known.fact(name).map(str::to_owned);
    let mut persona: Vec<AssistantPersonaDifference> = Vec::new();
    let mut policy = Vec::new();
    let (mut tools_added, mut tools_removed) = (Vec::new(), Vec::new());
    match old {
        None => {
            policy.push(row("previous_definition", None, Some(UNKNOWN.into())));
            let unknown = || Some(UNKNOWN.to_owned());
            policy.extend(
                FACTS
                    .into_iter()
                    .map(|name| row(name, unknown(), fact(new, name)))
                    .chain([row("tools", unknown(), list(&new.tools))])
                    .filter(|row| row.previous != row.current),
            );
        }
        Some(old) => {
            persona = differences((&old.persona, None), (&new.persona, None))?;
            policy.extend(
                FACTS
                    .into_iter()
                    .map(|name| row(name, fact(old, name), fact(new, name)))
                    .filter(|row| row.previous != row.current),
            );
            let (added, added_left) = beyond(&new.tools, &old.tools);
            let (removed, removed_left) = beyond(&old.tools, &new.tools);
            (tools_added, tools_removed) = (added, removed);
            let left = added_left + removed_left;
            if left > 0 {
                policy.push(row("tools_not_listed", None, Some(left.to_string())));
            }
            if persona.is_empty()
                && policy.is_empty()
                && tools_added.is_empty()
                && tools_removed.is_empty()
            {
                policy.push(row(
                    "other_content",
                    Some(short(from.digest)),
                    Some(short(to.digest)),
                ));
            }
        }
    }
    let all = persona.len();
    persona.truncate(PERSONA_ROWS);
    loop {
        let mut policy = policy.clone();
        if persona.len() < all {
            let left = all - persona.len();
            policy.push(row("persona_not_listed", None, Some(left.to_string())));
        }
        let preview = Preview::Migrate {
            from: from.clone(),
            to: to.clone(),
            persona: persona.clone(),
            policy,
            tools_added: tools_added.clone(),
            tools_removed: tools_removed.clone(),
            disclosures_ended,
            grants_ended,
        };
        let bytes = serde_json::to_vec(&preview).map_err(|_| unreadable())?;
        if bytes.len() <= limit {
            return Ok(preview);
        }
        if persona.pop().is_none() {
            return Err(unreadable());
        }
    }
}

#[cfg(test)]
mod tests {
    use std::{num::NonZeroU64, os::unix::fs::PermissionsExt as _};

    use serde_json::{Value, json};

    use super::*;
    use crate::{
        personal_uia_provision::open_private,
        test_support::{TestResult, ctx, some_or},
    };

    const LIMIT: usize = 64 * 1024;

    fn known_as(content: &str, name: &str, policy: &[(&str, &str)], tools: &[&str]) -> Known {
        Known {
            digest: ContentDigest::of(content.as_bytes()),
            persona: PersonaFields {
                name: Some(name.into()),
                ..PersonaFields::default()
            },
            policy: policy
                .iter()
                .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
                .collect(),
            tools: tools.iter().map(|name| (*name).to_owned()).collect(),
        }
    }

    fn reference(revision: u64, known: &Known) -> TestResult<DefinitionRef> {
        Ok(DefinitionRef {
            id: "fixture.agent.personal@1".into(),
            revision: some_or(NonZeroU64::new(revision), "revision")?,
            digest: known.digest,
        })
    }

    fn shown(old: Option<&Known>, new: &Known, limit: usize) -> TestResult<Value> {
        let earlier = known_as("earlier", "Mira", &[], &[]);
        let from = reference(1, old.unwrap_or(&earlier))?;
        let to = reference(2, new)?;
        let preview = preview((&from, &to), (old, new), (1, 2), limit).map_err(ctx("preview"))?;
        serde_json::to_value(&preview).map_err(ctx("encode"))
    }

    #[test]
    fn a_review_names_persona_settings_and_tools() -> TestResult {
        let old = known_as(
            "one",
            "Mira",
            &[("max_tokens", "100"), ("skills", "plan")],
            &["read", "write"],
        );
        let new = known_as("two", "Nora", &[("max_tokens", "200")], &["read", "send"]);
        let value = shown(Some(&old), &new, LIMIT)?;
        assert_eq!(
            value["persona"],
            json!([{
                "field": "name",
                "previous": {"kind": "text", "text": "Mira"},
                "current": {"kind": "text", "text": "Nora"},
            }])
        );
        assert_eq!(
            value["policy"],
            json!([
                {"name": "max_tokens", "previous": "100", "current": "200"},
                {"name": "skills", "previous": "plan"},
            ])
        );
        assert_eq!(value["tools_added"], json!(["send"]));
        assert_eq!(value["tools_removed"], json!(["write"]));
        assert_eq!(value["disclosures_ended"], 1);
        assert_eq!(value["grants_ended"], 2);
        Ok(())
    }

    #[test]
    fn unknown_old_content_is_never_shown_as_unchanged() -> TestResult {
        let new = known_as("two", "Nora", &[("max_tokens", "200")], &["read"]);
        let value = shown(None, &new, LIMIT)?;
        for empty in ["persona", "tools_added", "tools_removed"] {
            assert_eq!(value[empty], json!([]));
        }
        let policy = some_or(value["policy"].as_array(), "policy")?;
        assert_eq!(
            policy[0],
            json!({"name": "previous_definition", "current": "unknown"})
        );
        assert_eq!(policy.len(), FACTS.len() + 2);
        assert!(policy[1..].iter().all(|row| row["previous"] == "unknown"));
        assert!(
            policy
                .contains(&json!({"name": "max_tokens", "previous": "unknown", "current": "200"}))
        );
        assert!(
            policy.contains(&json!({"name": "tools", "previous": "unknown", "current": "read"}))
        );
        Ok(())
    }

    #[test]
    fn a_change_outside_the_shown_facts_is_still_named() -> TestResult {
        let (old, new) = (
            known_as("one", "Mira", &[], &["read"]),
            known_as("two", "Mira", &[], &["read"]),
        );
        let value = shown(Some(&old), &new, LIMIT)?;
        assert_eq!(
            value["policy"],
            json!([{
                "name": "other_content",
                "previous": short(old.digest),
                "current": short(new.digest),
            }])
        );
        Ok(())
    }

    #[test]
    fn whatever_does_not_fit_is_counted() -> TestResult {
        let many: Vec<String> = (0..70).map(|index| format!("tool-{index:02}")).collect();
        let mut names: Vec<&str> = many.iter().map(String::as_str).collect();
        names.push("*");
        let old = known_as("one", "Mira", &[], &[]);
        let mut new = known_as("two", "Nora", &[], &names);
        new.persona.self_description = Some("d".repeat(1000));
        let value = shown(Some(&old), &new, LIMIT)?;
        assert_eq!(value["tools_added"].as_array().map(Vec::len), Some(TOOLS));
        assert_eq!(
            value["policy"],
            json!([{"name": "tools_not_listed", "current": "7"}])
        );

        // A smaller reply loses the last persona rows and says how many.
        let full = serde_json::to_vec(&value).map_err(ctx("size"))?.len();
        let value = shown(Some(&old), &new, full - 1)?;
        assert_eq!(value["persona"].as_array().map(Vec::len), Some(1));
        let policy = some_or(value["policy"].as_array(), "policy")?;
        assert!(policy.contains(&json!({"name": "persona_not_listed", "current": "1"})));
        assert!(shown(Some(&old), &new, 16).is_err());

        let long = list(&many.iter().map(|name| name.repeat(3)).collect::<Vec<_>>());
        assert!(long.is_some_and(|text| text.starts_with("70 (") && text.len() == 17));
        assert_eq!(list(&[]), None);
        assert_eq!(
            list(&["b".into(), "a".into(), "b".into()]).as_deref(),
            Some("a, b")
        );
        Ok(())
    }

    #[test]
    fn a_copy_stays_while_an_assistant_uses_it() -> TestResult {
        let root = tempfile::tempdir().map_err(ctx("root"))?;
        std::fs::set_permissions(root.path(), std::fs::Permissions::from_mode(0o700))
            .map_err(ctx("private root"))?;
        let remote = open_private(root.path()).map_err(ctx("open root"))?;
        let (one, two, three) = (
            known_as("one", "Mira", &[], &[]),
            known_as("two", "Mira", &[], &[]),
            known_as("three", "Mira", &[], &[]),
        );
        assert!(known(&remote, one.digest).is_none());
        let used = BTreeSet::from([one.digest]);
        keep(&remote, vec![one.clone()], Some(&used)).map_err(ctx("first"))?;
        keep(&remote, vec![two.clone()], Some(&used)).map_err(ctx("second"))?;
        assert!(known(&remote, one.digest).as_ref() == Some(&one));
        assert!(known(&remote, two.digest).as_ref() == Some(&two));
        // Unreadable assistants never drop a copy.
        keep(&remote, vec![three.clone()], None).map_err(ctx("unread"))?;
        assert!(known(&remote, two.digest).is_some());
        let none = BTreeSet::new();
        keep(&remote, vec![three.clone()], Some(&none)).map_err(ctx("last"))?;
        assert!(known(&remote, one.digest).is_none() && known(&remote, two.digest).is_none());
        assert!(known(&remote, three.digest).is_some());

        std::fs::write(root.path().join(FILE), b"{").map_err(ctx("damage"))?;
        assert!(known(&remote, three.digest).is_none());
        // The damage is reported once and the installed content is kept again.
        assert!(keep(&remote, vec![three.clone()], None).is_err());
        assert!(known(&remote, three.digest).as_ref() == Some(&three));
        assert!(known(&remote, one.digest).is_none());
        keep(&remote, vec![three], None).map_err(ctx("repaired"))?;
        Ok(())
    }
}
