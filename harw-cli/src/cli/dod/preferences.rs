//! Closed presentation and observation choices. No answer, privileged
//! operation, arbitrary token, command or free-form instruction is accepted.

use super::DodReview;
use clap::{Args, Subcommand, ValueEnum};
use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Debug, Eq, PartialEq, ValueEnum, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DodPreferenceField {
    DecisionPattern,
    WorkingStyle,
    ReviewFocus,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, ValueEnum, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DodPreferenceValue {
    /// Nur die tatsächlich bestätigte Wahl als kontextgebundene Beobachtung.
    Observed,
    /// Diese Entscheidung darf nicht als Präzedenzfall erscheinen.
    OneOff,
    SummaryFirst,
    EvidenceFirst,
    ExplainUncertainty,
    ExplainImpact,
}

#[derive(Clone, Debug, Eq, PartialEq, Args)]
pub struct DodPreferenceControl {
    /// Feld, für das die Änderung gelten soll.
    #[arg(long, value_enum)]
    pub field: DodPreferenceField,
    #[command(flatten)]
    pub review: DodReview,
}

#[derive(Clone, Debug, Eq, PartialEq, Subcommand)]
pub enum DodPreferenceAction {
    /// Zeigt die aktiven Felder und die freigegebenen lokalen Beobachtungen.
    Show,
    /// Erlaubt dieses Feld innerhalb der Lernfreigabe.
    Enable {
        /// Optionales Ende nach RFC 3339, höchstens bis zum Ende der Lernfreigabe.
        /// Ohne Angabe gilt das Feld genauso lange wie die Lernfreigabe.
        #[arg(long)]
        expires_at: Option<String>,
        #[command(flatten)]
        control: DodPreferenceControl,
    },
    /// Prüft den gespeicherten Operatorbeleg erneut. Die Antwort bleibt unverändert.
    Record {
        /// Freigegebenes Feld für die neue Beobachtung.
        #[arg(long, value_enum)]
        field: DodPreferenceField,
        /// Passender Beobachtungswert für dieses Feld.
        #[arg(long, value_enum)]
        value: DodPreferenceValue,
        /// Request-UUID aus einem bereits geprüften Lernbeleg.
        #[arg(long)]
        receipt: String,
        /// Nur für die Korrektur des benannten Eintrags aus preferences show.
        #[arg(long)]
        replaces: Option<String>,
        #[command(flatten)]
        review: DodReview,
    },
    /// Schützt das Feld vor Änderungen. Löschen und Entzug bleiben möglich.
    Pin(DodPreferenceControl),
    /// Löst den Änderungsschutz ohne Verlängerung der Freigabe.
    Unpin(DodPreferenceControl),
    /// Entfernt die Werte des Feldes und sperrt die erneute Aufnahme derselben Quellen.
    Clear(DodPreferenceControl),
    /// Entzieht das Feld einschließlich der gespeicherten Werte.
    Disable(DodPreferenceControl),
}
