//! Private content and search terms use bounded UTF-8 standard input.

use clap::{Args, Subcommand, ValueEnum};
use harw_protocol::uia::{
    AssistantInstanceId, AssistantMemoryGrantAction as Rights, AssistantMemoryGrantOffer,
    AssistantMemoryGrantRight, AssistantMemoryLearning, AssistantMemoryNarrowing,
    AssistantMemoryPreset, AssistantMemoryProfileAction, AssistantMemorySettingsAction as Settings,
    AssistantMemorySpaceSettings, AssistantSharedMemoryAction as Shared,
    AssistantSharedMemoryPurpose, AssistantSharedMemoryRight,
};
use harw_types::{ContentDigest, DeviceId};
use harwness_sdk::{ASSISTANT_MEMORY_BYTES, ASSISTANT_PLANNING_TEXT_BYTES};

use super::super::notebook::arguments::read;
use super::{CHANGED, Change, Fact, Learn, OwnerEditor, Plan, Right, Timestamp};

#[derive(Debug, Args)]
pub(in super::super) struct Learning {
    #[command(subcommand)]
    action: Decision,
}

#[derive(Debug, Subcommand)]
enum Decision {
    /// Nur die aktuell prüfbaren, ausdrücklich freigegebenen Präferenzen auflisten.
    List,
    /// Genau einen Vorschlag aus der frischen Liste übernehmen.
    Approve {
        #[arg(long)]
        review: String,
    },
    /// Genau einen Vorschlag aus der frischen Liste ablehnen.
    Reject {
        #[arg(long)]
        review: String,
    },
}

impl Learning {
    pub(in super::super) fn command(self) -> Learn {
        match self.action {
            Decision::List => Learn::List,
            Decision::Approve { review } => Learn::Approve { review },
            Decision::Reject { review } => Learn::Reject { review },
        }
    }
}

#[derive(Debug, Args)]
pub(in super::super) struct Memory {
    #[command(subcommand)]
    action: MemoryAction,
}

#[derive(Debug, Subcommand)]
enum MemoryAction {
    /// Freigegebene Quellen und Auswahl ohne Inhalte prüfen.
    Overview,
    /// Nur Metadaten durchsuchen. Der Suchtext kommt optional von stdin.
    Search {
        #[arg(long)]
        filter_stdin: bool,
        #[arg(long, default_value_t = 0)]
        offset: u16,
        #[arg(long)]
        review: Option<String>,
    },
    /// Den genauen Eintrag aus einer freigegebenen Liste lesen.
    Get {
        #[arg(long)]
        space: String,
        #[arg(long)]
        fact: String,
        #[arg(long)]
        review: String,
    },
    /// Text von stdin für eine genaue Revision prüfen. Revision 0 legt neu an.
    Save(Record),
    /// Genau den ausgewählten Eintrag vergessen.
    Forget(Record),
    /// Die Leseliste und das Schreibziel vollständig ersetzen. Ohne Optionen wird die Auswahl geleert.
    Select {
        #[arg(long)]
        read: Vec<String>,
        #[arg(long)]
        write: Option<String>,
        #[command(flatten)]
        guard: Guard,
    },
    /// Genau eine vorhandene Freigabe mit deren eigener Revision widerrufen.
    Revoke {
        #[arg(long, value_enum)]
        right: Access,
        #[command(flatten)]
        record: Record,
    },
    /// Speicher prüfen, die mehrere eigene Assistenten gemeinsam nutzen.
    Shared(SharedMemory),
    /// Prüfen und festlegen, was sich dieses Gespräch auf diesem Gerät merken darf.
    Profile(MemoryProfile),
    /// Rechte dieses Geräts auf Speicher prüfen, erteilen und entziehen.
    Rights(MemoryRights),
    /// Lernen, Aufbewahrung und Prüferinnerung je Speicher prüfen und ändern.
    Settings(MemorySettings),
}

#[derive(Debug, Args)]
struct MemoryProfile {
    #[command(subcommand)]
    action: ProfileAction,
}

