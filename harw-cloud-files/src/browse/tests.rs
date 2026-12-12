use super::*;
use crate::policy::{Export, Revoke};
use sha2::{Digest, Sha256};
use std::{fs, os::unix::fs::PermissionsExt, path::PathBuf};

struct Fixture {
    _temp: tempfile::TempDir,
    root: PathBuf,
    owner: Policy,
    publisher: Arc<Publisher>,
    id: String,
}
impl Fixture {
    fn new() -> io::Result<Self> {
        let temp = tempfile::tempdir()?;
        let root = temp.path().join("home");
        let state = temp.path().join("state");
        fs::create_dir(&state)?;
        fs::set_permissions(&state, fs::Permissions::from_mode(0o700))?;
        fs::create_dir_all(root.join("Documents"))?;
        let account = Account::at(
            root.clone(),
            vec![state.clone()],
            rustix::process::geteuid().as_raw(),
        )?;
        let owner = Policy::initialize(&state, "source")?;
        let e = Export {
            id: String::new(),
            label: "Docs".into(),
            relative: "Documents".into(),
            identity: super::root_identity(&account.open_root(Path::new("Documents"))?)?,
            generation: String::new(),
        };
        let id = owner.share(
            &e,
            &[Recipient {
                tenant: "tenant".into(),
                device: "phone".into(),
                fingerprint: [1; 32],
            }],
        )?;
        let publisher = Arc::new(Publisher::new(Policy::open(&state, "source")?, account));
        Ok(Self {
            _temp: temp,
            root,
            owner,
            publisher,
            id,
        })
    }
    fn client(&self) -> BrowseSession {
        self.publisher.session("tenant", "phone", [1; 32])
    }
    fn list(&self, session: &mut BrowseSession, cursor: Option<String>) -> FilesReply {
        session.command(FilesCommand::ListDirectory {
            export_id: self.id.clone(),
            directory: None,
            hidden: false,
            cursor,
        })
    }
}
fn open_command(id: &str, e: &FileEntry) -> FilesCommand {
    FilesCommand::OpenFile {
        export_id: id.into(),
        entry: e.id.clone(),
        expected_revision: e.revision.clone(),
    }
}

#[test]
fn filesystem_export_requires_owner_publisher_and_separate_grant() -> io::Result<()> {
    let mut fixture = Fixture::new()?;
    let export = Export {
        id: String::new(),
        label: "Filesystem".into(),
        relative: "/".into(),
        identity: root_identity(&File::open(&fixture.root)?)?,
        generation: String::new(),
    };
    let id = fixture.owner.share(
        &export,
        &[Recipient {
            tenant: "tenant".into(),
            device: "phone".into(),
            fingerprint: [1; 32],
        }],
    )?;
    let list = || FilesCommand::ListDirectory {
        export_id: id.clone(),
        directory: None,
        hidden: false,
        cursor: None,
    };
    assert_eq!(
        fixture.client().command(list()),
        FilesReply::Failed {
            error: FilesError::NotShared
        }
    );
    let publisher = Arc::get_mut(&mut fixture.publisher).expect("no live sessions");
    publisher.owner_only = true;
    publisher.filesystem = Some(Account::at(
        fixture.root.clone(),
        Vec::new(),
        rustix::process::geteuid().as_raw(),
    )?);
    assert!(!publisher.allows_role(false));
    assert!(publisher.allows_role(true));
    let mut client = fixture.client();
    let FilesReply::Exports { exports } = client.command(FilesCommand::ListExports) else {
        panic!("catalog missing");
    };
    assert_eq!(exports.len(), 2);
    assert_eq!(
        exports
            .iter()
            .find(|e| e.id == id)
            .unwrap()
            .absolute_path
            .as_deref(),
        fixture.root.to_str()
    );
    assert!(matches!(
        client.command(list()),
        FilesReply::Directory { .. }
    ));
    assert_eq!(
        fixture
            .publisher
            .session("tenant", "other", [1; 32])
            .command(list()),
        FilesReply::Failed {
            error: FilesError::NotShared
        }
    );
    fixture.owner.revoke(Revoke::Export(&id))?;
    assert_eq!(
        client.command(list()),
        FilesReply::Failed {
            error: FilesError::Revoked
        }
    );
    assert!(matches!(
        fixture.list(&mut client, None),
        FilesReply::Directory { .. }
    ));
    Ok(())
}
#[test]
fn download_uses_current_grant_and_revision_on_every_chunk() -> io::Result<()> {
    let f = Fixture::new()?;
    let data = vec![5; MAX_CHUNK_BYTES + 1];
    fs::write(f.root.join("Documents/test.pdf"), &data)?;
    std::os::unix::fs::symlink("/etc", f.root.join("Documents/alias"))?;
    fs::write(f.root.join("Documents/credentials.json"), "sensitive")?;
    let mut s = f.client();
    let FilesReply::Directory { entries, .. } = f.list(&mut s, None) else {
        panic!("authorized directory required")
    };
    assert_eq!(
        entries.iter().map(|e| &e.name).collect::<Vec<_>>(),
        ["test.pdf"]
    );
    let mut other = f.client();
    assert!(matches!(
        other.command(open_command(&f.id, &entries[0])),
        FilesReply::Failed { .. }
    ));
    let FilesReply::Opened { ticket, size } = s.command(open_command(&f.id, &entries[0])) else {
        panic!("ticket required")
    };
    assert_eq!(size, data.len() as u64);
    let first = s
        .chunk(ChunkRequest {
            ticket: ticket.clone(),
            offset: 0,
        })
        .unwrap();
    assert_eq!(first.bytes, data[..MAX_CHUNK_BYTES]);
    assert_eq!(first.final_sha256, None);
    let last = s
        .chunk(ChunkRequest {
            ticket,
            offset: MAX_CHUNK_BYTES as u64,
        })
        .unwrap();
    assert_eq!(last.bytes, [5]);
    assert_eq!(last.final_sha256, Some(Sha256::digest(&data).into()));
    let FilesReply::Opened { ticket, .. } = s.command(open_command(&f.id, &entries[0])) else {
        panic!("ticket required")
    };
    f.owner.revoke(Revoke::All)?;
    assert_eq!(
        s.chunk(ChunkRequest { ticket, offset: 0 }),
        Err(FilesError::Revoked)
    );
    Ok(())
}
#[test]
fn changed_directory_never_continues_old_ordering() -> io::Result<()> {
    let f = Fixture::new()?;
    for i in 0..70 {
        fs::write(f.root.join(format!("Documents/{i:03}")), b"x")?;
    }
    let mut s = f.client();
    let FilesReply::Directory {
        entries,
        next_cursor: Some(token),
    } = f.list(&mut s, None)
    else {
        panic!("expected first page")
    };
    assert_eq!(entries.len(), 64);
    let FilesReply::Directory {
        entries: rest,
        next_cursor: None,
    } = f.list(&mut s, Some(token.clone()))
    else {
        panic!("expected final page")
    };
    assert_eq!(rest.len(), 6);
    fs::write(f.root.join("Documents/000"), b"changed")?;
    assert_eq!(
        f.list(&mut s, Some(token)),
        FilesReply::Failed {
            error: FilesError::Changed
        }
    );
    Ok(())
}

