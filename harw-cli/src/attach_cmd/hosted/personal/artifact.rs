//! Local draft construction only. No path, descriptor, stream or URI is
//! passed to the SDK, the conversation client, the checkpoint or a model.
use super::Printer;
use clap::ValueEnum;
use harw_fsutil::{
    EntryType, OpenMode, entry_type_at, open_beneath, open_dir_anchor_nofollow, same_file_at,
};
use harw_tui::hosted::personal::DocumentKind;
use harwness_sdk::{AssistantArtifactDraft, AssistantArtifactKind as Kind};
use std::{
    fs::{File, Metadata},
    io::{self, Read},
    os::{
        fd::AsFd as _,
        unix::fs::{FileTypeExt as _, MetadataExt as _},
    },
    path::Path,
};
use zeroize::Zeroizing;

#[derive(Clone, Copy, Debug, ValueEnum)]
pub(super) enum Input {
    /// Bis zu 2048 UTF-8-Bytes wörtlich zitieren.
    Text,
    /// SHA-256 und Größe eines PNG- oder JPEG-Bilds.
    Image,
    /// Nur SHA-256 und Größe der Datei.
    File,
}

const INVALID: &str = "Dokument nicht übernommen. Text bis 2.048 UTF-8-Bytes, PNG/JPEG oder Datei bis 8 MiB über die Standardeingabe bereitstellen.";

fn stamp(m: &Metadata) -> (u64, u64, u64, u64, i64, i64, i64, i64) {
    (
        m.dev(),
        m.ino(),
        m.nlink(),
        m.len(),
        m.mtime(),
        m.mtime_nsec(),
        m.ctime(),
        m.ctime_nsec(),
    )
}

fn read(file: &File, kind: Kind, pipe: bool) -> Option<Zeroizing<Vec<u8>>> {
    let before = file.metadata().ok()?;
    let limit = kind.max_bytes();
    if before.is_file() {
        if before.nlink() != 1 || !(1..=limit as u64).contains(&before.len()) {
            return None;
        }
    } else if !pipe || !before.file_type().is_fifo() {
        return None;
    }
    let mut buffer = Zeroizing::new(Vec::new());
    file.take(limit as u64 + 1).read_to_end(&mut buffer).ok()?;
    if buffer.is_empty() || buffer.len() > limit {
        return None;
    }
    if before.is_file()
        && (buffer.len() as u64 != before.len() || stamp(&before) != stamp(&file.metadata().ok()?))
    {
        return None;
    }
    Some(buffer)
}

fn prepare(file: &File, kind: Kind, draft: &str, pipe: bool) -> Option<Zeroizing<String>> {
    let bytes = read(file, kind, pipe)?;
    let document = AssistantArtifactDraft::from_bytes(&bytes, kind).ok()?;
    document.append_to(draft).ok().map(Zeroizing::new)
}

/// A descriptor selected by the operator. There is deliberately no command
/// line option for a local path, upload target, message or auto-send.
pub(super) fn local(input: Input, printer: &Printer) -> Result<(), String> {
    let kind = match input {
        Input::Text => Kind::Text,
        Input::Image => Kind::Image,
        Input::File => Kind::File,
    };
    let file = File::from(
        io::stdin()
            .as_fd()
            .try_clone_to_owned()
            .map_err(|_| INVALID)?,
    );
    let draft = prepare(&file, kind, "", true).ok_or(INVALID)?;
    // JSON escaping makes CR, tab, and all line boundaries unambiguous in
    // terminal output. The JSON value is the exact unescaped draft.
    let quoted = serde_json::to_string(draft.as_str()).map_err(|_| INVALID)?;
    printer.value(&format!("Lokaler Entwurf · nicht gesendet\n{quoted}\nVollständig prüfen und bei Bedarf als Nachricht mit aktuellem Verlaufsbeleg senden."),
        serde_json::json!({"draft":draft.as_str(),"sent":false}))
}

