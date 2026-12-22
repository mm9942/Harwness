//! Schalter, Freigabe und ausgewählte Quellen eines Projekts.
//!
//! Die Revision stammt aus dem Stand vor der Rückfrage. Hat sich das Projekt
//! seitdem geändert, scheitert der Schreibvorgang und wird nie wiederholt: die
//! Zustimmung galt dem alten Stand.

use std::io::ErrorKind;
use std::path::Path;

use harw_home::project_registry::{
    PolicyChange, ReleasedProject, deselect_source, register_ordinary, released_sources,
    select_source, update_policy,
};
use harw_home::{ProjectId, ProjectRecord, UiaPolicy};
use harw_knowledge::{KnowledgeStore, OriginFilter};
use harw_memory::{FactScope, FactStore, MemoryError, Origin};

use super::texts::{SELECTION_WITHOUT_EFFECT, SOURCE_UNAVAILABLE, UPDATE_SERVICES, switches};
use super::{Ask, Target, agrees, confirm, folder_name, lifecycle};
use crate::cli::values::OnOff;

const NO_SOURCES: &str = "Kein anderes Projekt dieser UIA ist freigegeben.";
const AMBIGUOUS_SOURCE: &str = "Mehrere Quellen heißen so; bitte die ID aus `harw project memory \
                                select` bzw. `show` angeben.";

/// Die auf der Befehlszeile genannten Schalter.
pub(super) fn change(
    read_general: Option<OnOff>,
    include_unknown_origin: Option<OnOff>,
    read_projects: Option<OnOff>,
) -> PolicyChange {
    let on = |state: OnOff| state == OnOff::On;
    PolicyChange {
        read_general: read_general.map(on),
        include_unknown_origin: include_unknown_origin.map(on),
        read_projects: read_projects.map(on),
        released: None,
    }
}

/// `harw project memory set`.
pub(super) fn set(
    home: &Path,
    project: Option<&str>,
    change: PolicyChange,
    ask: Ask<'_>,
) -> Result<String, String> {
    if change == PolicyChange::default() {
        return Err(
            "Bitte mindestens einen Schalter angeben: --read-general, --include-unknown-origin \
             oder --read-projects, jeweils mit on oder off."
                .to_owned(),
        );
    }
    let target = Target::locate(home, project)?;
    let (record, current) = target.open_part()?;
    let change = confirm_widening(
        &target.place.part_base,
        &record.name,
        &current,
        change,
        ask,
    )?;
    let policy = update(&target, record, change)?;
    Ok(format!(
        "Projekt „{}“{}\n{}",
        record.name,
        if policy == current {
            ": nichts zu ändern"
        } else {
            " geändert"
        },
        switches(&policy)
    ))
}

/// `harw project memory release`.
pub(super) fn release(
    home: &Path,
    project: Option<&str>,
    state: OnOff,
    ask: Ask<'_>,
) -> Result<String, String> {
    let released = state == OnOff::On;
    let target = Target::locate(home, project)?;
    let (record, current) = target.open_part()?;
    let name = &record.name;
    if current.released == released {
        return Ok(if released {
            format!("„{name}“ ist bereits für andere Projekte freigegeben; nichts geändert.")
        } else {
            format!("„{name}“ ist nicht für andere Projekte freigegeben; nichts geändert.")
        });
    }
    let change = PolicyChange {
        released: Some(released),
        ..PolicyChange::default()
    };
    let change = confirm_widening(&target.place.part_base, name, &current, change, ask)?;
    update(&target, record, change)?;
    Ok(if released {
        format!(
            "„{name}“ ist freigegeben. Andere Projekte dieser UIA lesen erst daraus, wenn sie es \
             mit `harw project memory select` auswählen."
        )
    } else {
        format!(
            "Die Freigabe von „{name}“ ist beendet und gilt sofort nicht mehr. Bereits an ein \
             Modell gesendete Daten lassen sich nicht zurückholen. Eine neue Freigabe braucht \
             eine neue Auswahl."
        )
    })
}

fn update(
    target: &Target,
    record: &ProjectRecord,
    change: PolicyChange,
) -> Result<UiaPolicy, String> {
    let place = &target.place;
    update_policy(
        &place.home,
        &record.id,
        &place.principal,
        record.revision,
        change,
    )
    .map(|record| record.effective_policy(&place.principal))
    .map_err(|error| target.explain(&error))
}

