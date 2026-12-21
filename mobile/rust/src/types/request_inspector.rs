//! Strictly redacted per-round request projection. Recheck even local
//! in-process events, which may never have gone through wire decoding.
use harw_types::RequestInspector;

#[derive(Clone, Copy, Debug, uniffi::Enum)]
pub enum MobileRequestMode {
    Chat,
    Plan,
    Explore,
    Work,
    Shell,
}

#[derive(Clone, Copy, Debug, uniffi::Enum)]
pub enum MobileRequestRole {
    User,
    Assistant,
    System,
    Tool,
    Agent,
}

#[derive(Clone, Debug, uniffi::Record)]
pub struct MobileAdmittedContextCost {
    pub spent: u32,
    pub limit: u32,
    pub granted: u32,
}

#[derive(Clone, Debug, uniffi::Record)]
pub struct MobileRequestInspector {
    pub round: u32,
    pub mode: MobileRequestMode,
    pub role: MobileRequestRole,
    pub model_id: Option<String>,
    pub revision: Option<String>,
    pub tool_ids: Vec<String>,
    pub skill_ids: Vec<String>,
    pub skill_count: u32,
    pub system_tokens: u64,
    pub instruction_tokens: u64,
    pub data_tokens: u64,
    pub history_tokens: u64,
    pub media_tokens: u64,
    pub tool_schema_tokens: u64,
    pub ceiling: Option<MobileAdmittedContextCost>,
    pub over_budget: u32,
    pub below_ceiling: u32,
    pub excluded_by_program: u32,
    pub superseded: u32,
    pub other: u32,
    pub preflight_compaction: bool,
}

impl MobileRequestInspector {
    pub(super) fn project(source: &RequestInspector) -> Option<Self> {
        let mode = match source.mode.as_str() {
            "chat" => MobileRequestMode::Chat,
            "plan" => MobileRequestMode::Plan,
            "explore" => MobileRequestMode::Explore,
            "work" => MobileRequestMode::Work,
            "shell" => MobileRequestMode::Shell,
            _ => return None,
        };
        let role = match source.role.as_str() {
            "user" => MobileRequestRole::User,
            "assistant" => MobileRequestRole::Assistant,
            "system" => MobileRequestRole::System,
            "tool" => MobileRequestRole::Tool,
            "agent" => MobileRequestRole::Agent,
            _ => return None,
        };
        if !source.valid_labels() {
            return None;
        }
        let estimates = source.estimated;
        let omissions = source.omissions;
        Some(Self {
            round: source.round,
            mode,
            role,
            model_id: source.model_id.clone(),
            revision: source.revision.clone(),
            tool_ids: source.tool_ids.clone(),
            skill_ids: source.skill_ids.clone(),
            skill_count: source.skill_count,
            system_tokens: estimates.system,
            instruction_tokens: estimates.instructions,
            data_tokens: estimates.data,
            history_tokens: estimates.history,
            media_tokens: estimates.media,
            tool_schema_tokens: estimates.tool_schemas,
            ceiling: source.ceiling.map(|cost| MobileAdmittedContextCost {
                spent: cost.spent,
                limit: cost.limit,
                granted: cost.granted,
            }),
            over_budget: omissions.over_budget,
            below_ceiling: omissions.below_ceiling,
            excluded_by_program: omissions.excluded_by_program,
            superseded: omissions.superseded,
            other: omissions.other,
            preflight_compaction: source.preflight_compaction,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::MobileRequestDiagnostics;
    use harw_types::{AdmittedContextCost, RequestDiagnostics, TokenUsage};

    #[test]
    fn refusing_raw_identifiers_preserves_only_independent_measurements() {
        let mut source = RequestInspector {
            round: 1,
            mode: "work".into(),
            role: "agent".into(),
            model_id: Some("0123456789abcdef".into()),
            tool_ids: vec!["fedcba9876543210".into()],
            ceiling: Some(AdmittedContextCost::default()),
            ..Default::default()
        };
        let projected = MobileRequestInspector::project(&source);
        assert_eq!(
            projected.and_then(|row| row.ceiling).map(|row| row.granted),
            Some(0)
        );
        source.ceiling = None;
        assert!(MobileRequestInspector::project(&source).is_some_and(|row| row.ceiling.is_none()));
        source.skill_ids = vec!["/private/skill".into()];
        assert!(MobileRequestInspector::project(&source).is_none());
        source.skill_ids = vec!["0123456789abcdef".into(); 33];
        assert!(MobileRequestInspector::project(&source).is_none());
        source.skill_ids.clear();
        source.mode = "raw instructions".into();
        let fallback = MobileRequestDiagnostics::from(&RequestDiagnostics {
            inspector: Some(Box::new(source)),
            estimated_prompt_tokens: 19,
            ..Default::default()
        });
        assert!(fallback.inspector.is_none());
        assert_eq!(fallback.estimated_prompt_tokens, 19);
    }

    #[test]
    fn signed_residual_keeps_large_values_and_provider_cache_semantics() {
        let mut source = RequestDiagnostics {
            estimated_prompt_tokens: 50,
            ..Default::default()
        };
        assert_eq!(
            MobileRequestDiagnostics::from(&source).residual_tokens,
            None
        );
        source.observed_usage = Some(TokenUsage {
            input_tokens: 40,
            output_tokens: 999,
            cached_tokens: Some(12),
            cache_write_tokens: Some(1),
            cache_separate: true,
            ..Default::default()
        });
        assert_eq!(
            MobileRequestDiagnostics::from(&source)
                .residual_tokens
                .as_deref(),
            Some("+3")
        );
        if let Some(usage) = source.observed_usage.as_mut() {
            usage.cache_separate = false;
        }
        assert_eq!(
            MobileRequestDiagnostics::from(&source)
                .residual_tokens
                .as_deref(),
            Some("-10")
        );
        source.observed_usage = Some(TokenUsage::default());
        source.estimated_prompt_tokens = u64::MAX;
        assert_eq!(
            MobileRequestDiagnostics::from(&source)
                .residual_tokens
                .as_deref(),
            Some("-18446744073709551615")
        );
    }
}
