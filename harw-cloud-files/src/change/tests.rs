use super::*;
use crate::{
    admin::LocalCommand,
    policy::{Revoke, TrashItem, WriteConsent},
};
use harw_protocol::{cloud_files::EntryKind, cloud_files_v2::TrashEntry};
use std::{
    cell::Cell,
    fs,
    os::unix::fs::{PermissionsExt, symlink},
};

const DAY: i64 = 24 * 60 * 60;

fn refused(refusal: HostRefusal) -> io::Error {
    io::Error::other(format!("{refusal:?}"))
}
fn device(name: &str, key: u8) -> Recipient {
    Recipient {
        tenant: "tenant".into(),
        device: name.into(),
        fingerprint: [key; 32],
    }
}
/// The Owner role stays, and `hook` runs at the given question for it. The
/// second question of most operations comes directly before the commit.
fn at_question(number: u32, hook: impl Fn()) -> impl Fn() -> bool {
    let asked = Cell::new(0);
    move || {
        asked.set(asked.get() + 1);
        if asked.get() == number {
            hook();
        }
        true
    }
}

struct Fixture {
    _temp: tempfile::TempDir,
    top: PathBuf,
    home: PathBuf,
    /// Another connection, as the local command has it.
    admin: Policy,
    policy: Policy,
    account: Account,
    filesystem: Option<Account>,
    phone: Recipient,
    id: String,
}
impl Fixture {
    fn new() -> io::Result<Self> {
        Self::with_private(None)
    }
    /// `private` is a private folder, relative to the home.
    fn with_private(private: Option<&str>) -> io::Result<Self> {
        let temp = tempfile::tempdir()?;
        let top = temp.path().canonicalize()?;
        let (home, state) = (top.join("home"), top.join("state"));
        fs::create_dir(&state)?;
        fs::set_permissions(&state, fs::Permissions::from_mode(0o700))?;
        fs::create_dir_all(home.join("Documents"))?;
        let mut protected = vec![state.clone()];
        if let Some(private) = private {
            fs::create_dir_all(home.join(private))?;
            protected.push(home.join(private));
        }
        let account = Account::at(home.clone(), protected, rustix::process::geteuid().as_raw())?;
        let admin = Policy::initialize(&state, "source")?;
        let policy = Policy::open(&state, "source")?;
        let mut fixture = Self {
            _temp: temp,
            top,
            home,
            admin,
            policy,
            account,
            filesystem: None,
            phone: device("phone", 1),
            id: String::new(),
        };
        fixture.id = fixture.share("Documents", &fixture.phone)?;
        fixture.allow(&fixture.id)?;
        Ok(fixture)
    }
    fn share(&self, relative: &str, to: &Recipient) -> io::Result<String> {
        let root = if relative == "/" {
            File::open(&self.top)?
        } else {
            self.account.open_root(Path::new(relative))?
        };
        let export = Export {
            id: String::new(),
            label: "Folder".into(),
            relative: relative.into(),
            identity: root_identity(&root)?,
            generation: String::new(),
        };
        self.admin.share(&export, std::slice::from_ref(to))
    }
    fn allow(&self, id: &str) -> io::Result<()> {
        let consent =
            WriteConsent::local(LocalCommand::for_test(), self.phone.clone(), id.to_owned());
        self.admin.allow_writing(consent).map_err(refused)
    }
    fn host(&self) -> ChangeHost<'_> {
        ChangeHost {
            policy: &self.policy,
            account: &self.account,
            filesystem: self.filesystem.as_ref(),
            enrolled: None,
        }
    }
    fn apply(&self, change: &Change) -> Result<ChangeResult> {
        self.apply_with(&|| true, change)
    }
    fn apply_with(&self, owner: &dyn Fn() -> bool, change: &Change) -> Result<ChangeResult> {
        apply_change(&self.host(), &self.phone, owner, change)
    }
    fn clean_up(&self) -> io::Result<()> {
        clean_up(&self.host(), |_| true)
    }
    fn path(&self, path: &str) -> PathBuf {
        self.home.join("Documents").join(path)
    }
    fn write(&self, path: &str, text: &str) -> io::Result<()> {
        fs::write(self.path(path), text)
    }
    fn read(&self, path: &str) -> io::Result<String> {
        fs::read_to_string(self.path(path))
    }
    fn change(&self, id: &str, path: &str, expected: Expected, op: ChangeOp) -> Change {
        Change {
            change_id: id.into(),
            origin: FileOrigin {
                export: self.id.clone(),
                path: path.into(),
            },
            expected,
            op,
        }
    }
    /// For a new file, folder or restored item.
    fn new_entry(&self, id: &str, path: &str, op: ChangeOp) -> Change {
        self.change(id, path, Expected::Absent, op)
    }
    /// For an existing file or folder in its present state.
    fn existing(&self, id: &str, path: &str, op: ChangeOp) -> io::Result<Change> {
        let expected = Expected::Revision {
            revision: revision(&fs::symlink_metadata(self.path(path))?),
            digest: None,
        };
        Ok(self.change(id, path, expected, op))
    }
    /// Runs SQL on the policy database, for example to make a row older.
    fn sql(&self, statement: &str) -> io::Result<()> {
        rusqlite::Connection::open(self.top.join("state/harw-cloud-files.sqlite3"))
            .and_then(|db| db.execute_batch(statement))
            .map_err(io::Error::other)
    }
    fn audits(&self, action: &str, outcome: &str) -> io::Result<usize> {
        let rows = self.policy.audit_list()?;
        Ok(rows
            .iter()
            .map(|row| row.split(' ').collect::<Vec<_>>())
            .filter(|row| row.get(1) == Some(&action) && row.get(5) == Some(&outcome))
            .count())
    }
    /// No hidden object of the host is left anywhere below the export.
    fn assert_tidy(&self) -> io::Result<()> {
        let mut folders = vec![self.home.join("Documents")];
        while let Some(folder) = folders.pop() {
            for entry in fs::read_dir(folder)? {
                let entry = entry?;
                let name = entry.file_name();
                assert!(!name.to_string_lossy().starts_with(".harw-"), "{name:?}");
                if entry.file_type()?.is_dir() {
                    folders.push(entry.path());
                }
            }
        }
        Ok(())
    }
    /// Journals `change` as started with the object at `place`.
    fn start(&self, change: &Change, place: &Path) -> io::Result<()> {
        let digest = request_digest(change).map_err(refused)?;
        let folder = File::open(place.parent().unwrap_or(Path::new("/")))?;
        let object = identity_at(&folder, place.file_name().unwrap_or_default())?;
        assert!(object.is_some());
        let entry = ChangeEntry {
            change_id: &change.change_id,
            export: &change.origin.export,
            action: action(&change.op),
            digest: &digest,
            temporary: object,
        };
        let begun = self
            .policy
            .begin_change(&self.phone, true, &entry)
            .map_err(refused)?;
        assert!(begun.is_none());
        Ok(())
    }
}
fn tag(change: &Change) -> io::Result<String> {
    Ok(hex::encode(&request_digest(change).map_err(refused)?[..16]))
}
fn create(text: &str) -> ChangeOp {
    ChangeOp::CreateFile { text: text.into() }
}
fn full(text: &str) -> ChangeOp {
    ChangeOp::EditText(TextChange::Full { text: text.into() })
}
fn exact(old: &str, new: &str) -> ChangeOp {
    ChangeOp::EditText(TextChange::Exact {
        old: old.into(),
        new: new.into(),
        replace_all: false,
    })
}
fn rename(name: &str) -> ChangeOp {
    ChangeOp::Rename { name: name.into() }
}
fn move_to(to: &str) -> ChangeOp {
    ChangeOp::Move { to: to.into() }
}
fn delete(permanent: bool, include_hidden: bool) -> ChangeOp {
    ChangeOp::Delete {
        permanent,
        include_hidden,
    }
}

