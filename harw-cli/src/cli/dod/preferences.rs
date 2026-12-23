//! Closed presentation, observation and lesson choices. No answer, privileged
//! operation, arbitrary token or command is accepted. The only free text is the
//! owner's own note (wording, rationale), and it is never an instruction.

use super::DodReview;
use clap::{Args, Subcommand, ValueEnum};
use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Debug, Eq, PartialEq, ValueEnum, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DodPreferenceField {
    DecisionPattern,
    WorkingStyle,
    ReviewFocus,
    /// Bekannte Grenzen der Beobachtung.
    Limitation,
    /// Lehren aus einem Vorfall, etwa Fehlalarm, späte Abdeckung oder Wiederherstellung.
    IncidentLesson,
    /// Vorschläge zur Verbesserung. Harw ändert dadurch keine Richtlinie.
    PolicyImprovement,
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
    /// Zeigt offene, abgelehnte und angenommene Lernvorschläge mit ihren Quellen. Ändert nichts.
    Review {
        /// Exakte Vorfall-ID. Ohne Angabe alle gespeicherten Vorfälle dieser Regel.
        #[arg(long)]
        incident: Option<String>,
    },
    /// Übernimmt genau einen offenen Lernvorschlag. Er ändert weder Bewertung noch Schutz.
    Accept {
        /// Exakte Vorfall-ID, aus der der Vorschlag stammt.
        #[arg(long)]
        incident: String,
        /// Exakte ID des Vorschlags aus preferences review.
        #[arg(long)]
        candidate: String,
        /// Eigener Wortlaut, höchstens 240 Byte. Er bleibt auf diesem Gerät.
        /// Ohne Angabe gilt der feste oder der bisherige eigene Text.
        #[arg(long)]
        wording: Option<String>,
        #[command(flatten)]
        review: DodReview,
    },
    /// Lehnt einen offenen Lernvorschlag ab. Er erscheint danach nicht mehr als offen.
    Reject {
        /// Exakte Vorfall-ID, aus der der Vorschlag stammt.
        #[arg(long)]
        incident: String,
        /// Exakte ID des Vorschlags aus preferences review.
        #[arg(long)]
        candidate: String,
        #[command(flatten)]
        review: DodReview,
    },
    /// Ändert den Wortlaut eines angenommenen Eintrags. Quellen und Art bleiben unverändert.
    Reword {
        /// Exakte ID des Eintrags aus preferences show.
        #[arg(long)]
        lesson: String,
        /// Eigener Wortlaut, höchstens 240 Byte. Ohne Angabe wieder der feste Text.
        #[arg(long)]
        wording: Option<String>,
        #[command(flatten)]
        review: DodReview,
    },
    /// Entfernt einen angenommenen Eintrag. Auch bei geschütztem oder abgelaufenem Feld möglich.
    Remove {
        /// Exakte ID des Eintrags aus preferences show.
        #[arg(long)]
        lesson: String,
        #[command(flatten)]
        review: DodReview,
    },
    /// Vermerkt den Grund eines Entscheids und liest dessen belegten Ausgang neu ein.
    /// Der Originalentscheid bleibt unverändert.
    Annotate {
        /// Request-UUID des bereits bestätigten Entscheids.
        #[arg(long)]
        receipt: String,
        /// Eigener Grund, höchstens 240 Byte. Er bleibt auf diesem Gerät.
        #[arg(long, conflicts_with = "clear_rationale")]
        rationale: Option<String>,
        /// Entfernt den vermerkten Grund.
        #[arg(long)]
        clear_rationale: bool,
        #[command(flatten)]
        review: DodReview,
    },
}
