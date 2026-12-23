//! Alle gespeicherten Chats: welche Ordner sie nennen, welche zu einem Teil
//! gehören und welche gerade offen sind.
//!
//! Was sich nicht lesen lässt, macht das Ergebnis unvollständig und wird nie
//! als „nichts gefunden“ gemeldet. Fehlertexte nennen keinen Pfad, denn einer
//! aus einem Teil würde den Teil nennen.

use std::collections::BTreeSet;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

use harw_home::project_registry::{SessionInventory, SessionLocation};
use harw_home::{ProjectId, SessionBinding, profile_dir, project_parts_dir};
use harw_memory::{PartRecord, ProjectPartStore};
use harw_runtime::session_binding;
use harw_session_store::{PartId, SESSION_META_VERSION, list_sessions, meta, peek_holder};
use harw_types::SessionId;

use crate::session_serve::STATE_DIR_NAME;
use crate::session_serve_remote::remote_state_dir_for_profile;

/// Unterverzeichnis eines Session-Hosts mit seinen Transkripten.
const SESSIONS: &str = "sessions";
/// Verzeichnis der persönlichen UIAs unter dem Remote-Zustand. Wörtlich, weil
/// `personal_uia_provision::STORE` nur mit dem Feature `onion` existiert.
const HOSTED_STORE: &str = "personal-uia";
/// Darin die unabhängigen Instanzen; eine ältere liegt direkt im Verzeichnis.
const HOSTED_INSTANCES: &str = "instances";
/// Transkripte einer Instanz.
const HOSTED_TRANSCRIPTS: &str = "transcripts";

const UNREADABLE: &str = "Nicht alle gespeicherten Chats und Projektdaten lassen sich lesen; ohne \
                          diese Prüfung wird nichts geändert.";
const UNVERIFIED: &str =
    "Die Zuordnung eines Chats zu seinem Projekt lässt sich nicht prüfen; nichts geändert.";

type Scan<T> = Result<T, &'static str>;

/// Ein Chat, der an einen Teil gebunden ist, mit seiner Sitzungswurzel.
pub(super) struct BoundChat {
    pub(super) root: PathBuf,
    pub(super) part: PartId,
    pub(super) id: SessionId,
}

/// Unterverzeichnisse von `parent`, sortiert; leer, wenn es ihn nicht gibt.
fn directories(parent: &Path) -> Scan<Vec<PathBuf>> {
    let entries = match std::fs::read_dir(parent) {
        Ok(entries) => entries,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(Vec::new()),
        Err(_) => return Err(UNREADABLE),
    };
    let mut found = Vec::new();
    for entry in entries {
        let path = entry.map_err(|_| UNREADABLE)?.path();
        if is_directory(&path)? {
            found.push(path);
        }
    }
    found.sort();
    Ok(found)
}

fn is_directory(path: &Path) -> Scan<bool> {
    match std::fs::metadata(path) {
        Ok(metadata) => Ok(metadata.is_dir()),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(false),
        Err(_) => Err(UNREADABLE),
    }
}

/// Alle Profile von `home`.
pub(super) fn profiles(home: &Path) -> Scan<Vec<String>> {
    Ok(directories(&home.join("profiles"))?
        .iter()
        .filter_map(|path| path.file_name()?.to_str())
        .filter(|name| profile_dir(home, name).is_ok())
        .map(str::to_owned)
        .collect())
}

/// Vorhandene Instanzverzeichnisse gehosteter UIAs in allen Profilen.
pub(super) fn hosted_bases(home: &Path) -> Scan<Vec<PathBuf>> {
    let mut bases = Vec::new();
    for profile in profiles(home)? {
        let store = remote_state_dir_for_profile(home, &profile)
            .map_err(|_| UNREADABLE)?
            .join(HOSTED_STORE);
        if is_directory(&store)? {
            bases.extend(directories(&store.join(HOSTED_INSTANCES))?);
            bases.push(store);
        }
    }
    Ok(bases)
}

/// Sitzungswurzeln eines Profils: die konfigurierte, die des lokalen und die
/// des entfernten Session-Hosts. Legt anders als
/// `runtime_entry::profile_sessions_root` nichts an und verschweigt keinen
/// Konfigurationsfehler.
pub(super) fn profile_roots(home: &Path, profile: &str) -> Scan<Vec<PathBuf>> {
    let dir = profile_dir(home, profile).map_err(|_| UNREADABLE)?;
    let config =
        harw_config::discover_config(&[home.to_path_buf(), dir.clone()]).map_err(|_| UNREADABLE)?;
    let configured = match config.harness.session.store_dir.trim() {
        "" => SESSIONS,
        configured => configured,
    };
    let remote = remote_state_dir_for_profile(home, profile).map_err(|_| UNREADABLE)?;
    let mut roots = Vec::new();
    for root in [
        // Ein absoluter Pfad ersetzt das Profilverzeichnis.
        dir.join(configured),
        dir.join(STATE_DIR_NAME).join(SESSIONS),
        remote.join(SESSIONS),
    ] {
        if !roots.contains(&root) {
            roots.push(root);
        }
    }
    Ok(roots)
}

/// Alle Sitzungswurzeln aller Profile und gehosteten UIAs; `None`, wenn sich
/// eine nicht bestimmen lässt.
pub(crate) fn all_session_roots(home: &Path) -> Option<Vec<PathBuf>> {
    let mut roots = hosted_session_roots(home)?;
    for profile in profiles(home).ok()? {
        roots.extend(profile_roots(home, &profile).ok()?);
    }
    Some(roots)
}