#[derive(Debug, Subcommand)]
enum ProfileAction {
    /// Speicher, Modell und Verlauf dieses Gesprächs ohne Inhalte anzeigen.
    Show {
        #[arg(long)]
        review: Option<String>,
    },
    /// Nur bereits genutzte Speicher behalten oder wieder der Geräteauswahl folgen.
    /// Zwischen Assistenten geteilte Speicher sind nicht betroffen.
    Select {
        /// Der Speicherauswahl dieses Geräts folgen.
        #[arg(long, conflicts_with_all = ["no_memory", "read", "write"], required_unless_present_any = ["no_memory", "read", "write"])]
        follow: bool,
        /// Keinen ausgewählten Speicher nutzen.
        #[arg(long, conflicts_with_all = ["read", "write"])]
        no_memory: bool,
        #[arg(long)]
        read: Vec<String>,
        #[arg(long)]
        write: Option<String>,
        /// Nur angeben, wenn die Ansicht es so zeigt.
        #[arg(long)]
        automatic_recall: bool,
        #[command(flatten)]
        guard: Guard,
    },
}

#[derive(Debug, Args)]
struct SharedMemory {
    /// Freigabewert aus der aktuellen Übersicht. Nur „spaces“ kommt ohne ihn aus.
    #[arg(long, global = true)]
    review: Option<String>,
    /// Bestätigt genau die zuvor geprüfte Änderung.
    #[arg(long, global = true)]
    confirm: Option<String>,
    #[command(subcommand)]
    action: SharedAction,
}

#[derive(Debug, Args)]
struct MemoryRights {
    /// Freigabewert aus der aktuellen Übersicht. Nur die erste Seite von „list“ kommt ohne ihn aus.
    #[arg(long, global = true)]
    review: Option<String>,
    /// Bestätigt genau die zuvor geprüfte Änderung.
    #[arg(long, global = true)]
    confirm: Option<String>,
    #[command(subcommand)]
    action: RightsAction,
}

#[derive(Debug, Subcommand)]
enum RightsAction {
    /// Rechte und mögliche Rechte ohne Inhalte.
    List {
        #[arg(long, default_value_t = 0)]
        offset: u16,
    },
    /// Ein Recht prüfen, ohne es zu erteilen.
    Propose(RightTerms),
    /// Genau das geprüfte Recht erteilen.
    Approve {
        #[command(flatten)]
        terms: RightTerms,
        /// Der Text geht an das gezeigte Modell. Nötig für inference und outreach.
        #[arg(long)]
        acknowledge: bool,
        /// Prüfwert aus „propose“ mit denselben Angaben.
        #[arg(long)]
        proof: ContentDigest,
    },
    /// Ein Recht dieses Geräts entziehen.
    Withdraw {
        #[arg(long)]
        space: String,
        #[arg(long)]
        fact: Option<String>,
        #[arg(long, value_enum)]
        right: DeviceRight,
        /// Aktuelle Revision dieses Rechts.
        #[arg(long)]
        revision: u64,
    },
}

// Flattened into two commands, so it has no help text of its own.
#[derive(Debug, Args)]
struct RightTerms {
    #[arg(long)]
    space: String,
    /// Entfällt nur beim Schreibrecht auf den ganzen Speicher.
    #[arg(long)]
    fact: Option<String>,
    #[arg(long, value_enum)]
    right: DeviceRight,
    /// Anderes Owner-Gerät. Ergibt nur einen Vorschlag für den Host.
    #[arg(long, value_parser = |value: &str| DeviceId::try_from_str(value))]
    device: Option<DeviceId>,
    /// Absoluter RFC-3339-Ablauf, nur mit --device. Ohne Angabe gilt das Recht bis zum Widerruf.
    #[arg(long, requires = "device")]
    expires_at: Option<Timestamp>,
}

#[derive(Clone, Copy, Debug, ValueEnum)]
enum DeviceRight {
    Read,
    Inference,
    Outreach,
    Write,
}

impl From<DeviceRight> for AssistantMemoryGrantRight {
    fn from(right: DeviceRight) -> Self {
        match right {
            DeviceRight::Read => Self::Read,
            DeviceRight::Inference => Self::Inference,
            DeviceRight::Outreach => Self::Outreach,
            DeviceRight::Write => Self::Write,
        }
    }
}

