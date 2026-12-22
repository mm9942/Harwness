//! Token-Nutzungs-Aggregat.

use serde::{Deserialize, Serialize};

/// Content-free, provider-neutral request accounting. Values are estimated
/// payload bytes, not exact serialized wire bytes or tokenizer counts.
/// Media uses the existing estimated-token-to-byte equivalent. Legacy
/// context is reported separately because the HTTP builders do not send it.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RequestSizeBreakdown {
    pub system_bytes: u64,
    pub instruction_bytes: u64,
    pub data_bytes: u64,
    pub history_bytes: u64,
    pub media_bytes: u64,
    pub tool_schema_bytes: u64,
    pub legacy_context_bytes: u64,
}

impl RequestSizeBreakdown {
    /// Estimated model-visible payload; excludes the compatibility-only field.
    #[must_use]
    pub fn total_bytes(&self) -> u64 {
        [
            self.system_bytes,
            self.instruction_bytes,
            self.data_bytes,
            self.history_bytes,
            self.media_bytes,
            self.tool_schema_bytes,
        ]
        .into_iter()
        .fold(0, u64::saturating_add)
    }
}

/// Redacted diagnostics for one completed model request, not session totals.
/// Estimates reflect the provider-neutral payload rather than the precise
/// provider tokenizer. Missing observed usage remains unknown, not zero.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RequestDiagnostics {
    pub size: RequestSizeBreakdown,
    pub estimated_prompt_tokens: u64,
    pub offered_tools: u32,
    pub included_fragments: u32,
    pub omitted_fragments: u32,
    pub history_items_dropped: u32,
    pub observed_usage: Option<TokenUsage>,
    /// Optional on pre-inspector peers and historical event logs.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub inspector: Option<Box<RequestInspector>>,
}

/// Cumulative rounding preserves the calibrated whole-request total. Media
/// uses its estimated token-to-byte equivalent in that same calculation.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RequestTokenBreakdown {
    pub system: u64,
    pub instructions: u64,
    pub data: u64,
    pub history: u64,
    pub media: u64,
    pub tool_schemas: u64,
}

/// Context fragment cost units. A granted zero is a closed ceiling. No
/// ceiling at all is expressed by the outer Option on the legacy path.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AdmittedContextCost {
    pub spent: u32,
    pub limit: u32,
    pub granted: u32,
}

/// Fixed counters keep fragment labels and provider-defined text off the wire.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RequestOmissions {
    pub over_budget: u32,
    pub below_ceiling: u32,
    pub excluded_by_program: u32,
    pub superseded: u32,
    pub other: u32,
}

/// Metadata about the final admitted round. IDs are short, session-scoped
/// aliases. They grant no lookup capability and carry no raw names or paths.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RequestInspector {
    pub round: u32,
    #[serde(deserialize_with = "inspector::mode")]
    pub mode: String,
    #[serde(deserialize_with = "inspector::role")]
    pub role: String,
    #[serde(default, deserialize_with = "inspector::id")]
    pub model_id: Option<String>,
    #[serde(deserialize_with = "inspector::ids")]
    pub tool_ids: Vec<String>,
    #[serde(deserialize_with = "inspector::ids")]
    pub skill_ids: Vec<String>,
    pub skill_count: u32,
    /// Revision of the witnessed context sources, absent for unversioned reads.
    #[serde(default, deserialize_with = "inspector::id")]
    pub revision: Option<String>,
    pub estimated: RequestTokenBreakdown,
    pub ceiling: Option<AdmittedContextCost>,
    pub omissions: RequestOmissions,
    pub preflight_compaction: bool,
}

mod inspector;

impl RequestInspector {
    /// Also used by transport adapters when projecting a trusted local value.
    pub const MAX_IDS: usize = 32;

    #[must_use]
    pub fn is_alias(id: &str) -> bool {
        id.len() == 16
            && id
                .bytes()
                .all(|b| b.is_ascii_digit() || matches!(b, b'a'..=b'f'))
    }

    #[must_use]
    pub fn valid_labels(&self) -> bool {
        inspector::known_mode(&self.mode)
            && inspector::known_role(&self.role)
            && self.model_id.as_deref().is_none_or(Self::is_alias)
            && self.revision.as_deref().is_none_or(Self::is_alias)
            && [&self.tool_ids, &self.skill_ids]
                .into_iter()
                .all(|ids| ids.len() <= Self::MAX_IDS && ids.iter().all(|id| Self::is_alias(id)))
    }
}

impl RequestDiagnostics {
    /// Difference between measured and estimated input. Includes tokenizer
    /// error, provider framing and native opaque replay. Either sign is possible.
    #[must_use]
    pub fn residual_tokens(&self) -> Option<i128> {
        let measured = self.observed_usage.as_ref()?.prompt_tokens();
        Some(i128::from(measured) - i128::from(self.estimated_prompt_tokens))
    }
}