/// Instanzverzeichnisse aller gehosteten UIAs, unter denen ihre Teile liegen;
/// `None`, wenn sie nicht vollständig lesbar sind.
pub(crate) fn hosted_part_bases(home: &Path) -> Option<Vec<PathBuf>> {
    hosted_bases(home).ok()
}

/// Sitzungswurzeln aller gehosteten UIAs; `None` wie bei [`hosted_part_bases`].
pub(crate) fn hosted_session_roots(home: &Path) -> Option<Vec<PathBuf>> {
    let bases = hosted_part_bases(home)?;
    Some(
        bases
            .iter()
            .map(|base| base.join(HOSTED_TRANSCRIPTS))
            .collect(),
    )
}

/// Alle Teile unter `base`, auch gelöschte.
fn part_records(base: &Path) -> Scan<Vec<PartRecord>> {
    ProjectPartStore::new(project_parts_dir(base))
        .list()
        .map_err(|_| UNREADABLE)
}

/// Die Teile des Projekts `project` unter `base`, auch gelöschte.
pub(super) fn parts_of(base: &Path, project: &ProjectId) -> Scan<Vec<PartRecord>> {
    let mut records = part_records(base)?;
    records.retain(|record| record.project().as_str() == project.as_str());
    Ok(records)
}

/// Die Chats aller Profile und gehosteten UIAs für die Prüfung, ob ein Ordner
/// neu ist, und die Zahl der Chats ohne Metadaten, die keinen Ordner nennen.
/// Bei jedem Lesefehler ist die Liste unvollständig.
pub(super) fn inventory(home: &Path) -> (SessionInventory, usize) {
    match locations(home) {
        Ok((entries, unnamed)) => (SessionInventory::complete(entries), unnamed),
        Err(_) => (SessionInventory::incomplete(), 0),
    }
}

fn locations(home: &Path) -> Scan<(Vec<SessionLocation>, usize)> {
    let mut roots = BTreeSet::new();
    let mut bases = hosted_bases(home)?;
    roots.extend(bases.iter().map(|base| base.join(HOSTED_TRANSCRIPTS)));
    for profile in profiles(home)? {
        roots.extend(profile_roots(home, &profile)?);
        bases.push(profile_dir(home, &profile).map_err(|_| UNREADABLE)?);
    }
    // `None` steht für die gewöhnlichen Chats einer Wurzel.
    let mut parts = vec![None];
    for base in &bases {
        for record in part_records(base)? {
            let part = PartId::parse(record.part().as_str()).map_err(|_| UNREADABLE)?;
            parts.push(Some(part));
        }
    }
    let mut entries = Vec::new();
    let mut unnamed = 0_usize;
    for root in &roots {
        for part in &parts {
            for id in list_sessions(root, part.as_ref()).map_err(|_| UNREADABLE)? {
                match meta::load(root, &id).map_err(|_| UNREADABLE)? {
                    Some(meta) if meta.session_id == id && meta.version == SESSION_META_VERSION => {
                        entries.push(SessionLocation {
                            cwd: named(meta.cwd),
                            project_root: named(meta.project_root),
                            project_key: meta.project_key.filter(|key| !key.is_empty()),
                        });
                    }
                    // Was sie über den Ordner sagen, ist nicht verlässlich.
                    Some(_) => return Err(UNREADABLE),
                    None => unnamed = unnamed.saturating_add(1),
                }
            }
        }
    }
    Ok((entries, unnamed))
}

/// Ein leerer Pfad nennt keinen Ordner.
pub(super) fn named(path: Option<PathBuf>) -> Option<PathBuf> {
    path.filter(|path| !path.as_os_str().is_empty())
}

/// Die Chats, die `record` im Profil `profile` nennt. `part.v1` kennt ihre
/// Sitzungswurzel nicht; eine nie gespeicherte Kennung wird übergangen.
pub(super) fn bound(home: &Path, profile: &str, record: &PartRecord) -> Scan<Vec<BoundChat>> {
    let part = PartId::parse(record.part().as_str()).map_err(|_| UNREADABLE)?;
    let roots = profile_roots(home, profile)?;
    let mut chats = Vec::new();
    for id in record.bound_sessions() {
        let id = SessionId::from_str(id.as_str());
        for root in &roots {
            match session_binding(root, &id) {
                SessionBinding::Part(found) if found.as_str() == part.as_str() => {
                    chats.push(BoundChat {
                        root: root.clone(),
                        part: part.clone(),
                        id: id.clone(),
                    });
                    break;
                }
                SessionBinding::New => {}
                SessionBinding::Part(_)
                | SessionBinding::Ordinary
                | SessionBinding::Unverifiable => return Err(UNVERIFIED),
            }
        }
    }
    Ok(chats)
}

/// Die Chats aller Teile des Projekts in allen Profilen, auch gelöschter Teile.
pub(super) fn bound_to_project(home: &Path, project: &ProjectId) -> Scan<Vec<BoundChat>> {
    let mut chats = Vec::new();
    for profile in profiles(home)? {
        let base = profile_dir(home, &profile).map_err(|_| UNREADABLE)?;
        for record in parts_of(&base, project)? {
            chats.extend(bound(home, &profile, &record)?);
        }
    }
    Ok(chats)
}

/// Ob einer der Chats gerade irgendwo offen ist.
pub(super) fn any_open(chats: &[BoundChat]) -> Scan<bool> {
    for chat in chats {
        if peek_holder(&chat.root, &chat.id)
            .map_err(|_| UNREADABLE)?
            .is_some()
        {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Ob ein Chat des Projekts gerade offen ist; `None`, wenn sich das nicht
/// prüfen lässt.
pub(crate) fn project_chat_open(home: &Path, project: &ProjectId) -> Option<bool> {
    any_open(&bound_to_project(home, project).ok()?).ok()
}
