//! Bound the work done under session admission. Finish verified the complete
//! SHA-256. Submit compares the exact excerpt and immutable descriptor again.
//! Downloads independently verify the complete file and addressed chunks.
use super::*;

pub(super) fn id(
    params: &FileBeginParams,
    binding: Option<ContentDigest>,
) -> Result<String, HostError> {
    let descriptor = match binding {
        Some(binding) => serde_json::to_vec(&(binding, params)),
        None => serde_json::to_vec(params),
    }
    .map_err(|e| HostError::Storage(e.to_string()))?;
    let domain = if binding.is_some() {
        "harw session file id v2"
    } else {
        "harw session file id v1"
    };
    Ok(
        blake3::Hash::from_bytes(blake3::derive_key(domain, &descriptor))
            .to_hex()
            .to_string(),
    )
}

pub(super) fn check(root: &Path, entry: &Manifest) -> Result<(), HostError> {
    let file = &entry.file;
    let params = FileBeginParams {
        session_id: entry.session.clone(),
        name: file.name.clone(),
        mime: file.mime.clone(),
        size_bytes: file.size_bytes,
        sha256: file.sha256.clone(),
    };
    validate_begin(&params)?;
    if !entry.ready || file.file_id != id(&params, entry.binding)? {
        return Err(HostError::NotFound);
    }
    let mut data = private_file(&data_path(root, file), OpenMode::read_only())?;
    if data.metadata()?.len() != file.size_bytes {
        return Err(HostError::NotFound);
    }
    let Some(text) = &entry.excerpt else {
        return Ok(());
    };
    let kind = file.mime.split(';').next().unwrap_or_default().trim();
    if !(file.name.to_ascii_lowercase().ends_with(".txt")
        || (!file.name.contains('.') && kind.eq_ignore_ascii_case("text/plain")))
    {
        return Err(HostError::NotFound);
    }
    let count = file.size_bytes.min(EXCERPT_BYTES as u64) as usize;
    let mut bytes = vec![0; count];
    data.read_exact(&mut bytes)?;
    let prefix = match std::str::from_utf8(&bytes) {
        Ok(valid) => valid,
        Err(partial) if partial.error_len().is_none() && file.size_bytes > count as u64 => {
            std::str::from_utf8(&bytes[..partial.valid_up_to()]).map_err(|_| HostError::NotFound)?
        }
        Err(_) => return Err(HostError::NotFound),
    };
    if prefix != text
        || bytes.contains(&0)
        || (count as u64 == file.size_bytes && digest_hex(&Sha256::digest(&bytes)) != file.sha256)
    {
        return Err(HostError::NotFound);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn rechecks_the_snapshot_and_exact_file_identity_before_model_submission()
    -> Result<(), HostError> {
        let directory = tempfile::tempdir()?;
        let root = directory.path();
        let data = b"immutable data";
        let upload = Upload::standalone(Some(ContentDigest::of(b"tenant-a/device-1/4")));
        let params = FileBeginParams {
            session_id: SessionId::new(),
            name: "notes.txt".to_owned(),
            mime: "text/plain".to_owned(),
            size_bytes: data.len() as u64,
            sha256: digest_hex(&Sha256::digest(data)),
        };
        let session_id = params.session_id.clone();
        let start = begin_bound(root, params, &upload)?;
        chunk_bound(
            root,
            FileChunkParams {
                session_id: session_id.clone(),
                file_id: start.file_id.clone(),
                offset: 0,
                data_b64: STANDARD.encode(data),
            },
            &upload,
        )?;
        let file = finish_bound(
            root,
            FileFinishParams {
                session_id,
                file_id: start.file_id.clone(),
            },
            &upload,
        )?;
        let mut entry = load(root, &start.file_id)?;
        check(root, &entry)?;
        entry.excerpt = Some("forged".to_owned());
        assert!(check(root, &entry).is_err());
        let mut entry = load(root, &start.file_id)?;
        entry.file.name = "renamed.txt".to_owned();
        assert!(check(root, &entry).is_err());
        let entry = load(root, &start.file_id)?;
        let mut on_disk = private_file(&data_path(root, &file), OpenMode::read_write())?;
        on_disk.write_all(b"X")?;
        assert!(check(root, &entry).is_err());
        Ok(())
    }
}
