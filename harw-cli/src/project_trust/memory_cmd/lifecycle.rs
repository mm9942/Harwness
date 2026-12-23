//! Projekte anlegen, mit einem neuen Ordner verknüpfen und ihr Gedächtnis
//! löschen.
//!
//! Jeder Vorgang steht zuerst in der Registry und lässt sich nach einem Abbruch
//! mit demselben Befehl fortsetzen. Bis dahin bleibt das Gedächtnis gesperrt.

use std::ffi::OsString;
use std::path::{Path, PathBuf};

use harw_home::project_registry::{
    CreateIsolated, NestedChoice, PartState, PendingOperation, PolicyChange, RelinkWork,
    abort_create, activate_create, begin_create, begin_delete, begin_relink, check_isolation,
    confirm_part_teardown, confirm_relink_sessions, finish_delete, finish_relink, pending_relink,
    prepare_create, register_ordinary, resolve_nested, start_empty_part,
};
use harw_home::{
    LockReason, MemoryRequest, OperationId, ProjectId, ProjectMemoryContext, ProjectMemoryError,
    ProjectMemoryState, ProjectRecord, ProjectRegistry, SessionBinding, UiaPolicy, UiaPrincipal,
    UnavailableReason, active_profile_name, discover_project, profile_dir, project_key,
    project_parts_dir, resolve_project_memory,
};
use harw_job_runtime::JobState;
use harw_memory::{ProjectPartError, ProjectPartStore};
use harw_session_store::{
    CancelRequest, JobListQuery, JobStore, ProjectRelink, meta, relink_sessions,
};
use harw_types::ApprovalActor;

use super::texts::{UPDATE_SERVICES, explain, state, switches, uia};
use super::{
    Ask, CHANGED, NOT_ISOLATED, Place, Target, canonical_folder, canonical_home, confirm,
    folder_name, load_registry, named_project, sessions, settings,
};
use crate::cli::ProjectFolderChoice;
use crate::runtime_jobs::withhold_parts;

const OPEN_CHAT: &str = "Ein Chat dieses Projekts ist noch offen. Bitte alle seine Chats schließen \
                         und den Befehl erneut ausführen.";
const CREATE_OPEN: &str = "Die Anlage dieses Projekts ist nicht abgeschlossen. Bitte zuerst im \
                           Projektordner `harw project new --own-memory` ausführen.";
const RELINK_OPEN: &str = "Das Verknüpfen dieses Projekts ist nicht abgeschlossen. Bitte zuerst im \
                           neuen Projektordner `harw project memory relink` ausführen.";
const RELINK_LOCKED: &str =
    "Das Projekt bleibt gesperrt; denselben Befehl erneut ausführen, um fortzufahren.";
const DELETE_STARTED: &str = "Das Löschen ist begonnen, das Gedächtnis ist geschlossen; denselben \
                              Befehl erneut ausführen, um fortzufahren.";
const NORMAL_POSSIBLE: &str =
    "Mit normalem Gedächtnis geht es weiterhin: `harw project new` ohne --own-memory.";

/// Die Angaben von `harw project new`.
pub(in crate::project_trust) struct NewProject {
    pub(in crate::project_trust) path: Option<PathBuf>,
    pub(in crate::project_trust) name: Option<String>,
    pub(in crate::project_trust) own_memory: bool,
    pub(in crate::project_trust) read_general: bool,
    pub(in crate::project_trust) read_projects: bool,
    pub(in crate::project_trust) release: bool,
}

/// `harw project new`.
///
/// Ein fehlender Ordner wird angelegt und bei einem Fehler wieder entfernt,
/// solange er leer ist und die Registry ihn nicht nennt.
///
/// # Errors
/// Ordner ungeeignet oder schon bekannt, Rückfrage abgelehnt, oder ein Fehler
/// der Registry.
pub(in crate::project_trust) fn create(
    home: &Path,
    request: NewProject,
    ask: Ask<'_>,
) -> Result<String, String> {
    let home = &canonical_home(home)?;
    let path = crate::project_trust::project_root(request.path.clone())?;
    let created = !path.exists();
    if created {
        std::fs::create_dir(&path).map_err(|error| {
            format!(
                "Ordner {} lässt sich nicht anlegen: {}",
                path.display(),
                error.kind()
            )
        })?;
    }
    let folder = canonical_folder(&path)?;
    let result = if request.own_memory {
        own_memory(home, &folder, &request, ask)
    } else {
        ordinary(home, &folder, request.name.as_deref())
    };
    if result.is_err() && created && !is_registered(home, &folder) {
        // Gelingt nur, solange der Ordner leer ist.
        let _ = std::fs::remove_dir(&folder);
    }
    result
}

