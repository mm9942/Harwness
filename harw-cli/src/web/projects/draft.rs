//! Vorschauen: aus dem gelesenen Stand und dem Wunsch der Seite wird genau die
//! Änderung, die später gesendet wird, samt ihrer Wirkung zum Anzeigen.
//!
//! Hier wird nichts gelesen und nichts gesendet. Was der Host ohnehin ablehnt,
//! wird schon hier zu `invalid` oder `unavailable`. Ob der getippte Name beim
//! Löschen stimmt, entscheidet allein der Host.

use harw_protocol::project_memory::{
    ProjectCreateParams, ProjectFolderDecision, ProjectId, ProjectMemoryChoice,
    ProjectMemoryDeleteParams, ProjectMemoryRelinkParams, ProjectMemorySource, ProjectMemoryState,
    ProjectMemoryTarget, ProjectMemoryUpdateParams, ProjectMemoryView, ProjectSourceSelection,
};
use harw_web::projects::{FolderDecision, IsolatedMemory, MemoryChange, SourcePin};
use serde_json::{Value, json};

use super::{Change, INVALID, OFFLINE, Result, UNAVAILABLE, random_id};

/// Eine geprüfte Änderung und ihre Wirkung für die Seite.
pub(super) struct Draft {
    pub(super) change: Change,
    pub(super) effect: Value,
}

impl Draft {
    fn checked(change: Change, effect: Value) -> Result<Self> {
        change.validate()?;
        Ok(Self { change, effect })
    }

    /// Ein neues Projekt. Die Kennung der Anfrage entsteht hier und bleibt für
    /// beide Schritte dieselbe.
    pub(super) fn create(name: String, isolated: Option<IsolatedMemory>) -> Result<Self> {
        let effect = json!({
            "kind": "create",
            "name": name,
            "isolated": isolated.as_ref().map(|memory| json!({
                "read_general": memory.read_general,
                "read_projects": memory.read_projects,
                "released": memory.released,
            })),
        });
        let memory = match isolated {
            Some(_) => ProjectMemoryChoice::Isolated,
            None => ProjectMemoryChoice::Normal,
        };
        let switches = isolated.unwrap_or(IsolatedMemory {
            read_general: false,
            read_projects: false,
            released: false,
        });
        let params = ProjectCreateParams {
            request_id: random_id().ok_or(OFFLINE)?,
            name,
            memory,
            read_general: switches.read_general,
            read_projects: switches.read_projects,
            released: switches.released,
            instance_id: None,
            confirmation: None,
        };
        Self::checked(Change::Create(params), effect)
    }

    /// Schalter gibt es nur bei eigenem Gedächtnis, eine Auswahl auch bei
    /// normalem. Was schon so ist, wird nicht gesendet.
    pub(super) fn update(
        view: &ProjectMemoryView,
        sources: Option<&[ProjectMemorySource]>,
        change: MemoryChange,
    ) -> Result<Self> {
        let settings = match view.state {
            ProjectMemoryState::Isolated => Some(view.settings.ok_or(UNAVAILABLE)?),
            ProjectMemoryState::Ordinary => None,
            _ => return Err(UNAVAILABLE),
        };
        let mut switches = [
            ("read_general", change.read_general),
            ("include_unknown_origin", change.include_unknown_origin),
            ("read_projects", change.read_projects),
            ("released", change.released),
        ];
        match settings {
            Some(now) => {
                let current = [
                    now.read_general,
                    now.include_unknown_origin,
                    now.read_projects,
                    now.released,
                ];
                let general = change.read_general.unwrap_or(now.read_general);
                if change.include_unknown_origin == Some(true) && !general {
                    return Err(INVALID);
                }
                for ((_, wanted), now) in switches.iter_mut().zip(current) {
                    *wanted = (*wanted).filter(|wanted| *wanted != now);
                }
                // Ohne allgemeines Gedächtnis enden auch die älteren Einträge.
                if !general && now.include_unknown_origin {
                    switches[1].1 = Some(false);
                }
            }
            None if switches.iter().any(|(_, wanted)| wanted.is_some()) => {
                return Err(UNAVAILABLE);
            }
            None => {}
        }

        let wanted = change
            .sources
            .map(|pins| pins.iter().map(selection).collect::<Result<Vec<_>>>())
            .transpose()?
            .filter(|wanted| {
                wanted.len() != view.selected.len()
                    || view.selected.iter().any(|pin| !wanted.contains(pin))
            });
        let mut added = Vec::new();
        let mut removed = Vec::new();
        if let Some(wanted) = &wanted {
            for pin in wanted.iter().filter(|pin| !view.selected.contains(pin)) {
                // Genau die Freigabe, die der Besitzer gesehen hat.
                added.push(source_label(sources, pin).ok_or(UNAVAILABLE)?);
            }
            removed.extend(
                view.selected
                    .iter()
                    .filter(|pin| !wanted.iter().any(|kept| kept.project_id == pin.project_id))
                    .map(|pin| source_label(sources, pin)),
            );
        }

        let shown: Vec<Value> = switches
            .iter()
            .filter_map(|(name, to)| to.map(|to| json!({"name": name, "to": to})))
            .collect();
        if shown.is_empty() && wanted.is_none() {
            return Err(INVALID);
        }
        let effect = json!({
            "kind": "update",
            "label": view.label,
            "switches": shown,
            "added": added,
            "removed": removed,
        });
        let [
            read_general,
            include_unknown_origin,
            read_projects,
            released,
        ] = switches.map(|(_, wanted)| wanted);
        let params = ProjectMemoryUpdateParams {
            target: target(view),
            project_id: view.project_id.clone(),
            expected_revision: view.revision,
            // Der Host schaltet die älteren Einträge selbst mit ab.
            include_unknown_origin: include_unknown_origin.filter(|_| read_general != Some(false)),
            read_general,
            read_projects,
            released,
            sources: wanted,
            confirmation: None,
        };
        Self::checked(Change::Update(params), effect)
    }

