//! What a change of the policy allows more, and what a shorter retention
//! deletes. Both are computed from the stored policy, never taken from a
//! request.

use std::fs::File;

use harw_ops::provider::STEPUP_TEXT_HEADER;
use harw_protocol::uia::{
    AssistantBackgroundMode, AssistantPolicyBudget, AssistantPolicyChange, AssistantPolicyDeletion,
    AssistantPolicyRetention, AssistantResearchMode,
};
use harw_session_host::uia_catalog::{PersonalUiaPolicy, PersonalUiaRecord};
use jiff::Timestamp;
use serde::Serialize;

use super::Expiry;

pub(super) const ACTION: &str = "assistant.policy";
const MAX_TEXT_BYTES: usize = 4096;
const UNLIMITED: &str = "ohne Grenze";
const UNRESTRICTED: &str = "ohne Einschränkung";

/// The policy after this change, or None if it changes nothing.
pub(super) fn successor(
    old: &PersonalUiaPolicy,
    change: &AssistantPolicyChange,
) -> Option<PersonalUiaPolicy> {
    let mut next = old.clone();
    match change {
        AssistantPolicyChange::Replace { settings } => next.settings = (**settings).clone(),
        AssistantPolicyChange::Resume => next.paused = false,
    }
    advance(old, next)
}

/// None for an unchanged policy, which is never written.
pub(super) fn advance(
    old: &PersonalUiaPolicy,
    mut next: PersonalUiaPolicy,
) -> Option<PersonalUiaPolicy> {
    next.revision = old.revision;
    if next == *old {
        return None;
    }
    next.revision = old.revision.checked_add(1)?;
    Some(next)
}

/// Whether any field allows more than before.
pub(super) fn relaxes(old: &PersonalUiaPolicy, next: &PersonalUiaPolicy) -> bool {
    !relaxed(old, next).is_empty()
}

/// One `key: old → new` line for every field which allows more.
fn relaxed(old: &PersonalUiaPolicy, next: &PersonalUiaPolicy) -> Vec<String> {
    let mut lines = Vec::new();
    if old.paused && !next.paused {
        lines.push("pause: ja → nein".to_owned());
    }
    let (before, after) = (&old.settings, &next.settings);
    if rank(after.background) > rank(before.background) {
        lines.push(format!(
            "hintergrund: {} → {}",
            mode(before.background),
            mode(after.background)
        ));
    }
    if after.memory_capture && !before.memory_capture {
        lines.push("vorlieben_lernen: aus → an".to_owned());
    }
    if (before.research, after.research)
        == (
            AssistantResearchMode::SuggestOnly,
            AssistantResearchMode::Authorized,
        )
    {
        lines.push("recherche: nur vorschlagen → freigegeben".to_owned());
    }
    list(&mut lines, "themen", &before.topics, &after.topics);
    list(&mut lines, "quellen", &before.sources, &after.sources);
    list(&mut lines, "projekte", &before.projects, &after.projects);
    list(&mut lines, "sitzungen", &before.sessions, &after.sessions);
    for (key, before, after) in limits(&before.budget, &after.budget) {
        let raised = match (before, after) {
            (Some(_), None) => true,
            (Some(before), Some(after)) => after > before,
            (None, _) => false,
        };
        if raised {
            lines.push(format!(
                "{key}: {} → {}",
                amount(key, before),
                amount(key, after)
            ));
        }
    }
    let loud: Vec<_> = before
        .quiet_notices
        .iter()
        .filter(|kind| !after.quiet_notices.contains(kind))
        .collect();
    if !loud.is_empty() {
        lines.push(format!("hinweise: {} stumm → mit Hinweis", names(&loud)));
    }
    if old.zone != next.zone {
        // Another zone moves the end of the day, which can free a used budget.
        let zone = |zone: &Option<String>| zone.clone().unwrap_or_else(|| "automatisch".into());
        lines.push(format!(
            "zeitzone: {} → {}",
            zone(&old.zone),
            zone(&next.zone)
        ));
    }
    lines
}

fn list<T: PartialEq + Serialize>(
    lines: &mut Vec<String>,
    key: &str,
    before: &Option<Vec<T>>,
    after: &Option<Vec<T>>,
) {
    let Some(before) = before else {
        return;
    };
    let count = before.len();
    let Some(after) = after else {
        lines.push(format!("{key}: {count} erlaubt → {UNRESTRICTED}"));
        return;
    };
    let added: Vec<_> = after.iter().filter(|row| !before.contains(row)).collect();
    if !added.is_empty() {
        lines.push(format!(
            "{key}: {count} erlaubt → zusätzlich {}",
            names(&added)
        ));
    }
}

/// JSON quotes each name, so none can look like two or like another line.
fn names(rows: &[impl Serialize]) -> String {
    serde_json::to_string(rows).unwrap_or_default()
}

const COST: &str = "kosten_pro_tag";