/// Ob die Registry den Ordner nennt; unlesbar zählt als ja.
fn is_registered(home: &Path, folder: &Path) -> bool {
    load_registry(home).map_or(true, |registry| {
        record_at(registry.as_ref(), folder).is_some()
    })
}

fn record_at<'a>(
    registry: Option<&'a ProjectRegistry>,
    folder: &Path,
) -> Option<&'a ProjectRecord> {
    registry?
        .records()
        .iter()
        .find(|record| record.canonical_root == folder)
}

fn ordinary(home: &Path, folder: &Path, name: Option<&str>) -> Result<String, String> {
    let registry = load_registry(home)?;
    let registry = registry.as_ref();
    if let Some(known) = record_at(registry, folder).filter(|record| !record.is_isolated()) {
        return Ok(already_known(known));
    }
    check_ordinary_folder(home, folder)?;
    let name = name.map_or_else(|| folder_name(folder), str::to_owned);
    let record =
        register_ordinary(home, folder, &name).map_err(|error| explain(&error, registry))?;
    // Ein anderer Checkout desselben Repositorys ist dasselbe Projekt.
    if registry.is_some_and(|registry| registry.get(&record.id).is_some()) {
        return Ok(already_known(&record));
    }
    Ok(format!(
        "Projekt „{}“ angelegt: {}\nNeues Wissen fließt ins normale Gedächtnis.",
        record.name,
        record.canonical_root.display()
    ))
}

fn already_known(record: &ProjectRecord) -> String {
    format!(
        "Projekt „{}“ ist bereits bekannt, nichts geändert: {}",
        record.name,
        record.canonical_root.display()
    )
}

/// Weist Ordner ab, die kein gewöhnliches Projekt sein sollen: gemeinsam
/// genutzte, den Speicher von Harwness und solche innerhalb eines anderen
/// Projekts.
pub(super) fn check_ordinary_folder(home: &Path, folder: &Path) -> Result<(), String> {
    let is = |path: Option<OsString>| {
        path.filter(|path| !path.is_empty())
            .and_then(|path| std::fs::canonicalize(path).ok())
            .is_some_and(|path| path == folder)
    };
    let reason = if folder.file_name().is_none()
        || is(std::env::var_os("HOME"))
        || is(Some(std::env::temp_dir().into_os_string()))
    {
        "der Ordner gehört vielen Projekten gemeinsam"
    } else if home.starts_with(folder) {
        "der Ordner enthält das Harwness-Home"
    } else if folder.starts_with(home.join("profiles")) {
        "der Ordner gehört zum Speicher von Harwness"
    } else {
        let found = discover_project(folder, &[]).map_err(|error| error.to_string())?;
        return if found.root == folder {
            Ok(())
        } else {
            Err(format!(
                "{} liegt im Projekt {}; bitte diesen Ordner verwenden.",
                folder.display(),
                found.root.display()
            ))
        };
    };
    Err(format!(
        "{} kann kein Projekt sein: {reason}.",
        folder.display()
    ))
}