#[test]
fn every_operation_works_and_leaves_nothing_behind() -> io::Result<()> {
    let f = Fixture::new()?;
    let run = |change: Change| f.apply(&change).map_err(refused);
    let made = run(f.new_entry("c1", "note.txt", create("one two")))?;
    assert_eq!(f.read("note.txt")?, "one two");
    assert!(made.origin.is_some_and(|origin| origin.path == "note.txt"));
    assert_eq!(made.digest, Some(blake3::hash(b"one two").into()));
    let now = |path: &str| fs::symlink_metadata(f.path(path)).map(|m| Some(revision(&m)));
    assert_eq!(made.revision, now("note.txt")?);

    fs::set_permissions(f.path("note.txt"), fs::Permissions::from_mode(0o640))?;
    let edited = run(f.existing("c2", "note.txt", exact("two", "three"))?)?;
    assert_eq!(f.read("note.txt")?, "one three");
    assert_eq!(edited.revision, now("note.txt")?);
    let mode = fs::metadata(f.path("note.txt"))?.permissions().mode();
    assert_eq!(mode & 0o7777, 0o640);

    run(f.new_entry("c3", "sub", ChangeOp::CreateFolder))?;
    let named = run(f.existing("c4", "note.txt", rename("list.txt"))?)?;
    assert_eq!(named.revision, now("list.txt")?);
    assert_eq!(named.digest, None);
    let moved = run(f.existing("c5", "list.txt", move_to("sub/list.txt"))?)?;
    assert!(
        moved
            .origin
            .is_some_and(|origin| origin.path == "sub/list.txt")
    );
    assert_eq!(f.read("sub/list.txt")?, "one three");
    run(f.existing("c6", "sub", rename("folder"))?)?;

    let trashed = run(f.existing("c7", "folder/list.txt", delete(false, false))?)?;
    assert!(trashed.origin.is_none() && trashed.revision.is_none());
    let trash_id = trashed.trash_id.unwrap_or_default();
    assert!(!f.path("folder/list.txt").exists());
    let place = f.home.join(".harw-trash").join(&trash_id);
    assert!(place.join("list.txt").exists());
    let restore = ChangeOp::Restore {
        trash_id: trash_id.clone(),
    };
    run(f.new_entry("c8", "back.txt", restore))?;
    assert_eq!(f.read("back.txt")?, "one three");
    assert!(!place.exists());

    let purged = f.existing("c9", "folder", delete(false, false))?;
    let trash_id = run(purged.clone())?.trash_id.unwrap_or_default();
    let purge = ChangeOp::Purge {
        trash_id: trash_id.clone(),
    };
    // The recorded revision counts, not the present one of the item.
    let gone = run(f.change("c10", "folder", purged.expected, purge))?;
    assert!(gone == empty_result("c10"));
    run(f.existing("c11", "back.txt", delete(true, false))?)?;
    assert!(!f.path("back.txt").exists());
    assert_eq!(fs::read_dir(f.home.join(".harw-trash"))?.count(), 0);
    let (rows, _) = f
        .policy
        .list_trash(&f.phone, true, &f.id, None)
        .map_err(refused)?;
    assert!(rows.is_empty());
    for word in [
        "create",
        "create-folder",
        "edit",
        "rename",
        "move",
        "delete",
        "restore",
        "purge",
        "delete-permanently",
    ] {
        assert!(f.audits(word, "allow")? > 0, "{word}");
    }
    f.assert_tidy()
}

