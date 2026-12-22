//! Deutsche Texte für Zustände, Schalter und Fehler des Projekt-Gedächtnisses.

use std::path::Path;

use harw_home::project_registry::{
    IsolationRefusal, KnownEvidence, KnownRelation, RegistryLimit,
};
use harw_home::{
    LockReason, ProjectMemoryError, ProjectMemoryState, ProjectRegistry, UiaPolicy, UiaPrincipal,
    UnavailableReason,
};

use super::{CHANGED, NOT_ISOLATED};
use crate::runtime_jobs::withhold_parts;

/// Der eine Text für jede Quelle, die nicht auswählbar ist, egal warum.
pub(super) const SOURCE_UNAVAILABLE: &str = "Diese Quelle ist nicht verfügbar.";

pub(super) const SELECTION_WITHOUT_EFFECT: &str =
    "ohne Wirkung, solange „Darf Wissen anderer Projekte lesen“ aus ist";

/// Hinweis für jede Wahl, die ältere Versionen nicht kennen.
pub(super) const UPDATE_SERVICES: &str = "Bitte vorher alle Harwness-Dienste aktualisieren und neu \
                                          starten: Ältere Versionen kennen diese Trennung nicht.";

/// Anzeigename der UIA, deren Teil gemeint ist.
pub(super) fn uia(principal: &UiaPrincipal) -> String {
    match principal {
        UiaPrincipal::LocalDefinition { definition, .. } => definition.clone(),
        UiaPrincipal::ProfileRoot { profile } => format!("Profil {profile}"),
        UiaPrincipal::Hosted { .. } => "gehostete UIA".to_owned(),
    }
}

/// Die vier Schalter eines getrennten Projekts, je eine Zeile.
pub(super) fn switches(policy: &UiaPolicy) -> String {
    let answer = |on: bool| if on { "ja" } else { "nein" };
    format!(
        "Darf allgemeines Gedächtnis lesen: {}\n\
         Ältere Einträge unbekannter Herkunft: {}\n\
         Darf Wissen anderer Projekte lesen: {}\n\
         Andere Projekte dürfen dieses Projekt lesen (Freigabe): {}",
        answer(policy.read_general),
        answer(policy.include_unknown_origin),
        answer(policy.read_projects),
        answer(policy.released),
    )
}

/// Der Zustand eines Projekts und was die Nutzerin tun kann.
pub(super) fn state(state: ProjectMemoryState) -> &'static str {
    match state {
        ProjectMemoryState::Ordinary | ProjectMemoryState::Isolated => "nutzbar",
        ProjectMemoryState::Locked(reason) => match reason {
            LockReason::NestedRoot => {
                "gesperrt; dieser Unterordner hat ein eigenes Harwness-Verzeichnis und ist dem \
                 getrennten Projekt um ihn herum noch nicht zugeordnet. Zuordnen mit \
                 `harw project memory relink --as part-of` oder `--as separate`"
            }
            LockReason::RootReplaced => {
                "gesperrt; der Projektordner wurde ersetzt. Neu verknüpfen mit \
                 `harw project memory relink`"
            }
            LockReason::MarkerMismatch => {
                "gesperrt; der Ordner ist ein verschobenes oder kopiertes Projekt mit eigenem \
                 Gedächtnis. Nach einem Umzug hier `harw project memory relink` ausführen"
            }
            LockReason::MarkerUnknown => {
                "gesperrt; der Ordner ist als getrenntes Projekt gekennzeichnet, das hier nicht \
                 bekannt ist"
            }
            LockReason::OperationPending => {
                "gesperrt; das Anlegen oder Verknüpfen ist nicht abgeschlossen"
            }
            LockReason::GitUnverifiable => {
                "gesperrt; das Git-Repository dieses Ordners lässt sich nicht prüfen"
            }
        },
        ProjectMemoryState::Unavailable(reason) => match reason {
            UnavailableReason::RegistryDamaged { .. } => {
                "nicht verfügbar; die Projekt-Registry ist beschädigt"
            }
            UnavailableReason::SessionUnverifiable => {
                "nicht verfügbar; das Projekt dieses Gesprächs lässt sich nicht prüfen"
            }
            UnavailableReason::BindingUnknown => {
                "nicht verfügbar; das Projekt dieses Gesprächs ist nicht bekannt"
            }
            UnavailableReason::FolderMissing => {
                "nicht verfügbar; der Projektordner fehlt. Nach einem Umzug im neuen Ordner \
                 `harw project memory relink` ausführen"
            }
            UnavailableReason::SessionFolderMismatch => {
                "nicht verfügbar; Gespräch und Ordner gehören zu verschiedenen Projekten"
            }
            UnavailableReason::PartDeleting => {
                "geschlossen; das eigene Gedächtnis wird gerade gelöscht"
            }
            UnavailableReason::PartDeleted => "geschlossen; das eigene Gedächtnis wurde gelöscht",
        },
    }
}