fn own_memory(
    home: &Path,
    folder: &Path,
    request: &NewProject,
    ask: Ask<'_>,
) -> Result<String, String> {
    let place = Place::open(home, folder)?;
    let mut registry = load_registry(home)?;
    let known = record_at(registry.as_ref(), folder)
        .filter(|record| record.is_isolated())
        .cloned();
    if let Some(record) = known {
        let part = record.effective_policy(&place.principal).part_state;
        match (&record.pending, part) {
            (Some(PendingOperation::Create { operation, .. }), _) => {
                confirm(
                    &mut *ask,
                    &format!(
                        "Für {} gibt es eine frühere, nicht abgeschlossene Anlage („{}“). Sie \
                         wird verworfen; das Projekt wird neu angelegt.",
                        folder.display(),
                        record.name
                    ),
                )?;
                abort_create(home, &record.id, operation)
                    .map_err(|error| explain(&error, registry.as_ref()))?;
                registry = load_registry(home)?;
            }
            (Some(PendingOperation::Relink { .. }), _) => return Err(RELINK_OPEN.to_owned()),
            (None, PartState::Active) => {
                // Geteilte Chats laufen im Namen des Profils. Ihr gelöschter
                // Teil beginnt hier neu, auch wenn das Terminal eine UIA hat.
                let shared = UiaPrincipal::profile_root(place.profile.clone())
                    .map_err(|error| explain(&error, registry.as_ref()))?;
                if shared != place.principal
                    && record.effective_policy(&shared).part_state == PartState::Deleted
                {
                    confirm(
                        &mut *ask,
                        &format!(
                            "Das eigene Gedächtnis von „{}“ wurde für {} gelöscht. Es wird neu \
                             und leer angelegt.",
                            record.name,
                            uia(&shared)
                        ),
                    )?;
                    let place = Place {
                        principal: shared,
                        ..place
                    };
                    return restart(&place, folder, &record, request);
                }
                return Err(format!(
                    "Projekt „{}“ hat schon ein eigenes Gedächtnis. `harw project memory show` \
                     zeigt seine Schalter.",
                    record.name
                ));
            }
            (None, PartState::Deleting) => {
                return Err(format!(
                    "Das eigene Gedächtnis von „{}“ wird noch gelöscht. Bitte zuerst im \
                     Projektordner `harw project memory delete` ausführen.",
                    record.name
                ));
            }
            (None, PartState::Deleted) => return restart(&place, folder, &record, request),
        }
    }

    let registry = registry.as_ref();
    let refused =
        |error: &ProjectMemoryError| format!("{}\n{NORMAL_POSSIBLE}", explain(error, registry));
    let (inventory, unnamed) = sessions::inventory(home);
    check_isolation(home, folder, &inventory).map_err(|error| refused(&error))?;
    let name = request.name.clone().unwrap_or_else(|| folder_name(folder));
    let rules = settings::confirm_widening(
        &place.part_base,
        &name,
        &UiaPolicy::new(place.principal.clone()),
        PolicyChange {
            read_general: Some(request.read_general),
            include_unknown_origin: None,
            read_projects: Some(request.read_projects),
            released: Some(request.release),
        },
        ask,
    )?;
    let record = begin_create(
        home,
        &CreateIsolated {
            folder: folder.to_path_buf(),
            name,
            request_id: OperationId::random()
                .map_err(|error| explain(&error, registry))?
                .as_str()
                .to_owned(),
            principal: place.principal.clone(),
            read_general: request.read_general,
            include_unknown_origin: rules.include_unknown_origin.unwrap_or(false),
            read_projects: request.read_projects,
            released: request.release,
            part_base: place.part_base.clone(),
        },
        &inventory,
    )
    .map_err(|error| refused(&error))?;
    let Some(PendingOperation::Create { operation, .. }) = &record.pending else {
        return Err(unclear("Die Anlage ist nicht offen."));
    };
    let record = match complete_create(&place, &record, operation) {
        Ok(record) => record,
        Err(error) => {
            return Err(match abort_create(home, &record.id, operation) {
                Ok(()) => format!("{error}\nDie Anlage wurde zurückgenommen; nichts geändert."),
                Err(_) => unclear(&error),
            });
        }
    };
    let mut text = format!(
        "Projekt „{}“ mit eigenem Gedächtnis angelegt: {}\n\
         Neues Wissen bleibt in diesem Projekt und gilt nur für diese UIA: {}\n{}\n{UPDATE_SERVICES}",
        record.name,
        record.canonical_root.display(),
        uia(&place.principal),
        switches(&record.effective_policy(&place.principal)),
    );
    if unnamed > 0 {
        text.push_str(&format!(
            "\nHinweis: {unnamed} ältere Sitzungen nennen keinen Ordner und konnten nicht \
             zugeordnet werden."
        ));
    }
    Ok(text)
}

fn unclear(error: &str) -> String {
    format!(
        "{error}\nOb die Anlage abgeschlossen ist, ist unklar; nichts wird wiederholt. \
         `harw project memory show` zeigt im Projektordner den Stand."
    )
}

