//! Capability-Tabelle der Anthropic-Modelle für Thinking, Effort, Ausgabe-Limit
//! und Präfixprüfung (W4a/A-ANTH).
//!
//! ## Verantwortung
//! Dieses Modul beantwortet für eine Modell-ID genau vier Fragen, die der
//! Wire-Builder in [`crate::anthropic`] braucht:
//! 1. Welcher `thinking`-Modus wird akzeptiert (`adaptive` oder nur das
//!    Legacy-`enabled`+`budget_tokens`)?
//! 2. Wird `output_config.effort` akzeptiert, und welche Stufen (`xhigh`,
//!    `max`) kennt das Modell?
//! 3. Wie viele Ausgabe-Tokens (`max_tokens`) erlaubt die synchrone
//!    Messages-API höchstens?
//! 4. Prüft die API bei signierten Thinking-Blöcken den Gesprächspräfix?
//!
//! Zwei Arten der Suche, bewusst getrennt:
//! - **Was gesendet wird** (`thinking`, `output_config`, `defer_loading`,
//!   Beta-Header): [`lookup`] vergleicht exakt, [`has_preserved_thinking`]
//!   nur mit Anbieter-Präfix. Andere Schreibweisen und unbekannte IDs
//!   (Foundry-Deployment-Namen, Gateway-Aliase) liefern `None`: der
//!   Wire-Builder sendet dann **keine** Reasoning-Felder (fail closed — ein
//!   falsches `thinking`-Feld erzeugt HTTP 400).
//! - **Was nur lokal gilt** (Ausgabe-Limit, Prüfung des Gesprächspräfixes vor
//!   der Wiedergabe): [`clamp_max_tokens`] und [`binds_thinking_locally`]
//!   erkennen zusätzlich Gateway-, Bedrock- und datierte Schreibweisen, aber
//!   nur bei vollständiger Gleichheit nach der Normalisierung. Ein wirklich
//!   unbekannter Name hat kein Limit, `max_tokens` bleibt dann ungeklemmt.
//!
//! ## Quellen (Stand 2026-12-26, offizielle Anthropic-Doku)
//! - Modelle, IDs, Aliase, Max-Output (Tabelle „All models“, 128k/64k):
//!   <https://platform.claude.com/docs/en/models/overview>
//! - Effort-Modelle und `xhigh`/`max`-Verfügbarkeit:
//!   <https://platform.claude.com/docs/en/build-with-claude/effort>
//! - Thinking-Modi und abgelehnte Konfigurationen je Modell (Tabelle
//!   „Thinking types by model“):
//!   <https://platform.claude.com/docs/en/build-with-claude/thinking/reference/configuration>
//! - Präfixprüfung signierter Thinking-Blöcke:
//!   <https://platform.claude.com/docs/en/build-with-claude/preserved-thinking/prefix-checks>
//! - 32k-Ausgabe für Opus 4.1 (nur noch über Bedrock und Google Cloud):
//!   dieselbe Modellübersicht
//! - 64k-Ausgabe für Opus 4.5 und Sonnet 4.5: Modellseiten
//!   `…/docs/en/models/opus-4-5/overview`, `…/docs/en/models/sonnet-4-5/overview`
//! - Extended thinking (`enabled` + `budget_tokens`) ist auf Opus 4.6 und
//!   Sonnet 4.6 veraltet und auf allen späteren Modellen nicht mehr
//!   akzeptiert. `thinking: {"type": "disabled"}` lehnen Fable/Mythos 5, 5.1
//!   und 5.2, Opus 5.5 und 5.6 sowie Sonnet 5.5 und 5.6 immer mit HTTP 400 ab,
//!   Opus 5 und Haiku 5.5 nur bei `xhigh`/`max`. Der Harness sendet weder
//!   `budget_tokens` noch `disabled`.
//!
//! ## Nebenläufigkeit
//! Reine `'static`-Daten und reine Funktionen; `Send + Sync`, lock-frei.
//!
//! ## Fehler
//! Keine — alle Funktionen sind total.

use harw_types::ReasoningEffort;

/// Akzeptierter `thinking`-Modus eines Modells.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ThinkingSupport {
    /// `thinking: {"type": "adaptive"}` wird akzeptiert (Claude 4.6 und neuer,
    /// Mythos Preview). Ab Opus 4.7 ist das der einzige Thinking-Modus; bei
    /// Opus 5.5/5.6, Sonnet 5.6 und Fable/Mythos ab 5 ist er immer an.
    Adaptive,
    /// Nur Legacy-`{"type": "enabled", "budget_tokens": N}`; `adaptive`
    /// liefert HTTP 400 („adaptive thinking is not supported on this model“).
    /// Der Harness sendet für diese Modelle kein `thinking`-Feld, weil er
    /// kein Token-Budget aus einem Effort-Level ableitet.
    ExtendedOnly,
}