/// Fragt nach, wenn `change` einen Schalter einschaltet, und liefert die
/// Änderung samt der Antwort zu Einträgen unbekannter Herkunft. Was nur
/// einschränkt, wird nicht gefragt.
///
/// # Errors
/// Abgelehnt, kein Terminal, oder unbekannte Herkunft ohne allgemeines
/// Gedächtnis.
pub(super) fn confirm_widening(
    part_base: &Path,
    name: &str,
    current: &UiaPolicy,
    mut change: PolicyChange,
    ask: Ask<'_>,
) -> Result<PolicyChange, String> {
    let general = change.read_general.unwrap_or(current.read_general);
    if change.include_unknown_origin == Some(true) && !general {
        return Err(
            "Ältere Einträge unbekannter Herkunft lassen sich nur zusammen mit dem allgemeinen \
             Gedächtnis lesen (--read-general on)."
                .to_owned(),
        );
    }
    if !change.widens(current) {
        return Ok(change);
    }
    let turns_on = |wanted: Option<bool>, now: bool| wanted == Some(true) && !now;
    let general = turns_on(change.read_general, current.read_general);
    let unknown = turns_on(
        change.include_unknown_origin,
        current.include_unknown_origin,
    );
    let mut text = format!("Projekt „{name}“ mit eigenem Gedächtnis:");
    if general {
        text.push_str(
            "\n- Es darf allgemeines Gedächtnis lesen, auch persönliche Angaben über dich.",
        );
    }
    if unknown {
        text.push_str(
            "\n- Es darf auch ältere Einträge unbekannter Herkunft lesen. Sie können Wissen aus \
             anderen Projekten enthalten.",
        );
    }
    if general || unknown {
        text.push_str("\n  Ältere Einträge unbekannter Herkunft: ");
        text.push_str(&unknown_entries(part_base).map_or_else(
            || "Anzahl nicht bestimmbar".to_owned(),
            |count| count.to_string(),
        ));
    }
    if turns_on(change.read_projects, current.read_projects) {
        text.push_str(
            "\n- Es darf Wissen anderer Projekte lesen: aus gewöhnlichen Projekten und aus \
             freigegebenen, die du auswählst.",
        );
    }
    if turns_on(change.released, current.released) {
        text.push_str(
            "\n- Andere Projekte derselben UIA dürfen es auswählen und lesen, aber nichts darin \
             ändern.\n  ",
        );
        text.push_str(UPDATE_SERVICES);
    }
    confirm(&mut *ask, &text)?;
    if general && change.include_unknown_origin.is_none() {
        let answer = ask(
            "Auch die älteren Einträge unbekannter Herkunft lesen? Sie können Wissen aus anderen \
             Projekten enthalten. Ohne Zustimmung bleiben sie außen vor. [j/N] ",
        )?;
        change.include_unknown_origin = Some(agrees(&answer));
    }
    Ok(change)
}

/// Ältere Einträge ohne verlässliche Herkunft im normalen Gedächtnis dieser UIA:
/// Fakten und Wissensartikel. `None`, wenn sie sich nicht zählen lassen; das ist
/// nicht dasselbe wie keine.
pub(super) fn unknown_entries(part_base: &Path) -> Option<usize> {
    let facts = match FactStore::open_existing(part_base.join("memories"), FactScope::Global) {
        Ok(store) => store
            .list()
            .ok()?
            .iter()
            .filter(|fact| store.origin_of(fact, |_| false) == Origin::Unknown)
            .count(),
        Err(MemoryError::Io { source, .. }) if source.kind() == ErrorKind::NotFound => 0,
        Err(_) => return None,
    };
    let filter = OriginFilter {
        unknown: true,
        ..OriginFilter::default()
    };
    let knowledge = KnowledgeStore::new(&harw_home::knowledge_dir(part_base))
        .index_for_origins(&filter)
        .ok()?
        .len();
    facts.checked_add(knowledge)
}

/// Freigegebene Projekte dieser UIA außer dem Projekt selbst.
fn sources(target: &Target) -> Result<Vec<ReleasedProject>, String> {
    let own = target.record.as_ref().map(|record| &record.id);
    let mut sources = released_sources(&target.place.home, &target.place.principal)
        .map_err(|error| target.explain(&error))?;
    sources.retain(|source| Some(&source.id) != own);
    Ok(sources)
}

fn is_selected(policy: &UiaPolicy, source: &ReleasedProject) -> bool {
    policy
        .selected
        .iter()
        .any(|selected| selected.project == source.id && selected.epoch == source.epoch)
}

/// `harw project memory select` ohne Quelle.
pub(super) fn list_sources(home: &Path, project: Option<&str>) -> Result<String, String> {
    let target = Target::locate(home, project)?;
    let policy = target.policy();
    let sources = sources(&target)?;
    if sources.is_empty() {
        return Ok(NO_SOURCES.to_owned());
    }
    let mut lines = vec![format!("Auswählbare Quellen für „{}“:", target.name())];
    lines.extend(sources.iter().map(|source| {
        let mark = if is_selected(&policy, source) { 'x' } else { ' ' };
        format!("  [{mark}] {} ({})", source.name, source.id)
    }));
    Ok(lines.join("\n"))
}