/// The path is entered only on the local, private full-screen surface.
/// Pin the directory, reject special entries before open, recheck after read.
pub(super) fn selected(path: &str, source: DocumentKind, draft: &str) -> Option<Zeroizing<String>> {
    let kind = match source {
        DocumentKind::Text => Kind::Text,
        DocumentKind::Image => Kind::Image,
        DocumentKind::File => Kind::File,
    };
    if path.is_empty()
        || path.len() > 4096
        || path.ends_with('/')
        || path.ends_with("/.")
        || path.chars().any(char::is_control)
    {
        return None;
    }
    let path = Path::new(path);
    let (anchor, relative) = if path.is_absolute() {
        (Path::new("/"), path.strip_prefix("/").ok()?)
    } else {
        (Path::new("."), path)
    };
    let root = open_dir_anchor_nofollow(anchor).ok()?;
    let parent = relative.parent()?;
    let directory = if parent.as_os_str().is_empty() {
        File::from(root)
    } else {
        open_beneath(root.as_fd(), parent, OpenMode::read_only()).ok()?
    };
    let name = Path::new(relative.file_name()?);
    if entry_type_at(directory.as_fd(), name).ok()?? != EntryType::File {
        return None;
    }
    let file = open_beneath(directory.as_fd(), name, OpenMode::read_only()).ok()?;
    let message = prepare(&file, kind, draft, false)?;
    same_file_at(directory.as_fd(), name, &file)
        .ok()?
        .then_some(message)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{fs, os::unix::fs::symlink};
    type TestResult = Result<(), Box<dyn std::error::Error>>;

    #[test]
    fn local_review_never_takes_paths_links_or_devices_into_a_message() -> TestResult {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("private-name.txt");
        fs::write(&path, "visible excerpt")?;
        let name = path.to_str().ok_or("utf8")?;
        let draft = selected(name, DocumentKind::Text, "question").ok_or("draft")?;
        assert!(draft.starts_with("question\n\n[Local text"));
        assert!(draft.ends_with("visible excerpt"));
        assert!(!draft.contains("private-name"));
        let reference = selected(name, DocumentKind::File, "").ok_or("reference")?;
        assert!(!reference.contains("visible excerpt") && !reference.contains("private-name"));
        assert!(selected(name, DocumentKind::Image, "").is_none());
        assert!(selected(&format!("{name}/."), DocumentKind::File, "").is_none());
        assert!(selected(name, DocumentKind::Text, "/prefer").is_none());
        let link = dir.path().join("link");
        symlink(&path, &link)?;
        assert!(selected(link.to_str().ok_or("utf8")?, DocumentKind::File, "").is_none());
        let folder_link = dir.path().join("folder");
        symlink(dir.path(), &folder_link)?;
        assert!(
            selected(
                folder_link
                    .join("private-name.txt")
                    .to_str()
                    .ok_or("utf8")?,
                DocumentKind::File,
                ""
            )
            .is_none()
        );
        fs::hard_link(&path, dir.path().join("other"))?;
        assert!(selected(name, DocumentKind::File, "").is_none());
        assert!(selected("/dev/zero", DocumentKind::File, "").is_none());
        assert!(selected("../outside", DocumentKind::File, "").is_none());
        Ok(())
    }

    #[test]
    fn bounded_input_rejects_empty_oversize_and_malformed_text() -> TestResult {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("doc");
        for bad in [vec![], vec![b'a'; 2049], vec![0xff], vec![b'a', 0x1b]] {
            fs::write(&path, bad)?;
            assert!(prepare(&File::open(&path)?, Kind::Text, "", true).is_none());
        }
        let file = File::create(&path)?;
        file.set_len(8 * 1024 * 1024 + 1)?;
        assert!(prepare(&File::open(&path)?, Kind::File, "", true).is_none());
        Ok(())
    }
}