impl From<RightTerms> for AssistantMemoryGrantOffer {
    fn from(terms: RightTerms) -> Self {
        Self {
            space: terms.space,
            fact: terms.fact,
            right: terms.right.into(),
            device: terms.device,
            expires_at: terms.expires_at,
        }
    }
}

impl From<RightsAction> for Rights {
    fn from(action: RightsAction) -> Self {
        match action {
            RightsAction::List { offset } => Self::List { offset },
            RightsAction::Propose(terms) => Self::Propose {
                offer: terms.into(),
            },
            RightsAction::Approve {
                terms,
                acknowledge,
                proof,
            } => Self::Approve {
                offer: terms.into(),
                acknowledged: acknowledge,
                proof,
            },
            RightsAction::Withdraw {
                space,
                fact,
                right,
                revision,
            } => Self::Withdraw {
                space,
                fact,
                right: right.into(),
                expected: revision,
            },
        }
    }
}

#[derive(Debug, Args)]
struct MemorySettings {
    /// Freigabewert aus der aktuellen Übersicht. Nur „list“ kommt ohne ihn aus.
    #[arg(long, global = true)]
    review: Option<String>,
    /// Bestätigt genau die zuvor geprüfte Änderung.
    #[arg(long, global = true)]
    confirm: Option<String>,
    #[command(subcommand)]
    action: SettingsAction,
}

#[derive(Debug, Subcommand)]
enum SettingsAction {
    /// Einstellungen je Speicher und Einträge, die du prüfen wolltest.
    List,
    /// Zählen, was eine Änderung entfernt, ohne sie auszuführen.
    Preview(SettingTerms),
    /// Genau die geprüften Einstellungen übernehmen.
    Apply {
        #[command(flatten)]
        terms: SettingTerms,
        /// Prüfwert aus „preview“ mit denselben Angaben.
        #[arg(long)]
        proof: ContentDigest,
    },
}

// Flattened into two commands, so it has no help text of its own.
#[derive(Debug, Args)]
struct SettingTerms {
    #[arg(long)]
    space: String,
    /// Aktuelle Revision der Einstellungen, 0 solange nichts eingestellt ist.
    #[arg(long)]
    revision: u64,
    #[arg(long, value_enum)]
    learning: SpaceLearning,
    /// Tage nach der letzten Änderung, dann wird der Eintrag entfernt.
    #[arg(long, value_name = "N|none", value_parser = day_limit)]
    retain_days: Days,
    /// Tage nach der letzten Änderung, dann erscheint der Eintrag zur Prüfung.
    #[arg(long, value_name = "N|none", value_parser = day_limit)]
    review_days: Days,
}

#[derive(Clone, Copy, Debug)]
struct Days(Option<u16>);

/// The host and the protocol check the range.
fn day_limit(value: &str) -> Result<Days, String> {
    if value == "none" {
        return Ok(Days(None));
    }
    value
        .parse()
        .map(|days| Days(Some(days)))
        .map_err(|_| "Gib eine ganze Zahl oder none an.".into())
}

#[derive(Clone, Copy, Debug, ValueEnum)]
enum SpaceLearning {
    Off,
    Manual,
    ApprovedAutomatic,
}

impl From<SpaceLearning> for AssistantMemoryLearning {
    fn from(learning: SpaceLearning) -> Self {
        match learning {
            SpaceLearning::Off => Self::Off,
            SpaceLearning::Manual => Self::Manual,
            SpaceLearning::ApprovedAutomatic => Self::ApprovedAutomatic,
        }
    }
}

impl SettingTerms {
    fn settings(&self) -> AssistantMemorySpaceSettings {
        AssistantMemorySpaceSettings {
            learning: self.learning.into(),
            retain_days: self.retain_days.0,
            review_days: self.review_days.0,
        }
    }
}

impl From<SettingsAction> for Settings {
    fn from(action: SettingsAction) -> Self {
        match action {
            SettingsAction::List => Self::List,
            SettingsAction::Preview(terms) => Self::Preview {
                settings: terms.settings(),
                expected: terms.revision,
                space: terms.space,
            },
            SettingsAction::Apply { terms, proof } => Self::Configure {
                settings: terms.settings(),
                expected: terms.revision,
                space: terms.space,
                proof,
            },
        }
    }
}