#[test]
fn another_state_of_the_file_is_never_overwritten() -> io::Result<()> {
    let f = Fixture::new()?;
    f.write("a.txt", "first")?;
    let stale = f.existing("c1", "a.txt", full("mine"))?;
    f.write("a.txt", "longer than before")?;
    assert_eq!(f.apply(&stale), Err(HostRefusal::Changed));
    // The metadata fits, but the content that was read does not.
    let mut wrong = f.existing("c2", "a.txt", full("mine"))?;
    if let Expected::Revision { digest, .. } = &mut wrong.expected {
        *digest = Some([9; 32]);
    }
    assert_eq!(f.apply(&wrong), Err(HostRefusal::Changed));
    // Written by a local program between staging and commit.
    let edit = f.existing("c3", "a.txt", full("mine"))?;
    let hook = at_question(2, || f.write("a.txt", "somebody else's").unwrap());
    assert_eq!(f.apply_with(&hook, &edit), Err(HostRefusal::Changed));
    assert_eq!(f.read("a.txt")?, "somebody else's");
    assert_eq!(f.audits("edit", "deny")?, 3);
    f.assert_tidy()
}

#[test]
fn a_right_that_ends_before_the_commit_changes_nothing() -> io::Result<()> {
    let f = Fixture::new()?;
    f.write("a.txt", "old")?;
    let edit = f.existing("c1", "a.txt", full("new"))?;
    let hook = at_question(2, || f.admin.revoke_writing(&f.phone, &f.id).unwrap());
    assert_eq!(f.apply_with(&hook, &edit), Err(HostRefusal::NotWritable));
    assert_eq!(f.read("a.txt")?, "old");
    f.assert_tidy()?;
    // Any other change of the grants only asks for a reload.
    f.allow(&f.id)?;
    let edit = f.existing("c2", "a.txt", full("new"))?;
    let hook = at_question(2, || {
        f.share("Documents", &f.phone).unwrap();
    });
    assert_eq!(f.apply_with(&hook, &edit), Err(HostRefusal::Reload));
    assert_eq!(f.read("a.txt")?, "old");
    assert!(f.apply(&edit).is_ok());

    // Confirmed on an Owner device that loses the role meanwhile.
    fs::create_dir(f.home.join("Pictures"))?;
    let id = f.share("Pictures", &f.phone)?;
    let consent = WriteConsent::owner(f.phone.clone(), id.clone(), || true);
    f.policy
        .allow_writing(consent.ok_or_else(|| io::Error::other("consent"))?)
        .map_err(refused)?;
    let mut change = f.new_entry("c3", "a.txt", create("new"));
    change.origin.export = id;
    let asked = Cell::new(false);
    let owner = || !asked.replace(true);
    assert_eq!(f.apply_with(&owner, &change), Err(HostRefusal::NotWritable));
    assert_eq!(fs::read_dir(f.home.join("Pictures"))?.count(), 0);
    f.admin.revoke(Revoke::All)?;
    assert_eq!(f.apply(&change), Err(HostRefusal::NotShared));
    Ok(())
}

#[test]
fn links_and_exchanged_folders_lead_nowhere() -> io::Result<()> {
    let f = Fixture::new()?;
    let outside = f.top.join("outside");
    fs::create_dir(&outside)?;
    fs::write(outside.join("a.txt"), "outside")?;
    symlink(&outside, f.path("link"))?;
    symlink(outside.join("a.txt"), f.path("alias.txt"))?;
    f.write("hard.txt", "two names")?;
    fs::hard_link(f.path("hard.txt"), f.path("other.txt"))?;
    for (id, path) in [
        ("c1", "alias.txt"),
        ("c2", "hard.txt"),
        ("c3", "link/a.txt"),
    ] {
        let edit = f.existing(id, path, full("mine"))?;
        assert_eq!(f.apply(&edit), Err(HostRefusal::Changed), "{path}");
        let away = f.existing(id, path, delete(true, true))?;
        assert_eq!(f.apply(&away), Err(HostRefusal::Changed), "{path}");
    }
    let through = f.new_entry("c4", "link/new.txt", create("x"));
    assert_eq!(f.apply(&through), Err(HostRefusal::Changed));
    assert_eq!(fs::read_dir(&outside)?.count(), 1);
    assert_eq!(fs::read_to_string(outside.join("a.txt"))?, "outside");

    // The target or its folder is exchanged directly before the commit.
    f.write("b.txt", "old")?;
    let edit = f.existing("c5", "b.txt", full("new"))?;
    let hook = at_question(2, || {
        fs::remove_file(f.path("b.txt")).unwrap();
        symlink(outside.join("a.txt"), f.path("b.txt")).unwrap();
    });
    assert_eq!(f.apply_with(&hook, &edit), Err(HostRefusal::Changed));
    assert!(f.path("b.txt").is_symlink());
    fs::create_dir(f.path("sub"))?;
    f.write("sub/a.txt", "old")?;
    let edit = f.existing("c6", "sub/a.txt", full("new"))?;
    let hook = at_question(2, || {
        fs::rename(f.path("sub"), f.path("aside")).unwrap();
        symlink(&outside, f.path("sub")).unwrap();
    });
    assert_eq!(f.apply_with(&hook, &edit), Err(HostRefusal::Changed));
    assert_eq!(f.read("aside/a.txt")?, "old");
    assert_eq!(fs::read_to_string(outside.join("a.txt"))?, "outside");
    assert_eq!(fs::read_dir(&outside)?.count(), 1);
    f.assert_tidy()
}

