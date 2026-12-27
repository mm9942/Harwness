//! Provider-Offering-Lebenszyklus: Overlay für Deprecation und Retirement.
//!
//! Spezifikation: `docs/planning/86-provider-model-lifecycle/README.md`
//! (D1/D3/D5) sowie `2026-10-14-audit.md` und `2026-10-14-migration-gates.md`.
//!
//! # Verantwortung
//! Das Modul beschreibt, welchen Lebenszyklus ein *Provider-Angebot*
//! (Provider plus Modell-ID) hat. Derselbe Modellname kann bei verschiedenen
//! Providern unterschiedliche Daten haben (z. B. `zai-glm-5-2` bei Mistral
//! gegenüber direktem Z.AI); der Schlüssel ist deshalb immer
//! `(provider, model)`.
//!
//! # Exportierte Typen
//! - [`RetirementDate`]: Zeitpunkt oder reines Kalenderdatum.
//! - [`ProviderLifecycle`]: Deprecation-/Retirement-Angaben samt Ersatzmodellen.
//! - [`LifecycleStatus`]: abgeleiteter Status zu einem Zeitpunkt.
//! - [`ExplicitSelection`] und [`RetiredModelError`]: Ergebnis einer expliziten Auswahl.
//! - [`LifecycleEntry`], [`bundled_lifecycles`], [`lookup`]: eingebettete Tabelle.
//! - [`lifecycle_vendor`]: Anbieter-Schlüssel für die Tabelle aus Name und Basis-URL.
//! - [`enforce_explicit`], [`implicitly_selectable_bundled`]: Prüfung gegen die eingebettete Tabelle.
//!
//! # Fehlerquellen
//! Ausschließlich [`RetiredModelError`] bei expliziter Auswahl eines
//! abgekündigten (retired) Modells. Das Modul ist rein und offline; es gibt
//! keine I/O und keine Uhr — der Zeitpunkt wird stets übergeben.
//!
//! # Concurrency
//! Reine Werttypen ohne innere Veränderlichkeit; `Send + Sync`.
//!
//! # Hinweise zur Semantik
//! - Ein Modell wird nie stillschweigend ersetzt: [`ProviderLifecycle::check_explicit`]
//!   liefert bei Retirement einen Fehler und tauscht die Modell-ID nicht aus.
//! - `earliest_retirement_at` ist eine Support-Untergrenze („frühestens“), kein
//!   angekündigtes Retirement, und wird von [`ProviderLifecycle::status`] nie gelesen.

use std::error::Error as StdError;
use std::fmt;

use serde::{Deserialize, Serialize};
/// Zeitpunkt-Typ der Lebenszyklus-Prüfungen; re-exportiert, damit Aufrufer
/// ohne eigene `time`-Abhängigkeit `enforce_explicit`/`implicitly_selectable_bundled`
/// mit `OffsetDateTime::now_utc()` füttern können.
pub use time::OffsetDateTime;
use time::{Date, Duration, Month};

use crate::descriptor::ModelId;

/// Vorlauf des Retirement-Fensters für reine Datumsangaben.
///
/// Ein Retirement zum Kalenderdatum `d` beginnt frühestens am Vortag
/// `d - 1` um 10:00 UTC, also 14 Stunden vor `d` 00:00 UTC. Provider nennen
/// nur Kalendertage ohne Zeitzone; vorher gilt das Modell nicht als im Fenster.
pub const DATE_ONLY_WINDOW_LEAD: Duration = Duration::hours(14);

/// Versatz nach `d` 00:00 UTC, ab dem ein reines Datums-Retirement als vollzogen gilt.
///
/// Ein Retirement zum Kalenderdatum `d` ist ab `d` 12:00 UTC endgültig
/// [`LifecycleStatus::Retired`]; bis dahin gilt [`LifecycleStatus::RetirementWindow`].
pub const DATE_ONLY_RETIRED_AFTER: Duration = Duration::hours(12);

/// Zeitangabe eines Retirements oder einer Deprecation.
///
/// # Beschreibung
/// Provider nennen entweder einen exakten Zeitpunkt oder nur ein Kalenderdatum
/// ohne Zeitzone. Reine Daten werden nicht als UTC-Mitternacht interpretiert,
/// sondern über [`DATE_ONLY_WINDOW_LEAD`] und [`DATE_ONLY_RETIRED_AFTER`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum RetirementDate {
    /// Exakter Zeitpunkt.
    Instant(OffsetDateTime),
    /// Nur ein Kalenderdatum ohne Uhrzeit und Zeitzone.
    DateOnly(Date),
}

impl RetirementDate {
    /// Beginn des Kalendertags in UTC (nur für `DateOnly` sinnvoll).
    fn midnight_utc(date: Date) -> OffsetDateTime {
        date.midnight().assume_utc()
    }

    /// Ab diesem Zeitpunkt beginnt das Retirement-Fenster (`None`: kein Fenster).
    fn window_start(&self) -> Option<OffsetDateTime> {
        match self {
            Self::Instant(_) => None,
            Self::DateOnly(date) => Self::midnight_utc(*date).checked_sub(DATE_ONLY_WINDOW_LEAD),
        }
    }

    /// Ab diesem Zeitpunkt gilt das Retirement als vollzogen (`None`: Überlauf).
    fn retired_from(&self) -> Option<OffsetDateTime> {
        match self {
            Self::Instant(instant) => Some(*instant),
            Self::DateOnly(date) => Self::midnight_utc(*date).checked_add(DATE_ONLY_RETIRED_AFTER),
        }
    }

    /// Ab diesem Zeitpunkt gilt eine Deprecation als wirksam.
    ///
    /// Reine Daten beginnen am Kalendertag um 00:00 UTC.
    fn started_at(&self) -> OffsetDateTime {
        match self {
            Self::Instant(instant) => *instant,
            Self::DateOnly(date) => Self::midnight_utc(*date),
        }
    }
}