#[test]
fn another_session_cannot_cancel_or_invalidate_a_ticket() -> io::Result<()> {
    let f = Fixture::new()?;
    fs::write(f.root.join("Documents/report.txt"), b"public")?;
    let mut s = f.client();
    let mut other = f.client();
    let FilesReply::Directory { entries, .. } = f.list(&mut s, None) else {
        panic!("directory")
    };
    let FilesReply::Opened { ticket, .. } = s.command(open_command(&f.id, &entries[0])) else {
        panic!("ticket")
    };
    assert!(matches!(
        other.command(FilesCommand::Cancel {
            ticket: ticket.clone()
        }),
        FilesReply::Failed { .. }
    ));
    assert!(
        other
            .chunk(ChunkRequest {
                ticket: ticket.clone(),
                offset: 0
            })
            .is_err()
    );
    assert_eq!(
        s.chunk(ChunkRequest { ticket, offset: 0 }).unwrap().bytes,
        b"public"
    );
    Ok(())
}
#[test]
fn replaced_directory_reference_must_refresh_before_listing() -> io::Result<()> {
    let f = Fixture::new()?;
    fs::create_dir(f.root.join("Documents/draft"))?;
    let mut s = f.client();
    let FilesReply::Directory { entries, .. } = f.list(&mut s, None) else {
        panic!("directory")
    };
    fs::rename(f.root.join("Documents/draft"), f.root.join("Documents/old"))?;
    fs::create_dir(f.root.join("Documents/draft"))?;
    assert_eq!(
        s.command(FilesCommand::ListDirectory {
            export_id: f.id,
            directory: Some(entries[0].id.clone()),
            hidden: false,
            cursor: None
        }),
        FilesReply::Failed {
            error: FilesError::Changed
        }
    );
    Ok(())
}

#[test]
fn changed_file_invalidates_open_transfer_without_releasing_new_bytes() -> io::Result<()> {
    let fixture = Fixture::new()?;
    let path = fixture.root.join("Documents/guide.txt");
    fs::write(&path, vec![5; MAX_CHUNK_BYTES + 10])?;
    let mut session = fixture.client();
    let FilesReply::Directory { entries, .. } = fixture.list(&mut session, None) else {
        panic!("directory")
    };
    let FilesReply::Opened { ticket, .. } = session.command(open_command(&fixture.id, &entries[0]))
    else {
        panic!("ticket")
    };
    session
        .chunk(ChunkRequest {
            ticket: ticket.clone(),
            offset: 0,
        })
        .unwrap();
    fs::write(&path, b"updated")?;
    assert_eq!(
        session.chunk(ChunkRequest {
            ticket: ticket.clone(),
            offset: MAX_CHUNK_BYTES as u64
        }),
        Err(FilesError::Changed)
    );
    assert_eq!(
        session.chunk(ChunkRequest { ticket, offset: 0 }),
        Err(FilesError::Revoked)
    );
    let audit = fixture.owner.audit_list()?.join("\n");
    assert!(audit.contains("deny"));
    assert!(!audit.contains("guide.txt"));
    Ok(())
}