#[test]
fn hidden_and_credential_names_are_neither_source_nor_target() -> io::Result<()> {
    let f = Fixture::new()?;
    f.write("plain.txt", "x")?;
    fs::create_dir(f.path("folder"))?;
    for (index, name) in [".profile", "credentials.json", "server.key"]
        .into_iter()
        .enumerate()
    {
        let id = |part: &str| format!("{part}{index}");
        let made = f.new_entry(&id("create"), name, create("x"));
        assert_eq!(f.apply(&made), Err(HostRefusal::Unsupported), "{name}");
        let named = f.existing(&id("rename"), "plain.txt", rename(name))?;
        assert_eq!(f.apply(&named), Err(HostRefusal::Unsupported), "{name}");
        let moved = format!("folder/{name}");
        let moved = f.existing(&id("move"), "plain.txt", move_to(&moved))?;
        assert_eq!(f.apply(&moved), Err(HostRefusal::Unsupported), "{name}");
        f.write(name, "private")?;
        for (part, op) in [
            ("edit", full("x")),
            ("show", rename("shown.txt")),
            ("delete", delete(true, true)),
        ] {
            let change = f.existing(&id(part), name, op)?;
            assert_eq!(f.apply(&change), Err(HostRefusal::Changed), "{name}");
        }
        assert_eq!(f.read(name)?, "private");
    }
    // A document may start with a dot. A folder like that is never served.
    let draft = f.new_entry("c1", ".draft", create("x"));
    assert!(f.apply(&draft).is_ok());
    let hidden = f.new_entry("c2", ".hidden", ChangeOp::CreateFolder);
    assert_eq!(f.apply(&hidden), Err(HostRefusal::Unsupported));
    let hidden = f.existing("c3", "folder", rename(".hidden"))?;
    assert_eq!(f.apply(&hidden), Err(HostRefusal::Unsupported));

    let away = f.existing("c4", "plain.txt", delete(false, false))?;
    let trash_id = f.apply(&away).map_err(refused)?.trash_id;
    let restore = ChangeOp::Restore {
        trash_id: trash_id.unwrap_or_default(),
    };
    let back = f.new_entry("c5", ".profile2", restore);
    assert_eq!(f.apply(&back), Err(HostRefusal::Unsupported));
    // Nor is a folder moved into itself, or anything into a missing folder.
    let inside = f.existing("c6", "folder", move_to("folder/deep"))?;
    assert_eq!(f.apply(&inside), Err(HostRefusal::Unsupported));
    let nowhere = f.existing("c7", "folder", move_to("missing/folder"))?;
    assert_eq!(f.apply(&nowhere), Err(HostRefusal::Changed));
    f.assert_tidy()
}

#[test]
fn a_target_that_appears_is_kept() -> io::Result<()> {
    let f = Fixture::new()?;
    f.write("a.txt", "a")?;
    let away = f.existing("c1", "a.txt", delete(false, false))?;
    let trash_id = f.apply(&away).map_err(refused)?.trash_id;
    let trash_id = trash_id.unwrap_or_default();
    f.write("b.txt", "b")?;
    // A restore also asks for the role when it reads the trash.
    for (id, question, change) in [
        ("n1", 2, f.new_entry("c2", "n1", create("mine"))),
        ("n2", 2, f.new_entry("c3", "n2", ChangeOp::CreateFolder)),
        ("n3", 2, f.existing("c4", "b.txt", rename("n3"))?),
        (
            "n4",
            3,
            f.new_entry(
                "c5",
                "n4",
                ChangeOp::Restore {
                    trash_id: trash_id.clone(),
                },
            ),
        ),
    ] {
        let hook = at_question(question, || f.write(id, "theirs").unwrap());
        assert_eq!(f.apply_with(&hook, &change), Err(HostRefusal::Exists));
        assert_eq!(f.read(id)?, "theirs");
        // The same request again: certainly nothing had happened.
        assert_eq!(f.apply(&change), Err(HostRefusal::Exists));
    }
    assert_eq!(f.read("b.txt")?, "b");
    let item = f.home.join(".harw-trash").join(trash_id).join("a.txt");
    assert_eq!(fs::read_to_string(item)?, "a");
    f.assert_tidy()
}

#[test]
fn the_same_request_changes_once() -> io::Result<()> {
    let f = Fixture::new()?;
    let change = f.new_entry("c1", "a.txt", create("text"));
    let first = f.apply(&change).map_err(refused)?;
    fs::remove_file(f.path("a.txt"))?;
    assert!(f.apply(&change).is_ok_and(|again| again == first));
    assert!(!f.path("a.txt").exists());
    assert_eq!(f.audits("create", "allow")?, 1);
    let other = f.new_entry("c1", "a.txt", create("other"));
    assert_eq!(f.apply(&other), Err(HostRefusal::Conflict));

    f.write("b.txt", "x")?;
    let change = f.existing("c2", "b.txt", exact("x", "xx"))?;
    let results = std::thread::scope(|scope| {
        [0, 1]
            .map(|_| scope.spawn(|| f.apply(&change)))
            .map(|thread| thread.join().unwrap())
    });
    assert!(results[0].is_ok());
    assert_eq!(results[0], results[1]);
    assert_eq!(f.read("b.txt")?, "xx");
    assert_eq!(f.audits("edit", "allow")?, 1);
    f.assert_tidy()
}

