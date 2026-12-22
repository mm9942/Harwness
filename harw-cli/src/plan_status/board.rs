//! Explicit local board only. No global knowledge scan or work-ledger access.
//! An existing board lock protects allocation. Existing per-card locks are
//! held during delivery. Board metadata replacement invalidates the grant.

use std::{
    fs::File,
    io::{BufRead, BufReader, Read},
    os::fd::AsFd,
    path::Path,
};

use harw_fsutil::{ensure_owned_directory, open_dir_at};
use harw_knowledge::kanban::board::{Board, Lane};
use harw_protocol::{PortError, plan_status::KanbanStatusV1};
use serde::Deserialize;

use super::{
    alias, digest,
    sources::{Directory, Stamp, stamp},
};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Manifest {
    board: Board,
    lanes: Vec<Lane>,
}

type Result<T> = std::result::Result<T, PortError>;
fn denied<E>(_: E) -> PortError {
    PortError::Revoked
}

fn lock(parent: &Directory, name: &Path) -> Result<File> {
    let file = parent.regular(name)?;
    file.try_lock_shared().map_err(denied)?;
    Ok(file)
}

fn header(file: &File, board: &Board) -> Result<()> {
    // Only the fenced header is relevant. Never load a card's free-form body.
    let mut reader = BufReader::new(file.take(32 * 1024));
    let mut text = String::new();
    loop {
        let start = text.len();
        if reader.read_line(&mut text).map_err(denied)? == 0 {
            return Err(PortError::Revoked);
        }
        if start != 0 && text[start..].trim_end_matches(['\r', '\n']) == "---" {
            break;
        }
    }
    let (meta, _) = harw_knowledge::store::parse_frontmatter(&text).map_err(denied)?;
    let lane = meta
        .extra
        .get("lane_id")
        .and_then(serde_json::Value::as_str)
        .ok_or(PortError::Revoked)?;
    if !meta.visibility.is_operator_only()
        || !board.lanes.iter().any(|id| id.as_str() == lane)
        || !meta
            .extra
            .get("title")
            .is_some_and(serde_json::Value::is_string)
    {
        return Err(PortError::Revoked);
    }
    Ok(())
}

fn file_stamp(dir: &Directory, path: &Path) -> Result<Stamp> {
    Ok(stamp(&dir.regular(path)?.metadata().map_err(denied)?))
}

pub(super) fn with_board<T>(
    root: Option<&Directory>,
    id: Option<&str>,
    key: &[u8; 32],
    read: impl FnOnce(Option<KanbanStatusV1>, Option<String>) -> Result<T>,
) -> Result<T> {
    let (Some(root), Some(id)) = (root, id) else {
        return if root.is_none() && id.is_none() {
            read(None, None)
        } else {
            Err(PortError::Revoked)
        };
    };
    let board_lock = lock(root, Path::new(".board.lock"))?;
    let manifest = root.regular(Path::new("board.toml"))?;
    let generation = stamp(&manifest.metadata().map_err(denied)?);
    let mut text = String::new();
    if generation.4 > 128 * 1024 {
        return Err(PortError::Revoked);
    }
    manifest
        .take(128 * 1024 + 1)
        .read_to_string(&mut text)
        .map_err(denied)?;
    let Manifest { board, lanes } = toml::from_str(&text).map_err(denied)?;
    if board.id.as_str() != id
        || !board.visibility.is_operator_only()
        || lanes.len() != board.lanes.len()
        || lanes.len() > 256
        || lanes
            .iter()
            .any(|lane| lane.board_id != board.id || !board.lanes.contains(&lane.id))
        || board
            .lanes
            .iter()
            .any(|id| lanes.iter().filter(|lane| &lane.id == id).count() != 1)
    {
        return Err(PortError::Revoked);
    }
    let cards = Directory(open_dir_at(root.0.as_fd(), Path::new("cards")).map_err(denied)?);
    ensure_owned_directory(&cards.0).map_err(denied)?;
    let initial = cards.generation()?;
    let mut locks = Vec::new();
    let mut files = Vec::new();
    for (index, entry) in cards.path().read_dir().map_err(denied)?.enumerate() {
        if index >= 512 {
            return Err(PortError::Revoked);
        }
        let name = entry
            .map_err(denied)?
            .file_name()
            .into_string()
            .map_err(denied)?;
        if name.starts_with('.') && name.ends_with(".md.lock") {
            continue;
        }
        if !name.ends_with(".md") || name.starts_with('.') || files.len() >= 256 {
            return Err(PortError::Revoked);
        }
        let lock_name = harw_knowledge::lock::lock_path_for(Path::new(&name));
        let guard = lock(&cards, &lock_name)?;
        let file = cards.regular(Path::new(&name))?;
        let generation = stamp(&file.metadata().map_err(denied)?);
        header(&file, &board)?;
        files.push((name, generation));
        locks.push((lock_name, guard));
    }
    files.sort_unstable();
    let revision = digest(&(
        "harw.plan-status.board/v1",
        id,
        root.generation()?,
        generation,
        initial,
        &files,
    ))?;
    let row = KanbanStatusV1 {
        id: alias(key, "board", id)?,
        revision: blake3::keyed_hash(key, revision.as_bytes())
            .to_hex()
            .to_string(),
        total: u32::try_from(files.len()).map_err(denied)?,
        completed: None,
        blocked: None,
    };
    if generation != file_stamp(root, Path::new("board.toml"))?
        || initial != cards.generation()?
        || file_stamp(root, Path::new(".board.lock"))?
            != stamp(&board_lock.metadata().map_err(denied)?)
    {
        return Err(PortError::Revoked);
    }
    for (name, version) in files {
        if version != file_stamp(&cards, Path::new(&name))? {
            return Err(PortError::Revoked);
        }
    }
    for (name, guard) in &locks {
        if file_stamp(&cards, name)? != stamp(&guard.metadata().map_err(denied)?) {
            return Err(PortError::Revoked);
        }
    }
    read(Some(row), Some(revision))
}