/// Abgeleiteter Lebenszyklus-Status eines Provider-Angebots.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum LifecycleStatus {
    /// Uneingeschränkt nutzbar.
    Active,
    /// Abgekündigt, funktioniert aber weiter.
    Deprecated,
    /// Das Retirement steht unmittelbar bevor (nur bei reinen Datumsangaben).
    RetirementWindow,
    /// Abgeschaltet.
    Retired,
}

/// Lebenszyklus-Angaben eines Provider-Angebots.
///
/// # Beschreibung
/// Alle Felder sind optional. `earliest_retirement_at` dokumentiert nur eine
/// Support-Untergrenze und beeinflusst [`ProviderLifecycle::status`] nicht.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct ProviderLifecycle {
    /// Zeitpunkt der Deprecation.
    pub deprecated_at: Option<RetirementDate>,
    /// Angekündigtes Retirement.
    pub retired_at: Option<RetirementDate>,
    /// Frühestmögliches Retirement (Support-Untergrenze, kein Retirement-Datum).
    pub earliest_retirement_at: Option<RetirementDate>,
    /// Vom Provider empfohlene Ersatzmodelle.
    pub replacements: Vec<ModelId>,
}

/// Ergebnis einer expliziten Modellauswahl, die nicht abgelehnt wurde.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ExplicitSelection {
    /// Das Modell ist ohne Einschränkung nutzbar.
    Ok,
    /// Das Modell ist nutzbar, aber abgekündigt; der Aufrufer sollte warnen.
    Deprecated {
        /// Empfohlene Ersatzmodelle.
        replacements: Vec<ModelId>,
    },
}

/// Fehler: ein explizit gewähltes Modell ist abgeschaltet.
///
/// Die Modell-ID wird nie automatisch ersetzt; `replacements` sind nur Hinweise.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RetiredModelError {
    /// Provider des abgeschalteten Angebots.
    pub provider: String,
    /// Abgeschaltete Modell-ID.
    pub model: String,
    /// Empfohlene Ersatzmodelle (ggf. leer).
    pub replacements: Vec<ModelId>,
}

impl fmt::Display for RetiredModelError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            formatter,
            "model {} of provider {} is retired",
            self.model, self.provider
        )?;
        if self.replacements.is_empty() {
            formatter.write_str("; no replacement announced")
        } else {
            let names: Vec<&str> = self.replacements.iter().map(ModelId::as_str).collect();
            write!(formatter, "; suggested replacement: {}", names.join(", "))
        }
    }
}

impl StdError for RetiredModelError {}

impl ProviderLifecycle {
    /// Bestimmt den Status zum Zeitpunkt `now`.
    ///
    /// Retired hat Vorrang vor RetirementWindow, dieses vor Deprecated.
    /// `earliest_retirement_at` wird nie gelesen.
    #[must_use]
    pub fn status(&self, now: OffsetDateTime) -> LifecycleStatus {
        if let Some(retired) = &self.retired_at {
            if retired.retired_from().is_some_and(|from| now >= from) {
                return LifecycleStatus::Retired;
            }
            if retired.window_start().is_some_and(|start| now >= start) {
                return LifecycleStatus::RetirementWindow;
            }
        }
        let deprecated_now = self
            .deprecated_at
            .is_some_and(|deprecated| now >= deprecated.started_at());
        if deprecated_now {
            return LifecycleStatus::Deprecated;
        }
        LifecycleStatus::Active
    }

    /// Ob das Angebot ohne explizite Nutzerwahl automatisch gewählt werden darf.
    ///
    /// `false` bei `RetirementWindow` und `Retired`.
    #[must_use]
    pub fn implicitly_selectable(&self, now: OffsetDateTime) -> bool {
        !matches!(
            self.status(now),
            LifecycleStatus::RetirementWindow | LifecycleStatus::Retired
        )
    }

    /// Prüft eine explizite Auswahl von `provider`/`model` zum Zeitpunkt `now`.
    ///
    /// `RetirementWindow` wird wie `Deprecated` behandelt.
    ///
    /// # Errors
    /// [`RetiredModelError`], wenn das Angebot retired ist. Die Modell-ID wird
    /// dabei nicht ersetzt.
    pub fn check_explicit(
        &self,
        provider: &str,
        model: &str,
        now: OffsetDateTime,
    ) -> Result<ExplicitSelection, RetiredModelError> {
        match self.status(now) {
            LifecycleStatus::Active => Ok(ExplicitSelection::Ok),
            LifecycleStatus::Deprecated | LifecycleStatus::RetirementWindow => {
                Ok(ExplicitSelection::Deprecated {
                    replacements: self.replacements.clone(),
                })
            }
            LifecycleStatus::Retired => Err(RetiredModelError {
                provider: provider.to_owned(),
                model: model.to_owned(),
                replacements: self.replacements.clone(),
            }),
        }
    }
}

/// Eintrag der eingebetteten Lebenszyklus-Tabelle.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LifecycleEntry {
    /// Provider-Kennung des Angebots, z. B. `"mistral"`.
    pub provider: &'static str,
    /// Modell-ID beim Provider.
    pub model: &'static str,
    /// Weitere IDs desselben Angebots, z. B. die ID ohne Datum.
    pub aliases: &'static [&'static str],
    /// Lebenszyklus-Angaben.
    pub lifecycle: ProviderLifecycle,
}

/// Baut ein Kalenderdatum; `None` bei ungültigen Werten.
fn date(year: i32, month: u8, day: u8) -> Option<Date> {
    let month = Month::try_from(month).ok()?;
    Date::from_calendar_date(year, month, day).ok()
}