#[test]
fn a_busy_change_is_not_run_twice() {
    let turn = Turn::take("busy-test", Duration::ZERO);
    assert!(turn.is_ok());
    assert!(matches!(
        Turn::take("busy-test", Duration::ZERO),
        Err(HostRefusal::Busy)
    ));
    drop(turn);
    assert!(Turn::take("busy-test", Duration::ZERO).is_ok());
}

#[test]
fn after_a_crash_the_place_of_the_object_decides() -> io::Result<()> {
    let f = Fixture::new()?;
    let hidden = |mark: &str, change: &Change| -> io::Result<PathBuf> {
        Ok(f.path(&format!("{mark}{}", tag(change)?)))
    };
    // Still staged: nothing had happened, so the change runs.
    let change = f.new_entry("c1", "a.txt", create("text"));
    let staged = hidden(NEW, &change)?;
    fs::write(&staged, "te")?;
    f.start(&change, &staged)?;
    let result = f.apply(&change).map_err(refused)?;
    assert!(result.revision.is_some());
    assert_eq!(f.read("a.txt")?, "text");
    assert_eq!(f.audits("create", "allow")?, 1);

    // Already at its target: only the answer was missing.
    let change = f.new_entry("c2", "b.txt", create("text"));
    f.write("b.txt", "text")?;
    f.start(&change, &f.path("b.txt"))?;
    let inode = fs::metadata(f.path("b.txt"))?.ino();
    let result = f.apply(&change).map_err(refused)?;
    assert_eq!(result.digest, Some(blake3::hash(b"text").into()));
    let metadata = fs::metadata(f.path("b.txt"))?;
    assert_eq!(result.revision, Some(revision(&metadata)));
    assert_eq!(metadata.ino(), inode);
    assert!(f.apply(&change).is_ok_and(|again| again == result));

    // Written since then: the device must read again before its next edit.
    let change = f.new_entry("c3", "c.txt", create("text"));
    f.write("c.txt", "text and more")?;
    f.start(&change, &f.path("c.txt"))?;
    let result = f.apply(&change).map_err(refused)?;
    assert!(result.origin.is_some());
    assert!(result.revision.is_none() && result.digest.is_none());
    f.write("d.txt", "one")?;
    let change = f.existing("c4", "d.txt", exact("one", "two"))?;
    f.write("d.txt", "two")?;
    f.start(&change, &f.path("d.txt"))?;
    let result = f.apply(&change).map_err(refused)?;
    assert!(result.revision.is_none() && result.digest.is_none());

    // Nowhere: never run again, and the answer stays.
    let change = f.new_entry("c5", "e.txt", create("text"));
    let staged = hidden(NEW, &change)?;
    fs::write(&staged, "text")?;
    f.start(&change, &staged)?;
    // Kept, so that its inode is not used again.
    fs::rename(&staged, f.top.join("kept"))?;
    for _ in 0..2 {
        assert_eq!(f.apply(&change), Err(HostRefusal::OutcomeUnknown));
    }
    assert!(!f.path("e.txt").exists());
    assert_eq!(f.audits("create", "unknown")?, 1);
    assert_eq!(f.audits("create", "deny")?, 0);

    // A crash before the journal entry leaves only a hidden object.
    let change = f.new_entry("c6", "f.txt", create("text"));
    fs::write(hidden(NEW, &change)?, "te")?;
    assert!(f.apply(&change).is_ok());
    assert_eq!(f.read("f.txt")?, "text");
    f.assert_tidy()
}

#[test]
fn an_interrupted_rename_or_deletion_is_finished_or_repeated() -> io::Result<()> {
    let f = Fixture::new()?;
    f.write("a.txt", "a")?;
    let change = f.existing("c1", "a.txt", rename("b.txt"))?;
    f.start(&change, &f.path("a.txt"))?;
    fs::rename(f.path("a.txt"), f.path("b.txt"))?;
    let result = f.apply(&change).map_err(refused)?;
    assert!(result.origin.is_some_and(|origin| origin.path == "b.txt"));
    assert!(result.revision.is_none());

    // Stopped after the trash row, before the journal.
    let change = f.existing("c2", "b.txt", delete(false, false))?;
    let id = tag(&change)?;
    let trash = f.home.join(".harw-trash");
    let record = |change: &Change, id: &str, name: &str| -> io::Result<()> {
        fs::create_dir_all(trash.join(id))?;
        fs::set_permissions(&trash, fs::Permissions::from_mode(0o700))?;
        let item = TrashItem {
            entry: TrashEntry {
                trash_id: id.into(),
                origin: change.origin.clone(),
                kind: EntryKind::File,
                size: Some(1),
                revision: "r1".into(),
                deleted_at_ms: 1_700_000_000_000,
            },
            place: Path::new(TRASH).join(id).join(name),
        };
        f.policy
            .record_trash(&f.phone, true, &item)
            .map_err(refused)
    };
    record(&change, &id, "b.txt")?;
    let result = f.apply(&change).map_err(refused)?;
    assert_eq!(result.trash_id, Some(id.clone()));
    assert_eq!(fs::read_to_string(trash.join(&id).join("b.txt"))?, "a");

    // Stopped after the move into the trash.
    f.write("c.txt", "c")?;
    let change = f.existing("c3", "c.txt", delete(false, false))?;
    let id = tag(&change)?;
    record(&change, &id, "c.txt")?;
    f.start(&change, &f.path("c.txt"))?;
    fs::rename(f.path("c.txt"), trash.join(&id).join("c.txt"))?;
    let result = f.apply(&change).map_err(refused)?;
    assert_eq!(result.trash_id, Some(id.clone()));

    // Stopped after a restore: the item is back, only the rest is tidied.
    let restore = ChangeOp::Restore {
        trash_id: id.clone(),
    };
    let change = f.new_entry("c4", "c.txt", restore);
    f.start(&change, &trash.join(&id).join("c.txt"))?;
    fs::rename(trash.join(&id).join("c.txt"), f.path("c.txt"))?;
    assert!(f.apply(&change).is_ok());
    assert_eq!(f.read("c.txt")?, "c");
    assert!(!trash.join(&id).exists());
    let row = f.policy.trash_item(&f.phone, true, &id).map_err(refused)?;
    assert!(row.is_none());

    // Stopped after the item had left its place for good.
    let change = f.existing("c5", "c.txt", delete(true, false))?;
    f.start(&change, &f.path("c.txt"))?;
    let gone = f.path(&format!("{GONE}{}", tag(&change)?));
    fs::rename(f.path("c.txt"), &gone)?;
    assert!(f.apply(&change).is_ok());
    assert!(!gone.exists());
    f.assert_tidy()
}