#[derive(Debug, Subcommand)]
enum SharedAction {
    /// Gemeinsame Speicher und mögliche Empfänger ohne Inhalte.
    Spaces,
    /// Einträge und Freigaben eines gemeinsamen Speichers ohne Inhalte.
    Space {
        #[arg(long)]
        space: String,
    },
    /// Genau einen gemeinsamen Eintrag mit seinem Verfasser lesen.
    Get {
        #[arg(long)]
        space: String,
        #[arg(long)]
        fact: String,
    },
    /// Einen leeren gemeinsamen Speicher anlegen. Noch kein Assistent hat Zugriff.
    Create {
        #[arg(long)]
        space: String,
    },
    /// Empfänger, Modell und Einträge einer Freigabe prüfen, ohne sie zu erteilen.
    Preview {
        #[command(flatten)]
        access: SharedAccess,
        /// Absoluter RFC-3339-Ablauf. Ohne Angabe gilt die Freigabe bis zum Widerruf.
        #[arg(long)]
        expires_at: Option<Timestamp>,
    },
    /// Genau die geprüfte Freigabe erteilen.
    Grant {
        #[command(flatten)]
        access: SharedAccess,
        /// Derselbe Ablauf wie in der Vorschau.
        #[arg(long)]
        expires_at: Option<Timestamp>,
        /// Prüfwert aus „preview“ mit denselben Angaben.
        #[arg(long)]
        proof: ContentDigest,
    },
    /// Ein Recht eines Assistenten sofort zurückziehen.
    Revoke {
        #[command(flatten)]
        access: SharedAccess,
        /// Aktuelle Revision dieser Freigabe.
        #[arg(long)]
        revision: u64,
    },
    /// Text von stdin im Namen dieser UIA ablegen. Revision 0 legt neu an.
    Save {
        #[arg(long)]
        space: String,
        #[arg(long)]
        fact: String,
        #[arg(long)]
        revision: u64,
    },
    /// Genau den ausgewählten gemeinsamen Eintrag vergessen.
    Forget {
        #[arg(long)]
        space: String,
        #[arg(long)]
        fact: String,
        #[arg(long)]
        revision: u64,
    },
}

// Flattened into three commands, so it has no help text of its own.
#[derive(Debug, Args)]
struct SharedAccess {
    #[arg(long)]
    space: String,
    /// Instanz-ID des Empfängers.
    #[arg(long, value_name = "INSTANCE", value_parser = AssistantInstanceId::parse)]
    assistant: AssistantInstanceId,
    #[arg(long, value_enum)]
    right: SharedRight,
    /// Lehren sind ein eigenes Schreibrecht.
    #[arg(long, value_enum, default_value = "conversation")]
    purpose: SharedPurpose,
}

#[derive(Clone, Copy, Debug, ValueEnum)]
enum SharedRight {
    Read,
    Write,
}

#[derive(Clone, Copy, Debug, ValueEnum)]
enum SharedPurpose {
    Conversation,
    Lessons,
}

impl From<SharedRight> for AssistantSharedMemoryRight {
    fn from(right: SharedRight) -> Self {
        match right {
            SharedRight::Read => Self::Read,
            SharedRight::Write => Self::Write,
        }
    }
}

impl From<SharedPurpose> for AssistantSharedMemoryPurpose {
    fn from(purpose: SharedPurpose) -> Self {
        match purpose {
            SharedPurpose::Conversation => Self::Conversation,
            SharedPurpose::Lessons => Self::Lessons,
        }
    }
}

impl SharedAction {
    fn command(self) -> Result<Shared, String> {
        Ok(match self {
            Self::Spaces => Shared::Spaces,
            Self::Space { space } => Shared::Space { space },
            Self::Get { space, fact } => Shared::Get { space, fact },
            Self::Create { space } => Shared::Create { space },
            Self::Preview { access, expires_at } => Shared::Preview {
                space: access.space,
                instance: access.assistant,
                right: access.right.into(),
                purpose: access.purpose.into(),
                expires_at,
            },
            Self::Grant {
                access,
                expires_at,
                proof,
            } => Shared::Grant {
                space: access.space,
                instance: access.assistant,
                right: access.right.into(),
                purpose: access.purpose.into(),
                expires_at,
                proof,
            },
            Self::Revoke { access, revision } => Shared::Revoke {
                space: access.space,
                instance: access.assistant,
                right: access.right.into(),
                purpose: access.purpose.into(),
                expected: revision,
            },
            Self::Save {
                space,
                fact,
                revision,
            } => Shared::Save {
                space,
                fact,
                expected: revision,
                text: read(ASSISTANT_MEMORY_BYTES)?.as_str().to_owned(),
            },
            Self::Forget {
                space,
                fact,
                revision,
            } => Shared::Forget {
                space,
                fact,
                expected: revision,
            },
        })
    }
}