/// `harw project memory select QUELLE`.
pub(super) fn select(
    home: &Path,
    project: Option<&str>,
    source: &str,
    ask: Ask<'_>,
) -> Result<String, String> {
    let target = Target::locate(home, project)?;
    let isolated = target
        .record
        .as_ref()
        .is_some_and(ProjectRecord::is_isolated);
    if isolated {
        target.open_part()?;
    } else {
        target.require_changeable()?;
    }
    let sources = sources(&target)?;
    let source = match matching(&sources, source, |source| {
        (&source.id, source.name.as_str())
    })? {
        Some(source) => source,
        None => return Err(SOURCE_UNAVAILABLE.to_owned()),
    };
    let policy = target.policy();
    let name = target.name();
    let without_effect = if isolated && !policy.read_projects {
        format!(
            "\nDie Auswahl ist {SELECTION_WITHOUT_EFFECT}: \
             `harw project memory set --read-projects on`."
        )
    } else {
        String::new()
    };
    if is_selected(&policy, source) {
        return Ok(format!(
            "„{}“ ist für „{name}“ bereits ausgewählt.{without_effect}",
            source.name
        ));
    }
    if target.record.is_none() {
        lifecycle::check_ordinary_folder(home, &target.root)?;
    }
    let learned = if isolated {
        "bleibt im eigenen Gedächtnis dieses Projekts, ist aber nur sichtbar, solange die Quelle \
         freigegeben und ausgewählt ist."
    } else {
        "gehört zum Leserbereich der Quelle und fließt nicht ins normale Gedächtnis. Es ist nur \
         sichtbar, solange die Quelle freigegeben und ausgewählt ist."
    };
    confirm(
        ask,
        &format!(
            "Gespräche in „{name}“ dürfen dann das eigene Gedächtnis von „{}“ lesen.\nWas ein \
             Gespräch danach lernt, {learned}",
            source.name
        ),
    )?;
    let registered;
    let record = match &target.record {
        Some(record) => record,
        // Eine Auswahl braucht eine Projekt-ID. Das trennt nichts.
        None => {
            registered = register_ordinary(home, &target.root, &folder_name(&target.root))
                .map_err(|error| target.explain(&error))?;
            &registered
        }
    };
    select_source(
        home,
        &record.id,
        &target.place.principal,
        record.revision,
        &source.id,
    )
    .map_err(|error| target.explain(&error))?;
    Ok(format!(
        "„{}“ ist jetzt Quelle von „{name}“.{without_effect}",
        source.name
    ))
}

/// `harw project memory select QUELLE --remove`. Fragt nicht: es schränkt ein.
pub(super) fn deselect(
    home: &Path,
    project: Option<&str>,
    source: &str,
) -> Result<String, String> {
    let target = Target::locate(home, project)?;
    target.require_changeable()?;
    let policy = target.policy();
    let released = sources(&target)?;
    // Eine nicht verfügbare Quelle hat hier keinen Namen, nur ihre ID.
    let selected: Vec<(&ProjectId, &str)> = policy
        .selected
        .iter()
        .map(|selected| {
            let name = released
                .iter()
                .find(|source| source.id == selected.project)
                .map_or("", |source| source.name.as_str());
            (&selected.project, name)
        })
        .collect();
    let found = matching(&selected, source, |entry| (entry.0, entry.1))?;
    let (Some(record), Some((id, _))) = (&target.record, found) else {
        return Err("Diese Quelle ist nicht ausgewählt.".to_owned());
    };
    deselect_source(
        home,
        &record.id,
        &target.place.principal,
        record.revision,
        id,
    )
    .map_err(|error| target.explain(&error))?;
    Ok(format!(
        "Die Quelle ist nicht mehr für „{}“ ausgewählt.",
        record.name
    ))
}

/// Der Eintrag mit der ID oder, falls keine passt, dem genauen Namen `text`.
///
/// # Errors
/// Mehrere Einträge heißen so.
fn matching<'a, T>(
    entries: &'a [T],
    text: &str,
    key: impl Fn(&'a T) -> (&'a ProjectId, &'a str),
) -> Result<Option<&'a T>, String> {
    if let Some(entry) = entries.iter().find(|entry| key(entry).0.as_str() == text) {
        return Ok(Some(entry));
    }
    let mut named = entries
        .iter()
        .filter(|entry| !text.is_empty() && key(entry).1 == text);
    let first = named.next();
    if named.next().is_some() {
        return Err(AMBIGUOUS_SOURCE.to_owned());
    }
    Ok(first)
}