/// Eine Zeile der Capability-Tabelle.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct AnthropicModelCaps {
    /// Claude-API-ID (bei Modellen vor 4.6 die datierte Snapshot-ID).
    pub(crate) id: &'static str,
    /// Weitere akzeptierte Schreibweisen (Claude-API-Alias).
    pub(crate) aliases: &'static [&'static str],
    /// Akzeptierter `thinking`-Modus.
    pub(crate) thinking: ThinkingSupport,
    /// `output_config.effort` mit `low`/`medium`/`high` wird akzeptiert.
    pub(crate) effort: bool,
    /// Stufe `xhigh` wird akzeptiert.
    pub(crate) xhigh: bool,
    /// Stufe `max` wird akzeptiert.
    pub(crate) max: bool,
    /// Obergrenze für `max_tokens` der synchronen Messages-API; `None`, wenn
    /// die offizielle Doku für dieses Modell keinen Wert mehr ausweist.
    pub(crate) max_output_tokens: Option<u32>,
}

// 128k Ausgabe-Tokens: alle 1M-Kontext-Modelle (models/overview).
const OUT_128K: Option<u32> = Some(128_000);
// 64k Ausgabe-Tokens: Haiku 4.5, Opus 4.5, Sonnet 4.5 (models/overview, Modellseiten).
const OUT_64K: Option<u32> = Some(64_000);

// Die Tabelle. Jede Zeile ist gegen die im Modulkopf genannten Seiten geprüft.
const MODELS: &[AnthropicModelCaps] = &[
    AnthropicModelCaps {
        id: "claude-fable-5-2",
        aliases: &[],
        thinking: ThinkingSupport::Adaptive,
        effort: true,
        xhigh: true,
        max: true,
        max_output_tokens: OUT_128K,
    },
    AnthropicModelCaps {
        id: "claude-mythos-5-2",
        aliases: &[],
        thinking: ThinkingSupport::Adaptive,
        effort: true,
        xhigh: true,
        max: true,
        max_output_tokens: OUT_128K,
    },
    AnthropicModelCaps {
        id: "claude-fable-5-1",
        aliases: &[],
        thinking: ThinkingSupport::Adaptive,
        effort: true,
        xhigh: true,
        max: true,
        max_output_tokens: OUT_128K,
    },
    AnthropicModelCaps {
        id: "claude-mythos-5-1",
        aliases: &[],
        thinking: ThinkingSupport::Adaptive,
        effort: true,
        xhigh: true,
        max: true,
        max_output_tokens: OUT_128K,
    },
    AnthropicModelCaps {
        id: "claude-fable-5",
        aliases: &[],
        thinking: ThinkingSupport::Adaptive,
        effort: true,
        xhigh: true,
        max: true,
        max_output_tokens: OUT_128K,
    },
    AnthropicModelCaps {
        id: "claude-mythos-5",
        aliases: &[],
        thinking: ThinkingSupport::Adaptive,
        effort: true,
        xhigh: true,
        max: true,
        max_output_tokens: OUT_128K,
    },
    AnthropicModelCaps {
        id: "claude-mythos-preview",
        aliases: &[],
        thinking: ThinkingSupport::Adaptive,
        effort: true,
        xhigh: false,
        max: true,
        max_output_tokens: OUT_128K,
    },
    AnthropicModelCaps {
        id: "claude-opus-5-6",
        aliases: &[],
        thinking: ThinkingSupport::Adaptive,
        effort: true,
        xhigh: true,
        max: true,
        max_output_tokens: OUT_128K,
    },
    AnthropicModelCaps {
        id: "claude-opus-5-5",
        aliases: &[],
        thinking: ThinkingSupport::Adaptive,
        effort: true,
        xhigh: true,
        max: true,
        max_output_tokens: OUT_128K,
    },
    AnthropicModelCaps {
        id: "claude-opus-5",
        aliases: &[],
        thinking: ThinkingSupport::Adaptive,
        effort: true,
        xhigh: true,
        max: true,
        max_output_tokens: OUT_128K,
    },
    AnthropicModelCaps {
        id: "claude-opus-4-8",
        aliases: &[],
        thinking: ThinkingSupport::Adaptive,
        effort: true,
        xhigh: true,
        max: true,
        max_output_tokens: OUT_128K,
    },
    AnthropicModelCaps {
        id: "claude-opus-4-7",
        aliases: &[],
        thinking: ThinkingSupport::Adaptive,
        effort: true,
        xhigh: true,
        max: true,
        max_output_tokens: OUT_128K,
    },
    AnthropicModelCaps {
        id: "claude-opus-4-6",
        aliases: &[],
        thinking: ThinkingSupport::Adaptive,
        effort: true,
        xhigh: false,
        max: true,
        max_output_tokens: OUT_128K,
    },
    AnthropicModelCaps {
        id: "claude-sonnet-5-6",
        aliases: &[],
        thinking: ThinkingSupport::Adaptive,
        effort: true,
        xhigh: true,
        max: true,
        max_output_tokens: OUT_128K,
    },
    AnthropicModelCaps {
        id: "claude-sonnet-5-5",
        aliases: &[],
        thinking: ThinkingSupport::Adaptive,
        effort: true,
        xhigh: true,
        max: true,
        max_output_tokens: OUT_128K,
    },
    AnthropicModelCaps {
        id: "claude-sonnet-5",
        aliases: &[],
        thinking: ThinkingSupport::Adaptive,
        effort: true,
        xhigh: true,
        max: true,
        max_output_tokens: OUT_128K,
    },
    AnthropicModelCaps {
        id: "claude-sonnet-4-6",
        aliases: &[],
        thinking: ThinkingSupport::Adaptive,
        effort: true,
        xhigh: false,
        max: true,
        max_output_tokens: OUT_128K,
    },
    AnthropicModelCaps {
        id: "claude-opus-4-5-20251101",
        aliases: &["claude-opus-4-5"],
        thinking: ThinkingSupport::ExtendedOnly,
        effort: true,
        xhigh: false,
        max: false,
        max_output_tokens: OUT_64K,
    },
    AnthropicModelCaps {
        id: "claude-sonnet-4-5-20250929",
        aliases: &["claude-sonnet-4-5"],
        thinking: ThinkingSupport::ExtendedOnly,
        effort: false,
        xhigh: false,
        max: false,
        max_output_tokens: OUT_64K,
    },
    AnthropicModelCaps {
        id: "claude-haiku-5-5",
        aliases: &[],
        thinking: ThinkingSupport::Adaptive,
        effort: true,
        xhigh: true,
        max: true,
        max_output_tokens: OUT_128K,
    },
    AnthropicModelCaps {
        id: "claude-haiku-4-5-20251001",
        aliases: &["claude-haiku-4-5"],
        thinking: ThinkingSupport::ExtendedOnly,
        effort: false,
        xhigh: false,
        max: false,
        max_output_tokens: OUT_64K,
    },
];

