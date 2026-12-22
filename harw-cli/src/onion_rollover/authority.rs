//! Offline creation of a fresh pair of locator authorities. The publisher
//! only opens an enrolled key. It never creates or repairs one at startup.

use super::*;
use clap::{Args, ValueEnum};
use data_encoding::HEXLOWER;
use std::io::Write;
use std::os::unix::ffi::OsStrExt;

mod provision;
#[cfg(test)]
mod tests;

const RESERVED: &str = "harw-locator-v1-";
const PENDING: &str = ".harw-locator-pending-";
const ROLE_FILE: &str = "locator-authority-pair-v1.json";
const INVALID: &str = "locator authority differs from its provisioned role or key pair";
const UNAVAILABLE: &str = "locator authority storage unavailable";
const ROLE_VERSION: u32 = 1;

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
enum Operation {
    /// Erstellt beide Schlüssel in einem neuen Verzeichnis. Ersetzt keine Dateien.
    Provision,
    /// Prüft beide Schlüssel und zeigt ihre öffentlichen Daten erneut an.
    Inspect,
}

#[derive(Debug, Clone, PartialEq, Eq, Args)]
pub struct Arguments {
    /// Absoluter Pfad unter einem vorhandenen privaten Verzeichnis.
    #[arg(long)]
    directory: PathBuf,
    #[arg(value_enum)]
    operation: Operation,
}

impl Arguments {
    pub(crate) fn run(self) -> Result<()> {
        let report = self.execute()?;
        let json = serde_json::to_string(&report).map_err(|_| INVALID)?;
        writeln!(std::io::stdout().lock(), "{json}")
            .map_err(|_| "locator authority output unavailable, repeat inspect")
    }

    fn execute(self) -> Result<Report> {
        let name = self
            .directory
            .file_name()
            .and_then(OsStr::to_str)
            .filter(|s| !s.starts_with(PENDING))
            .ok_or("invalid locator authority destination")?;
        let parent = PrivateDirectory::open(self.directory.parent().ok_or(UNAVAILABLE)?)?;
        let expected = match self.operation {
            Operation::Provision => Some(provision::create(&parent, name)?),
            Operation::Inspect => None,
        };
        // Use the same single validated leaf for the rename and readback,
        // including when the argument had a trailing slash.
        let pair = PrivateDirectory::open(&parent.path.join(name))?;
        let (client, client_binding) = inspect(&pair, RolloverPlane::Client)?;
        let (internal, internal_binding) = inspect(&pair, RolloverPlane::Internal)?;
        if client_binding != internal_binding
            || expected.is_some_and(|binding| binding != client_binding)
            || !parent.same_file(name, &pair.dir)?
        {
            return Err(INVALID);
        }
        pair.still_owned()?;
        parent.still_owned()?;
        Ok(Report { client, internal })
    }
}

// Keep the serialization boundary deliberately small. No directory, private
// key, or operational enrollment state is part of the output.
#[derive(Serialize, PartialEq, Eq)]
struct Report {
    client: Pin,
    internal: Pin,
}

#[derive(Serialize, PartialEq, Eq)]
struct Pin {
    authority_id: String,
    authority_version: u32,
    authority_public_key_hex: String,
    authority_fingerprint_hex: String,
}

fn role_name(plane: RolloverPlane) -> &'static str {
    match plane {
        RolloverPlane::Client => "harw-locator-v1-client",
        RolloverPlane::Internal => "harw-locator-v1-internal",
    }
}

// The same public record lives beside each key. The independently enrolled
// authority ID binds both ordered fingerprints and the specific role. A
// publisher never needs to open the other authority's private directory.
#[derive(Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
struct Binding {
    client: Digest,
    internal: Digest,
}

impl Binding {
    fn id(&self, plane: RolloverPlane) -> String {
        let pair = digest(&[self.client, self.internal].concat());
        format!("{}-{}", role_name(plane), HEXLOWER.encode(&pair))
    }

    fn read(
        directory: &PrivateDirectory,
        plane: RolloverPlane,
        public: &[u8],
    ) -> Result<Option<Self>> {
        let name = directory.path.file_name().ok_or(INVALID)?;
        let Some(file) = directory.file(ROLE_FILE)? else {
            if name.as_bytes().starts_with(RESERVED.as_bytes()) {
                return Err(INVALID);
            }
            return Ok(None);
        };
        if name != role_name(plane)
            || directory
                .path
                .parent()
                .and_then(Path::file_name)
                .is_some_and(|s| s.as_bytes().starts_with(PENDING.as_bytes()))
        {
            return Err(INVALID);
        }
        const LIMIT: u64 = 1024;
        let mut bytes = Vec::new();
        (&file)
            .take(LIMIT + 1)
            .read_to_end(&mut bytes)
            .map_err(|_| INVALID)?;
        if bytes.len() as u64 > LIMIT || !directory.same_file(ROLE_FILE, &file)? {
            return Err(INVALID);
        }
        let binding: Self = serde_json::from_slice(&bytes).map_err(|_| INVALID)?;
        let expected = match plane {
            RolloverPlane::Client => binding.client,
            RolloverPlane::Internal => binding.internal,
        };
        if binding.client == binding.internal
            || binding.client == [0; 32]
            || binding.internal == [0; 32]
            || expected != digest(public)
        {
            return Err(INVALID);
        }
        Ok(Some(binding))
    }
}

pub(super) fn require_role(
    directory: &PrivateDirectory,
    scope: &RouteScope,
    public: &[u8],
) -> Result<()> {
    match Binding::read(directory, scope.plane, public)? {
        Some(binding)
            if scope.authority_version == ROLE_VERSION
                && scope.authority_id == binding.id(scope.plane) =>
        {
            Ok(())
        }
        // Existing externally provisioned keys have no pair record. Neither
        // the reserved names nor the new pin IDs can enter this branch.
        None if !scope.authority_id.starts_with(RESERVED) => Ok(()),
        _ => Err(INVALID),
    }
}

fn inspect(pair: &PrivateDirectory, plane: RolloverPlane) -> Result<(Pin, Binding)> {
    let name = role_name(plane);
    let directory = PrivateDirectory::open(&pair.path.join(name))?;
    let (key, custody, _) = LocatorSigner::read_key(&directory)?;
    let public = key.public_key().as_ref();
    let binding = Binding::read(&directory, plane, public)?.ok_or(INVALID)?;
    if !directory.same_file(KEY_FILE, &custody)? || !pair.same_file(name, &directory.dir)? {
        return Err(INVALID);
    }
    directory.still_owned()?;
    let pin = Pin {
        authority_id: binding.id(plane),
        authority_version: ROLE_VERSION,
        authority_public_key_hex: HEXLOWER.encode(public),
        authority_fingerprint_hex: HEXLOWER.encode(&digest(public)),
    };
    Ok((pin, binding))
}