/// Legt den Teil an und gibt das Projekt frei. `part.v1` muss der erste Inhalt
/// des Teils sein; alles Weitere legt erst der Chat an.
fn complete_create(
    place: &Place,
    record: &ProjectRecord,
    operation: &OperationId,
) -> Result<ProjectRecord, String> {
    prepare_create(&place.home, &record.id, operation).map_err(|error| explain(&error, None))?;
    create_part(place, record)?;
    activate_create(&place.home, &record.id, operation).map_err(|error| explain(&error, None))
}

fn create_part(place: &Place, record: &ProjectRecord) -> Result<(), String> {
    let (part, project) = part_ids(place, record)?;
    ProjectPartStore::new(project_parts_dir(&place.part_base))
        .create(&part, &project)
        .map(|_| ())
        .map_err(withhold_parts)
}

/// Teil und Projekt in den Typen des Teilspeichers.
fn part_ids(
    place: &Place,
    record: &ProjectRecord,
) -> Result<(harw_memory::PartId, harw_memory::ProjectId), String> {
    let ids = || -> Result<_, ProjectPartError> {
        Ok((
            harw_memory::PartId::parse(record.part_id(&place.principal).as_str())?,
            harw_memory::ProjectId::parse(record.id.as_str())?,
        ))
    };
    ids().map_err(withhold_parts)
}

/// Der Rückweg nach `harw project memory delete`: ein neuer, leerer Teil mit
/// allen Schaltern aus.
fn restart(
    place: &Place,
    folder: &Path,
    record: &ProjectRecord,
    request: &NewProject,
) -> Result<String, String> {
    if request.read_general || request.read_projects || request.release {
        return Err(
            "Das neue Gedächtnis beginnt mit allen Schaltern aus. Bitte ohne --read-general, \
             --read-projects und --release anlegen und danach `harw project memory set` oder \
             `release` benutzen."
                .to_owned(),
        );
    }
    if request
        .name
        .as_ref()
        .is_some_and(|name| *name != record.name)
    {
        return Err(format!(
            "Das Projekt heißt „{}“ und behält diesen Namen; bitte ohne --name ausführen.",
            record.name
        ));
    }
    let found = place.resolve(folder)?.state();
    if found != ProjectMemoryState::Unavailable(UnavailableReason::PartDeleted) {
        return Err(format!("{}: {}", folder.display(), state(found)));
    }
    let record = start_empty_part(&place.home, &record.id, &place.principal, record.revision)
        .map_err(|error| explain(&error, None))?;
    create_part(place, &record).map_err(|error| {
        format!(
            "{error}\nDas neue, leere Gedächtnis ist freigegeben, aber noch nicht angelegt; der \
             nächste Chat in diesem Ordner legt es an."
        )
    })?;
    Ok(format!(
        "Projekt „{}“ hat wieder ein eigenes Gedächtnis; es ist neu und leer: {}\n{}",
        record.name,
        folder.display(),
        switches(&record.effective_policy(&place.principal)),
    ))
}

/// Was `folder` für die Registry ist, unabhängig von der eingestellten UIA: ein
/// Umzug betrifft das ganze Projekt.
fn placement(home: &Path, folder: &Path) -> Result<ProjectMemoryContext, String> {
    let profile = active_profile_name(home);
    let part_base = profile_dir(home, &profile).map_err(|error| error.to_string())?;
    let project = discover_project(folder, &[]).map_err(|error| error.to_string())?;
    UiaPrincipal::profile_root(profile)
        .and_then(|principal| {
            resolve_project_memory(&MemoryRequest {
                home: home.to_path_buf(),
                principal,
                part_base,
                cwd: folder.to_path_buf(),
                project,
                session: SessionBinding::New,
            })
        })
        .map_err(|error| explain(&error, None))
}

