use super::*;
use harw_fsutil::{entry_type_at, mkdir_at, open_dir_at};
use rustix::fs::{RenameFlags, renameat_with};

const EXISTS: &str = "locator authority destination already exists, use inspect";
const INTERRUPTED: &str =
    "locator authority staging directory exists, review the interrupted provision";
const SYNC: &str = "locator authority directory sync failed, check storage before enrollment";

/// Publish both roles in a single no-replace rename. On an interrupted
/// write, keep the private staging tree for the operator. A subsequent
/// provision for this destination must never reuse a partial key pair.
pub(super) fn create(parent: &PrivateDirectory, name: &str) -> Result<Binding> {
    parent
        .dir
        .try_lock()
        .map_err(|_| "locator authority parent is busy")?;
    if entry_type_at(parent.dir.as_fd(), Path::new(name))
        .map_err(|_| UNAVAILABLE)?
        .is_some()
    {
        return Err(EXISTS);
    }
    let staging = format!("{PENDING}{}", HEXLOWER.encode(&digest(name.as_bytes())));
    let pair = fresh_directory(parent, &staging)?;
    parent.dir.sync_all().map_err(|_| SYNC)?;

    let client = generate()?;
    let internal = generate()?;
    let binding = Binding {
        client: digest(client.public_key().as_ref()),
        internal: digest(internal.public_key().as_ref()),
    };
    if binding.client == binding.internal {
        return Err(INVALID);
    }
    let record = serde_json::to_vec(&binding).map_err(|_| INVALID)?;
    for (plane, key) in [
        (RolloverPlane::Client, client),
        (RolloverPlane::Internal, internal),
    ] {
        let directory = fresh_directory(&pair, role_name(plane))?;
        // AWS-LC's PKCS#8 Document zeroizes its own allocation on drop.
        let document = key
            .to_pkcs8v1()
            .map_err(|_| "locator key encoding failed")?;
        write_new(&directory, ROLE_FILE, &record)?;
        write_new(&directory, KEY_FILE, document.as_ref())?;
        directory.dir.sync_all().map_err(|_| SYNC)?;
        let (stored, _, _) = LocatorSigner::read_key(&directory)?;
        if stored.public_key().as_ref() != key.public_key().as_ref() {
            return Err(INVALID);
        }
        directory.still_owned()?;
    }
    pair.dir.sync_all().map_err(|_| SYNC)?;
    parent.still_owned()?;
    pair.still_owned()?;
    renameat_with(
        &parent.dir,
        staging.as_str(),
        &parent.dir,
        name,
        RenameFlags::NOREPLACE,
    )
    .map_err(|_| "could not publish both locator authorities without replacement")?;
    parent.dir.sync_all().map_err(|_| SYNC)?;
    if !parent.same_file(name, &pair.dir)? {
        return Err(INVALID);
    }
    Ok(binding)
}

fn generate() -> Result<PqdsaKeyPair> {
    let key = PqdsaKeyPair::generate(&ML_DSA_87_SIGNING)
        .map_err(|_| "locator authority key generation failed")?;
    if key.public_key().as_ref().len() != AUTHORITY_KEY_BYTES {
        return Err(INVALID);
    }
    Ok(key)
}

fn fresh_directory(parent: &PrivateDirectory, name: &str) -> Result<PrivateDirectory> {
    parent.still_owned()?;
    let path = Path::new(name);
    if !mkdir_at(parent.dir.as_fd(), path, 0o700).map_err(|_| UNAVAILABLE)? {
        return Err(INTERRUPTED);
    }
    let directory = PrivateDirectory {
        path: parent.path.join(name),
        dir: open_dir_at(parent.dir.as_fd(), path).map_err(|_| UNAVAILABLE)?,
    };
    directory.still_owned()?;
    Ok(directory)
}

fn write_new(directory: &PrivateDirectory, name: &str, bytes: &[u8]) -> Result<()> {
    directory.still_owned()?;
    let mut file = open_beneath(
        directory.dir.as_fd(),
        Path::new(name),
        OpenMode::write_create_new(0o600),
    )
    .map_err(|_| UNAVAILABLE)?;
    directory.require_file(&file)?;
    file.write_all(bytes).map_err(|_| UNAVAILABLE)?;
    file.sync_all().map_err(|_| SYNC)?;
    if !directory.same_file(name, &file)? {
        return Err(INVALID);
    }
    Ok(())
}