/// Baut ein reines Datum als [`RetirementDate`].
fn date_only(year: i32, month: u8, day: u8) -> Option<RetirementDate> {
    date(year, month, day).map(RetirementDate::DateOnly)
}

/// Wandelt eine optionale Ersatz-ID in die Ersatzliste um.
fn replacement_list(replacement: Option<&str>) -> Vec<ModelId> {
    replacement.map(ModelId::from).into_iter().collect()
}

/// Eintrag mit reinem Datums-Retirement.
fn retired_entry(
    provider: &'static str,
    model: &'static str,
    retired: (i32, u8, u8),
    replacement: Option<&str>,
) -> Option<LifecycleEntry> {
    Some(LifecycleEntry {
        provider,
        model,
        aliases: &[],
        lifecycle: ProviderLifecycle {
            retired_at: Some(date_only(retired.0, retired.1, retired.2)?),
            replacements: replacement_list(replacement),
            ..ProviderLifecycle::default()
        },
    })
}

/// Eingebettete Lebenszyklus-Tabelle.
///
/// Anthropic: Stand 2026-12-26 laut
/// <https://platform.claude.com/docs/en/about-claude/model-deprecations>. Diese
/// Daten gelten nur für von Anthropic betriebene Plattformen; Amazon Bedrock
/// und die von Google betriebenen Claude-Modelle auf Google Cloud setzen eigene.
///
/// Übrige Anbieter: Stand Audit 2026-10-14, Quellen
/// `docs/research/models/*-2026-10-14.md`. Es gibt bewusst keine Z.AI-Einträge:
/// die Mistral-Daten gelten nur für das Mistral-Angebot.
#[must_use]
pub fn bundled_lifecycles() -> Vec<LifecycleEntry> {
    let mut entries: Vec<Option<LifecycleEntry>> = vec![
        retired_entry(
            "mistral",
            "mistral-ocr-4-0",
            (2026, 9, 30),
            Some("mistral-ocr-4-1"),
        ),
        retired_entry("mistral", "labs-leanstral-1-5", (2026, 9, 30), None),
        retired_entry(
            "mistral",
            "zai-glm-5-2",
            (2026, 10, 31),
            Some("zai-glm-5-3"),
        ),
        anthropic_mythos_preview(),
        anthropic_haiku_5_5(),
    ];
    entries.extend(anthropic_retirements());
    for model in [
        "gpt-4o-2024-08-06",
        "gpt-4o-2024-11-20",
        "gpt-4o-mini-2024-07-18",
        "gpt-4.1-2025-04-14",
        "gpt-4.1-mini-2025-04-14",
    ] {
        entries.push(retired_entry(
            "openai",
            model,
            (2027, 1, 14),
            Some("gpt-6-luna"),
        ));
    }
    entries.into_iter().flatten().collect()
}

/// Anthropic-Eintrag mit angekündigtem oder vollzogenem Retirement.
///
/// `aliases` nennt nur IDs, die die Anthropic-Doku selbst dem Modell zuordnet.
fn anthropic_retirement(
    model: &'static str,
    aliases: &'static [&'static str],
    deprecated: (i32, u8, u8),
    retired: (i32, u8, u8),
    replacements: &[&str],
) -> Option<LifecycleEntry> {
    Some(LifecycleEntry {
        provider: "anthropic",
        model,
        aliases,
        lifecycle: ProviderLifecycle {
            deprecated_at: Some(date_only(deprecated.0, deprecated.1, deprecated.2)?),
            retired_at: Some(date_only(retired.0, retired.1, retired.2)?),
            earliest_retirement_at: None,
            replacements: replacements.iter().map(|id| ModelId::from(*id)).collect(),
        },
    })
}

/// Anthropic-Modelle mit Abkündigungs- und Abschaltdatum (Stand 2026-12-26).
///
/// Reihenfolge der Daten: abgekündigt, abgeschaltet.
fn anthropic_retirements() -> Vec<Option<LifecycleEntry>> {
    let mut entries = vec![
        // Opus 5.5, falls die für Opus 5.6 verlangte Datenaufbewahrung nicht möglich ist.
        anthropic_retirement(
            "claude-opus-4-5-20251101",
            &["claude-opus-4-5"],
            (2026, 11, 23),
            (2027, 1, 22),
            &["claude-opus-5-6", "claude-opus-5-5"],
        ),
        anthropic_retirement(
            "claude-sonnet-4-5-20250929",
            &["claude-sonnet-4-5"],
            (2026, 9, 30),
            (2026, 11, 30),
            &["claude-sonnet-5-6"],
        ),
        anthropic_retirement(
            "claude-opus-4-1-20250805",
            &["claude-opus-4-1"],
            (2026, 6, 5),
            (2026, 8, 5),
            &["claude-opus-4-8"],
        ),
        anthropic_retirement(
            "claude-opus-4-20250514",
            &[],
            (2026, 4, 14),
            (2026, 6, 15),
            &["claude-opus-4-8"],
        ),
        anthropic_retirement(
            "claude-sonnet-4-20250514",
            &[],
            (2026, 4, 14),
            (2026, 6, 15),
            &["claude-sonnet-5-5"],
        ),
        anthropic_retirement(
            "claude-3-haiku-20240307",
            &[],
            (2026, 2, 19),
            (2026, 4, 20),
            &["claude-haiku-4-5-20251001"],
        ),
        anthropic_retirement(
            "claude-3-5-haiku-20241022",
            &["claude-3-5-haiku-latest"],
            (2025, 12, 19),
            (2026, 2, 19),
            &["claude-haiku-4-5-20251001"],
        ),
        anthropic_retirement(
            "claude-3-7-sonnet-20250219",
            &[],
            (2025, 10, 28),
            (2026, 2, 19),
            &["claude-sonnet-5-5"],
        ),
        anthropic_retirement(
            "claude-3-opus-20240229",
            &[],
            (2025, 6, 30),
            (2026, 1, 5),
            &["claude-opus-4-8"],
        ),
        anthropic_retirement(
            "claude-3-sonnet-20240229",
            &[],
            (2025, 1, 21),
            (2025, 7, 21),
            &["claude-sonnet-5-5"],
        ),
    ];
    for model in ["claude-3-5-sonnet-20240620", "claude-3-5-sonnet-20241022"] {
        entries.push(anthropic_retirement(
            model,
            &[],
            (2025, 8, 13),
            (2025, 10, 28),
            &["claude-sonnet-5-5"],
        ));
    }
    for model in ["claude-2.0", "claude-2.1"] {
        entries.push(anthropic_retirement(
            model,
            &[],
            (2025, 1, 21),
            (2025, 7, 21),
            &["claude-opus-4-8"],
        ));
    }
    for model in [
        "claude-1.0",
        "claude-1.1",
        "claude-1.2",
        "claude-1.3",
        "claude-instant-1.0",
        "claude-instant-1.1",
        "claude-instant-1.2",
    ] {
        entries.push(anthropic_retirement(
            model,
            &[],
            (2024, 9, 4),
            (2024, 11, 6),
            &["claude-haiku-4-5-20251001"],
        ));
    }
    entries
}