// Zeilen nur für Ausgabe-Limit und lokale Prüfung. Nicht in `MODELS`: ein
// Treffer in `lookup` würde am offiziellen Host `defer_loading` einschalten.
const LIMIT_ONLY_MODELS: &[AnthropicModelCaps] = &[
    // Modellübersicht: „32K tokens“, gezählt wie dort 64K und 128K, also 32000.
    AnthropicModelCaps {
        id: "claude-opus-4-1-20250805",
        aliases: &["claude-opus-4-1"],
        thinking: ThinkingSupport::ExtendedOnly,
        effort: false,
        xhigh: false,
        max: false,
        max_output_tokens: Some(32_000),
    },
];

/// Sucht die Capability-Zeile zu einer Modell-ID (exakt, inkl. Alias).
///
/// # Arguments
/// - `model` (`&str`): Modell-/Deployment-Name aus dem Request.
///
/// # Returns
/// `Some(&caps)` für eine dokumentierte ID, sonst `None` (fail closed).
#[must_use]
pub(crate) fn lookup(model: &str) -> Option<&'static AnthropicModelCaps> {
    MODELS.iter().find(|caps| matches_id(caps, model))
}

/// `true`, wenn `id` genau die ID oder ein Alias der Zeile ist.
fn matches_id(caps: &AnthropicModelCaps, id: &str) -> bool {
    caps.id == id || caps.aliases.contains(&id)
}

/// Zeile für Ausgabe-Limit und lokale Präfixprüfung, **nie** für Wire-Felder.
///
/// # Description
/// Erst exakt, dann nach [`canonical_id`], beides nur bei vollständiger
/// Gleichheit: kein Präfix- oder Teilstring-Vergleich, ein anderes Modell
/// bekommt nie die Zeile eines Nachbarn.
fn resolve(model: &str) -> Option<&'static AnthropicModelCaps> {
    let rows = || MODELS.iter().chain(LIMIT_ONLY_MODELS);
    rows().find(|caps| matches_id(caps, model)).or_else(|| {
        let canonical = canonical_id(model);
        rows().find(|caps| matches_id(caps, &canonical))
    })
}