#[test]
fn folders_with_private_content_or_an_export_stay_in_place() -> io::Result<()> {
    let mut f = Fixture::with_private(Some("Documents/box/State"))?;
    fs::create_dir_all(f.path("other/deep"))?;
    fs::create_dir_all(f.path("group/team"))?;
    let refuse = |f: &Fixture, id: &str, path: &str| -> io::Result<()> {
        for (part, op) in [
            ("rename", rename("renamed")),
            ("move", move_to("moved")),
            ("trash", delete(false, true)),
            ("delete", delete(true, true)),
        ] {
            let change = f.existing(&format!("{id}-{part}"), path, op)?;
            assert_eq!(f.apply(&change), Err(HostRefusal::HoldsPrivatePath));
        }
        assert!(f.path(path).is_dir());
        Ok(())
    };
    refuse(&f, "state", "box")?;
    // The private folder was moved after the start of the host.
    fs::rename(f.path("box/State"), f.path("other/deep/archive"))?;
    refuse(&f, "moved", "other")?;
    // The root of an export that belongs to another device.
    f.share("Documents/group/team", &device("tablet", 2))?;
    refuse(&f, "root", "group/team")?;
    refuse(&f, "above", "group")?;

    // The same folders through the filesystem export.
    f.filesystem = Some(Account::at(
        f.top.clone(),
        vec![f.top.join("state"), f.path("box/State")],
        rustix::process::geteuid().as_raw(),
    )?);
    let id = f.share("/", &f.phone)?;
    f.allow(&id)?;
    for (index, path) in ["group", "group/team", "box"].into_iter().enumerate() {
        let mut change = f.existing(&format!("full{index}"), path, delete(false, true))?;
        change.origin = FileOrigin {
            export: id.clone(),
            path: format!("home/Documents/{path}"),
        };
        assert_eq!(f.apply(&change), Err(HostRefusal::HoldsPrivatePath));
    }
    // Its trash lies in the root of that export.
    f.write("a.txt", "a")?;
    let mut change = f.existing("full", "a.txt", delete(false, false))?;
    change.origin = FileOrigin {
        export: id,
        path: "home/Documents/a.txt".into(),
    };
    let trash_id = f.apply(&change).map_err(refused)?.trash_id;
    let place = f.top.join(".harw-trash").join(trash_id.unwrap_or_default());
    assert!(place.join("a.txt").exists());
    Ok(())
}

#[test]
fn hidden_content_is_counted_before_a_folder_goes() -> io::Result<()> {
    let f = Fixture::new()?;
    fs::create_dir_all(f.path("folder/sub"))?;
    fs::create_dir_all(f.path("folder/.git/objects"))?;
    f.write("folder/seen.txt", "x")?;
    f.write("folder/server.key", "x")?;
    f.write("folder/sub/.profile", "x")?;
    let change = f.existing("c1", "folder", delete(false, false))?;
    let count = HostRefusal::HiddenContent { count: 3 };
    assert_eq!(f.apply(&change), Err(count));
    assert!(f.path("folder/seen.txt").exists());
    let change = f.existing("c2", "folder", delete(false, true))?;
    let trash_id = f.apply(&change).map_err(refused)?.trash_id;
    let place = f
        .home
        .join(".harw-trash")
        .join(trash_id.unwrap_or_default());
    assert!(place.join("folder/sub/.profile").exists());
    assert!(!f.path("folder").exists());
    Ok(())
}

/// Deletes a new file and answers its trash ID and recorded revision.
fn into_trash(f: &Fixture, name: &str) -> io::Result<(String, Expected)> {
    f.write(name, name)?;
    // A change ID has no dot.
    let change_id = format!("away-{}", name.replace('.', "-"));
    let away = f.existing(&change_id, name, delete(false, false))?;
    let id = f.apply(&away).map_err(refused)?.trash_id;
    let id = id.ok_or_else(|| io::Error::other("no trash ID"))?;
    Ok((id, away.expected))
}
fn empty_trash(trash_id: &str, count: u64) -> ChangeOp {
    ChangeOp::EmptyTrash {
        trash_id: trash_id.into(),
        count,
    }
}