/// Claude Mythos Preview: deprecated seit 2026-06-09, Retirement nicht angekündigt.
fn anthropic_mythos_preview() -> Option<LifecycleEntry> {
    Some(LifecycleEntry {
        provider: "anthropic",
        model: "claude-mythos-preview",
        aliases: &[],
        lifecycle: ProviderLifecycle {
            deprecated_at: Some(date_only(2026, 6, 9)?),
            retired_at: None,
            earliest_retirement_at: None,
            replacements: replacement_list(Some("claude-mythos-5")),
        },
    })
}

/// Claude Haiku 5.5: aktiv, Retirement frühestens 2027-10-07 (nur Untergrenze).
fn anthropic_haiku_5_5() -> Option<LifecycleEntry> {
    Some(LifecycleEntry {
        provider: "anthropic",
        model: "claude-haiku-5-5",
        aliases: &[],
        lifecycle: ProviderLifecycle {
            deprecated_at: None,
            retired_at: None,
            earliest_retirement_at: Some(date_only(2027, 10, 7)?),
            replacements: Vec::new(),
        },
    })
}

/// Anbieter-Schlüssel der Anthropic-Einträge in der Lebenszyklus-Tabelle.
const ANTHROPIC_VENDOR: &str = "anthropic";
/// Offizieller Host der Anthropic-API.
const ANTHROPIC_API_HOST: &str = "api.anthropic.com";

/// Bestimmt den Anbieter-Schlüssel für Abfragen der Lebenszyklus-Tabelle.
///
/// `base_url` ist die vollständige Basis-URL samt Schema. Zeigt sie auf die
/// offizielle Anthropic-API, ist das Ergebnis `"anthropic"`, egal wie der
/// Provider konfiguriert heißt. Sonst bleibt `provider` unverändert: Der Name
/// `anthropic` und die Einträge anderer Anbieter gelten weiter, ein fremder
/// Dienst findet keinen Eintrag und bleibt damit unbekannt.
///
/// `api = "anthropic-messages"` allein genügt nicht, denn auch fremde Dienste
/// sprechen dieses Format. Das Ergebnis ist nur ein Suchschlüssel, kein
/// Anzeigename und keine Vertrauens- oder Zugangsdaten-Entscheidung.
///
/// # Name und Basis-URL
/// - Ein Provider mit dem Namen `anthropic` übernimmt die offiziellen Daten bei
///   jeder `base_url`, also auch ein so benanntes Gateway oder ein Proxy, selbst
///   wenn dieser Dienst das Modell noch ausliefert.
/// - Dasselbe Gateway unter einem anderen Namen übernimmt sie nicht; sein Status
///   bleibt unbekannt.
/// - Aufrufer müssen die tatsächlich konfigurierte Basis-URL übergeben, nie `""`
///   als Platzhalter: Mit leerer URL wird ein umbenannter offizieller Provider
///   nicht erkannt, und ein abgeschaltetes Modell käme ungeprüft durch.
///
/// # Examples
/// ```rust
/// use harw_model_catalog::lifecycle::lifecycle_vendor;
/// assert_eq!(
///     lifecycle_vendor("claude-api", "https://api.anthropic.com/v1"),
///     "anthropic"
/// );
/// assert_eq!(
///     lifecycle_vendor("my-proxy", "https://proxy.example/v1"),
///     "my-proxy"
/// );
/// ```
#[must_use]
pub fn lifecycle_vendor<'a>(provider: &'a str, base_url: &str) -> &'a str {
    if is_official_anthropic_api(base_url) {
        ANTHROPIC_VENDOR
    } else {
        provider
    }
}

/// `true`, wenn `base_url` exakt `https://api.anthropic.com` auf Port 443 ist.
///
/// `reqwest::Url` schreibt den Host klein; ein abschließender Punkt zählt als
/// derselbe Host. Subdomains, andere Ports, Benutzerangaben und nicht
/// lesbare URLs zählen nicht.
fn is_official_anthropic_api(base_url: &str) -> bool {
    reqwest::Url::parse(base_url).is_ok_and(|url| {
        url.scheme() == "https"
            && url.username().is_empty()
            && url.password().is_none()
            && url.port_or_known_default() == Some(443)
            && url
                .host_str()
                .is_some_and(|host| host.strip_suffix('.').unwrap_or(host) == ANTHROPIC_API_HOST)
    })
}

