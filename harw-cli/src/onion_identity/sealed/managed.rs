//! A managed service can skip aborted generations. Its signed journal proves
//! ancestry from the last encrypted checkpoint before any floor can advance.
use super::*;

pub(crate) const DIRECTORY: &str = ".onion-managed-custody";

#[derive(Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub(crate) struct Record {
    pub(crate) checkpoint: [u8; 32],
    pub(crate) binding: [u8; 32],
    pub(crate) pin: Pin,
}

pub(crate) struct Vault(Custody);

impl Vault {
    pub(crate) fn open(
        home: &Path,
        slot: &str,
        anchor: [u8; 32],
        initialize: bool,
    ) -> Result<Self, String> {
        if slot.len() != 64
            || !slot
                .bytes()
                .all(|b| b.is_ascii_digit() || matches!(b, b'a'..=b'f'))
        {
            return Err(INVALID.into());
        }
        let base = child(&directory(home)?, Path::new(DIRECTORY), initialize)?;
        let context =
            serde_json::to_vec(&("harw.managed-onion.v3", slot, anchor)).map_err(|_| INVALID)?;
        let custody = Custody::open_slot(
            &base,
            Path::new(slot),
            *blake3::hash(&context).as_bytes(),
            initialize,
        )?;
        if custody.fresh != initialize {
            return Err(INVALID.into());
        }
        custody.root.try_lock().map_err(|_| STORAGE)?;
        Ok(Self(custody))
    }

    pub(crate) fn current(&self) -> Result<Record, String> {
        let bytes = read(&self.0.root, FLOOR, LIMIT)?.ok_or(INVALID)?;
        let clear = self.0.decrypt(FLOOR, None, &bytes)?;
        let record: Record = serde_json::from_slice(&clear).map_err(|_| INVALID)?;
        record.pin.generation()?;
        record.pin.locator()?;
        Ok(record)
    }

    // The active record remains valid across signed Aborts. Only the
    // checkpoint advances then, never the active key or its storage binding.
    fn label(record: &Record) -> String {
        format!(
            "managed-{}",
            blake3::Hash::from_bytes(record.binding).to_hex()
        )
    }

    pub(crate) fn restore(
        &self,
        dir: &File,
        name: &str,
        record: &Record,
    ) -> Result<Zeroizing<Vec<u8>>, String> {
        if self.current()? != *record {
            return Err(INVALID.into());
        }
        let bytes = read(dir, name, LIMIT)?.ok_or(INVALID)?;
        let key = self
            .0
            .decrypt(&Self::label(record), Some(&record.pin), &bytes)?;
        record.pin.check(&key)?;
        Ok(key)
    }

    /// The caller holds the journal and signer, has verified the exact active
    /// locator, and has replayed the journal through the previous checkpoint.
    pub(crate) fn backup(
        &self,
        dir: &File,
        name: &str,
        previous: Option<&Record>,
        record: &Record,
        key: &[u8],
    ) -> Result<(), String> {
        record.pin.check(key)?;
        record.pin.generation()?;
        record.pin.locator()?;
        if let Some(old) = previous {
            if self.current()? != *old
                || old.pin.generation > record.pin.generation
                || (old.pin.generation == record.pin.generation
                    && (old.binding != record.binding || old.pin != record.pin))
                || (old.pin.generation < record.pin.generation
                    && (old.pin.key_digest == record.pin.key_digest
                        || old.pin.locator == record.pin.locator))
            {
                return Err(INVALID.into());
            }
        } else if !self.0.fresh || read(&self.0.root, FLOOR, LIMIT)?.is_some() {
            return Err(INVALID.into());
        }
        if read(dir, name, LIMIT)?.is_some() {
            let old = previous.ok_or(INVALID)?;
            if self.restore(dir, name, old)?.as_slice() != key {
                return Err(INVALID.into());
            }
        }
        let wrapped = self
            .0
            .encrypt(&Self::label(record), Some(&record.pin), key)?;
        let floor = serde_json::to_vec(record).map_err(|_| INVALID)?;
        write(&self.0.root, FLOOR, &self.0.encrypt(FLOOR, None, &floor)?)?;
        if self.current()? != *record {
            return Err(INVALID.into());
        }
        write(dir, name, &wrapped)?;
        if self.restore(dir, name, record)?.as_slice() != key {
            return Err(INVALID.into());
        }
        Ok(())
    }
}