/// Der Fehler als Text für die Nutzerin. `registry` liefert den Namen eines
/// bekannten Projekts. Ein Text, der einen Teil nennen würde, wird ersetzt.
pub(super) fn explain(error: &ProjectMemoryError, registry: Option<&ProjectRegistry>) -> String {
    withhold_parts(match error {
        ProjectMemoryError::IsolationRefused(refusal) => format!(
            "Ein eigenes Gedächtnis ist für diesen Ordner nicht möglich: {}",
            refusal_text(refusal, registry)
        ),
        ProjectMemoryError::FolderRefused { path, reason } => {
            format!("{} ist nicht möglich: {}", path.display(), folder(*reason))
        }
        ProjectMemoryError::RevisionConflict { .. } => CHANGED.to_owned(),
        ProjectMemoryError::ContextChanged => {
            "Der Projektordner oder seine Einstellungen haben sich inzwischen geändert; bitte \
             erneut versuchen."
                .to_owned()
        }
        ProjectMemoryError::InvalidName => {
            "Ein Projektname braucht 1 bis 256 Bytes ohne Steuerzeichen; bitte mit --name angeben."
                .to_owned()
        }
        ProjectMemoryError::NameMismatch => {
            "Der eingegebene Name ist nicht der Name des Projekts; nichts geändert.".to_owned()
        }
        ProjectMemoryError::OperationPending => {
            "Ein früherer Vorgang an diesem Projekt ist nicht abgeschlossen. \
             `harw project memory show` nennt den Befehl, der ihn fortsetzt."
                .to_owned()
        }
        ProjectMemoryError::NotIsolated => NOT_ISOLATED.to_owned(),
        ProjectMemoryError::PartNotActive => {
            "Das eigene Gedächtnis ist geschlossen oder wurde gelöscht. \
             `harw project memory show` nennt den nächsten Schritt."
                .to_owned()
        }
        ProjectMemoryError::SourceUnavailable => SOURCE_UNAVAILABLE.to_owned(),
        ProjectMemoryError::LimitReached { limit, max } => limit_text(*limit, *max),
        ProjectMemoryError::RegistryDamaged { path, reason } => format!(
            "Die Projekt-Registry {} ist beschädigt ({reason}). Bis sie repariert ist, wird kein \
             Projekt-Gedächtnis gelesen oder geändert.",
            path.display()
        ),
        ProjectMemoryError::RegistryBusy => {
            "Ein anderer Prozess benutzt gerade die Projekt-Registry; bitte erneut versuchen."
                .to_owned()
        }
        ProjectMemoryError::SettingsConflict { path } => format!(
            "Die Projekt-Einstellungen in {} widersprechen der Trennung dieses Projekts; bitte \
             dort prüfen.",
            path.display()
        ),
        other => other.to_string(),
    })
}