/// `harw project memory relink`.
pub(super) fn relink(
    home: &Path,
    path: Option<PathBuf>,
    project: Option<&str>,
    folder_is: ProjectFolderChoice,
    ask: Ask<'_>,
) -> Result<String, String> {
    let given = path.is_some();
    let folder = canonical_folder(&crate::project_trust::project_root(path)?)?;
    let registry = load_registry(home)?;
    let registry = registry.as_ref();
    let context = placement(home, &folder)?;
    let here = context
        .project()
        .and_then(|id| registry?.get(id))
        .filter(|record| record.is_isolated());
    let record = match project {
        Some(text) => match named_project(registry, text)? {
            (_, Some(record)) => record,
            (root, None) => record_at(registry, &root)
                .cloned()
                .ok_or_else(|| format!("{} ist kein bekanntes Projekt.", root.display()))?,
        },
        None => here.cloned().ok_or_else(|| {
            if context.state() == ProjectMemoryState::Ordinary {
                "Bitte mit --project angeben, welches Projekt mit eigenem Gedächtnis gemeint ist."
                    .to_owned()
            } else {
                format!("{}: {}", folder.display(), state(context.state()))
            }
        })?,
    };
    if !record.is_isolated() {
        return Err(NOT_ISOLATED.to_owned());
    }
    let is_here = here.is_some_and(|here| here.id == record.id);
    let nested = context.state() == ProjectMemoryState::Locked(LockReason::NestedRoot);
    match folder_is {
        ProjectFolderChoice::Moved if nested => Err(format!(
            "{} ist ein Unterordner eines getrennten Projekts, kein neuer Ort. Bitte zuordnen: \
             `--as part-of`, wenn er dazugehört, oder `--as separate` für ein eigenes, \
             gewöhnliches Projekt.",
            context.project_root().display()
        )),
        ProjectFolderChoice::Moved => {
            // Ohne DIR darf der Befehl auch tiefer im umgezogenen Ordner laufen.
            let locked = matches!(context.state(), ProjectMemoryState::Locked(_));
            let target: &Path = if !given && is_here && locked {
                context.project_root()
            } else {
                &folder
            };
            if is_here && !locked && record.pending.is_none() {
                return Ok(format!(
                    "„{}“ ist bereits mit {} verknüpft; nichts zu tun.",
                    record.name,
                    record.canonical_root.display()
                ));
            }
            moved(home, registry, &record, target, ask)
        }
        ProjectFolderChoice::PartOf | ProjectFolderChoice::Separate if !(nested && is_here) => {
            Err(format!(
                "{} ist kein gesperrter Unterordner dieses Projekts; `--as part-of` und \
                 `--as separate` gibt es nur dafür.",
                folder.display()
            ))
        }
        ProjectFolderChoice::PartOf => assign(home, &record, &context, NestedChoice::Belongs, ask),
        ProjectFolderChoice::Separate => {
            assign(home, &record, &context, NestedChoice::Ordinary, ask)
        }
    }
}

/// Ordnet einen Unterordner mit eigenem Harwness-Verzeichnis zu.
fn assign(
    home: &Path,
    record: &ProjectRecord,
    context: &ProjectMemoryContext,
    choice: NestedChoice,
    ask: Ask<'_>,
) -> Result<String, String> {
    let folder = context.project_root();
    let effect = match choice {
        NestedChoice::Belongs => {
            "Er gehört dann zu diesem Projekt: Gespräche darin nutzen dessen eigenes Gedächtnis."
        }
        NestedChoice::Ordinary => {
            "Er ist dann ein eigenes, gewöhnliches Projekt: neues Wissen daraus fließt ins normale \
             Gedächtnis."
        }
    };
    confirm(
        ask,
        &format!(
            "Unterordner {} im getrennten Projekt „{}“.\n{effect}",
            folder.display(),
            record.name
        ),
    )?;
    resolve_nested(home, &record.id, record.revision, folder, choice)
        .map_err(|error| explain(&error, None))?;
    Ok(format!("{} ist zugeordnet.\n{effect}", folder.display()))
}