/// Sucht den Eintrag für `provider`/`model` (exakter, providergebundener Treffer).
///
/// Ein Alias liefert den Eintrag der datierten ID; `entry.model` kann also vom
/// angefragten Namen abweichen. Meldungen nennen weiter den angefragten Namen.
#[must_use]
pub fn lookup<'a>(
    entries: &'a [LifecycleEntry],
    provider: &str,
    model: &str,
) -> Option<&'a LifecycleEntry> {
    entries.iter().find(|entry| {
        entry.provider == provider && (entry.model == model || entry.aliases.contains(&model))
    })
}

/// Formuliert die Warnung für ein abgekündigtes Angebot samt Ersatzmodellen.
#[must_use]
pub fn deprecation_warning(provider: &str, model: &str, replacements: &[ModelId]) -> String {
    if replacements.is_empty() {
        return format!("Modell {provider}/{model} ist abgekündigt; ohne Ersatzhinweis");
    }
    let names: Vec<&str> = replacements.iter().map(ModelId::as_str).collect();
    format!(
        "Modell {provider}/{model} ist abgekündigt; empfohlener Ersatz: {}",
        names.join(", ")
    )
}

/// Prüft eine explizite Auswahl gegen die eingebettete Tabelle.
///
/// Unbekanntes Angebot → `Ok(None)`. Deprecated/RetirementWindow →
/// `Ok(Some(warnung))` mit den Ersatzmodellen im Text. Retired →
/// [`RetiredModelError`]. Die Modell-ID wird nie ersetzt.
///
/// # Errors
/// [`RetiredModelError`], wenn das Angebot zum Zeitpunkt `now` abgeschaltet
/// (retired) ist; `replacements` enthält die empfohlenen Ersatzmodelle.
pub fn enforce_explicit(
    provider: &str,
    model: &str,
    now: OffsetDateTime,
) -> Result<Option<String>, RetiredModelError> {
    let entries = bundled_lifecycles();
    let Some(entry) = lookup(&entries, provider, model) else {
        return Ok(None);
    };
    match entry.lifecycle.check_explicit(provider, model, now)? {
        ExplicitSelection::Ok => Ok(None),
        ExplicitSelection::Deprecated { replacements } => {
            Ok(Some(deprecation_warning(provider, model, &replacements)))
        }
    }
}