fn limits(
    before: &AssistantPolicyBudget,
    after: &AssistantPolicyBudget,
) -> [(&'static str, Option<u64>, Option<u64>); 7] {
    let small = |value: Option<u32>| value.map(u64::from);
    [
        (
            "modellaufrufe_pro_tag",
            small(before.model_calls),
            small(after.model_calls),
        ),
        ("tokens_pro_tag", before.tokens, after.tokens),
        (COST, before.cost_micro_usd, after.cost_micro_usd),
        (
            "laufzeit_sekunden_pro_tag",
            before.wall_seconds,
            after.wall_seconds,
        ),
        (
            "webabrufe_pro_tag",
            small(before.web_requests),
            small(after.web_requests),
        ),
        ("starts_pro_tag", small(before.wakes), small(after.wakes)),
        (
            "gleichzeitig",
            before.concurrent.map(u64::from),
            after.concurrent.map(u64::from),
        ),
    ]
}

fn amount(key: &str, value: Option<u64>) -> String {
    match value {
        None => UNLIMITED.to_owned(),
        Some(micro) if key == COST => {
            format!("{}.{:06} USD", micro / 1_000_000, micro % 1_000_000)
        }
        Some(value) => value.to_string(),
    }
}

const fn rank(mode: AssistantBackgroundMode) -> u8 {
    match mode {
        AssistantBackgroundMode::Off => 0,
        AssistantBackgroundMode::Observe => 1,
        AssistantBackgroundMode::ApprovedWork => 2,
    }
}

const fn mode(mode: AssistantBackgroundMode) -> &'static str {
    match mode {
        AssistantBackgroundMode::Off => "aus",
        AssistantBackgroundMode::Observe => "beobachten",
        AssistantBackgroundMode::ApprovedWork => "freigegebene Arbeit",
    }
}

/// The only text a step-up for this change can show. It names every relaxed
/// field, so one which does not fit completely is refused.
pub(super) fn stepup_text(
    instance: &str,
    old: &PersonalUiaPolicy,
    next: &PersonalUiaPolicy,
) -> Option<String> {
    let relaxed = relaxed(old, next);
    if relaxed.is_empty() {
        return None;
    }
    let mut lines = vec![
        STEPUP_TEXT_HEADER.to_owned(),
        format!("aktion: {ACTION}"),
        format!("assistent: {instance}"),
    ];
    lines.extend(relaxed);
    let hidden = |ch: char| {
        ch.is_control()
            || matches!(ch, '\u{61c}' | '\u{200b}'..='\u{200f}' | '\u{2028}'..='\u{202e}'
                | '\u{2060}'..='\u{2069}' | '\u{feff}')
    };
    if lines.iter().any(|line| line.contains(hidden)) {
        return None;
    }
    let text = lines.join("\n");
    (text.len() <= MAX_TEXT_BYTES).then_some(text)
}

/// Whether the change deletes records which would otherwise stay.
pub(super) fn shortens(old: &AssistantPolicyRetention, next: &AssistantPolicyRetention) -> bool {
    [
        (old.memory_days, next.memory_days),
        (old.research_days, next.research_days),
        (old.notice_days, next.notice_days),
    ]
    .into_iter()
    .any(|(old, next)| next.is_some_and(|next| old.is_none_or(|old| next < old)))
}

/// What the next maintenance deletes, if the retention gets shorter. Memories
/// are those of the assistant's own memory spaces. This takes the locks of the
/// notebook and of these spaces, so call it before any lock of the policy.
pub(super) fn deletes(
    dir: &File,
    record: &PersonalUiaRecord,
    old: &PersonalUiaPolicy,
    next: &PersonalUiaPolicy,
) -> Option<AssistantPolicyDeletion> {
    let retention = &next.settings.retention;
    if !shortens(&old.settings.retention, retention) {
        return None;
    }
    let now = Timestamp::now();
    let expiry = |days: Option<u16>| Expiry::after_days(dir, record, days?, now);
    Some(AssistantPolicyDeletion {
        memories: expiry(retention.memory_days).and_then(|rows| rows.memories(false).ok()),
        research: expiry(retention.research_days).and_then(|rows| rows.research(false).ok()),
        notices: expiry(retention.notice_days).and_then(|rows| rows.notices(false).ok()),
    })
}

#[cfg(test)]
mod tests {
    use harw_protocol::uia::{AssistantNoticeKind, AssistantPolicySettings};
    use harw_types::SessionId;

    use super::*;

    type TestResult = Result<(), Box<dyn std::error::Error>>;

    fn policy(change: impl FnOnce(&mut PersonalUiaPolicy)) -> PersonalUiaPolicy {
        let mut policy = PersonalUiaPolicy {
            revision: 1,
            ..PersonalUiaPolicy::default()
        };
        change(&mut policy);
        policy
    }

    fn settings(change: impl FnOnce(&mut AssistantPolicySettings)) -> PersonalUiaPolicy {
        policy(|policy| change(&mut policy.settings))
    }

    fn budget(change: impl FnOnce(&mut AssistantPolicyBudget)) -> PersonalUiaPolicy {
        settings(|settings| change(&mut settings.budget))
    }