/// Verknüpft das Projekt mit `target` oder setzt das Verknüpfen fort.
fn moved(
    home: &Path,
    registry: Option<&ProjectRegistry>,
    record: &ProjectRecord,
    target: &Path,
    ask: Ask<'_>,
) -> Result<String, String> {
    let open = match &record.pending {
        Some(PendingOperation::Create { .. }) => return Err(CREATE_OPEN.to_owned()),
        Some(PendingOperation::Relink { .. }) => true,
        None => false,
    };
    if sessions::any_open(&sessions::bound_to_project(home, &record.id)?)? {
        return Err(OPEN_CHAT.to_owned());
    }
    let resumed = pending_relink(home, &record.id)
        .map_err(|error| explain(&error, registry))?
        .filter(|_| record.canonical_root == target);
    let question = if resumed.is_some() {
        format!(
            "Das begonnene Verknüpfen von „{}“ mit {} wird fortgesetzt.",
            record.name,
            target.display()
        )
    } else {
        format!(
            "Projekt „{}“ mit eigenem Gedächtnis:\n  bisher: {}\n  neu: {}\nBis das Verknüpfen \
             abgeschlossen ist, bleibt das Projekt gesperrt. Der neue Ordner braucht eine neue \
             Freigabe. Gibt es den bisherigen Ordner noch, gilt er als Kopie und bleibt gesperrt.",
            record.name,
            record.canonical_root.display(),
            target.display()
        )
    };
    confirm(ask, &question)?;

    let locked = |text: String| format!("{text}\n{RELINK_LOCKED}");
    let begin = |revision: u64| {
        let (inventory, _) = sessions::inventory(home);
        begin_relink(home, &record.id, revision, target, &inventory)
            .map_err(|error| explain(&error, registry))
    };
    let mut fresh = resumed.is_none();
    let mut work = match resumed {
        Some(work) => work,
        None => begin(record.revision).map_err(|text| if open { locked(text) } else { text })?,
    };
    let linked = loop {
        rewrite_sessions(home, &work).map_err(locked)?;
        let finished = confirm_relink_sessions(home, &work.project, &work.operation)
            .and_then(|()| finish_relink(home, &work.project, &work.operation));
        match finished {
            Ok(record) => break record,
            // Der Ordner wurde seit dem Beginn ersetzt. Die Zustimmung gilt
            // demselben Pfad, also einmal neu beginnen.
            Err(ProjectMemoryError::ContextChanged) if !fresh => {
                fresh = true;
                let current = current_record(home, &work.project).map_err(locked)?;
                work = begin(current.revision).map_err(locked)?;
            }
            Err(error) => return Err(locked(explain(&error, registry))),
        }
    };
    Ok(format!(
        "„{}“ ist jetzt mit {} verknüpft. Der Ordner braucht eine neue Freigabe: im Projektordner \
         `harw project trust`.",
        linked.name,
        linked.canonical_root.display()
    ))
}

fn current_record(home: &Path, id: &ProjectId) -> Result<ProjectRecord, String> {
    load_registry(home)?
        .and_then(|registry| registry.get(id).cloned())
        .ok_or_else(|| CHANGED.to_owned())
}

/// Schreibt Ordner und Schlüssel jedes Chats des Projekts um. Wiederholbar:
/// fertige Chats bleiben unverändert.
fn rewrite_sessions(home: &Path, work: &RelinkWork) -> Result<(), String> {
    let record = current_record(home, &work.project)?;
    let chats = sessions::bound_to_project(home, &work.project)?;
    if sessions::any_open(&chats)? {
        return Err(OPEN_CHAT.to_owned());
    }
    for chat in &chats {
        let found = meta::load(&chat.root, &chat.id).map_err(withhold_parts)?;
        let old = found
            .and_then(|meta| sessions::named(meta.project_root).or(sessions::named(meta.cwd)))
            .or_else(|| work.roots.first().map(|root| root.old_root.clone()))
            .unwrap_or_else(|| record.canonical_root.clone());
        let (old_root, new_root) = moved_root(&old, work, &record);
        relink_sessions(
            &chat.root,
            &chat.part,
            std::slice::from_ref(&chat.id),
            &ProjectRelink {
                old_root,
                new_root,
                new_key: &project_key(new_root),
            },
        )
        .map_err(withhold_parts)?;
    }
    Ok(())
}

/// Bisherige und neue Projektwurzel eines Chats, der `old` nennt. `old` kann
/// tiefer liegen als die Wurzel; dann ist die alte Wurzel um ebenso viele Ebenen
/// höher, und der Rest bleibt erhalten.
fn moved_root<'a>(
    old: &'a Path,
    work: &RelinkWork,
    record: &'a ProjectRecord,
) -> (&'a Path, &'a Path) {
    let moved = work.rebase(old).unwrap_or_else(|| old.to_path_buf());
    let depth = |path: &Path| path.components().count();
    record
        .roots()
        .filter(|root| moved.starts_with(root))
        .max_by_key(|root| depth(root))
        .and_then(|root| {
            let below = depth(&moved).saturating_sub(depth(root));
            Some((old.ancestors().nth(below)?, root))
        })
        .unwrap_or((old, record.canonical_root.as_path()))
}