/// Normalisiert eine Schreibweise auf die Claude-API-ID oder ihren Alias.
///
/// # Description
/// Kleinschreibung; Gateway- und ARN-Pfad bis zum letzten `/`; Bedrock-Präfix
/// (`anthropic.`, `us.anthropic.`, …); `@Datum`, `@latest`, `@default`;
/// Bedrock-Revision (`-v1:0`); `-latest`; **ein** Datumssuffix (`-YYYYMMDD`
/// oder `-YYYY-MM-DD`); Versionspunkte (`4.5` → `4-5`). Ein vierstelliges
/// `-YYMM`, das der Katalogabgleich in harw-runtime auch entfernt, bleibt
/// stehen: Anthropic nutzt es nicht, es wäre geraten. Das Ergebnis dient nur
/// dem Vergleich; gesendet wird immer die konfigurierte ID.
fn canonical_id(model: &str) -> String {
    let lowered = model.trim().to_ascii_lowercase();
    let mut id = lowered
        .rsplit_once('/')
        .map_or(lowered.as_str(), |(_, tail)| tail);
    if let Some((head, tail)) = id.split_once("anthropic.")
        && (head.is_empty() || head.ends_with('.'))
    {
        id = tail;
    }
    if let Some((head, version)) = id.rsplit_once('@')
        && (is_date(version) || version == "latest" || version == "default")
    {
        id = head;
    }
    id = strip_bedrock_revision(id);
    id = id.strip_suffix("-latest").unwrap_or(id);
    id = strip_date(id);
    let bytes = id.as_bytes();
    id.char_indices()
        .map(|(index, character)| {
            let between_digits = character == '.'
                && index > 0
                && bytes.get(index - 1).is_some_and(u8::is_ascii_digit)
                && bytes.get(index + 1).is_some_and(u8::is_ascii_digit);
            if between_digits { '-' } else { character }
        })
        .collect()
}

/// Entfernt eine Bedrock-Revision `-v<Ziffern>` oder `-v<Ziffern>:<Ziffern>`.
fn strip_bedrock_revision(id: &str) -> &str {
    let Some((head, revision)) = id.rsplit_once("-v") else {
        return id;
    };
    let is_revision = revision
        .splitn(2, ':')
        .all(|part| !part.is_empty() && part.bytes().all(|byte| byte.is_ascii_digit()));
    if is_revision { head } else { id }
}

/// Entfernt ein Datumssuffix `-YYYYMMDD` oder `-YYYY-MM-DD`.
fn strip_date(id: &str) -> &str {
    if let Some((head, tail)) = id.rsplit_once('-')
        && is_date(tail)
    {
        return head;
    }
    let mut parts = id.rsplitn(4, '-');
    match (parts.next(), parts.next(), parts.next(), parts.next()) {
        (Some(day), Some(month), Some(year), Some(head))
            if year.len() == 4
                && month.len() == 2
                && day.len() == 2
                && is_date(&format!("{year}{month}{day}")) =>
        {
            head
        }
        _ => id,
    }
}

/// `true` für acht Ziffern, die ein plausibles Datum `YYYYMMDD` bilden.
fn is_date(digits: &str) -> bool {
    if digits.len() != 8 || !digits.bytes().all(|byte| byte.is_ascii_digit()) {
        return false;
    }
    let number =
        |range: std::ops::Range<usize>| digits.get(range).and_then(|part| part.parse::<u32>().ok());
    matches!(
        (number(0..4), number(4..6), number(6..8)),
        (Some(2023..=2099), Some(1..=12), Some(1..=31))
    )
}

/// Übersetzt ein internes Effort-Level in den `output_config.effort`-Wert
/// eines Modells.
///
/// # Description
/// - `Minimal` → `None` (Feld weglassen; Anthropic kennt keine Stufe
///   „minimal“).
/// - `Low`/`Medium`/`High` → gleichnamige Stufe.
/// - `Xhigh` → `xhigh`, sonst `high` (nie über die Anforderung hinaus).
/// - `Max` → `max`, sonst `xhigh`, sonst `high`.
/// - Modelle ohne Effort-Unterstützung → immer `None`.
///
/// # Returns
/// `Some(wire_value)` oder `None` (Feld weglassen).
#[must_use]
pub(crate) fn effort_wire_value(
    caps: &AnthropicModelCaps,
    effort: ReasoningEffort,
) -> Option<&'static str> {
    if !caps.effort {
        return None;
    }
    match effort {
        ReasoningEffort::Minimal => None,
        ReasoningEffort::Low => Some("low"),
        ReasoningEffort::Medium => Some("medium"),
        ReasoningEffort::High => Some("high"),
        ReasoningEffort::Xhigh if caps.xhigh => Some("xhigh"),
        ReasoningEffort::Xhigh => Some("high"),
        ReasoningEffort::Max if caps.max => Some("max"),
        ReasoningEffort::Max if caps.xhigh => Some("xhigh"),
        ReasoningEffort::Max => Some("high"),
    }
}