    #[test]
    fn every_field_relaxes_in_exactly_one_direction() -> TestResult {
        let session = SessionId::try_from_str("work")?;
        let narrow = [
            policy(|policy| policy.paused = true),
            settings(|row| row.background = AssistantBackgroundMode::Off),
            settings(|row| row.background = AssistantBackgroundMode::Observe),
            settings(|row| row.memory_capture = false),
            settings(|row| row.research = AssistantResearchMode::SuggestOnly),
            settings(|row| row.topics = Some(vec!["garden".into()])),
            settings(|row| row.sources = Some(vec!["example.org".into()])),
            settings(|row| row.projects = Some(Vec::new())),
            settings(|row| row.sessions = Some(vec![session])),
            budget(|row| row.model_calls = Some(3)),
            budget(|row| row.tokens = Some(3)),
            budget(|row| row.cost_micro_usd = Some(3)),
            budget(|row| row.wall_seconds = Some(3)),
            budget(|row| row.web_requests = Some(3)),
            budget(|row| row.wakes = Some(3)),
            budget(|row| row.concurrent = Some(3)),
            settings(|row| row.quiet_notices = vec![AssistantNoticeKind::Research]),
        ];
        let open = policy(|_| {});
        for (index, narrow) in narrow.iter().enumerate() {
            assert!(!relaxes(&open, narrow), "{index}");
            assert!(relaxes(narrow, &open), "{index}");
            assert!(!relaxes(narrow, narrow), "{index}");
            assert!(stepup_text("studio", narrow, &open).is_some(), "{index}");
        }
        assert!(relaxes(
            &budget(|row| row.tokens = Some(3)),
            &budget(|row| row.tokens = Some(4))
        ));
        assert!(!relaxes(
            &budget(|row| row.tokens = Some(3)),
            &budget(|row| row.tokens = Some(0))
        ));
        // Another entry allows more, even if one disappears.
        assert!(relaxes(
            &settings(|row| row.topics = Some(vec!["garden".into(), "music".into()])),
            &settings(|row| row.topics = Some(vec!["travel".into()]))
        ));
        let zoned = policy(|policy| policy.zone = Some("Europe/Berlin".into()));
        assert!(relaxes(&open, &zoned) && relaxes(&zoned, &open));
        // One stricter field does not hide a looser one.
        let mixed = budget(|row| (row.tokens, row.wakes) = (Some(1), None));
        assert!(relaxes(&budget(|row| row.wakes = Some(1)), &mixed));
        Ok(())
    }

    #[test]
    fn only_a_shorter_retention_deletes_and_none_of_it_relaxes() {
        let days = |memory_days, research_days, notice_days| AssistantPolicyRetention {
            memory_days,
            research_days,
            notice_days,
        };
        let kept = days(None, None, None);
        for next in [
            days(Some(9), None, None),
            days(None, Some(9), None),
            days(None, None, Some(9)),
        ] {
            assert!(shortens(&kept, &next));
            assert!(!shortens(&next, &kept));
            assert!(!shortens(&next, &next));
        }
        assert!(shortens(
            &days(None, Some(9), None),
            &days(None, Some(8), None)
        ));
        assert!(!shortens(
            &days(None, Some(9), None),
            &days(None, Some(10), None)
        ));
        let short = settings(|row| row.retention = days(None, Some(9), None));
        let open = policy(|_| {});
        assert!(!relaxes(&open, &short) && !relaxes(&short, &open));
    }

    #[test]
    fn the_text_names_each_relaxed_field_on_one_line() -> TestResult {
        let old = settings(|row| {
            row.background = AssistantBackgroundMode::Off;
            row.topics = Some(vec!["garden".into()]);
            row.budget.cost_micro_usd = Some(500_000);
        });
        let next = settings(|row| {
            row.background = AssistantBackgroundMode::Observe;
            row.topics = Some(vec!["garden".into(), "a\", \"b".into()]);
        });
        let text = stepup_text("studio", &old, &next).ok_or("text")?;
        assert_eq!(
            text.lines().collect::<Vec<_>>(),
            [
                "harw step-up v1",
                "aktion: assistant.policy",
                "assistent: studio",
                "hintergrund: aus → beobachten",
                r#"themen: 1 erlaubt → zusätzlich ["a\", \"b"]"#,
                "kosten_pro_tag: 0.500000 USD → ohne Grenze",
            ]
        );
        assert!(stepup_text("studio", &next, &next).is_none());
        // Never a shortened text.
        let hosts = (0..32).map(|index| format!("{index}{}.org", "a".repeat(200)));
        let none = settings(|row| row.sources = Some(Vec::new()));
        let many = settings(|row| row.sources = Some(hosts.collect()));
        assert!(relaxes(&none, &many) && stepup_text("studio", &none, &many).is_none());
        Ok(())
    }

    #[test]
    fn an_unchanged_policy_has_no_successor() -> TestResult {
        let old = policy(|policy| policy.paused = true);
        let same = AssistantPolicyChange::Replace {
            settings: Box::new(old.settings.clone()),
        };
        assert!(successor(&old, &same).is_none());
        let resumed = successor(&old, &AssistantPolicyChange::Resume).ok_or("resume")?;
        assert_eq!((resumed.revision, resumed.paused), (2, false));
        assert!(successor(&resumed, &AssistantPolicyChange::Resume).is_none());
        Ok(())
    }
}