#[test]
fn distinguishes_raw_unix_names_and_limits_download_size() -> io::Result<()> {
    use std::{ffi::OsStr, os::unix::ffi::OsStrExt};
    let fixture = Fixture::new()?;
    let dir = fixture.root.join("Documents");
    for (byte, name) in [(1, &b"a\xff"[..]), (2, &b"a\xfe"[..])] {
        fs::write(dir.join(OsStr::from_bytes(name)), [byte])?;
    }
    File::create(dir.join("large"))?.set_len(MAX_FILE + 1)?;
    fs::create_dir(dir.join("zz"))?;
    let mut session = fixture.client();
    let FilesReply::Directory { entries, .. } = fixture.list(&mut session, None) else {
        panic!("directory")
    };
    assert_eq!(entries[0].name, "zz");
    assert_ne!(entries[1].id, entries[2].id);
    assert_ne!(entries[1].name, entries[2].name);
    for (entry, expected) in [(&entries[1], 2), (&entries[2], 1)] {
        let FilesReply::Opened { ticket, .. } = session.command(open_command(&fixture.id, entry))
        else {
            panic!("ticket")
        };
        assert_eq!(
            session
                .chunk(ChunkRequest { ticket, offset: 0 })
                .unwrap()
                .bytes,
            [expected]
        );
    }
    assert_eq!(
        session.command(open_command(&fixture.id, &entries[3])),
        FilesReply::Failed {
            error: FilesError::TooLarge
        }
    );
    Ok(())
}

#[test]
fn cancelled_revoked_ticket_is_released_and_reports_revocation() -> io::Result<()> {
    let fixture = Fixture::new()?;
    fs::write(fixture.root.join("Documents/readme"), b"test")?;
    let mut session = fixture.client();
    let FilesReply::Directory { entries, .. } = fixture.list(&mut session, None) else {
        panic!("directory")
    };
    let FilesReply::Opened { ticket, .. } = session.command(open_command(&fixture.id, &entries[0]))
    else {
        panic!("ticket")
    };
    fixture.owner.revoke(Revoke::All)?;
    assert_eq!(
        session.command(FilesCommand::Cancel {
            ticket: ticket.clone()
        }),
        FilesReply::Failed {
            error: FilesError::Revoked
        }
    );
    assert!(
        !fixture
            .publisher
            .active
            .lock()
            .unwrap()
            .contains_key(&ticket)
    );
    Ok(())
}

#[test]
fn listing_state_is_bounded_across_authenticated_connections() -> io::Result<()> {
    let fixture = Fixture::new()?;
    let mut active = Vec::new();
    for _ in 0..16 {
        let mut session = fixture.client();
        assert!(matches!(
            fixture.list(&mut session, None),
            FilesReply::Directory { .. }
        ));
        active.push(session);
    }
    let mut extra = fixture.client();
    assert_eq!(
        fixture.list(&mut extra, None),
        FilesReply::Failed {
            error: FilesError::Busy
        }
    );
    drop(active.pop());
    assert!(matches!(
        fixture.list(&mut extra, None),
        FilesReply::Directory { .. }
    ));
    Ok(())
}

#[test]
fn denial_audit_never_persists_client_tokens_as_export_ids() -> io::Result<()> {
    let fixture = Fixture::new()?;
    fs::write(fixture.root.join("Documents/report"), b"x")?;
    let mut session = fixture.client();
    let FilesReply::Directory { entries, .. } = fixture.list(&mut session, None) else {
        panic!("directory")
    };
    let FilesReply::Opened { ticket, .. } = session.command(open_command(&fixture.id, &entries[0]))
    else {
        panic!("ticket")
    };
    assert!(matches!(
        session.command(FilesCommand::ListDirectory {
            export_id: ticket.clone(),
            directory: None,
            hidden: false,
            cursor: None
        }),
        FilesReply::Failed {
            error: FilesError::NotShared
        }
    ));
    assert!(!fixture.owner.audit_list()?.join("\n").contains(&ticket));
    Ok(())
}

#[test]
fn root_publication_requires_explicit_opt_in_and_owner_admission() -> io::Result<()> {
    if !rustix::process::geteuid().is_root() {
        return Ok(());
    }
    let state = tempfile::tempdir()?;
    fs::set_permissions(state.path(), fs::Permissions::from_mode(0o700))?;
    Policy::initialize(state.path(), "owner-source")?;
    assert!(Publisher::open(state.path(), "owner-source").is_err());
    let root = Publisher::open_owner_root(state.path(), "owner-source")?;
    assert!(!root.allows_role(false));
    assert!(root.allows_role(true));
    let ordinary = Fixture::new()?;
    assert!(ordinary.publisher.allows_role(false));
    Ok(())
}
