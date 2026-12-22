use super::*;

const SIGNATURE: [u8; SEALED_CONTROL_SIGNATURE_BYTES] = [6; SEALED_CONTROL_SIGNATURE_BYTES];
const RECIPIENTS_AT: usize = SEALED_OBJECT_HEADER_BYTES
    + SEALED_OBJECT_ENCAPSULATION_BYTES
    + SEALED_OBJECT_METADATA_CIPHERTEXT_BYTES;

fn header(total_bytes: u32) -> SealedObjectHeader {
    SealedObjectHeader {
        plane: SealedControlPlane::AgentInternal,
        object_id: [1; 16],
        version: 2,
        sender_credential: [3; 32],
        object_key: [4; 32],
        issued_at_ms: 100,
        expires_at_ms: 200,
        total_bytes,
    }
}

fn wrap(recipient: u8) -> SealedObjectWrap<'static> {
    SealedObjectWrap {
        recipient_credential: [recipient; 32],
        context_commitment: [recipient; 32],
        wrapped: &[7; SEALED_OBJECT_WRAP_BYTES],
    }
}

fn digests(header: &SealedObjectHeader) -> Vec<ContentDigest> {
    (0..header.chunk_count())
        .map(|index| ContentDigest::of(&index.to_be_bytes()))
        .collect()
}