#[derive(Clone, Copy, Debug, ValueEnum)]
enum Access {
    Read,
    Inference,
    Outreach,
}

#[derive(Debug, Args)]
struct Record {
    #[arg(long)]
    space: String,
    #[arg(long)]
    fact: String,
    #[command(flatten)]
    guard: Guard,
}

#[derive(Debug, Args)]
struct Guard {
    #[arg(long)]
    revision: u64,
    /// Freigabewert aus der aktuellen Übersicht oder Eintragszeile.
    #[arg(long)]
    review: String,
    /// Bestätigt genau die zuvor geprüfte Änderung.
    #[arg(long)]
    confirm: Option<String>,
}

impl Memory {
    pub(super) fn command(self) -> Result<(Fact, Option<String>, Option<String>), String> {
        let (action, guard) = match self.action {
            MemoryAction::Overview => return Ok((Fact::Overview, None, None)),
            MemoryAction::Search {
                filter_stdin,
                offset,
                review,
            } => {
                let query = if filter_stdin {
                    read(256)?.as_str().to_owned()
                } else {
                    String::new()
                };
                return Ok((Fact::Search { query, offset }, review, None));
            }
            MemoryAction::Get {
                space,
                fact,
                review,
            } => return Ok((Fact::Get { space, fact }, Some(review), None)),
            MemoryAction::Shared(SharedMemory {
                review,
                confirm,
                action,
            }) => {
                let action = action.command()?;
                return Ok((Fact::Shared { action }, review, confirm));
            }
            MemoryAction::Rights(MemoryRights {
                review,
                confirm,
                action,
            }) => {
                return Ok((
                    Fact::Rights {
                        action: action.into(),
                    },
                    review,
                    confirm,
                ));
            }
            MemoryAction::Settings(MemorySettings {
                review,
                confirm,
                action,
            }) => {
                return Ok((
                    Fact::Settings {
                        action: action.into(),
                    },
                    review,
                    confirm,
                ));
            }
            MemoryAction::Profile(MemoryProfile { action }) => {
                return Ok(match action {
                    ProfileAction::Show { review } => (
                        Fact::Profile {
                            action: AssistantMemoryProfileAction::Inspect,
                        },
                        review,
                        None,
                    ),
                    // Without `follow` an empty choice means no memory.
                    ProfileAction::Select {
                        follow,
                        no_memory: _,
                        read,
                        write,
                        automatic_recall,
                        guard,
                    } => (
                        Fact::Profile {
                            action: AssistantMemoryProfileAction::Select {
                                expected: guard.revision,
                                preset: AssistantMemoryPreset::CloudPersonal,
                                automatic_recall,
                                narrowed: (!follow)
                                    .then_some(AssistantMemoryNarrowing { read, write }),
                            },
                        },
                        Some(guard.review),
                        guard.confirm,
                    ),
                });
            }
            MemoryAction::Save(Record { space, fact, guard }) => (
                Fact::Save {
                    space,
                    fact,
                    expected: guard.revision,
                    text: read(ASSISTANT_MEMORY_BYTES)?.as_str().to_owned(),
                },
                guard,
            ),
            MemoryAction::Forget(Record { space, fact, guard }) => (
                Fact::Forget {
                    space,
                    fact,
                    expected: guard.revision,
                },
                guard,
            ),
            MemoryAction::Select { read, write, guard } => (
                Fact::Select {
                    read,
                    write,
                    expected: guard.revision,
                },
                guard,
            ),
            MemoryAction::Revoke {
                right,
                record: Record { space, fact, guard },
            } => (
                Fact::Revoke {
                    space,
                    fact,
                    expected: guard.revision,
                    right: match right {
                        Access::Read => Right::Read,
                        Access::Inference => Right::Inference,
                        Access::Outreach => Right::Outreach,
                    },
                },
                guard,
            ),
        };
        Ok((action, Some(guard.review), guard.confirm))
    }
}

