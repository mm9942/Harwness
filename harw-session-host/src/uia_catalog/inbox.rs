//! One shared logical read horizon for this owner and canonical conversation.
//! No delivery receipt, per-device preference or model-facing storage.

use std::{
    os::{fd::AsFd, unix::fs::MetadataExt},
    path::Path,
};

use harw_fsutil::{OpenMode, ensure_private_regular, open_beneath, same_file_at};
use harw_types::{ContentDigest, ItemId};
use serde::{Deserialize, Serialize};

use super::{PersonalUiaCatalog, PersonalUiaRecord, avatar::scope};
use crate::HostError;

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ReadPosition {
    pub(crate) scope: ContentDigest,
    pub(crate) head: u64,
    pub(crate) digest: [u8; 32],
    pub(crate) latest: ItemId,
}

impl PersonalUiaCatalog {
    pub(crate) fn read_position(
        &self,
        binding: &PersonalUiaRecord,
    ) -> Result<Option<ReadPosition>, HostError> {
        let expected = scope(binding)?;
        let name = format!(".read-{expected}");
        let prior = self.read_private::<ReadPosition>(Path::new(&name))?;
        if prior
            .as_ref()
            .is_some_and(|p| p.scope != expected || p.head == 0)
        {
            return Err(HostError::Revoked);
        }
        Ok(prior)
    }

    /// The caller holds the complete read delivery authority and catalog lock.
    /// This separate nonblocking lock orders concurrent acknowledgements only.
    pub(crate) fn advance_read_position(
        &self,
        binding: &PersonalUiaRecord,
        expected: Option<&ReadPosition>,
        head: u64,
        digest: [u8; 32],
        latest: ItemId,
    ) -> Result<(), HostError> {
        let scope = scope(binding)?;
        let name = format!(".read-{scope}");
        let lock = format!("{name}.lock");
        let dir = self.directory.as_fd();
        let path = Path::new(&lock);
        let file = open_beneath(
            dir,
            path,
            OpenMode {
                create: true,
                ..OpenMode::read_write()
            },
        )?;
        ensure_private_regular(&file)?;
        file.try_lock()
            .map_err(|_| HostError::Busy("personal UIA inbox busy".into()))?;
        if !same_file_at(dir, path, &file)? || file.metadata()?.nlink() != 1 || head == 0 {
            return Err(HostError::Revoked);
        }
        let current = self.read_position(binding)?;
        let next = ReadPosition {
            scope,
            head,
            digest,
            latest,
        };
        if current.as_ref() == Some(&next) {
            return Ok(());
        }
        if current.as_ref() != expected || current.is_some_and(|prior| prior.head >= head) {
            return Err(HostError::Revoked);
        }
        self.write_entry(&name, &Self::encode(&next)?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{fs::Permissions, os::unix::fs::PermissionsExt};

    #[test]
    fn owner_cursor_is_durable_monotone_and_competing_review_cannot_overwrite()
    -> Result<(), Box<dyn std::error::Error>> {
        let root = tempfile::Builder::new()
            .permissions(Permissions::from_mode(0o700))
            .tempdir()?;
        let catalog = PersonalUiaCatalog::open(root.path())?;
        let binding = crate::uia_catalog::tests::test_record()?;
        catalog.compare_and_set(None, &binding)?;
        let first = ItemId::from_str("one");
        let second = ItemId::from_str("two");
        catalog.advance_read_position(&binding, None, 2, [2; 32], first.clone())?;
        catalog.advance_read_position(&binding, None, 2, [2; 32], first.clone())?;
        let previous = catalog.read_position(&binding)?.ok_or("missing")?;
        assert!(
            catalog
                .advance_read_position(&binding, None, 3, [3; 32], second.clone())
                .is_err()
        );
        assert!(
            catalog
                .advance_read_position(&binding, Some(&previous), 1, [1; 32], first)
                .is_err()
        );
        catalog.advance_read_position(&binding, Some(&previous), 3, [3; 32], second.clone())?;
        let reopened = PersonalUiaCatalog::open(root.path())?;
        let current = reopened.read_position(&binding)?.ok_or("missing")?;
        assert!(current.head == 3 && current.latest == second);
        let mut other = binding.clone();
        other.instance.scope.user_id.push('2');
        assert!(reopened.read_position(&other)?.is_none());
        let mut fresh = binding;
        fresh.canonical_session = harw_types::SessionId::new();
        assert!(reopened.read_position(&fresh)?.is_none());
        Ok(())
    }
}