/// `true` für Modelle, die signierte Thinking-Blöcke an den davor gesendeten
/// Gesprächspräfix binden und Abweichungen mit HTTP 400 ablehnen können.
///
/// # Description
/// Schranke für das, was **gesendet** wird (`defer_loading` und, über die
/// Wiedergabe, Beta-Header und `block_binding`). Nur vollständige IDs, nie ein
/// Familienpräfix; Gateway- und Bedrock-Schreibweisen (`anthropic/…`,
/// `global.anthropic.…`) zählen mit. Für die lokale Prüfung gilt das weitere
/// [`binds_thinking_locally`].
/// Quelle:
/// <https://platform.claude.com/docs/en/build-with-claude/preserved-thinking/prefix-checks>
#[must_use]
pub(crate) fn has_preserved_thinking(model: &str) -> bool {
    is_prefix_checked_id(model.rsplit(['/', '.']).next().unwrap_or(model))
}

/// Die dokumentierten IDs mit Präfixprüfung.
fn is_prefix_checked_id(id: &str) -> bool {
    matches!(
        id,
        "claude-fable-5-2"
            | "claude-mythos-5-2"
            | "claude-fable-5-1"
            | "claude-mythos-5-1"
            | "claude-opus-5-6"
            | "claude-opus-5-5"
            | "claude-sonnet-5-6"
            | "claude-sonnet-5-5"
            | "claude-haiku-5-5"
    )
}

/// `true`, wenn die Wiedergabe veraltetes signiertes Thinking selbst entfernen
/// muss. Ändert nichts an dem, was an Feldern und Headern gesendet wird.
///
/// # Description
/// Gilt für Modelle mit Präfixprüfung in jeder erkannten Schreibweise, für
/// unbekannte Namen (ein Deployment-Name kann für ein prüfendes Modell stehen)
/// und für `-latest`/`@latest`, weil der Zeiger weiterwandern kann. Bekannte
/// Modelle ohne Prüfung liefern `false`.
///
/// Preis bei unbekannten Namen: hat sich System, Tools oder eine frühere
/// Nachricht geändert, wird älteres Thinking nicht mehr wiedergegeben. Das
/// Modell verliert diese frühere Überlegung und ab dort den Prompt-Cache;
/// Text, Tool-Aufrufe und Ergebnisse bleiben vollständig. Das ist besser als
/// HTTP 400 auf jede weitere Nachricht des Chats.
#[must_use]
pub(crate) fn binds_thinking_locally(model: &str) -> bool {
    let name = model.trim().to_ascii_lowercase();
    has_preserved_thinking(model)
        || name.ends_with("-latest")
        || name.ends_with("@latest")
        || resolve(model).is_none_or(|caps| is_prefix_checked_id(caps.id))
}

