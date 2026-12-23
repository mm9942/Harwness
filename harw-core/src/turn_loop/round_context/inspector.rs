//! Content-free diagnostics of the exact request selected after preflight.
use super::{AgentSession, ModelRequest, RoundContext};
use crate::context_budget::TokenCalibration;
use harw_types::{
    AgentRole, ContentDigest, RequestInspector, RequestOmissions, RequestSizeBreakdown,
    RequestTokenBreakdown,
};

// A session-local alias is only a comparison aid, never an authorization ID.
fn alias(session: &str, domain: &str, name: &str) -> String {
    let digest = ContentDigest::of(
        format!("harw:request-inspector:v1\0{session}\0{domain}\0{name}").as_bytes(),
    );
    digest.to_string().chars().take(16).collect()
}

fn tokens(size: RequestSizeBreakdown, calibration: &TokenCalibration) -> RequestTokenBreakdown {
    // Use cumulative boundaries to allocate rounding once, including when
    // calibrated bytes/token is non-integral or a category is empty.
    let mut bytes = 0u64;
    let mut previous = 0u64;
    let mut part = |additional| {
        bytes = bytes.saturating_add(additional);
        let cumulative = calibration.bytes_to_tokens(bytes);
        let result = cumulative.saturating_sub(previous);
        previous = cumulative;
        result
    };
    RequestTokenBreakdown {
        system: part(size.system_bytes),
        instructions: part(size.instruction_bytes),
        data: part(size.data_bytes),
        history: part(size.history_bytes),
        media: part(size.media_bytes),
        tool_schemas: part(size.tool_schema_bytes),
    }
}

fn omissions(assembly: &crate::context_budget::ContextAssembly) -> RequestOmissions {
    let mut counts = RequestOmissions::default();
    for (_, reason) in &assembly.omission_reasons {
        let count = match reason.as_str() {
            "over-budget" | "over-context-budget" => &mut counts.over_budget,
            "below-ceiling" => &mut counts.below_ceiling,
            "excluded-by-program" => &mut counts.excluded_by_program,
            "superseded" => &mut counts.superseded,
            _ => &mut counts.other,
        };
        *count = count.saturating_add(1);
    }
    let missing = assembly
        .omitted_fragment_labels
        .len()
        .saturating_sub(assembly.omission_reasons.len());
    counts.other = counts
        .other
        .saturating_add(u32::try_from(missing).unwrap_or(u32::MAX));
    counts
}

impl RoundContext {
    pub(in crate::turn_loop) fn inspect(
        &self,
        session: &AgentSession,
        request: &ModelRequest,
        size: RequestSizeBreakdown,
        round: u32,
        preflight_compaction: bool,
    ) -> RequestInspector {
        let id = session.id().as_str();
        let role = match session.role() {
            AgentRole::Assistant => "assistant",
            AgentRole::User => "user",
            AgentRole::Agent { .. } => "agent",
            AgentRole::Tool => "tool",
            AgentRole::System => "system",
        };
        let skills: std::collections::BTreeSet<_> = self
            .skill_labels
            .iter()
            .map(|label| {
                // A delivered section has the same skill ID as its siblings.
                let name = label.strip_prefix("skill:").unwrap_or(label);
                name.split_once(':').map_or(name, |(skill, _)| skill)
            })
            .collect();
        RequestInspector {
            round,
            mode: session.mode().as_str().to_owned(),
            role: role.to_owned(),
            model_id: request
                .model_id
                .as_ref()
                .map(|model| alias(id, "model", model.as_str())),
            tool_ids: request
                .tools
                .iter()
                .take(RequestInspector::MAX_IDS)
                .map(|tool| alias(id, "tool", tool.name()))
                .collect(),
            skill_count: u32::try_from(skills.len()).unwrap_or(u32::MAX),
            skill_ids: skills
                .into_iter()
                .take(RequestInspector::MAX_IDS)
                .map(|name| alias(id, "skill", name))
                .collect(),
            revision: self
                .revisions
                .inspector_revision()
                .map(|revision| alias(id, "revision", &revision.to_string())),
            estimated: tokens(size, session.token_calibration()),
            ceiling: self.admitted_cost,
            omissions: omissions(&request.context_assembly),
            preflight_compaction,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn aliases_are_bounded_and_separate_sessions_and_domains() {
        let secret = "name:/secret/key\n\u{1b}[12H";
        let a = alias("s1", "skill", secret);
        assert!(RequestInspector::is_alias(&a));
        assert_eq!(a, alias("s1", "skill", secret));
        assert_ne!(a, alias("s2", "skill", secret));
        assert_ne!(a, alias("s1", "tool", secret));
    }

    #[test]
    fn allocations_reconcile_with_preflight_even_when_rounded() {
        let size = RequestSizeBreakdown {
            system_bytes: 1,
            instruction_bytes: 12,
            data_bytes: 20,
            history_bytes: 0,
            media_bytes: 47,
            tool_schema_bytes: 153,
            legacy_context_bytes: 64_000,
        };
        for ratio in [1.5, 2.4, 3.73, 4.0, 6.0] {
            let calibration = TokenCalibration::with_bytes_per_token(ratio);
            let e = tokens(size, &calibration);
            assert_eq!(e.history, 0);
            assert_eq!(
                e.system + e.instructions + e.data + e.history + e.media + e.tool_schemas,
                calibration.bytes_to_tokens(size.total_bytes())
            );
        }
    }

    #[test]
    fn legacy_omissions_are_counted_without_guessing_a_reason() {
        let assembly = crate::context_budget::ContextAssembly {
            omitted_fragment_labels: vec!["private-name".to_owned(); 3],
            omission_reasons: vec![
                ("private-name".to_owned(), "superseded".to_owned()),
                ("private-name".to_owned(), "unrecognized".to_owned()),
            ],
            ..Default::default()
        };
        assert_eq!(
            omissions(&assembly),
            RequestOmissions {
                superseded: 1,
                other: 2,
                ..Default::default()
            }
        );
    }
}