fn body(header: &SealedObjectHeader, wraps: &[SealedObjectWrap<'_>]) -> Result<Vec<u8>, Error> {
    SealedObjectManifest::encode_body(
        header,
        &[8; SEALED_OBJECT_ENCAPSULATION_BYTES],
        &[9; SEALED_OBJECT_METADATA_CIPHERTEXT_BYTES],
        wraps,
        &digests(header),
    )
}

fn manifest(header: &SealedObjectHeader, recipients: &[u8]) -> Result<Vec<u8>, Error> {
    let wraps: Vec<_> = recipients.iter().copied().map(wrap).collect();
    let mut wire = body(header, &wraps)?;
    wire.extend_from_slice(&SIGNATURE);
    Ok(wire)
}

#[test]
fn chunks_match_the_direct_route_and_the_feature_is_not_reviewed() {
    assert_eq!(
        usize::try_from(SEALED_OBJECT_CHUNK_BYTES).ok(),
        Some(crate::internal_probe::runtime::CHUNK_BYTES)
    );
    assert_eq!(MAX_CHUNKS, 256);
    assert_eq!(
        SEALED_OBJECT_ENCAPSULATION_BYTES,
        crate::e2ee::credential::RECIPIENT_PUBLIC_KEY_BYTES
    );
    assert_eq!(SEALED_OBJECT_PROTOCOL_REVIEW, None);
}

#[test]
fn header_round_trip_has_a_fixed_prefix() -> Result<(), Error> {
    let header = header(SEALED_OBJECT_CHUNK_BYTES + 1);
    let encoded = header.encode()?;
    assert_eq!(encoded.len(), SEALED_OBJECT_HEADER_BYTES);
    assert_eq!(&encoded[..9], b"HWO1\x00\x01\x03\x01\x02");
    assert_eq!(&encoded[117..], &[0, 1, 0, 0, 0, 0, 0, 2]);
    assert_eq!(SealedObjectHeader::decode(&encoded)?, header);
    for (offset, error) in [
        (0, Error::WrongMagic),
        (5, Error::UnsupportedVersion),
        (7, Error::UnsupportedProfile),
        (8, Error::WrongPlane),
        // Total size, chunk size and chunk count.
        (113, Error::InvalidSize),
        (117, Error::InvalidSize),
        (124, Error::InvalidSize),
    ] {
        let mut changed = encoded.clone();
        changed[offset] = 0xff;
        assert_eq!(SealedObjectHeader::decode(&changed), Err(error), "{offset}");
    }
    let mut client = encoded.clone();
    client[8] = 1;
    assert_eq!(SealedObjectHeader::decode(&client), Err(Error::WrongPlane));
    Ok(())
}

#[test]
fn header_refuses_zero_selectors_lifetimes_and_sizes() {
    let refused = |change: &dyn Fn(&mut SealedObjectHeader)| {
        let mut value = header(1);
        change(&mut value);
        value.encode().err()
    };
    assert_eq!(refused(&|_| {}), None);
    let selectors: [fn(&mut SealedObjectHeader); 4] = [
        |value| value.object_id = [0; 16],
        |value| value.version = 0,
        |value| value.sender_credential = [0; 32],
        |value| value.object_key = [0; 32],
    ];
    for change in selectors {
        assert_eq!(refused(&change), Some(Error::ZeroSelector));
    }
    let lifetimes: [fn(&mut SealedObjectHeader); 4] = [
        |value| value.issued_at_ms = 0,
        |value| value.expires_at_ms = value.issued_at_ms,
        |value| value.expires_at_ms = value.issued_at_ms - 1,
        |value| value.expires_at_ms = value.issued_at_ms + MAX_SEALED_CONTROL_LIFETIME_MS + 1,
    ];
    for change in lifetimes {
        assert_eq!(refused(&change), Some(Error::InvalidLifetime));
    }
    for total in [0, MAX_SEALED_OBJECT_BYTES + 1, u32::MAX] {
        assert_eq!(
            refused(&|value| value.total_bytes = total),
            Some(Error::InvalidSize)
        );
    }
    assert_eq!(
        refused(&|value| value.total_bytes = MAX_SEALED_OBJECT_BYTES),
        None
    );
}

#[test]
fn chunk_lengths_and_aad_bind_the_position_and_the_end() -> Result<(), Error> {
    let single = header(1);
    assert_eq!((single.chunk_count(), single.chunk_len(0)), (1, Some(1)));
    assert_eq!(single.chunk_len(1), None);
    let exact = header(SEALED_OBJECT_CHUNK_BYTES);
    assert_eq!(exact.chunk_count(), 1);
    assert_eq!(exact.chunk_len(0), Some(SEALED_OBJECT_CHUNK_BYTES));
    assert_eq!(exact.chunk_len(1), None);

    let split = header(SEALED_OBJECT_CHUNK_BYTES + 1);
    assert_eq!(split.chunk_len(0), Some(SEALED_OBJECT_CHUNK_BYTES));
    assert_eq!(split.chunk_len(1), Some(1));
    for index in [2, u32::MAX] {
        assert_eq!(split.chunk_len(index), None);
        assert_eq!(split.chunk_aad(index), None);
    }
    let first = split.chunk_aad(0).ok_or(Error::InvalidSize)?;
    let last = split.chunk_aad(1).ok_or(Error::InvalidSize)?;
    assert_ne!(first, last);
    assert_eq!(first.last(), Some(&0));
    assert_eq!(last.last(), Some(&1));
    assert_eq!(
        exact.chunk_aad(0).and_then(|aad| aad.last().copied()),
        Some(1)
    );

    let texts = [split.hpke_info()?, split.metadata_aad()?, split.wrap_aad()?];
    for (index, text) in texts.iter().enumerate() {
        assert!(text.ends_with(&split.encode()?));
        assert!(!texts[..index].contains(text));
    }
    Ok(())
}

#[test]
fn wrap_info_binds_every_selector() {
    let base = wrap_info(&[1; 32], &[2; 32], &[3; 32]);
    assert_eq!(base.len(), WRAP_INFO_DOMAIN.len() + 96);
    for other in [
        wrap_info(&[9; 32], &[2; 32], &[3; 32]),
        wrap_info(&[1; 32], &[9; 32], &[3; 32]),
        wrap_info(&[1; 32], &[2; 32], &[9; 32]),
        wrap_info(&[2; 32], &[1; 32], &[3; 32]),
    ] {
        assert_ne!(base, other);
    }
}

#[test]
fn manifest_round_trip_exposes_exactly_the_signed_parts() -> Result<(), Error> {
    let header = header(2 * SEALED_OBJECT_CHUNK_BYTES);
    let wire = manifest(&header, &[10, 11])?;
    let decoded = SealedObjectManifest::decode(&wire)?;
    assert_eq!(decoded.header(), &header);
    assert_eq!(
        decoded.encapsulation(),
        &[8; SEALED_OBJECT_ENCAPSULATION_BYTES]
    );
    assert_eq!(
        decoded.metadata(),
        &[9; SEALED_OBJECT_METADATA_CIPHERTEXT_BYTES]
    );
    assert_eq!(decoded.signature(), &SIGNATURE);
    assert_eq!(decoded.body(), &wire[..wire.len() - SIGNATURE.len()]);
    for (index, digest) in (0..).zip(digests(&header)) {
        assert_eq!(decoded.chunk_digest(index), Some(digest.as_bytes()));
    }
    assert_eq!(decoded.chunk_digest(2), None);
    assert_eq!(decoded.chunk_digest(u32::MAX), None);
    let found = decoded
        .wrap_for(&[11; 32])
        .ok_or(Error::InvalidRecipients)?;
    assert_eq!(found.context_commitment, [11; 32]);
    assert_eq!(found.wrapped, &[7; SEALED_OBJECT_WRAP_BYTES]);
    assert!(decoded.wrap_for(&[12; 32]).is_none());

    let transcript = SealedObjectManifest::signature_transcript(decoded.body());
    assert!(transcript.starts_with(MANIFEST_DOMAIN));
    let mut changed = decoded.body().to_vec();
    changed[RECIPIENTS_AT + 40] ^= 1;
    assert_ne!(
        transcript,
        SealedObjectManifest::signature_transcript(&changed)
    );
    Ok(())
}

#[test]
fn manifest_refuses_every_truncation_and_a_trailing_byte() -> Result<(), Error> {
    let wire = manifest(&header(SEALED_OBJECT_CHUNK_BYTES + 1), &[10])?;
    for len in 0..wire.len() {
        assert_eq!(
            SealedObjectManifest::decode(&wire[..len]).err(),
            Some(Error::WrongLength),
            "{len}"
        );
    }
    let mut longer = wire;
    longer.push(0);
    assert_eq!(
        SealedObjectManifest::decode(&longer).err(),
        Some(Error::WrongLength)
    );
    Ok(())
}

#[test]
fn manifest_bounds_its_size_before_reading_it() -> Result<(), Error> {
    let largest = manifest(&header(MAX_SEALED_OBJECT_BYTES), &[10, 11, 12, 13])?;
    assert_eq!(largest.len(), MAX_SEALED_OBJECT_MANIFEST_BYTES);
    assert!(SealedObjectManifest::decode(&largest).is_ok());
    let oversize = vec![0; MAX_SEALED_OBJECT_MANIFEST_BYTES + 1];
    assert_eq!(
        SealedObjectManifest::decode(&oversize).err(),
        Some(Error::WrongLength)
    );
    // A claimed size cannot select more chunk digests than are present.
    let mut claimed = manifest(&header(1), &[10])?;
    claimed[113..117].copy_from_slice(&MAX_SEALED_OBJECT_BYTES.to_be_bytes());
    claimed[121..125].copy_from_slice(&256_u32.to_be_bytes());
    assert_eq!(
        SealedObjectManifest::decode(&claimed).err(),
        Some(Error::WrongLength)
    );
    Ok(())
}

#[test]
fn manifest_refuses_wrong_recipient_sets() -> Result<(), Error> {
    let header = header(1);
    for recipients in [
        &[][..],
        &[10, 11, 12, 13, 14],
        &[10, 10],
        &[11, 10],
        &[0],
        // The sender is not its own recipient.
        &[3],
    ] {
        assert_eq!(
            manifest(&header, recipients).err(),
            Some(Error::InvalidRecipients)
        );
    }
    let wire = manifest(&header, &[10, 11])?;
    for count in [0, 5, u8::MAX] {
        let mut changed = wire.clone();
        changed[RECIPIENTS_AT] = count;
        assert_eq!(
            SealedObjectManifest::decode(&changed).err(),
            Some(Error::InvalidRecipients)
        );
    }
    let mut fewer = wire.clone();
    fewer[RECIPIENTS_AT] = 1;
    assert_eq!(
        SealedObjectManifest::decode(&fewer).err(),
        Some(Error::WrongLength)
    );
    let second = RECIPIENTS_AT + 1 + WRAP_ENTRY_BYTES;
    for recipient in [9, 10] {
        let mut changed = wire.clone();
        changed[second..second + 32].fill(recipient);
        assert_eq!(
            SealedObjectManifest::decode(&changed).err(),
            Some(Error::InvalidRecipients)
        );
    }
    Ok(())
}

#[test]
fn manifest_requires_one_digest_per_chunk() {
    let header = header(SEALED_OBJECT_CHUNK_BYTES + 1);
    for count in [0, 1, 3] {
        let body = SealedObjectManifest::encode_body(
            &header,
            &[8; SEALED_OBJECT_ENCAPSULATION_BYTES],
            &[9; SEALED_OBJECT_METADATA_CIPHERTEXT_BYTES],
            &[wrap(10)],
            &vec![ContentDigest::of(b"chunk"); count],
        );
        assert_eq!(body, Err(Error::InvalidSize));
    }
}

#[test]
fn metadata_has_a_fixed_length_and_canonical_padding() -> Result<(), Error> {
    let digest = ContentDigest::of(b"plaintext");
    let longest = "n".repeat(MAX_NAME_BYTES);
    for name in ["a", "Bericht für alle.pdf", ".hidden", &longest] {
        let bytes = SealedObjectMetadata::new(name, digest)?.encode()?;
        let decoded = SealedObjectMetadata::decode(&bytes)?;
        assert_eq!(decoded.name(), name);
        assert_eq!(decoded.plaintext(), digest.as_bytes());
        assert_eq!(
            SealedObjectMetadata::decode(&bytes[1..]).err(),
            Some(Error::WrongLength)
        );
    }
    let bytes = SealedObjectMetadata::new("a", digest)?.encode()?;
    for (offset, value) in [
        (SEALED_OBJECT_METADATA_BYTES - 1, 1),
        (36, 1),
        (37, 0),
        (38, b'/'),
    ] {
        let mut changed = bytes;
        changed[offset] = value;
        assert_eq!(
            SealedObjectMetadata::decode(&changed).err(),
            Some(Error::InvalidMetadata),
            "{offset}"
        );
    }
    Ok(())
}

#[test]
fn metadata_refuses_names_that_are_not_plain_file_names() {
    let digest = ContentDigest::of(b"plaintext");
    let too_long = "n".repeat(MAX_NAME_BYTES + 1);
    for name in [
        "",
        ".",
        "..",
        "a/b",
        "a\\b",
        "/etc/passwd",
        " a",
        "a ",
        "a\nb",
        "a\0",
        "a\u{7f}",
        &too_long,
    ] {
        assert_eq!(
            SealedObjectMetadata::new(name, digest).err(),
            Some(Error::InvalidMetadata)
        );
    }
}

#[test]
fn debug_omits_selectors() -> Result<(), Error> {
    let header = header(1);
    let wire = manifest(&header, &[10])?;
    let manifest = SealedObjectManifest::decode(&wire)?;
    for debug in [format!("{header:?}"), format!("{manifest:?}")] {
        for name in ["object_id", "sender_credential", "object_key", "wraps"] {
            assert!(!debug.contains(name));
        }
    }
    Ok(())
}