#[test]
fn emptying_the_trash_removes_exactly_what_was_shown() -> io::Result<()> {
    let f = Fixture::new()?;
    let trash = f.home.join(".harw-trash");
    let left = || -> io::Result<usize> { Ok(fs::read_dir(&trash)?.count()) };
    // More than one page of the list.
    let mut newest = (String::new(), Expected::Absent);
    for number in 0..70 {
        newest = into_trash(&f, &format!("old{number}.txt"))?;
    }
    let (newest, expected) = newest;
    let (newer, _) = into_trash(&f, "newer.txt")?;
    // An entry of another export.
    fs::create_dir(f.home.join("Pictures"))?;
    let pictures = f.share("Pictures", &f.phone)?;
    f.allow(&pictures)?;
    let foreign = TrashItem {
        entry: TrashEntry {
            trash_id: "foreign".into(),
            origin: FileOrigin {
                export: pictures,
                path: "a.txt".into(),
            },
            kind: EntryKind::File,
            size: Some(1),
            revision: "r1".into(),
            deleted_at_ms: 1_700_000_000_000,
        },
        place: Path::new(TRASH).join("foreign").join("a.txt"),
    };
    f.policy
        .record_trash(&f.phone, true, &foreign)
        .map_err(refused)?;
    fs::create_dir(trash.join("foreign"))?;
    assert_eq!(left()?, 72);

    let empty = |id: &str, path: &str, expected: &Expected, count: u64| {
        f.change(id, path, expected.clone(), empty_trash(&newest, count))
    };
    let other_revision = Expected::Revision {
        revision: "other".into(),
        digest: None,
    };
    for (id, path, expected, count) in [
        ("w1", "old69.txt", &expected, 69),
        ("w2", "old69.txt", &expected, 71),
        ("w3", "old68.txt", &expected, 70),
        ("w4", "old69.txt", &other_revision, 70),
    ] {
        let wrong = empty(id, path, expected, count);
        assert_eq!(f.apply(&wrong), Err(HostRefusal::Changed), "{id}");
    }
    let unknown = f.change("w5", "old69.txt", expected.clone(), empty_trash("none", 70));
    assert_eq!(f.apply(&unknown), Err(HostRefusal::Changed));
    assert_eq!(left()?, 72);

    let change = empty("c1", "old69.txt", &expected, 70);
    assert_eq!(f.apply(&change), Ok(empty_result("c1")));
    assert_eq!(left()?, 2);
    assert!(trash.join(&newer).join("newer.txt").exists());
    assert!(trash.join("foreign").exists());
    let row = |id: &str| f.policy.trash_item(&f.phone, true, id).map_err(refused);
    assert!(row(&newest)?.is_none() && row(&newer)?.is_some());
    assert!(row("foreign")?.is_some());

    // The journal answers a repeat, also after more was deleted.
    into_trash(&f, "later.txt")?;
    assert_eq!(f.apply(&change), Ok(empty_result("c1")));
    assert_eq!(left()?, 3);
    assert_eq!(f.audits("empty-trash", "allow")?, 1);
    assert_eq!(f.audits("empty-trash", "deny")?, 5);
    f.assert_tidy()
}

#[test]
fn an_emptying_that_stops_halfway_is_never_run_again() -> io::Result<()> {
    let f = Fixture::new()?;
    let trash = f.home.join(".harw-trash");
    let left = || -> io::Result<usize> { Ok(fs::read_dir(&trash)?.count()) };
    for name in ["a.txt", "b.txt"] {
        into_trash(&f, name)?;
    }
    let (newest, expected) = into_trash(&f, "c.txt")?;
    let empty =
        |id: &str, count: u64| f.change(id, "c.txt", expected.clone(), empty_trash(&newest, count));
    // The role is asked for at the start, for the list, before and with the
    // journal entry, and then twice for every item.
    let revoke = || f.admin.revoke_writing(&f.phone, &f.id).unwrap();
    let change = empty("c1", 3);
    let before_the_first = at_question(5, revoke);
    assert_eq!(
        f.apply_with(&before_the_first, &change),
        Err(HostRefusal::NotWritable)
    );
    assert_eq!(left()?, 3);
    f.allow(&f.id)?;

    // Certainly nothing had happened, so the same request may run now.
    let before_the_second = at_question(7, revoke);
    assert_eq!(
        f.apply_with(&before_the_second, &change),
        Err(HostRefusal::OutcomeUnknown)
    );
    assert_eq!(left()?, 2);
    f.allow(&f.id)?;
    assert_eq!(f.apply(&change), Err(HostRefusal::OutcomeUnknown));
    assert_eq!(left()?, 2);

    // The process ended while it ran.
    let (newest, expected) = into_trash(&f, "d.txt")?;
    let change = f.change("c2", "d.txt", expected, empty_trash(&newest, 3));
    let digest = request_digest(&change).map_err(refused)?;
    let entry = ChangeEntry {
        change_id: &change.change_id,
        export: &change.origin.export,
        action: action(&change.op),
        digest: &digest,
        temporary: None,
    };
    let begun = f.policy.begin_change(&f.phone, true, &entry);
    assert!(begun.map_err(refused)?.is_none());
    assert_eq!(f.apply(&change), Err(HostRefusal::OutcomeUnknown));
    assert_eq!(f.apply(&change), Err(HostRefusal::OutcomeUnknown));
    assert_eq!(left()?, 3);
    f.assert_tidy()
}

#[test]
fn a_foreign_trash_is_never_used() -> io::Result<()> {
    let f = Fixture::new()?;
    f.write("a.txt", "a")?;
    let outside = f.top.join("outside");
    fs::create_dir(&outside)?;
    fs::set_permissions(&outside, fs::Permissions::from_mode(0o700))?;
    let trash = f.home.join(".harw-trash");
    symlink(&outside, &trash)?;
    let change = f.existing("c1", "a.txt", delete(false, false))?;
    assert_eq!(f.apply(&change), Err(HostRefusal::NoTrash));
    assert_eq!(fs::read_dir(&outside)?.count(), 0);
    fs::remove_file(&trash)?;
    fs::create_dir(&trash)?;
    fs::set_permissions(&trash, fs::Permissions::from_mode(0o755))?;
    assert_eq!(f.apply(&change), Err(HostRefusal::NoTrash));
    assert_eq!(fs::metadata(&trash)?.permissions().mode() & 0o777, 0o755);
    assert_eq!(f.read("a.txt")?, "a");
    Ok(())
}