/// `true`, wenn `provider`/`model` jetzt implizit (Router/Default) gewählt werden darf.
///
/// Unbekanntes Angebot → `true`; sonst [`ProviderLifecycle::implicitly_selectable`]
/// (`false` im Retirement-Fenster und nach dem Retirement).
#[must_use]
pub fn implicitly_selectable_bundled(provider: &str, model: &str, now: OffsetDateTime) -> bool {
    let entries = bundled_lifecycles();
    lookup(&entries, provider, model).is_none_or(|entry| entry.lifecycle.implicitly_selectable(now))
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use super::*;
    use crate::test_support::{TestError, TestResult, ctx};

    fn utc(year: i32, month: u8, day: u8, hour: u8) -> TestResult<OffsetDateTime> {
        let day = date(year, month, day).ok_or(TestError::Missing("valid test date"))?;
        let moment = day.with_hms(hour, 0, 0).map_err(ctx("valid test time"))?;
        Ok(moment.assume_utc())
    }

    fn retired_on(year: i32, month: u8, day: u8) -> TestResult<ProviderLifecycle> {
        Ok(ProviderLifecycle {
            retired_at: Some(date_only(year, month, day).ok_or(TestError::Missing("date"))?),
            replacements: vec![ModelId::from("next-model")],
            ..ProviderLifecycle::default()
        })
    }

    fn entry<'a>(
        entries: &'a [LifecycleEntry],
        provider: &str,
        model: &str,
    ) -> TestResult<&'a LifecycleEntry> {
        lookup(entries, provider, model).ok_or(TestError::Missing("bundled lifecycle entry"))
    }

    #[test]
    fn deprecated_warns_on_explicit_and_stays_implicitly_selectable() -> TestResult {
        let lifecycle = ProviderLifecycle {
            deprecated_at: Some(RetirementDate::Instant(utc(2026, 9, 30, 0)?)),
            replacements: vec![ModelId::from("next-model")],
            ..ProviderLifecycle::default()
        };
        let now = utc(2026, 10, 14, 0)?;

        assert_eq!(lifecycle.status(now), LifecycleStatus::Deprecated);
        assert!(lifecycle.implicitly_selectable(now));
        let selection = lifecycle
            .check_explicit("p", "m", now)
            .map_err(ctx("deprecated model stays selectable"))?;
        assert_eq!(
            selection,
            ExplicitSelection::Deprecated {
                replacements: vec![ModelId::from("next-model")]
            }
        );
        assert_eq!(
            lifecycle.status(utc(2026, 9, 29, 23)?),
            LifecycleStatus::Active
        );
        Ok(())
    }

    #[test]
    fn retired_instant_is_an_error_with_replacements_and_no_substitution() -> TestResult {
        let at = utc(2026, 11, 30, 8)?;
        let lifecycle = ProviderLifecycle {
            deprecated_at: Some(RetirementDate::Instant(utc(2026, 9, 30, 0)?)),
            retired_at: Some(RetirementDate::Instant(at)),
            replacements: vec![ModelId::from("next-model")],
            ..ProviderLifecycle::default()
        };

        assert_eq!(
            lifecycle.status(at - Duration::seconds(1)),
            LifecycleStatus::Deprecated
        );
        assert_eq!(lifecycle.status(at), LifecycleStatus::Retired);
        assert!(!lifecycle.implicitly_selectable(at));
        let Err(error) = lifecycle.check_explicit("prov", "old-model", at) else {
            return Err(TestError::Unexpected(
                "retired model must be rejected".to_owned(),
            ));
        };
        assert_eq!(error.provider, "prov");
        assert_eq!(error.model, "old-model");
        assert_eq!(error.replacements, vec![ModelId::from("next-model")]);
        assert!(error.to_string().contains("old-model"));
        assert!(error.to_string().contains("next-model"));
        Ok(())
    }

    #[test]
    fn date_only_window_boundaries() -> TestResult {
        let lifecycle = retired_on(2026, 9, 30)?;
        let window_start = utc(2026, 9, 29, 10)?;
        let retired_from = utc(2026, 9, 30, 12)?;
        let second = Duration::seconds(1);

        assert_eq!(
            lifecycle.status(window_start - second),
            LifecycleStatus::Active
        );
        assert_eq!(
            lifecycle.status(window_start),
            LifecycleStatus::RetirementWindow
        );
        assert_eq!(
            lifecycle.status(retired_from - second),
            LifecycleStatus::RetirementWindow
        );
        assert_eq!(lifecycle.status(retired_from), LifecycleStatus::Retired);
        assert!(!lifecycle.implicitly_selectable(window_start));

        let selection = lifecycle
            .check_explicit("p", "m", window_start)
            .map_err(ctx("window is not yet retired"))?;
        assert!(matches!(selection, ExplicitSelection::Deprecated { .. }));
        assert!(lifecycle.check_explicit("p", "m", retired_from).is_err());
        Ok(())
    }

    #[test]
    fn support_floor_does_not_change_status() -> TestResult {
        let entries = bundled_lifecycles();
        let haiku = entry(&entries, "anthropic", "claude-haiku-5-5")?;
        assert!(haiku.lifecycle.earliest_retirement_at.is_some());

        for now in [
            utc(2026, 10, 16, 0)?,
            utc(2027, 10, 8, 0)?,
            utc(2030, 1, 1, 0)?,
        ] {
            assert_eq!(haiku.lifecycle.status(now), LifecycleStatus::Active);
            assert!(haiku.lifecycle.implicitly_selectable(now));
        }
        Ok(())
    }

    #[test]
    fn bundled_statuses_follow_the_audit() -> TestResult {
        let entries = bundled_lifecycles();
        let now = utc(2026, 10, 16, 0)?;

        let ocr = entry(&entries, "mistral", "mistral-ocr-4-0")?;
        assert_eq!(ocr.lifecycle.status(now), LifecycleStatus::Retired);
        let sonnet = entry(&entries, "anthropic", "claude-sonnet-4-5-20250929")?;
        assert_eq!(sonnet.lifecycle.status(now), LifecycleStatus::Deprecated);
        let mythos = entry(&entries, "anthropic", "claude-mythos-preview")?;
        assert_eq!(mythos.lifecycle.status(now), LifecycleStatus::Deprecated);
        let gpt = entry(&entries, "openai", "gpt-4.1-2025-04-14")?;
        assert_eq!(gpt.lifecycle.status(now), LifecycleStatus::Active);
        Ok(())
    }

    #[test]
    fn mistral_and_zai_keys_do_not_collide() -> TestResult {
        let entries = bundled_lifecycles();

        assert!(lookup(&entries, "mistral", "zai-glm-5-2").is_some());
        assert!(lookup(&entries, "zai", "zai-glm-5-2").is_none());
        assert!(entries.iter().all(|entry| entry.provider != "zai"));

        let mut keys = BTreeSet::new();
        for entry in &entries {
            assert!(
                keys.insert((entry.provider, entry.model)),
                "duplicate key {}/{}",
                entry.provider,
                entry.model
            );
            for alias in entry.aliases {
                assert!(
                    keys.insert((entry.provider, *alias)),
                    "duplicate alias {}/{alias}",
                    entry.provider
                );
            }
        }
        Ok(())
    }

    #[test]
    fn every_expected_key_is_present() {
        let entries = bundled_lifecycles();
        let expected = [
            ("mistral", "mistral-ocr-4-0"),
            ("mistral", "labs-leanstral-1-5"),
            ("mistral", "zai-glm-5-2"),
            ("anthropic", "claude-sonnet-4-5-20250929"),
            ("anthropic", "claude-mythos-preview"),
            ("anthropic", "claude-haiku-5-5"),
            ("anthropic", "claude-opus-4-5-20251101"),
            ("anthropic", "claude-opus-4-1-20250805"),
            ("anthropic", "claude-opus-4-20250514"),
            ("anthropic", "claude-sonnet-4-20250514"),
            ("anthropic", "claude-3-haiku-20240307"),
            ("anthropic", "claude-3-5-haiku-20241022"),
            ("anthropic", "claude-3-7-sonnet-20250219"),
            ("anthropic", "claude-3-opus-20240229"),
            ("anthropic", "claude-3-sonnet-20240229"),
            ("anthropic", "claude-3-5-sonnet-20240620"),
            ("anthropic", "claude-3-5-sonnet-20241022"),
            ("anthropic", "claude-2.0"),
            ("anthropic", "claude-2.1"),
            ("anthropic", "claude-1.0"),
            ("anthropic", "claude-1.1"),
            ("anthropic", "claude-1.2"),
            ("anthropic", "claude-1.3"),
            ("anthropic", "claude-instant-1.0"),
            ("anthropic", "claude-instant-1.1"),
            ("anthropic", "claude-instant-1.2"),
            ("openai", "gpt-4o-2024-08-06"),
            ("openai", "gpt-4o-2024-11-20"),
            ("openai", "gpt-4o-mini-2024-07-18"),
            ("openai", "gpt-4.1-2025-04-14"),
            ("openai", "gpt-4.1-mini-2025-04-14"),
        ];
        for (provider, model) in expected {
            assert!(
                lookup(&entries, provider, model).is_some(),
                "missing {provider}/{model}"
            );
        }
        assert_eq!(entries.len(), expected.len());
    }

    #[test]
    fn retired_entries_except_leanstral_have_replacements() {
        let entries = bundled_lifecycles();
        for entry in entries
            .iter()
            .filter(|entry| entry.lifecycle.retired_at.is_some())
        {
            if entry.model == "labs-leanstral-1-5" {
                assert!(entry.lifecycle.replacements.is_empty());
            } else {
                assert!(
                    !entry.lifecycle.replacements.is_empty(),
                    "no replacement for {}/{}",
                    entry.provider,
                    entry.model
                );
            }
        }
    }

    #[test]
    fn bundled_replacements_exist_in_the_anthropic_catalog() -> TestResult {
        let catalog = crate::vendor_anthropic::anthropic_descriptors();
        let known: BTreeSet<&str> = catalog.iter().map(|d| d.model.as_str()).collect();
        // Ersatz-IDs anderer Provider werden hier nicht geprüft.
        let other_providers = crate::descriptor::bootstrap_descriptors();
        let foreign: BTreeSet<&str> = other_providers
            .iter()
            .filter(|d| d.provider != "anthropic")
            .map(|d| d.model.as_str())
            .collect();

        let entries = bundled_lifecycles();
        let mut checked = 0_usize;
        for entry in entries.iter().filter(|e| e.provider == "anthropic") {
            for replacement in &entry.lifecycle.replacements {
                let id = replacement.as_str();
                if !known.contains(id) && foreign.contains(id) {
                    continue;
                }
                assert!(
                    known.contains(id),
                    "replacement {id} of anthropic/{} fehlt in anthropic_descriptors()",
                    entry.model
                );
                checked += 1;
            }
        }
        assert!(checked > 0, "kein Anthropic-Ersatzmodell geprüft");
        Ok(())
    }

    #[test]
    fn lifecycle_serde_round_trip() -> TestResult {
        let lifecycle = ProviderLifecycle {
            deprecated_at: Some(RetirementDate::Instant(utc(2026, 9, 30, 6)?)),
            retired_at: date_only(2026, 11, 30),
            earliest_retirement_at: date_only(2027, 10, 7),
            replacements: vec![ModelId::from("claude-sonnet-5-5")],
        };

        let json = serde_json::to_string(&lifecycle)?;
        let parsed: ProviderLifecycle = serde_json::from_str(&json)?;
        assert_eq!(parsed, lifecycle);
        Ok(())
    }

    #[test]
    fn enforce_explicit_unknown_model_is_ok() -> TestResult {
        let now = utc(2026, 10, 27, 0)?;

        let outcome =
            enforce_explicit("nope", "x", now).map_err(ctx("unknown offer is allowed"))?;

        assert_eq!(outcome, None);
        Ok(())
    }

    #[test]
    fn enforce_explicit_retired_names_replacement() -> TestResult {
        // `mistral-ocr-4-0`: Retirement 2026-09-30, also am 2026-10-14 vollzogen.
        let now = utc(2026, 10, 14, 0)?;

        let Err(error) = enforce_explicit("mistral", "mistral-ocr-4-0", now) else {
            return Err(TestError::Unexpected(
                "retired model must be rejected".to_owned(),
            ));
        };

        assert_eq!(error.provider, "mistral");
        assert_eq!(error.model, "mistral-ocr-4-0");
        assert!(!error.replacements.is_empty());
        assert_eq!(error.replacements, vec![ModelId::from("mistral-ocr-4-1")]);
        Ok(())
    }

    #[test]
    fn enforce_explicit_deprecated_warns() -> TestResult {
        // Sonnet 4.5: deprecated seit 2026-09-30, Retirement erst 2026-11-30.
        let now = utc(2026, 10, 27, 0)?;

        let warning = enforce_explicit("anthropic", "claude-sonnet-4-5-20250929", now)
            .map_err(ctx("deprecated model stays selectable"))?
            .ok_or(TestError::Missing("deprecation warning"))?;

        assert!(warning.contains("claude-sonnet-4-5-20250929"));
        assert!(warning.contains("claude-sonnet-5-6"));

        let active = enforce_explicit("anthropic", "claude-haiku-5-5", now)
            .map_err(ctx("active model is allowed"))?;
        assert_eq!(active, None);
        Ok(())
    }

    #[test]
    fn undated_aliases_resolve_to_the_dated_entry() -> TestResult {
        let entries = bundled_lifecycles();
        for (alias, dated) in [
            ("claude-opus-4-5", "claude-opus-4-5-20251101"),
            ("claude-sonnet-4-5", "claude-sonnet-4-5-20250929"),
        ] {
            assert_eq!(entry(&entries, "anthropic", alias)?.model, dated);
            for provider in ["openrouter", "claude-api"] {
                assert!(
                    lookup(&entries, provider, alias).is_none(),
                    "{provider}/{alias}"
                );
            }
        }

        let now = utc(2026, 12, 26, 0)?;
        let Err(error) = enforce_explicit("anthropic", "claude-sonnet-4-5", now) else {
            return Err(TestError::Unexpected(
                "retired alias must be rejected".to_owned(),
            ));
        };
        // Der Fehler nennt den angefragten Namen, nicht die datierte ID.
        assert_eq!(error.model, "claude-sonnet-4-5");
        assert_eq!(error.replacements, vec![ModelId::from("claude-sonnet-5-6")]);
        assert!(!implicitly_selectable_bundled(
            "anthropic",
            "claude-sonnet-4-5",
            now
        ));
        Ok(())
    }

    #[test]
    fn opus_4_5_is_deprecated_until_its_retirement() -> TestResult {
        let entries = bundled_lifecycles();
        let now = utc(2026, 12, 26, 0)?;
        for model in ["claude-opus-4-5-20251101", "claude-opus-4-5"] {
            let lifecycle = &entry(&entries, "anthropic", model)?.lifecycle;
            for (at, expected) in [
                (utc(2026, 11, 22, 23)?, LifecycleStatus::Active),
                (now, LifecycleStatus::Deprecated),
                (utc(2027, 1, 21, 10)?, LifecycleStatus::RetirementWindow),
                (utc(2027, 1, 22, 12)?, LifecycleStatus::Retired),
            ] {
                assert_eq!(lifecycle.status(at), expected, "{model} at {at}");
            }

            let warning = enforce_explicit("anthropic", model, now)
                .map_err(ctx("deprecated model stays selectable"))?
                .ok_or(TestError::Missing("deprecation warning"))?;
            assert!(warning.contains(model), "{warning}");
            assert!(
                warning.contains("claude-opus-5-6, claude-opus-5-5"),
                "{warning}"
            );
        }
        Ok(())
    }

    #[test]
    fn older_claude_4_models_carry_the_documented_dates() -> TestResult {
        let entries = bundled_lifecycles();
        for (model, deprecated, retired, replacement) in [
            (
                "claude-opus-4-1-20250805",
                date_only(2026, 6, 5),
                date_only(2026, 8, 5),
                "claude-opus-4-8",
            ),
            (
                "claude-opus-4-20250514",
                date_only(2026, 4, 14),
                date_only(2026, 6, 15),
                "claude-opus-4-8",
            ),
            (
                "claude-sonnet-4-20250514",
                date_only(2026, 4, 14),
                date_only(2026, 6, 15),
                "claude-sonnet-5-5",
            ),
        ] {
            let lifecycle = &entry(&entries, "anthropic", model)?.lifecycle;
            assert!(deprecated.is_some() && retired.is_some(), "{model}");
            assert_eq!(lifecycle.deprecated_at, deprecated, "{model}");
            assert_eq!(lifecycle.retired_at, retired, "{model}");
            assert_eq!(
                lifecycle.replacements,
                vec![ModelId::from(replacement)],
                "{model}"
            );
        }
        Ok(())
    }

    #[test]
    fn implicit_skips_retirement_window() -> TestResult {
        let sonnet = ("anthropic", "claude-sonnet-4-5-20250929");
        // Retirement 2026-11-30: Fenster ab 2026-11-29 10:00 UTC.
        let in_window = utc(2026, 11, 29, 10)?;
        let well_before = utc(2026, 10, 27, 0)?;

        assert!(!implicitly_selectable_bundled(
            sonnet.0, sonnet.1, in_window
        ));
        assert!(implicitly_selectable_bundled(
            sonnet.0,
            sonnet.1,
            well_before
        ));
        assert!(!implicitly_selectable_bundled(
            "mistral",
            "mistral-ocr-4-0",
            well_before
        ));
        assert!(implicitly_selectable_bundled("nope", "x", in_window));
        Ok(())
    }

    #[test]
    fn lifecycle_vendor_resolves_official_host_for_any_provider_name() -> TestResult {
        for base_url in [
            "https://api.anthropic.com",
            "https://api.anthropic.com/v1",
            "https://API.Anthropic.COM./v1",
            "https://api.anthropic.com:443/v1",
        ] {
            assert_eq!(
                lifecycle_vendor("claude-api", base_url),
                "anthropic",
                "{base_url}"
            );
        }

        let model = "claude-sonnet-4-5-20250929";
        let now = utc(2026, 10, 27, 0)?;
        let by_name = enforce_explicit("claude-api", model, now)
            .map_err(ctx("configured name has no entry"))?;
        assert_eq!(by_name, None);

        let vendor = lifecycle_vendor("claude-api", "https://api.anthropic.com/v1");
        let warning = enforce_explicit(vendor, model, now)
            .map_err(ctx("deprecated model stays selectable"))?
            .ok_or(TestError::Missing("deprecation warning"))?;
        assert!(warning.contains(model));
        Ok(())
    }

    #[test]
    fn lifecycle_vendor_rejects_lookalike_and_foreign_hosts() {
        let entries = bundled_lifecycles();
        for base_url in [
            "https://api.anthropic.com.example.org/v1",
            "https://example.org/api.anthropic.com/v1",
            "https://example.org/?host=api.anthropic.com",
            "https://api.anthropic.com@example.org/v1",
            "https://user:pw@api.anthropic.com/v1",
            "https://eu.api.anthropic.com/v1",
            "https://notapi.anthropic.com/v1",
            "https://anthropic.com/v1",
            "http://api.anthropic.com/v1",
            "https://api.anthropic.com:8443/v1",
            // Fremder Dienst mit demselben Wire-Format.
            "https://proxy.example/anthropic/v1/messages",
            "api.anthropic.com",
            "",
        ] {
            let vendor = lifecycle_vendor("claude-api", base_url);
            assert_eq!(vendor, "claude-api", "{base_url}");
            assert!(
                lookup(&entries, vendor, "claude-sonnet-4-5-20250929").is_none(),
                "{base_url}"
            );
        }
    }

    #[test]
    fn lifecycle_vendor_keeps_provider_names() {
        let entries = bundled_lifecycles();

        for base_url in ["https://proxy.example/v1", ""] {
            assert_eq!(lifecycle_vendor("anthropic", base_url), "anthropic");
        }
        let mistral = lifecycle_vendor("mistral", "https://api.mistral.ai/v1");
        assert_eq!(mistral, "mistral");
        assert!(lookup(&entries, mistral, "mistral-ocr-4-0").is_some());
        assert_eq!(
            lifecycle_vendor("openai", "https://api.openai.com/v1"),
            "openai"
        );
    }
}