/// Aggregierte Token-Nutzung für einen Turn oder eine Session.
#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct TokenUsage {
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub reasoning_tokens: Option<u64>,
    pub cached_tokens: Option<u64>,
    /// Anzahl der Tokens, die beim Schreiben eines neuen Prompt-Cache-Eintrags
    /// angefallen sind (z. B. `cache_creation_input_tokens`).
    #[serde(default)]
    pub cache_write_tokens: Option<u64>,
    /// `true`, wenn der Provider Cache-Tokens **getrennt** von
    /// `input_tokens` meldet (Anthropic: `input_tokens` zählt nur den
    /// ungecachten Rest). `false` (OpenAI-Semantik): `cached_tokens` ist eine
    /// Teilmenge von `input_tokens`.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub cache_separate: bool,
}

impl TokenUsage {
    /// Summe aus Input- und Output-Tokens (ohne Caching-Korrektur).
    #[must_use]
    pub fn total(&self) -> u64 {
        self.input_tokens.saturating_add(self.output_tokens)
    }

    /// Alle Prompt-Tokens dieses Aufrufs inklusive Cache-Read/-Write —
    /// die tatsächliche Kontextfenster-Belegung vor der Ausgabe.
    #[must_use]
    pub fn prompt_tokens(&self) -> u64 {
        self.checked_prompt_tokens().unwrap_or(u64::MAX)
    }

    fn checked_prompt_tokens(&self) -> Option<u64> {
        if self.cache_separate {
            self.input_tokens
                .checked_add(self.cached_tokens.unwrap_or(0))?
                .checked_add(self.cache_write_tokens.unwrap_or(0))
        } else {
            Some(self.input_tokens)
        }
    }

    /// Ungecachte, neu verarbeitete Eingabe-Tokens dieses Aufrufs.
    ///
    /// # Beschreibung
    /// Bei `cache_separate` (Anthropic) ist `input_tokens` bereits der
    /// ungecachte Rest; Cache-Writes kommen hinzu, weil sie erstmals
    /// verarbeitet wurden. Sonst (OpenAI-Semantik) ist `cached_tokens` eine
    /// Teilmenge von `input_tokens` und wird abgezogen. Cache-Reads zählen in
    /// beiden Fällen nicht: sie sind ein erneut gesendeter, bereits
    /// bekannter Kontext.
    #[must_use]
    pub fn uncached_input_tokens(&self) -> u64 {
        if self.cache_separate {
            self.input_tokens
                .saturating_add(self.cache_write_tokens.unwrap_or(0))
        } else {
            self.input_tokens
                .saturating_sub(self.cached_tokens.unwrap_or(0))
        }
    }

    /// Neue Tokens eines Aufrufs: [`Self::uncached_input_tokens`] plus
    /// `output_tokens`.
    ///
    /// # Beschreibung
    /// Grundlage eines Token-Budgets, das die Arbeit eines Agenten misst
    /// statt der Länge seines Verlaufs: ein wieder gesendeter, gecachter
    /// Prompt zählt nicht jede Runde erneut.
    #[must_use]
    pub fn fresh_tokens(&self) -> u64 {
        self.uncached_input_tokens()
            .saturating_add(self.output_tokens)
    }

    fn input_without_cache(&self) -> u64 {
        if self.cache_separate {
            self.input_tokens
        } else {
            self.uncached_input_tokens()
                .saturating_sub(self.cache_write_tokens.unwrap_or(0))
        }
    }

    /// Akkumuliert eine weitere Nutzung in `self`. Gemischte Zähler verwenden
    /// die gesamte Prompt-Länge als Eingabe. Bei Überlauf bleiben die Anteile
    /// getrennt, damit Cache-Treffer keine frischen Tokens verdrängen.
    pub fn add(&mut self, other: &TokenUsage) {
        if *other == Self::default() {
            return;
        }
        if *self == Self::default() {
            self.clone_from(other);
            return;
        }
        let prompt = self
            .checked_prompt_tokens()
            .zip(other.checked_prompt_tokens())
            .and_then(|(left, right)| left.checked_add(right));
        if let Some(total) = prompt.filter(|_| !(self.cache_separate && other.cache_separate)) {
            self.input_tokens = total;
            self.cache_separate = false;
        } else {
            self.input_tokens = self
                .input_without_cache()
                .saturating_add(other.input_without_cache());
            self.cache_separate = true;
        }
        self.output_tokens = self.output_tokens.saturating_add(other.output_tokens);
        self.reasoning_tokens = sum_opt(self.reasoning_tokens, other.reasoning_tokens);
        self.cached_tokens = sum_opt(self.cached_tokens, other.cached_tokens);
        self.cache_write_tokens = sum_opt(self.cache_write_tokens, other.cache_write_tokens);
    }
}

fn sum_opt(a: Option<u64>, b: Option<u64>) -> Option<u64> {
    match (a, b) {
        (None, None) => None,
        (x, y) => Some(x.unwrap_or(0).saturating_add(y.unwrap_or(0))),
    }
}

#[cfg(test)]
mod prompt_token_tests {
    use super::TokenUsage;

    fn sum(left: &TokenUsage, right: &TokenUsage) -> TokenUsage {
        let mut result = left.clone();
        result.add(right);
        result
    }

