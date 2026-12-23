//! Bound even remote diagnostic metadata before a terminal or mobile renderer
//! receives it. A fragment or registry label can contain arbitrary source text.
use super::RequestInspector;
use serde::{Deserialize, Deserializer, de::Error};

pub(super) fn known_mode(mode: &str) -> bool {
    matches!(mode, "chat" | "plan" | "explore" | "work" | "shell")
}

pub(super) fn known_role(role: &str) -> bool {
    matches!(role, "user" | "assistant" | "system" | "tool" | "agent")
}

pub(super) fn mode<'de, D: Deserializer<'de>>(input: D) -> Result<String, D::Error> {
    let value = String::deserialize(input)?;
    known_mode(&value)
        .then_some(value)
        .ok_or_else(|| D::Error::custom("unknown context mode"))
}

pub(super) fn role<'de, D: Deserializer<'de>>(input: D) -> Result<String, D::Error> {
    let value = String::deserialize(input)?;
    known_role(&value)
        .then_some(value)
        .ok_or_else(|| D::Error::custom("unknown context role"))
}

pub(super) fn id<'de, D: Deserializer<'de>>(input: D) -> Result<Option<String>, D::Error> {
    let value = Option::<String>::deserialize(input)?;
    value
        .as_deref()
        .is_none_or(RequestInspector::is_alias)
        .then_some(value)
        .ok_or_else(|| D::Error::custom("invalid context alias"))
}

pub(super) fn ids<'de, D: Deserializer<'de>>(input: D) -> Result<Vec<String>, D::Error> {
    struct IdList;

    impl<'de> serde::de::Visitor<'de> for IdList {
        type Value = Vec<String>;

        fn expecting(&self, out: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            out.write_str("bounded list of context aliases")
        }

        fn visit_seq<A: serde::de::SeqAccess<'de>>(
            self,
            mut values: A,
        ) -> Result<Self::Value, A::Error> {
            let mut ids = Vec::new();
            while let Some(value) = values.next_element::<String>()? {
                if ids.len() >= RequestInspector::MAX_IDS || !RequestInspector::is_alias(&value) {
                    return Err(A::Error::custom("invalid context aliases"));
                }
                ids.push(value);
            }
            Ok(ids)
        }
    }

    input.deserialize_seq(IdList)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{RequestDiagnostics, TokenUsage};

    #[test]
    fn wire_rejects_untrusted_labels_excess_aliases_and_raw_source_revisions()
    -> serde_json::Result<()> {
        let safe = RequestInspector {
            mode: "chat".to_owned(),
            role: "assistant".to_owned(),
            model_id: Some("0123456789abcdef".to_owned()),
            revision: Some("abcdef0123456789".to_owned()),
            skill_ids: vec!["abcdef0123456789".to_owned(); RequestInspector::MAX_IDS],
            ..Default::default()
        };
        let wire = serde_json::to_value(&safe)?;
        assert_eq!(
            safe,
            serde_json::from_value::<RequestInspector>(wire.clone())?
        );
        for (field, invalid) in [
            ("toolIds", serde_json::json!(["untrusted label"])),
            (
                "skillIds",
                serde_json::json!(vec!["abcdef0123456789"; RequestInspector::MAX_IDS + 1]),
            ),
            ("role", serde_json::json!("agent:personal")),
            ("mode", serde_json::json!("chat\u{1b}[12H")),
            ("modelId", serde_json::json!("/home/user/model-name")),
            ("revision", serde_json::json!("workspace-path")),
        ] {
            let mut bad = wire.clone();
            bad[field] = invalid;
            assert!(serde_json::from_value::<RequestInspector>(bad).is_err());
        }
        Ok(())
    }

    #[test]
    fn legacy_round_and_reported_zero_keep_distinct_residuals() -> serde_json::Result<()> {
        let unknown = RequestDiagnostics {
            estimated_prompt_tokens: 80,
            ..Default::default()
        };
        let legacy = serde_json::to_value(&unknown)?;
        assert!(legacy.get("inspector").is_none());
        let mut d: RequestDiagnostics = serde_json::from_value(legacy)?;
        assert!(d.inspector.is_none());
        assert_eq!(d.residual_tokens(), None);
        d.observed_usage = Some(TokenUsage::default());
        assert_eq!(d.residual_tokens(), Some(-80));
        d.observed_usage = Some(TokenUsage {
            input_tokens: 10,
            cached_tokens: Some(90),
            cache_write_tokens: Some(5),
            cache_separate: true,
            ..Default::default()
        });
        assert_eq!(d.residual_tokens(), Some(25));
        Ok(())
    }
}