const WRONG_FORM: &str = "Das Formular ist ungültig. priority und due sind Pflicht.";

#[derive(Debug, Args)]
pub(in super::super) struct Planning {
    #[command(subcommand)]
    action: PlanningAction,
}

#[derive(Debug, Subcommand)]
enum PlanningAction {
    /// Aktuelle genehmigte Ziele und Planaufgaben anzeigen.
    Inspect {
        #[arg(long, default_value_t = 0)]
        offset: u16,
        #[arg(long)]
        review: Option<String>,
    },
    /// Neue Zielbeschreibung aus einer einzelnen Zeile von stdin prüfen.
    EditGoal(PlanningEdit),
    /// Das ausgewählte Ziel als blockiert markieren.
    BlockGoal(PlanningEdit),
    /// Geänderte Aufgabenbeschreibung aus einer einzelnen Zeile von stdin prüfen.
    EditTask(PlanningEdit),
    /// Die Aufgabe im geprüften Plan als blockiert markieren.
    BlockTask(PlanningEdit),
    /// Eigenen Zielentwurf dieses Geräts und das aktuelle Ziel anzeigen.
    InspectDraft,
    /// Neuen Zielentwurf aus einem Formular von stdin prüfen. Er startet nichts.
    CreateGoal {
        /// „create_expected“ aus der aktuellen Entwurfsansicht.
        #[arg(long)]
        expected: u64,
        #[command(flatten)]
        step: PlanningStep,
    },
    /// Text, Priorität, Fälligkeit, Erfolgskriterien und Abhängigkeiten aus einem
    /// Formular von stdin prüfen. Je eine Zeile „text:“, „priority:“ und „due:“, dazu
    /// „criterion:“ und „goal:“ je Eintrag. „none“ entfernt einen Wert.
    EditGoalDetails(PlanningEdit),
    /// Den eigenen Entwurf als aktuelles Ziel prüfen. Die Vorschau zeigt beide Ziele.
    ActivateGoal {
        #[command(flatten)]
        edit: PlanningEdit,
        /// Kennung des aktuellen Ziels aus der Entwurfsansicht. Ohne aktuelles Ziel weglassen.
        #[arg(long, requires = "replaced_revision")]
        replaces: Option<String>,
        #[arg(long, requires = "replaces")]
        replaced_revision: Option<u64>,
    },
}

#[derive(Debug, Args)]
struct PlanningEdit {
    #[arg(long)]
    id: String,
    /// Zielrevision oder bei einer Aufgabe die Revision des Plans.
    #[arg(long)]
    revision: u64,
    #[command(flatten)]
    step: PlanningStep,
}

#[derive(Debug, Args)]
struct PlanningStep {
    /// Freigabewert der Ziel- oder Aufgabenzeile.
    #[arg(long)]
    review: String,
    /// Einmalwerte aus der Vorschau. Die übrigen Daten bleiben exakt gleich.
    #[arg(long, requires = "until")]
    confirm: Option<String>,
    #[arg(long, requires = "confirm")]
    until: Option<String>,
}