/// `harw project memory delete`: nur der Teil der eingestellten UIA.
pub(super) fn delete(
    home: &Path,
    project: Option<&str>,
    with_chats: bool,
    ask: Ask<'_>,
) -> Result<String, String> {
    let target = Target::locate(home, project)?;
    target.require_changeable()?;
    let place = &target.place;
    let record = target
        .record
        .as_ref()
        .filter(|record| record.is_isolated())
        .ok_or(NOT_ISOLATED)?;
    match &record.pending {
        Some(PendingOperation::Create { .. }) => return Err(CREATE_OPEN.to_owned()),
        Some(PendingOperation::Relink { .. }) => return Err(RELINK_OPEN.to_owned()),
        None => {}
    }
    let policy = target.policy();
    if policy.part_state == PartState::Deleted {
        return Ok(format!(
            "Das eigene Gedächtnis von „{}“ ist bereits gelöscht; nichts geändert. Neu und leer \
             beginnen: im Projektordner `harw project new --own-memory`.",
            record.name
        ));
    }
    // Ein beschädigter Teil oder ein offener Chat hält das Löschen auf, bevor
    // es beginnt.
    let part = Part::of(place, record)?;
    if part.has_open_chat(place)? {
        return Err(OPEN_CHAT.to_owned());
    }
    let mut note = "";
    let (operation, include_chats) = match (policy.part_state, policy.deletion) {
        (PartState::Active, _) => {
            let typed = ask(&delete_question(place, record, with_chats))?;
            let operation = begin_delete(
                home,
                &record.id,
                &place.principal,
                record.revision,
                &typed,
                with_chats,
            )
            .map_err(|error| target.explain(&error))?;
            (operation, with_chats)
        }
        (_, Some(started)) => {
            if started.include_chats != with_chats {
                note = "\nFür die Chats galt die Wahl beim Beginn des Löschens.";
            }
            (started.operation, started.include_chats)
        }
        (_, None) => return Err(target.explain(&ProjectMemoryError::OperationMismatch)),
    };
    part.tear_down(place, include_chats)
        .and_then(|()| {
            confirm_part_teardown(home, &record.id, &place.principal, &operation)
                .and_then(|()| {
                    finish_delete(
                        home,
                        &record.id,
                        &place.principal,
                        &operation,
                        &place.part_base,
                    )
                })
                .map_err(|error| target.explain(&error))
        })
        .map_err(|error| format!("{error}\n{DELETE_STARTED}"))?;
    Ok(format!(
        "Das eigene Gedächtnis von „{}“ für {} ist gelöscht. {}{note}\nDas Projekt bleibt \
         getrennt. Neu und leer beginnen: im Projektordner `harw project new --own-memory`.",
        record.name,
        uia(&place.principal),
        if include_chats {
            "Die Chats dieser UIA in dem Projekt sind ebenfalls gelöscht."
        } else {
            "Die Chats bleiben erhalten."
        }
    ))
}

fn delete_question(place: &Place, record: &ProjectRecord, with_chats: bool) -> String {
    format!(
        "Eigenes Gedächtnis endgültig löschen\n  Projekt: {}\n  Ordner: {}\n  UIA: {}\n\
         - Alles, was diese UIA hier gelernt hat, wird gelöscht, auch was andere Projekte beim \
         Lesen daraus gelernt haben.\n\
         - Freigabe und laufende Aufträge enden.\n\
         - {}\n\
         - Das Projekt bleibt getrennt; andere UIAs behalten ihr eigenes Gedächtnis.\n\
         - Sicherungskopien und Daten bei Modellanbietern erreicht das Löschen nicht.\n\
         Zum Bestätigen den genauen Projektnamen eingeben: ",
        record.name,
        record.canonical_root.display(),
        uia(&place.principal),
        if with_chats {
            "Die Chats dieser UIA in dem Projekt werden ebenfalls gelöscht."
        } else {
            "Die Chats bleiben erhalten (mit --with-chats werden sie auch gelöscht)."
        }
    )
}

/// Der Teil einer UIA in einem Projekt.
struct Part {
    store: ProjectPartStore,
    id: harw_memory::PartId,
    project: harw_memory::ProjectId,
}