/// Klemmt eine gewünschte Ausgabe-Obergrenze auf das Modell-Limit.
///
/// # Returns
/// `min(requested, max_output_tokens)` für bekannte Modelle mit Limit, auch in
/// Gateway-, Bedrock- und datierter Schreibweise (siehe [`resolve`]), sonst
/// `requested` unverändert. Nie `0`: ein Wunsch von `0` wird auf `1` gehoben,
/// weil die API `max_tokens >= 1` verlangt.
#[must_use]
pub(crate) fn clamp_max_tokens(model: &str, requested: u32) -> u32 {
    let requested = requested.max(1);
    match resolve(model).and_then(|caps| caps.max_output_tokens) {
        Some(limit) => requested.min(limit),
        None => requested,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{TestError, TestResult};

    #[test]
    fn test_lookup_finds_current_models_and_aliases() {
        for id in [
            "claude-fable-5-2",
            "claude-mythos-5-2",
            "claude-opus-5-6",
            "claude-sonnet-5-6",
            "claude-sonnet-5-5",
            "claude-haiku-5-5",
            "claude-fable-5-1",
            "claude-opus-5-5",
            "claude-opus-5",
            "claude-sonnet-5",
            "claude-haiku-4-5-20251001",
            "claude-haiku-4-5",
            "claude-opus-4-5",
        ] {
            assert!(lookup(id).is_some(), "{id}");
        }
        assert_eq!(
            lookup("claude-haiku-4-5").map(|caps| caps.id),
            Some("claude-haiku-4-5-20251001")
        );
    }

    #[test]
    fn test_lookup_unknown_deployment_alias_is_none() {
        assert!(lookup("anthropic-deployment-alias").is_none());
        assert!(lookup("claude-opus-5 ").is_none());
        assert!(lookup("anthropic.claude-opus-5").is_none());
        assert!(lookup("global.anthropic.claude-opus-5-6").is_none());
    }

    #[test]
    fn test_lookup_thinking_modes_match_docs() {
        let adaptive = [
            "claude-fable-5-2",
            "claude-mythos-5-2",
            "claude-opus-5-6",
            "claude-sonnet-5-6",
            "claude-sonnet-5-5",
            "claude-haiku-5-5",
            "claude-fable-5-1",
            "claude-mythos-5-1",
            "claude-fable-5",
            "claude-mythos-5",
            "claude-mythos-preview",
            "claude-opus-5-5",
            "claude-opus-5",
            "claude-opus-4-8",
            "claude-opus-4-7",
            "claude-opus-4-6",
            "claude-sonnet-5",
            "claude-sonnet-4-6",
        ];
        for id in adaptive {
            assert_eq!(
                lookup(id).map(|caps| caps.thinking),
                Some(ThinkingSupport::Adaptive),
                "{id}"
            );
        }
        for id in [
            "claude-opus-4-5-20251101",
            "claude-sonnet-4-5-20250929",
            "claude-haiku-4-5-20251001",
        ] {
            assert_eq!(
                lookup(id).map(|caps| caps.thinking),
                Some(ThinkingSupport::ExtendedOnly),
                "{id}"
            );
        }
    }

    #[test]
    fn test_effort_wire_value_maps_levels_per_model() -> TestResult {
        let opus5 = lookup("claude-opus-5").ok_or(TestError::Missing("opus 5 row"))?;
        assert_eq!(effort_wire_value(opus5, ReasoningEffort::Minimal), None);
        assert_eq!(effort_wire_value(opus5, ReasoningEffort::Low), Some("low"));
        assert_eq!(
            effort_wire_value(opus5, ReasoningEffort::Medium),
            Some("medium")
        );
        assert_eq!(
            effort_wire_value(opus5, ReasoningEffort::High),
            Some("high")
        );
        assert_eq!(
            effort_wire_value(opus5, ReasoningEffort::Xhigh),
            Some("xhigh")
        );
        assert_eq!(effort_wire_value(opus5, ReasoningEffort::Max), Some("max"));

        let sonnet46 = lookup("claude-sonnet-4-6").ok_or(TestError::Missing("sonnet 4.6 row"))?;
        assert_eq!(
            effort_wire_value(sonnet46, ReasoningEffort::Xhigh),
            Some("high")
        );
        assert_eq!(
            effort_wire_value(sonnet46, ReasoningEffort::Max),
            Some("max")
        );

        let opus45 = lookup("claude-opus-4-5").ok_or(TestError::Missing("opus 4.5 row"))?;
        assert_eq!(
            effort_wire_value(opus45, ReasoningEffort::Max),
            Some("high")
        );

        let haiku = lookup("claude-haiku-4-5").ok_or(TestError::Missing("haiku row"))?;
        assert_eq!(effort_wire_value(haiku, ReasoningEffort::High), None);
        Ok(())
    }

    #[test]
    fn test_opus_5_5_and_fable_5_1_are_adaptive_with_all_effort_levels() -> TestResult {
        for id in ["claude-opus-5-5", "claude-fable-5-1"] {
            let caps = lookup(id).ok_or(TestError::Missing("current flagship row"))?;
            assert_eq!(caps.thinking, ThinkingSupport::Adaptive, "{id}");
            assert!(caps.effort && caps.xhigh && caps.max, "{id}");
            assert_eq!(caps.max_output_tokens, Some(128_000), "{id}");
            assert_eq!(
                effort_wire_value(caps, ReasoningEffort::Medium),
                Some("medium")
            );
            assert_eq!(
                effort_wire_value(caps, ReasoningEffort::Xhigh),
                Some("xhigh")
            );
            assert_eq!(effort_wire_value(caps, ReasoningEffort::Max), Some("max"));
        }
        Ok(())
    }

    #[test]
    fn test_has_preserved_thinking_matches_documented_models_only() {
        for id in [
            "claude-fable-5-2",
            "claude-mythos-5-2",
            "claude-fable-5-1",
            "claude-mythos-5-1",
            "claude-opus-5-6",
            "claude-opus-5-5",
            "claude-sonnet-5-6",
            "claude-sonnet-5-5",
            "claude-haiku-5-5",
            "anthropic/claude-opus-5-6",
            "global.anthropic.claude-opus-5-6",
        ] {
            assert!(has_preserved_thinking(id), "{id}");
        }
        for id in [
            "claude-opus-5",
            "claude-opus-4-8",
            "claude-opus-5-custom",
            "",
        ] {
            assert!(!has_preserved_thinking(id), "{id}");
        }
    }

    #[test]
    fn test_every_current_model_has_a_row_and_sends_its_documented_effort() -> TestResult {
        // IDs aus harw-model-catalog::vendor_anthropic (ohne zurückgezogene)
        // plus die aktuellen Modelle, die dort noch fehlen. Erwartet je Modell
        // die Wire-Werte für low, medium, high, xhigh und max.
        type Levels = [Option<&'static str>; 5];
        const ALL: Levels = [
            Some("low"),
            Some("medium"),
            Some("high"),
            Some("xhigh"),
            Some("max"),
        ];
        const NO_XHIGH: Levels = [
            Some("low"),
            Some("medium"),
            Some("high"),
            Some("high"),
            Some("max"),
        ];
        const UP_TO_HIGH: Levels = [
            Some("low"),
            Some("medium"),
            Some("high"),
            Some("high"),
            Some("high"),
        ];
        const NO_EFFORT: Levels = [None; 5];
        let models: [(&str, Levels); 20] = [
            ("claude-fable-5-2", ALL),
            ("claude-mythos-5-2", ALL),
            ("claude-opus-5-6", ALL),
            ("claude-sonnet-5-6", ALL),
            ("claude-sonnet-5-5", ALL),
            ("claude-haiku-5-5", ALL),
            ("claude-fable-5-1", ALL),
            ("claude-mythos-5-1", ALL),
            ("claude-fable-5", ALL),
            ("claude-mythos-5", ALL),
            ("claude-opus-5-5", ALL),
            ("claude-opus-5", ALL),
            ("claude-opus-4-8", ALL),
            ("claude-opus-4-7", ALL),
            ("claude-sonnet-5", ALL),
            ("claude-opus-4-6", NO_XHIGH),
            ("claude-sonnet-4-6", NO_XHIGH),
            ("claude-opus-4-5-20251101", UP_TO_HIGH),
            ("claude-sonnet-4-5-20250929", NO_EFFORT),
            ("claude-haiku-4-5-20251001", NO_EFFORT),
        ];
        let efforts = [
            ReasoningEffort::Low,
            ReasoningEffort::Medium,
            ReasoningEffort::High,
            ReasoningEffort::Xhigh,
            ReasoningEffort::Max,
        ];
        for (id, expected) in models {
            let caps = lookup(id).ok_or_else(|| TestError::Unexpected(format!("no row: {id}")))?;
            assert_eq!(
                efforts.map(|effort| effort_wire_value(caps, effort)),
                expected,
                "{id}"
            );
            assert_eq!(
                effort_wire_value(caps, ReasoningEffort::Minimal),
                None,
                "{id}"
            );
        }
        Ok(())
    }

    #[test]
    fn test_prefix_checked_models_have_an_adaptive_row_with_limit() {
        for id in [
            "claude-fable-5-2",
            "claude-mythos-5-2",
            "claude-opus-5-6",
            "claude-sonnet-5-6",
            "claude-sonnet-5-5",
            "claude-haiku-5-5",
            "claude-fable-5-1",
            "claude-mythos-5-1",
            "claude-opus-5-5",
        ] {
            assert!(has_preserved_thinking(id), "{id}");
            assert!(lookup(id).is_some(), "{id}");
        }
        for caps in MODELS.iter().filter(|caps| has_preserved_thinking(caps.id)) {
            assert_eq!(caps.thinking, ThinkingSupport::Adaptive, "{}", caps.id);
            assert!(caps.max_output_tokens.is_some(), "{}", caps.id);
        }
    }

    #[test]
    fn test_clamp_max_tokens_respects_model_limits() {
        assert_eq!(clamp_max_tokens("claude-mythos-5-2", 256_000), 128_000);
        assert_eq!(clamp_max_tokens("claude-mythos-5-2", 4_096), 4_096);
        assert_eq!(clamp_max_tokens("claude-opus-5-6", 136_192), 128_000);
        assert_eq!(clamp_max_tokens("claude-fable-5-2", 500_000), 128_000);
        assert_eq!(clamp_max_tokens("claude-sonnet-5-6", 500_000), 128_000);
        assert_eq!(clamp_max_tokens("claude-sonnet-5-5", 500_000), 128_000);
        assert_eq!(clamp_max_tokens("claude-haiku-5-5", 500_000), 128_000);
        assert_eq!(clamp_max_tokens("claude-opus-5-custom", 500_000), 500_000);
        assert_eq!(clamp_max_tokens("claude-opus-5-5", 500_000), 128_000);
        assert_eq!(clamp_max_tokens("claude-fable-5-1", 500_000), 128_000);
        assert_eq!(clamp_max_tokens("claude-opus-4-5", 500_000), 64_000);
        assert_eq!(
            clamp_max_tokens("claude-sonnet-4-5-20250929", 500_000),
            64_000
        );
        assert_eq!(clamp_max_tokens("claude-opus-5", 500_000), 128_000);
        assert_eq!(clamp_max_tokens("claude-haiku-4-5", 100_000), 64_000);
        assert_eq!(clamp_max_tokens("claude-opus-5", 4096), 4096);
        assert_eq!(clamp_max_tokens("custom-deployment", 500_000), 500_000);
        assert_eq!(clamp_max_tokens("claude-opus-5", 0), 1);
    }

    #[test]
    fn test_clamp_max_tokens_recognises_other_spellings() {
        for (model, limit) in [
            ("anthropic/claude-opus-5-6", 128_000),
            ("openrouter/anthropic/claude-opus-5.6", 128_000),
            ("anthropic.claude-opus-5-6", 128_000),
            ("us.anthropic.claude-opus-5-6-v1:0", 128_000),
            ("global.anthropic.claude-opus-5-6", 128_000),
            ("claude-opus-5-6-20260801", 128_000),
            ("claude-opus-5-6-2026-08-01", 128_000),
            ("claude-opus-5-6@20260801", 128_000),
            ("claude-opus-5-latest", 128_000),
            ("Claude-Opus-5-6", 128_000),
            ("claude-opus-4-5@20251101", 64_000),
            ("eu.anthropic.claude-sonnet-4-5-20250929-v1:0", 64_000),
            ("claude-opus-4-1", 32_000),
            ("claude-opus-4-1-20250805", 32_000),
            ("us.anthropic.claude-opus-4-1-20250805-v1:0", 32_000),
        ] {
            assert_eq!(clamp_max_tokens(model, 136_192), limit, "{model}");
        }
        // Das Limit allein schaltet keine Wire-Felder ein.
        assert!(lookup("claude-opus-4-1").is_none());
    }

    #[test]
    fn test_resolve_keeps_the_model_apart_from_its_neighbours() {
        for (model, row) in [
            ("claude-opus-5-20260401", "claude-opus-5"),
            ("claude-opus-5-6-20260801", "claude-opus-5-6"),
            ("claude-opus-4-6-20260101", "claude-opus-4-6"),
        ] {
            assert_eq!(resolve(model).map(|caps| caps.id), Some(row), "{model}");
        }
        for model in [
            "claude-opus-4-20250514",
            "claude-opus-4",
            "claude-opus-5-custom",
            "claude-opus-5-7",
            "claude-opus-5-60",
            "claude-opus-5-20269901",
            "claude-opus-5@6",
            "my-claude-opus-5-6",
            "claude-opus-5-6-mini",
            "",
            "modell-ä-€€€€",
        ] {
            assert!(resolve(model).is_none(), "{model}");
            assert_eq!(clamp_max_tokens(model, 500_000), 500_000, "{model}");
        }
    }

    #[test]
    fn test_every_id_and_alias_names_exactly_one_row() {
        let mut seen = std::collections::HashSet::new();
        for caps in MODELS.iter().chain(LIMIT_ONLY_MODELS) {
            for id in std::iter::once(&caps.id).chain(caps.aliases) {
                assert!(seen.insert(*id), "{id}");
                assert_eq!(resolve(id).map(|row| row.id), Some(caps.id), "{id}");
            }
        }
    }

    #[test]
    fn test_binds_thinking_locally_covers_unknown_and_dated_names() {
        for model in [
            "claude-opus-5-6-20260801",
            "us.anthropic.claude-opus-5-6-v1:0",
            "my-deployment",
            "claude-opus-5-latest",
        ] {
            assert!(binds_thinking_locally(model), "{model}");
        }
        for model in [
            "claude-opus-5",
            "anthropic/claude-opus-5",
            "claude-opus-5-20260401",
            "claude-opus-4-1",
        ] {
            assert!(!binds_thinking_locally(model), "{model}");
        }
        // Gesendet wird für diese Namen nichts Neues.
        for model in ["claude-opus-5-6-20260801", "my-deployment"] {
            assert!(!has_preserved_thinking(model), "{model}");
        }
    }
}