/// `registry` nennt den Namen, wenn der bekannte Ordner registriert ist.
fn refusal_text(refusal: &IsolationRefusal, registry: Option<&ProjectRegistry>) -> String {
    match refusal {
        IsolationRefusal::Known {
            evidence,
            relation,
            root,
        } => {
            let place = match relation {
                KnownRelation::Folder => "Harwness kennt ihn schon als Projekt",
                KnownRelation::Repository => "Harwness kennt sein Repository schon als Projekt",
                KnownRelation::Below => "er enthält ein bekanntes Projekt",
                KnownRelation::Above => "er liegt in einem bekannten Projekt",
            };
            let source = match evidence {
                KnownEvidence::Registry => "Projekt-Registry",
                KnownEvidence::HarwnessDirectory => "Harwness-Verzeichnis",
                KnownEvidence::Session => "vorhandener Chat",
                KnownEvidence::Settings => "Projekt-Einstellungen",
                KnownEvidence::Trust => "Projekt-Freigabe",
            };
            let name = known_name(registry, root)
                .map(|name| format!("„{name}“, "))
                .unwrap_or_default();
            format!("{place} ({source}): {name}{}.", root.display())
        }
        IsolationRefusal::SearchLimit { max } => {
            format!("er enthält mehr als {max} Dateien und Ordner und lässt sich nicht prüfen.")
        }
        IsolationRefusal::SearchIncomplete { path } => {
            format!("{} lässt sich nicht prüfen.", path.display())
        }
        IsolationRefusal::SessionsUnverified => {
            "nicht alle gespeicherten Chats lassen sich prüfen.".to_owned()
        }
        IsolationRefusal::RepositoryUnverified { path } => format!(
            "die Git-Daten von {} lassen sich nicht prüfen.",
            path.display()
        ),
    }
}

fn known_name<'a>(registry: Option<&'a ProjectRegistry>, root: &Path) -> Option<&'a str> {
    registry?
        .records()
        .iter()
        .find(|record| record.roots().any(|known| known == root))
        .map(|record| record.name.as_str())
}

/// Die bekannten Gründe auf Deutsch; ein anderer bleibt, wie die Registry ihn
/// nennt.
fn folder(reason: &'static str) -> &'static str {
    let locked = [
        LockReason::NestedRoot,
        LockReason::RootReplaced,
        LockReason::MarkerMismatch,
        LockReason::MarkerUnknown,
        LockReason::OperationPending,
        LockReason::GitUnverifiable,
    ]
    .into_iter()
    .map(ProjectMemoryState::Locked)
    .find(|locked| locked.reason() == Some(reason));
    if let Some(locked) = locked {
        return state(locked);
    }
    match reason {
        "it is not a folder" => "es ist kein Ordner.",
        "its path is not valid UTF-8" => "der Pfad ist kein gültiges UTF-8.",
        "it is shared by unrelated projects" => "der Ordner gehört vielen Projekten gemeinsam.",
        "it contains the Harwness home" => "der Ordner enthält das Harwness-Home.",
        "it belongs to the storage of Harwness" => "der Ordner gehört zum Speicher von Harwness.",
        "it belongs to a project with isolated memory" => {
            "der Ordner gehört zu einem Projekt mit eigenem Gedächtnis."
        }
        "its repository belongs to a project with isolated memory" => {
            "sein Repository gehört zu einem Projekt mit eigenem Gedächtnis."
        }
        "it lies inside a former folder of the project or contains one" => {
            "der Ordner liegt in einem früheren Ordner des Projekts oder enthält einen."
        }
        "it is marked as another isolated project" => {
            "der Ordner ist als anderes getrenntes Projekt gekennzeichnet."
        }
        "the storage folder of the assistant does not exist" => {
            "das Profil ist noch nicht eingerichtet; bitte zuerst `harw init` ausführen."
        }
        other => other,
    }
}

fn limit_text(limit: RegistryLimit, max: usize) -> String {
    let what = match limit {
        RegistryLimit::Projects => "registrierte Projekte",
        RegistryLimit::IsolatedProjects => "Projekte mit eigenem Gedächtnis",
        RegistryLimit::SelectedSources => "ausgewählte Quellen je Projekt",
        RegistryLimit::Policies => "UIAs je Projekt",
        RegistryLimit::RelinkTargets => "Ordnerwechsel in einem offenen Verknüpfen",
        RegistryLimit::Revisions => return "Dieses Projekt lässt keine Änderung mehr zu.".to_owned(),
        RegistryLimit::FileBytes => "Bytes in der Projekt-Registry",
    };
    format!("Obergrenze erreicht: höchstens {max} {what}.")
}