#[test]
fn permanent_removal_stays_inside_the_folder() -> io::Result<()> {
    let f = Fixture::new()?;
    let outside = f.top.join("outside");
    fs::create_dir(&outside)?;
    fs::write(outside.join("kept.txt"), "kept")?;
    fs::create_dir_all(f.path("folder/locked"))?;
    f.write("folder/locked/a.txt", "x")?;
    symlink(&outside, f.path("folder/link"))?;
    symlink(outside.join("kept.txt"), f.path("folder/locked/alias"))?;
    fs::set_permissions(f.path("folder/locked"), fs::Permissions::from_mode(0o000))?;
    let change = f.existing("c1", "folder", delete(true, true))?;
    assert!(f.apply(&change).is_ok());
    assert!(!f.path("folder").exists());
    assert_eq!(fs::read_to_string(outside.join("kept.txt"))?, "kept");
    f.assert_tidy()
}

#[test]
fn a_folder_that_everybody_may_write_to_is_refused() -> io::Result<()> {
    let f = Fixture::new()?;
    fs::create_dir(f.path("shared"))?;
    f.write("shared/a.txt", "a")?;
    fs::set_permissions(f.path("shared"), fs::Permissions::from_mode(0o777))?;
    let made = f.new_entry("c1", "shared/b.txt", create("b"));
    assert_eq!(f.apply(&made), Err(HostRefusal::Unsupported));
    let moved = f.existing("c2", "shared/a.txt", move_to("a.txt"))?;
    assert_eq!(f.apply(&moved), Err(HostRefusal::Unsupported));
    assert_eq!(f.read("shared/a.txt")?, "a");
    f.assert_tidy()
}

#[test]
fn clean_up_ends_the_trash_after_a_month_and_leftovers_after_a_day() -> io::Result<()> {
    let f = Fixture::new()?;
    f.write("old.txt", "x")?;
    f.write("new.txt", "x")?;
    let old = f.existing("c1", "old.txt", delete(false, false))?;
    let new = f.existing("c2", "new.txt", delete(false, false))?;
    let old = f.apply(&old).map_err(refused)?.trash_id.unwrap_or_default();
    let new = f.apply(&new).map_err(refused)?.trash_id.unwrap_or_default();
    f.clean_up()?;
    let trash = f.home.join(".harw-trash");
    assert!(trash.join(&old).exists());
    f.sql(&format!(
        "UPDATE trash SET time=unixepoch()-{} WHERE id='{old}'",
        31 * DAY
    ))?;
    f.clean_up()?;
    assert!(!trash.join(&old).exists());
    assert_eq!(fs::read_dir(&trash)?.count(), 1);
    assert!(trash.join(&new).exists());
    let row = |id: &str| f.policy.trash_item(&f.phone, true, id).map_err(refused);
    assert!(row(&old)?.is_none());
    assert!(row(&new)?.is_some());

    // A staged file whose change was journalled, but never happened.
    let staged = f.new_entry("c3", "a.txt", create("a"));
    let staged_file = f.path(&format!("{NEW}{}", tag(&staged)?));
    fs::write(&staged_file, "a")?;
    f.start(&staged, &staged_file)?;
    // An item that had left its place, but was not yet removed.
    f.write("b.txt", "b")?;
    let gone = f.existing("c4", "b.txt", delete(true, false))?;
    let gone_file = f.path(&format!("{GONE}{}", tag(&gone)?));
    f.start(&gone, &f.path("b.txt"))?;
    fs::rename(f.path("b.txt"), &gone_file)?;
    f.write("mine.txt", "mine")?;
    for file in [&staged_file, &gone_file, &f.path("mine.txt")] {
        let place = file.strip_prefix(&f.home).map_err(io::Error::other)?;
        f.policy.note_leftover(&f.id, place).map_err(refused)?;
    }
    f.clean_up()?;
    assert!(staged_file.exists() && gone_file.exists());
    f.sql(&format!(
        "UPDATE leftovers SET time=unixepoch()-{}",
        2 * DAY
    ))?;
    f.clean_up()?;
    assert!(!staged_file.exists() && !gone_file.exists());
    // Only names of the host are ever removed.
    assert_eq!(f.read("mine.txt")?, "mine");
    assert_eq!(f.apply(&gone), Ok(empty_result("c4")));
    assert!(f.apply(&staged).is_ok());
    assert_eq!(f.read("a.txt")?, "a");
    f.assert_tidy()
}

#[test]
fn failed_writes_have_fixed_answers() {
    let answer = |errno: Errno| write_error(&errno.into());
    assert_eq!(answer(Errno::NOSPC), HostRefusal::NoSpace);
    assert_eq!(answer(Errno::DQUOT), HostRefusal::NoSpace);
    assert_eq!(answer(Errno::FBIG), HostRefusal::TooLarge);
    assert_eq!(answer(Errno::NOTEMPTY), HostRefusal::Exists);
    assert_eq!(answer(Errno::ROFS), HostRefusal::NotWritable);
    assert_eq!(answer(Errno::XDEV), HostRefusal::Unsupported);
    assert_eq!(answer(Errno::IO), HostRefusal::Unavailable);
}