impl Planning {
    pub(in super::super) fn command(self) -> Result<(Plan, Option<String>), String> {
        let input = || read(ASSISTANT_PLANNING_TEXT_BYTES).map(|s| s.as_str().to_owned());
        let form = || read(OwnerEditor::GOAL_FORM_BYTES);
        let (change, step) = match self.action {
            PlanningAction::Inspect { offset, review } => {
                return Ok((Plan::InspectAll { offset }, review));
            }
            PlanningAction::InspectDraft => return Ok((Plan::InspectDraft {}, None)),
            PlanningAction::CreateGoal { expected, step } => (
                OwnerEditor::new_goal(expected, &form()?).ok_or(WRONG_FORM)?,
                step,
            ),
            PlanningAction::EditGoalDetails(e) => (
                OwnerEditor::goal_parts(&e.id, e.revision, &form()?).ok_or(WRONG_FORM)?,
                e.step,
            ),
            PlanningAction::ActivateGoal {
                edit: e,
                replaces,
                replaced_revision,
            } => (
                Change::ActivateGoal {
                    id: e.id,
                    revision: e.revision,
                    replaces,
                    expected: replaced_revision.unwrap_or(0),
                },
                e.step,
            ),
            PlanningAction::EditGoal(e) => (
                Change::EditGoal {
                    id: e.id,
                    expected: e.revision,
                    statement: input()?,
                },
                e.step,
            ),
            PlanningAction::BlockGoal(e) => (
                Change::BlockGoal {
                    id: e.id,
                    expected: e.revision,
                },
                e.step,
            ),
            PlanningAction::EditTask(e) => (
                Change::EditTask {
                    id: e.id,
                    expected: e.revision,
                    objective: input()?,
                },
                e.step,
            ),
            PlanningAction::BlockTask(e) => (
                Change::BlockTask {
                    id: e.id,
                    expected: e.revision,
                },
                e.step,
            ),
        };
        let action = match (step.confirm, step.until) {
            (None, None) => Plan::Preview { change },
            (Some(review), Some(until)) => Plan::Apply {
                change,
                review,
                review_until: until.parse::<Timestamp>().map_err(|_| CHANGED)?,
            },
            _ => return Err(CHANGED.into()),
        };
        Ok((action, Some(step.review)))
    }
}

#[cfg(test)]
mod tests {
    use clap::Parser;

    use super::*;

    type Parsed = (Fact, Option<String>, Option<String>);

    #[derive(Parser)]
    struct Cli {
        #[command(flatten)]
        memory: Memory,
    }

    /// Never parses Save, which reads stdin.
    fn parse(arguments: &str) -> Result<Parsed, String> {
        Cli::try_parse_from(std::iter::once("memory").chain(arguments.split_whitespace()))
            .map_err(|error| error.to_string())?
            .memory
            .command()
    }

    #[derive(Parser)]
    struct Plans {
        #[command(flatten)]
        planning: Planning,
    }

    /// Never parses a change with a text, which reads stdin.
    fn plan(arguments: &str) -> Result<(Plan, Option<String>), String> {
        Plans::try_parse_from(std::iter::once("planning").chain(arguments.split_whitespace()))
            .map_err(|error| error.to_string())?
            .planning
            .command()
    }

    #[test]
    fn planning_reads_ask_for_every_detail_and_need_no_text() -> Result<(), String> {
        assert!(plan("inspect")? == (Plan::InspectAll { offset: 0 }, None));
        assert!(
            plan("inspect --offset 8 --review token")?
                == (Plan::InspectAll { offset: 8 }, Some("token".into()))
        );
        assert!(plan("inspect-draft")? == (Plan::InspectDraft {}, None));
        assert!(plan("inspect-draft --review token").is_err());
        Ok(())
    }

    #[test]
    fn an_activation_names_the_replaced_goal_completely_or_not_at_all() -> Result<(), String> {
        let draft = "activate-goal --id draft --revision 3 --review token";
        let change = |replaces: Option<&str>, expected| Change::ActivateGoal {
            id: "draft".into(),
            revision: 3,
            replaces: replaces.map(str::to_owned),
            expected,
        };
        let (action, review) = plan(draft)?;
        assert!(
            action
                == Plan::Preview {
                    change: change(None, 0)
                }
        );
        assert_eq!(review.as_deref(), Some("token"));
        let replacing = format!("{draft} --replaces other --replaced-revision 2");
        let (action, _) = plan(&format!(
            "{replacing} --confirm sum --until 2027-01-03T08:30:00Z"
        ))?;
        assert!(matches!(
            action,
            Plan::Apply {
                change: applied,
                review,
                ..
            } if applied == change(Some("other"), 2) && review == "sum"
        ));
        for partial in [
            "--replaces other",
            "--replaced-revision 2",
            "--confirm sum",
            "--until 2027-01-03T08:30:00Z",
        ] {
            assert!(plan(&format!("{draft} {partial}")).is_err(), "{partial}");
        }
        Ok(())
    }

    const READER: &str = "--space team --assistant second --right read";

