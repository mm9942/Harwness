use std::{fs, os::unix::fs::PermissionsExt as _, path::PathBuf};

use harw_types::ContentDigest;
use jiff::Timestamp;

use super::{
    storage::{FILE, MAX_MARKS, MAX_NAMED, Mark, Row, Threads, Writer, new_id, read},
    *,
};
use crate::{
    personal_uia_policy::tests::{TestResult, instance},
    personal_uia_provision::{STORE, open_private},
};

fn fixture() -> TestResult<(tempfile::TempDir, PathBuf, File, PersonalUiaRecord)> {
    let (root, remote, record) = instance()?;
    let path = remote.join(STORE);
    let directory = open_private(&path)?;
    Ok((root, path, directory, record))
}

fn digest(value: &str) -> ContentDigest {
    ContentDigest::of(value.as_bytes())
}

fn added(threads: Threads, name: &str) -> TestResult<Threads> {
    let id = new_id()?;
    let mark = Mark {
        id: digest(id.as_str()),
        content: digest(name),
        thread: id.clone(),
    };
    let row = Row {
        id,
        name: name.to_owned(),
        revision: 1,
        archived: false,
        created_at: Timestamp::now(),
    };
    Ok(threads.commit(row, mark)?)
}

fn archived(threads: Threads, index: usize) -> TestResult<Threads> {
    let mut row = threads.rows[index].clone();
    row.archived = true;
    row.revision += 1;
    let mark = Mark {
        id: digest(&format!("archive-{index}")),
        content: digest("archive"),
        thread: row.id.clone(),
    };
    Ok(threads.commit(row, mark)?)
}

#[test]
fn a_missing_file_is_an_empty_list_and_a_damaged_one_an_error() -> TestResult {
    let (_root, path, directory, record) = fixture()?;
    let key = &record.instance;
    assert!(read(&directory, key)? == Threads::default());
    assert!(!path.join(FILE).exists());
    let stored = added(Threads::default(), "Reise")?;
    Writer::begin(&directory, key)?.save(&stored, || true)?;
    assert!(read(&directory, key)? == stored);
    let bytes = fs::read(path.join(FILE))?;
    assert!(!bytes.windows(5).any(|part| part == b"Reise"));

    // The file of one assistant is not the list of another one.
    let mut other = key.clone();
    other.scope.user_id = "u_20000000000000000000000000000000".into();
    assert!(read(&directory, &other).is_err());
    fs::write(path.join(FILE), &bytes[..bytes.len() / 2])?;
    fs::set_permissions(path.join(FILE), fs::Permissions::from_mode(0o600))?;
    assert!(read(&directory, key).is_err());
    assert!(open_rows(&directory, key).is_err());
    assert!(sessions(&directory, &record).is_err());
    Ok(())
}

#[test]
fn the_longest_list_fits_and_one_more_is_refused() -> TestResult {
    let (_root, _path, directory, record) = fixture()?;
    let key = &record.instance;
    let name = "\u{1F30D}".repeat(80);
    let mut threads = Threads::default();
    for _ in 0..MAX_NAMED {
        threads = added(threads, &name)?;
    }
    for device in 0..80 {
        let thread = threads.rows[device % MAX_NAMED].id.clone();
        threads = threads.select(digest(&format!("device-{device}")), Some(&thread));
    }
    let writer = Writer::begin(&directory, key)?;
    writer.save(&threads, || true)?;
    let stored = writer.read()?;
    assert!(stored == threads);
    assert!(
        stored
            .committed(digest(stored.rows[0].id.as_str()))
            .is_none()
    );
    let recent = &stored.rows[MAX_NAMED - MAX_MARKS];
    assert!(stored.committed(digest(recent.id.as_str())).is_some());
    // The oldest selections are gone, the newest stay.
    assert!(stored.active(digest("device-0")).is_none());
    assert!(stored.active(digest("device-79")).is_some());
    assert!(writer.save(&added(threads, "one more")?, || true).is_err());
    assert!(writer.read()? == stored);
    Ok(())
}

#[test]
fn a_revoked_right_and_a_second_writer_change_nothing() -> TestResult {
    let (_root, _path, directory, record) = fixture()?;
    let key = &record.instance;
    let stored = added(Threads::default(), "Reise")?;
    let writer = Writer::begin(&directory, key)?;
    assert!(writer.save(&stored, || false).is_err());
    assert!(matches!(
        Writer::begin(&directory, key),
        Err(HostError::Busy(_))
    ));
    drop(writer);
    assert!(read(&directory, key)? == Threads::default());
    Ok(())
}

#[test]
fn an_archived_conversation_stays_known_with_its_session() -> TestResult {
    let (_root, _path, directory, record) = fixture()?;
    let key = &record.instance;
    let threads = added(added(Threads::default(), "First")?, "Second")?;
    let threads = archived(added(threads, "Third")?, 1)?;
    Writer::begin(&directory, key)?.save(&threads, || true)?;
    let names: Vec<_> = open_rows(&directory, key)?
        .into_iter()
        .map(|(_, name)| name)
        .collect();
    assert_eq!(names, ["Third", "First"]);
    let second = ThreadId::from_str(threads.rows[1].id.as_str());
    let found = find(&directory, key, &second)?.ok_or("archived thread")?;
    assert!(found.archived);
    assert!(find(&directory, key, &ThreadId::from_str("thread-unknown"))?.is_none());
    let all = sessions(&directory, &record)?;
    assert_eq!(all.len(), 3);
    assert!(all.iter().all(|session| record.may_name_session(session)));
    assert!(all.contains(&ThreadKey::of(&record, &second)?.session()));
    Ok(())
}