    pub(super) fn relink(view: &ProjectMemoryView, decision: FolderDecision) -> Result<Self> {
        let project_id = registered(view, ProjectMemoryState::Locked)?;
        let (word, decision) = match decision {
            FolderDecision::Moved => ("moved", ProjectFolderDecision::Moved),
            FolderDecision::PartOf => ("part_of", ProjectFolderDecision::PartOf),
            FolderDecision::Separate => ("separate", ProjectFolderDecision::Separate),
        };
        let effect = json!({"kind": "relink", "label": view.label, "decision": word});
        let params = ProjectMemoryRelinkParams {
            project_key: view.project_key.clone(),
            project_id,
            expected_revision: view.revision,
            decision,
            confirmation: None,
        };
        Self::checked(Change::Relink(params), effect)
    }

    /// `name` geht unverändert an den Host.
    pub(super) fn delete(
        view: &ProjectMemoryView,
        name: String,
        delete_chats: bool,
    ) -> Result<Self> {
        let project_id = registered(view, ProjectMemoryState::Isolated)?;
        let part_id = view.part_id.clone().ok_or(UNAVAILABLE)?;
        let effect = json!({
            "kind": "delete",
            "label": view.label,
            "delete_chats": delete_chats,
        });
        let params = ProjectMemoryDeleteParams {
            target: target(view),
            project_id,
            part_id,
            expected_revision: view.revision,
            name,
            delete_chats,
            confirmation: None,
        };
        Self::checked(Change::Delete(params), effect)
    }
}

/// Die Kennung eines eingetragenen Projekts in genau diesem Zustand.
fn registered(view: &ProjectMemoryView, state: ProjectMemoryState) -> Result<ProjectId> {
    if view.state != state || view.revision == 0 {
        return Err(UNAVAILABLE);
    }
    view.project_id.clone().ok_or(UNAVAILABLE)
}

fn target(view: &ProjectMemoryView) -> ProjectMemoryTarget {
    ProjectMemoryTarget {
        project_key: view.project_key.clone(),
        instance_id: None,
    }
}

fn selection(pin: &SourcePin) -> Result<ProjectSourceSelection> {
    Ok(ProjectSourceSelection {
        project_id: ProjectId::parse(&pin.id).map_err(|_| INVALID)?,
        release_epoch: pin.epoch.parse().map_err(|_| INVALID)?,
    })
}

/// Der Name eines freigegebenen Projekts, nur bei gleicher Kennung und Epoche.
pub(super) fn source_label<'a>(
    sources: Option<&'a [ProjectMemorySource]>,
    pin: &ProjectSourceSelection,
) -> Option<&'a str> {
    sources?
        .iter()
        .find(|source| {
            source.project_id == pin.project_id && source.release_epoch == pin.release_epoch
        })
        .map(|source| source.label.as_str())
}