impl Part {
    /// # Errors
    /// Der Teil ist beschädigt oder gehört zu einem anderen Projekt.
    fn of(place: &Place, record: &ProjectRecord) -> Result<Self, String> {
        let (id, project) = part_ids(place, record)?;
        let part = Self {
            store: ProjectPartStore::new(project_parts_dir(&place.part_base)),
            id,
            project,
        };
        if part
            .record()?
            .is_some_and(|record| *record.project() != part.project)
        {
            return Err(withhold_parts(ProjectPartError::ProjectMismatch));
        }
        Ok(part)
    }

    /// `None`, wenn die UIA hier nie etwas gespeichert hat.
    fn record(&self) -> Result<Option<harw_memory::PartRecord>, String> {
        self.store.load(&self.id).map_err(withhold_parts)
    }

    fn has_open_chat(&self, place: &Place) -> Result<bool, String> {
        let Some(record) = self.record()? else {
            return Ok(false);
        };
        let chats = sessions::bound(&place.home, &place.profile, &record)?;
        Ok(sessions::any_open(&chats)?)
    }

    /// Beendet Aufträge und entfernt Inhalte und, falls gewählt, Chats. Jeder
    /// Schritt ist wiederholbar. `part.v1` und die Zuordnungen der Chats bleiben,
    /// damit kein Chat später als gewöhnlicher gilt.
    fn tear_down(&self, place: &Place, include_chats: bool) -> Result<(), String> {
        let started = self.record()?.is_some();
        if started {
            self.store
                .begin_delete(&self.id, &self.project)
                .map_err(withhold_parts)?;
            stop_jobs(&self.store.part_dir(&self.id))?;
            if self.has_open_chat(place)? {
                return Err(OPEN_CHAT.to_owned());
            }
        }
        if include_chats {
            let part =
                harw_session_store::PartId::parse(self.id.as_str()).map_err(withhold_parts)?;
            let roots = sessions::profile_roots(&place.home, &place.profile)?;
            for root in &roots {
                harw_session_store::part_chats::delete_part_chats(root, &part).map_err(
                    // Der Pfad enthält den Teil, also nur eine allgemeine Meldung.
                    |_| {
                        "Die Chats lassen sich nicht löschen. Beende offene Chats dieses Projekts und wiederhole den Befehl."
                            .to_owned()
                    },
                )?;
            }
            // Erst wenn alle Speicher leer sind: ein Chat, den es noch gibt, hielte
            // freigegebenes Wissen sonst für eigenes.
            if let Some(record) = self.record()? {
                for id in record.bound_sessions() {
                    let id = harw_types::SessionId::from_str(id.as_str());
                    let bound = roots.iter().any(|root| {
                        matches!(
                            harw_session_store::session_part(root, &id),
                            Ok(Some(bound)) if bound == part
                        )
                    });
                    if bound {
                        harw_runtime::project_memory::remove_released_reads(&place.part_base, &id)
                            .map_err(withhold_parts)?;
                    }
                }
            }
        }
        if started {
            self.store.finish_delete(&self.id).map_err(withhold_parts)?;
        }
        Ok(())
    }
}

/// Beendet alle offenen Aufträge eines Teils.
pub(crate) fn stop_jobs(part_dir: &Path) -> Result<(), String> {
    if !part_dir.join("jobs").is_dir() {
        return Ok(());
    }
    let store = JobStore::new(part_dir);
    let uid = rustix::process::getuid().as_raw();
    let mut query = JobListQuery {
        states: Some(vec![
            JobState::Pending,
            JobState::Ready,
            JobState::Running,
            JobState::Blocked,
        ]),
        ..JobListQuery::default()
    };
    loop {
        let page = store.list(&query).map_err(withhold_parts)?;
        for job in &page.jobs {
            let id = &job.job.id;
            let request = CancelRequest {
                cancelled_at: jiff::Timestamp::now(),
                cancelled_by: ApprovalActor::Operator {
                    id: format!("uid:{uid}"),
                },
                reason: "project memory deleted".to_owned(),
            };
            if let Err(error) = store.cancel_or_deny_blocked(id, &request) {
                // Er kann inzwischen von selbst geendet haben.
                let ended = store.get(id).is_ok_and(|job| {
                    matches!(
                        job.job.state,
                        JobState::Completed | JobState::Failed | JobState::Cancelled
                    )
                });
                if !ended {
                    return Err(withhold_parts(error));
                }
            }
        }
        match page.next_cursor {
            Some(cursor) => query.cursor = Some(cursor),
            None => return Ok(()),
        }
    }
}
