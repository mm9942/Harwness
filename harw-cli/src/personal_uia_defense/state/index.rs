//! Device-local hints for an assignment-only read. Check the original slot
//! and all live authority before contacting the exported findings source.
//! A missing hint can only withhold a row. It cannot grant access.

use super::*;

const LIMIT: usize = 256;

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Index {
    version: u8,
    membership: ContentDigest,
    slots: Vec<(ContentDigest, i64)>,
}

fn name(member: ContentDigest) -> String {
    format!("dod-reader-{member}.json")
}

fn load(directory: &File, member: ContentDigest) -> Result<Index> {
    let path = name(member);
    let path = Path::new(&path);
    let file = match open_beneath(directory.as_fd(), path, OpenMode::read_only()) {
        Err(err) if err.kind() == io::ErrorKind::NotFound => {
            return Ok(Index {
                version: 1,
                membership: member,
                slots: Vec::new(),
            });
        }
        other => other?,
    };
    ensure_private_regular(&file)?;
    let mut bytes = Vec::new();
    (&file).take(MAX_BYTES as u64 + 1).read_to_end(&mut bytes)?;
    if bytes.len() > MAX_BYTES
        || file.metadata()?.nlink() != 1
        || !same_file_at(directory.as_fd(), path, &file)?
    {
        return Err(storage());
    }
    let index: Index = serde_json::from_slice(&bytes).map_err(|_| storage())?;
    if index.version != 1 || index.membership != member || index.slots.len() > LIMIT {
        return Err(storage());
    }
    Ok(index)
}

pub(super) fn register(directory: &File, assignment: &Assignment) -> Result<()> {
    let Some(grant) = &assignment.grant else {
        return Ok(());
    };
    let at = now();
    if grant.expires_unix <= at {
        return Ok(());
    }
    let principal = &assignment.principal;
    let member = principal.membership;
    let id = digest(&(
        "harw.dod.primary.v1",
        &principal.assistant.key.scope,
        &principal.rule,
    ))?;
    let key = name(member);
    let guard = format!("{key}.lock");
    let path = Path::new(&guard);
    let lock = open_beneath(
        directory.as_fd(),
        path,
        OpenMode {
            create: true,
            ..OpenMode::read_write()
        },
    )?;
    ensure_private_regular(&lock)?;
    lock.try_lock()
        .map_err(|_| HostError::Busy("DoD-Eintrag ist belegt.".into()))?;
    if lock.metadata()?.nlink() != 1 || !same_file_at(directory.as_fd(), path, &lock)? {
        return Err(storage());
    }
    let mut index = load(directory, member)?;
    if index.slots.contains(&(id, grant.expires_unix)) {
        return Ok(());
    }
    index
        .slots
        .retain(|(slot, until)| *slot != id && *until > at);
    if index.slots.len() >= LIMIT {
        // Remove stale hints only. Never evict another current grant.
        let mut kept = Vec::new();
        for (slot, until) in index.slots {
            let state = read(directory, &format!("dod-assignment-{slot}.json"))?;
            if state.assignment.as_ref().is_some_and(|a| {
                a.principal.membership == member
                    && a.grant.as_ref().is_some_and(|g| g.expires_unix > at)
            }) {
                kept.push((slot, until));
            }
        }
        index.slots = kept;
    }
    if index.slots.len() >= LIMIT {
        return Err(storage());
    }
    index.slots.push((id, grant.expires_unix));
    let bytes = serde_json::to_vec(&index).map_err(|_| storage())?;
    if bytes.len() > MAX_BYTES {
        return Err(storage());
    }
    match write_atomic_at_with_outcome(
        directory.as_fd(),
        OsStr::new(&key),
        &bytes,
        AtomicWriteOptions::private(),
    )? {
        AtomicWriteOutcome::Committed => Ok(()),
        AtomicWriteOutcome::DurabilityUncertain(_) => Err(storage()),
    }
}

pub(super) fn candidates(
    directory: &File,
    member: &VerifiedUserMembership,
) -> Result<Vec<Principal>> {
    let identity = Principal::identity(member)?;
    let mut result = Vec::new();
    for (slot, until) in load(directory, identity)?.slots {
        if until <= now() {
            continue;
        }
        let name = format!("dod-assignment-{slot}.json");
        let Some(a) = read(directory, &name)?.assignment else {
            continue;
        };
        if a.principal.membership == identity
            && a.principal.device == member.device
            && a.principal.slot()? == name
            && a.grant.is_some_and(|g| g.expires_unix > now())
        {
            result.push(a.principal);
        }
    }
    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::personal_uia_defense::tests::principal;
    use harw_types::{NodeId, TenantId};

    #[test]
    fn only_a_current_exact_slot_activates_a_source()
    -> std::result::Result<(), Box<dyn std::error::Error>> {
        let temp = tempfile::tempdir()?;
        let directory = File::open(temp.path())?;
        let mut target = principal()?;
        let mut member = VerifiedUserMembership {
            user_id: "owner".into(),
            tenant: TenantId::try_from_str("tenant")?,
            device: target.device.clone(),
            node: NodeId::try_from_str("phone")?,
            key_fingerprint: [17; 32],
            issued_revision: 3,
        };
        target.membership = Principal::identity(&member)?;
        let name = target.slot()?;
        let assignment = Assignment {
            principal: target.clone(),
            source: Installation {
                host: HostId::try_from_str("host")?,
                identity: (1, 2),
                dispatcher: "00000000-0000-4000-8000-000000000003".into(),
            },
            revision: NonZeroU64::MIN,
            expires_unix: now() + 300,
            grant: Some(Grant {
                revision: NonZeroU64::new(2).ok_or("revision")?,
                expires_unix: now() + 120,
                orient: true,
                recommend: false,
                analyze: false,
                recover: false,
                learn: false,
            }),
            execution: None,
            decisions: Vec::new(),
        };
        // A crash between writing the hint and committing the policy.
        register(&directory, &assignment)?;
        assert!(candidates(&directory, &member)?.is_empty());
        let mut writer = Locked {
            principal: target.clone(),
            remote: &directory,
            name: name.clone(),
            current: read(&directory, &name)?,
        };
        let mut state = writer.current.clone();
        let mut inactive = assignment.clone();
        inactive.grant = None;
        state.revision = 1;
        state.assignment = Some(inactive.clone());
        writer.store(&state)?;
        writer.current = state.clone();
        state.revision = 2;
        state.assignment = Some(assignment);
        writer.store(&state)?;
        writer.current = state.clone();
        assert!(candidates(&directory, &member)? == [target]);
        member.issued_revision += 1;
        assert!(candidates(&directory, &member)?.is_empty());
        member.issued_revision -= 1;
        let held = Pinned::hold(&directory, name, state.clone())?;
        state.revision = 3;
        state.assignment = Some(inactive);
        assert!(writer.store(&state).is_err());
        held.confirm(&directory)?;
        drop(held);
        writer.store(&state)?;
        assert!(candidates(&directory, &member)?.is_empty());
        Ok(())
    }
}
