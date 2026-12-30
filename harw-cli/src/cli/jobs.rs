//! Grammatik von `harw jobs`: Hintergrundaufträge einsehen und steuern.

use clap::{Subcommand, ValueHint};

/// Aktionen des `harw jobs`-Subcommands.
#[derive(Debug, Clone, Subcommand)]
pub enum JobsAction {
    /// Trägt den Nachweis eines bereits abgeschlossenen delegierten Lesejobs
    /// nach. Startet keinen Job und liest die Zieldatei nicht erneut.
    AcknowledgeRead {
        #[arg(long, value_hint = ValueHint::DirPath)]
        project: std::path::PathBuf,
        #[arg(long)]
        plan_id: String,
        #[arg(long)]
        task_id: String,
        /// Ursprüngliche Revision des laufenden Auftrags aus assign-read.
        #[arg(long, value_parser = clap::value_parser!(u64).range(1..))]
        revision: u64,
        /// Genaue Job-ID aus assign-read.
        #[arg(long)]
        job_id: String,
    },
    /// Bindet eine bestätigte Einzelprüfung an ein neues Ziel im leeren Zielstore.
    /// Vergibt keine Rechte und startet keinen Job.
    AssignRead {
        #[arg(long, value_hint = ValueHint::DirPath)]
        project: std::path::PathBuf,
        #[arg(long)]
        plan_id: String,
        /// Zugelassener Knoten der Zelle assigned-read-*.
        #[arg(long)]
        task_id: String,
        #[arg(long, value_parser = clap::value_parser!(u64).range(1..))]
        revision: u64,
        /// Neues Prüfziel. Kein vorhandenes Ziel wird ersetzt.
        #[arg(long)]
        new_goal: String,
    },
    /// Legt einen neuen lokalen Prüfvorschlag an und wechselt darauf.
    /// Bestätigt den Plan nicht und führt keinen Job aus.
    ProposeArtifact {
        /// Kanonische Projektwurzel.
        #[arg(long, value_hint = ValueHint::DirPath)]
        project: std::path::PathBuf,
        /// Neue, noch nicht vergebene Plan-ID.
        #[arg(long)]
        plan_id: String,
        /// Exakte Aufgabenkennung.
        #[arg(long)]
        task_id: String,
        /// Eine relative, vom Prüfer unterstützte Datei.
        #[arg(long)]
        path: String,
        /// Unabhängig vorgegebener ContentDigest, niemals aus der Datei abgeleitet.
        #[arg(long)]
        digest: String,
    },
    /// Nimmt genau eine bestätigte lokale TUI-Artefaktprüfung auf.
    /// Wiederholt nur die Freigabe zur Ausführung eines unveränderten Pending-Jobs.
    VerifyArtifact {
        /// Kanonische Projektwurzel des lokalen TUI-Plans.
        #[arg(long, value_hint = ValueHint::DirPath)]
        project: std::path::PathBuf,
        /// Aktiver Plan im Projekt.
        #[arg(long)]
        plan_id: String,
        /// Bereits bereiter Verifikationsknoten.
        #[arg(long)]
        task_id: String,
        /// Exakte aktuelle Planrevision, auch beim erneuten Aufruf.
        #[arg(long, value_parser = clap::value_parser!(u64).range(1..))]
        revision: u64,
    },
    /// Zeigt die profilweiten Plätze oder ändert das Limit einer Jobart.
    Permits {
        /// Jobart des aktiven Profils.
        #[arg(value_parser = ["work_driver", "memory"], requires = "limit")]
        lane: Option<String>,
        /// Erlaubte parallele Läufe. Laufende Aufträge bleiben aktiv.
        #[arg(value_parser = clap::value_parser!(u16).range(1..=256), requires = "lane")]
        limit: Option<u16>,
    },
    /// Listet Aufträge auf. Ohne `--kind` nur die Übersicht je Art mit Zählern
    /// pro Zustand; mit `--kind work|process` die Zeilen dieser Art.
    List {
        /// Optionaler Statusfilter, z. B. `running` oder `failed`.
        #[arg(value_hint = ValueHint::Other)]
        filter: Option<String>,
        /// Art der Zeilen: `work` (Arbeitsaufträge) oder `process`
        /// (Hintergrundprozesse aus `job.start`).
        #[arg(long, value_parser = ["work", "process"])]
        kind: Option<String>,
    },
    /// Zeigt Details zu einem Auftrag.
    Show {
        /// Auftrags-ID.
        #[arg(value_hint = ValueHint::Other)]
        id: String,
    },
    /// Gibt einen wartenden Auftrag frei.
    Approve {
        /// Auftrags-ID. Für persönliche WorkDriver-Pausen die vollständige
        /// ApprovalId aus `harw jobs show <Auftrags-ID>`.
        #[arg(value_hint = ValueHint::Other)]
        id: String,
        /// Optionale Notiz zur Freigabe.
        #[arg(long, value_hint = ValueHint::Other)]
        note: Option<String>,
    },
    /// Lehnt einen wartenden Auftrag ab.
    Deny {
        /// Auftrags-ID.
        #[arg(value_hint = ValueHint::Other)]
        id: String,
        /// Optionale Begründung der Ablehnung.
        #[arg(long, value_hint = ValueHint::Other)]
        reason: Option<String>,
    },
    /// Bricht einen Auftrag ab.
    Cancel {
        /// Auftrags-ID.
        #[arg(value_hint = ValueHint::Other)]
        id: String,
    },
    /// Startet einen fehlgeschlagenen Auftrag erneut.
    Retry {
        /// Auftrags-ID.
        #[arg(value_hint = ValueHint::Other)]
        id: String,
    },
}