    #[test]
    fn mixed_cache_totals_are_order_independent_and_associative() {
        let inclusive = TokenUsage {
            input_tokens: 100,
            output_tokens: 3,
            cached_tokens: Some(90),
            ..TokenUsage::default()
        };
        let separate = TokenUsage {
            input_tokens: 10,
            output_tokens: 7,
            cached_tokens: Some(90),
            cache_write_tokens: Some(5),
            cache_separate: true,
            ..TokenUsage::default()
        };
        let mixed = sum(&inclusive, &separate);
        assert_eq!(mixed, sum(&separate, &inclusive));
        assert_eq!(mixed.prompt_tokens(), 205);
        assert_eq!(mixed.cached_tokens, Some(180));
        assert_eq!(mixed.cache_write_tokens, Some(5));
        assert_eq!(mixed.uncached_input_tokens(), 25);
        assert_eq!(mixed.fresh_tokens(), 35);

        let writes_included = TokenUsage {
            input_tokens: 23,
            cached_tokens: Some(2),
            cache_write_tokens: Some(8),
            reasoning_tokens: Some(0),
            ..TokenUsage::default()
        };
        let total = sum(&mixed, &writes_included);
        assert_eq!(total, sum(&inclusive, &sum(&separate, &writes_included)));
        assert_eq!(total, sum(&sum(&writes_included, &inclusive), &separate));
        assert_eq!(total.prompt_tokens(), 228);
        assert_eq!(total.fresh_tokens(), 56);
        assert_eq!(total.cache_write_tokens, Some(13));
        assert_eq!(total.reasoning_tokens, Some(0));
    }

    #[test]
    fn empty_usage_preserves_separate_counters_and_measured_zero() {
        let empty = TokenUsage::default();
        let separate = TokenUsage {
            input_tokens: 9,
            cached_tokens: Some(4),
            cache_write_tokens: Some(0),
            cache_separate: true,
            ..TokenUsage::default()
        };
        assert_eq!(sum(&empty, &separate), separate);
        assert_eq!(sum(&separate, &empty), separate);
        let doubled = sum(&separate, &separate);
        assert!(doubled.cache_separate);
        assert_eq!(doubled.input_tokens, 18);
        assert_eq!(doubled.prompt_tokens(), 26);
        assert_eq!(doubled.cache_write_tokens, Some(0));
        assert_eq!(doubled.reasoning_tokens, None);
    }

    #[test]
    fn saturated_prompt_keeps_fresh_tokens_across_groupings() {
        let cached = TokenUsage {
            input_tokens: u64::MAX,
            cached_tokens: Some(u64::MAX - 4),
            cache_write_tokens: Some(3),
            ..TokenUsage::default()
        };
        let uncached = TokenUsage {
            input_tokens: 7,
            ..TokenUsage::default()
        };
        let separate = TokenUsage {
            input_tokens: 1,
            cached_tokens: Some(5),
            cache_write_tokens: Some(2),
            cache_separate: true,
            ..TokenUsage::default()
        };
        let total = sum(&sum(&cached, &uncached), &separate);
        assert_eq!(total, sum(&cached, &sum(&uncached, &separate)));
        assert_eq!(total, sum(&uncached, &sum(&separate, &cached)));
        assert_eq!(total.prompt_tokens(), u64::MAX);
        assert_eq!(total.cached_tokens, Some(u64::MAX));
        assert_eq!(total.cache_write_tokens, Some(5));
        assert_eq!(total.fresh_tokens(), 14);
        assert_eq!(sum(&total, &uncached).fresh_tokens(), 21);
    }

    #[test]
    fn prompt_tokens_respects_cache_semantics() {
        let anthropic = TokenUsage {
            input_tokens: 10,
            cached_tokens: Some(90),
            cache_write_tokens: Some(5),
            cache_separate: true,
            ..TokenUsage::default()
        };
        assert_eq!(anthropic.prompt_tokens(), 105);
        let openai = TokenUsage {
            input_tokens: 100,
            cached_tokens: Some(90),
            ..TokenUsage::default()
        };
        assert_eq!(openai.prompt_tokens(), 100);
    }

    #[test]
    fn fresh_tokens_ignore_cached_input() {
        let anthropic = TokenUsage {
            input_tokens: 10,
            output_tokens: 7,
            cached_tokens: Some(90),
            cache_write_tokens: Some(5),
            cache_separate: true,
            ..TokenUsage::default()
        };
        assert_eq!(anthropic.uncached_input_tokens(), 15);
        assert_eq!(anthropic.fresh_tokens(), 22);
        let openai = TokenUsage {
            input_tokens: 100,
            output_tokens: 3,
            cached_tokens: Some(90),
            ..TokenUsage::default()
        };
        assert_eq!(openai.uncached_input_tokens(), 10);
        assert_eq!(openai.fresh_tokens(), 13);
        let uncached = TokenUsage {
            input_tokens: 40,
            output_tokens: 2,
            ..TokenUsage::default()
        };
        assert_eq!(uncached.fresh_tokens(), 42);
    }
}