    #[test]
    fn shared_review_is_accepted_on_both_sides_and_only_the_list_needs_none() -> Result<(), String>
    {
        for arguments in [
            "shared --review token --confirm sum create --space team",
            "shared create --space team --review token --confirm sum",
        ] {
            let (action, review, confirm) = parse(arguments)?;
            assert!(
                action
                    == Fact::Shared {
                        action: Shared::Create {
                            space: "team".into()
                        }
                    }
            );
            assert_eq!(review.as_deref(), Some("token"));
            assert_eq!(confirm.as_deref(), Some("sum"));
        }
        let (action, review, confirm) = parse("shared spaces")?;
        assert!(
            action
                == Fact::Shared {
                    action: Shared::Spaces
                }
        );
        assert!(review.is_none() && confirm.is_none());
        Ok(())
    }

    #[test]
    fn shared_grant_needs_a_proof_and_a_known_right() -> Result<(), String> {
        assert!(parse(&format!("shared grant {READER}")).is_err());
        assert!(parse(&format!("shared grant {READER} --proof short")).is_err());
        assert!(parse("shared preview --space team --assistant second --right all").is_err());
        assert!(parse("shared preview --space team --assistant second").is_err());
        let proof = ContentDigest::of(b"preview");
        let (action, _, _) = parse(&format!(
            "shared grant {READER} --expires-at 2030-01-01T00:00:00Z --proof {proof}"
        ))?;
        assert!(matches!(
            action,
            Fact::Shared {
                action: Shared::Grant {
                    right: AssistantSharedMemoryRight::Read,
                    expires_at: Some(_),
                    proof: given,
                    ..
                }
            } if given == proof
        ));
        Ok(())
    }

    #[test]
    fn shared_access_defaults_to_conversation_until_revoked() -> Result<(), String> {
        let (action, _, _) = parse(&format!("shared preview {READER} --review token"))?;
        assert!(matches!(
            action,
            Fact::Shared {
                action: Shared::Preview {
                    space,
                    instance,
                    right: AssistantSharedMemoryRight::Read,
                    purpose: AssistantSharedMemoryPurpose::Conversation,
                    expires_at: None,
                }
            } if space == "team" && instance.as_str() == "second"
        ));
        let (action, _, _) = parse(
            "shared revoke --space team --assistant second --right write --purpose lessons \
             --revision 7 --review token",
        )?;
        assert!(matches!(
            action,
            Fact::Shared {
                action: Shared::Revoke {
                    right: AssistantSharedMemoryRight::Write,
                    purpose: AssistantSharedMemoryPurpose::Lessons,
                    expected: 7,
                    ..
                }
            }
        ));
        Ok(())
    }

    #[test]
    fn settings_name_every_value_and_a_change_needs_its_proof() -> Result<(), String> {
        let (action, review, confirm) = parse("settings list")?;
        assert!(
            action
                == Fact::Settings {
                    action: Settings::List
                }
        );
        assert!(review.is_none() && confirm.is_none());
        let terms = "--space house --revision 2 --learning approved-automatic \
                     --retain-days 30 --review-days none";
        let settings = AssistantMemorySpaceSettings {
            learning: AssistantMemoryLearning::ApprovedAutomatic,
            retain_days: Some(30),
            review_days: None,
        };
        let (action, review, _) = parse(&format!("settings preview {terms} --review token"))?;
        assert!(
            action
                == Fact::Settings {
                    action: Settings::Preview {
                        space: "house".into(),
                        expected: 2,
                        settings,
                    }
                }
        );
        assert_eq!(review.as_deref(), Some("token"));
        assert!(parse(&format!("settings apply {terms}")).is_err());
        let proof = ContentDigest::of(b"preview");
        let (action, _, confirm) = parse(&format!(
            "settings apply {terms} --proof {proof} --review token --confirm sum"
        ))?;
        assert!(
            action
                == Fact::Settings {
                    action: Settings::Configure {
                        space: "house".into(),
                        expected: 2,
                        settings,
                        proof,
                    }
                }
        );
        assert_eq!(confirm.as_deref(), Some("sum"));
        // A value that is left out must never mean none.
        assert!(
            parse("settings preview --space house --revision 2 --learning off --retain-days 30")
                .is_err()
        );
        Ok(())
    }
}
