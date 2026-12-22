//! The codes between a phone and this server: `HARW:ENROLL:1:` of a new
//! device and `HARW:PROFILE:` of the server. The same formats as in
//! `mobile/rust/src/qr`. Pure functions without I/O.

use std::ops::RangeInclusive;

use harw_node_transport::ML_DSA_65_PUBLIC_KEY_LEN;
use harw_protocol::{
    device_access::{Enrollment, MAX_LABEL_CHARS},
    uia::is_safe_display_name,
};
use harw_types::NodeId;
use serde::Deserialize;

use crate::device_access::enrolled_key;

pub(super) const PREFIX: &str = "HARW:ENROLL:1:";
pub(super) const MAX_TEXT_LEN: usize = 4096;
const PROFILE_V1: &str = "HARW:PROFILE:1:";
const PROFILE_V2: &str = "HARW:PROFILE:2:";
const MAX_PAYLOAD_LEN: usize = 3600;
const FIELD_LEN: RangeInclusive<usize> = 1..=128;
const ENDPOINT_LEN: RangeInclusive<usize> = 1..=63;
const ONION_LEN: RangeInclusive<usize> = 62..=68;
const ALPHABET: &[u8; 45] = b"0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZ $%*+-./:";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum CodeError {
    TooLong,
    /// Something else, for example a server profile.
    Foreign,
    Invalid,
}

/// The new device behind the text of its code. Only one line ending is
/// removed: a space is a digit of the code.
pub(super) fn decode_enrollment(text: &str) -> Result<Enrollment, CodeError> {
    if text.len() > MAX_TEXT_LEN {
        return Err(CodeError::TooLong);
    }
    let text = text.strip_suffix('\n').unwrap_or(text);
    let text = text.strip_suffix('\r').unwrap_or(text);
    let payload = text.strip_prefix(PREFIX).ok_or(CodeError::Foreign)?;
    let raw = base45_decode(payload).ok_or(CodeError::Invalid)?;
    let [label_len, node_len, rest @ ..] = raw.as_slice() else {
        return Err(CodeError::Invalid);
    };
    let (label, rest) = rest
        .split_at_checked(usize::from(*label_len))
        .ok_or(CodeError::Invalid)?;
    let (node, key) = rest
        .split_at_checked(usize::from(*node_len))
        .ok_or(CodeError::Invalid)?;
    let label = std::str::from_utf8(label).map_err(|_| CodeError::Invalid)?;
    let node = std::str::from_utf8(node).map_err(|_| CodeError::Invalid)?;
    enrollment(label, node, key)
}

/// The new device behind an exported file: the app's JSON or the code itself.
pub(super) fn decode_file(bytes: &[u8]) -> Result<Enrollment, CodeError> {
    #[derive(Deserialize)]
    struct Export {
        version: u32,
        label: String,
        node_id: String,
        public_key_hex: String,
    }

    let text = std::str::from_utf8(bytes).map_err(|_| CodeError::Invalid)?;
    if !text.trim_start().starts_with('{') {
        return decode_enrollment(text);
    }
    let export: Export = serde_json::from_str(text).map_err(|_| CodeError::Invalid)?;
    if export.version != 1 {
        return Err(CodeError::Invalid);
    }
    let key = data_encoding::HEXLOWER_PERMISSIVE
        .decode(export.public_key_hex.as_bytes())
        .map_err(|_| CodeError::Invalid)?;
    enrollment(&export.label, &export.node_id, &key)
}

fn enrollment(label: &str, node: &str, key: &[u8]) -> Result<Enrollment, CodeError> {
    if !FIELD_LEN.contains(&label.len())
        || !FIELD_LEN.contains(&node.len())
        || key.len() != ML_DSA_65_PUBLIC_KEY_LEN
        || label.trim().is_empty()
        || label.chars().any(char::is_control)
    {
        return Err(CodeError::Invalid);
    }
    let enrollment = Enrollment {
        label: safe_name(label),
        node: NodeId::try_from_str(node).map_err(|_| CodeError::Invalid)?,
        public_key_hex: data_encoding::HEXLOWER.encode(key),
    };
    // Also proves that the node ID belongs to the key.
    enrolled_key(&enrollment).map_err(|_| CodeError::Invalid)?;
    Ok(enrollment)
}

/// The request list takes only names that are safe to show.
fn safe_name(name: &str) -> String {
    let visible: String = name.chars().filter(|c| !unsafe_in_name(*c)).collect();
    let short: String = visible.trim().chars().take(MAX_LABEL_CHARS).collect();
    let short = short.trim();
    if is_safe_display_name(short) {
        short.to_owned()
    } else {
        "device".to_owned()
    }
}

/// Control characters and marks that change the direction of a line.
fn unsafe_in_name(c: char) -> bool {
    c.is_control()
        || matches!(
            c,
            '\u{061c}'
                | '\u{200e}'..='\u{200f}'
                | '\u{2028}'..='\u{202e}'
                | '\u{2066}'..='\u{206f}'
        )
}

/// The QR text of a server profile, or `None` if it does not fit into one. An
/// address of the admin page is not part of the code.
pub(super) fn profile_code(profile_json: &str) -> Option<String> {
    #[derive(Deserialize)]
    struct Profile {
        version: u32,
        label: String,
        endpoint: String,
        server_node_id: String,
        server_public_key_hex: String,
        onion: Option<String>,
    }

    let profile: Profile = serde_json::from_str(profile_json).ok()?;
    let key = data_encoding::HEXLOWER_PERMISSIVE
        .decode(profile.server_public_key_hex.as_bytes())
        .ok()?;
    let onion = profile.onion.as_deref();
    if profile.version != 1
        || key.len() != ML_DSA_65_PUBLIC_KEY_LEN
        || !FIELD_LEN.contains(&profile.label.len())
        || !FIELD_LEN.contains(&profile.server_node_id.len())
        || !ENDPOINT_LEN.contains(&profile.endpoint.len())
        || onion.is_some_and(|onion| !ONION_LEN.contains(&onion.len()))
    {
        return None;
    }
    let mut fields = vec![
        profile.label.as_str(),
        profile.server_node_id.as_str(),
        profile.endpoint.as_str(),
    ];
    fields.extend(onion);
    let mut raw = Vec::new();
    for field in &fields {
        raw.push(u8::try_from(field.len()).ok()?);
    }
    for field in &fields {
        raw.extend_from_slice(field.as_bytes());
    }
    raw.extend_from_slice(&key);
    let prefix = if onion.is_some() {
        PROFILE_V2
    } else {
        PROFILE_V1
    };
    Some(format!("{prefix}{}", base45_encode(&raw)))
}

fn digit(c: u8) -> Option<u32> {
    ALPHABET
        .iter()
        .position(|digit| *digit == c)
        .and_then(|value| u32::try_from(value).ok())
}

/// Base45 (RFC 9285).
fn base45_decode(text: &str) -> Option<Vec<u8>> {
    if text.len() > MAX_PAYLOAD_LEN {
        return None;
    }
    let mut out = Vec::with_capacity(text.len() / 3 * 2 + 1);
    for chunk in text.as_bytes().chunks(3) {
        match *chunk {
            [a, b, c] => {
                let value = digit(a)? + digit(b)? * 45 + digit(c)? * 2025;
                out.extend(u16::try_from(value).ok()?.to_be_bytes());
            }
            [a, b] => out.push(u8::try_from(digit(a)? + digit(b)? * 45).ok()?),
            _ => return None,
        }
    }
    Some(out)
}

fn base45_encode(bytes: &[u8]) -> String {
    let mut out = String::with_capacity((bytes.len() * 3).div_ceil(2));
    let mut push = |value: usize| out.extend(ALPHABET.get(value).map(|digit| char::from(*digit)));
    for chunk in bytes.chunks(2) {
        match *chunk {
            [high, low] => {
                let value = usize::from(high) * 256 + usize::from(low);
                push(value % 45);
                push(value / 45 % 45);
                push(value / 2025);
            }
            [last] => {
                push(usize::from(last) % 45);
                push(usize::from(last) / 45);
            }
            _ => {}
        }
    }
    out
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;
    use crate::test_support::{TestError, TestResult, ctx};

    pub(in super::super) const PHONE: [u8; ML_DSA_65_PUBLIC_KEY_LEN] =
        [7; ML_DSA_65_PUBLIC_KEY_LEN];

    pub(in super::super) fn node_of(key: &[u8]) -> String {
        let hash = blake3::hash(key).to_hex();
        format!("phone-{}", &hash.as_str()[..32])
    }

    /// The text that the app builds for its QR code.
    pub(in super::super) fn code_of(label: &str, node: &str, key: &[u8]) -> TestResult<String> {
        let mut raw = vec![
            u8::try_from(label.len()).map_err(ctx("label"))?,
            u8::try_from(node.len()).map_err(ctx("node"))?,
        ];
        raw.extend_from_slice(label.as_bytes());
        raw.extend_from_slice(node.as_bytes());
        raw.extend_from_slice(key);
        Ok(format!("{PREFIX}{}", base45_encode(&raw)))
    }

    fn decoded(text: &str) -> TestResult<Enrollment> {
        decode_enrollment(text).map_err(|error| TestError::Unexpected(format!("{error:?}")))
    }

    #[test]
    fn base45_matches_the_examples_of_the_rfc() {
        for (raw, text) in [
            (&b"AB"[..], "BB8"),
            (b"Hello!!", "%69 VD92EX0"),
            (b"base-45", "UJCLQE7W581"),
        ] {
            assert_eq!(base45_encode(raw), text);
            assert_eq!(base45_decode(text).as_deref(), Some(raw));
        }
        // A remainder of one digit, a triple and a pair out of range, and a
        // character that is no digit.
        for text in ["BB8B", "GGW", "::", "ab8"] {
            assert_eq!(base45_decode(text), None, "{text}");
        }
    }

    #[test]
    fn a_code_gives_the_device_that_showed_it() -> TestResult {
        let node = node_of(&PHONE);
        let text = code_of("My phone", &node, &PHONE)?;
        for text in [
            text.clone(),
            format!("{text}\n"),
            format!("{text}\r\n"),
        ] {
            let enrollment = decoded(&text)?;
            assert_eq!(enrollment.label, "My phone");
            assert_eq!(enrollment.node.as_str(), node);
            assert_eq!(
                enrollment.public_key_hex,
                data_encoding::HEXLOWER.encode(&PHONE)
            );
        }
        let export = serde_json::json!({
            "version": 1, "label": "My phone", "node_id": node,
            "public_key_hex": data_encoding::HEXLOWER.encode(&PHONE),
        });
        assert_eq!(decode_file(export.to_string().as_bytes()), decode_enrollment(&text));
        assert_eq!(decode_file(text.as_bytes()), decode_enrollment(&text));
        Ok(())
    }

    #[test]
    fn a_name_that_could_deceive_is_replaced() -> TestResult {
        let node = node_of(&PHONE);
        let hidden = decoded(&code_of("\u{202e}enohp", &node, &PHONE)?)?;
        assert_eq!(hidden.label, "enohp");
        let empty = decoded(&code_of("\u{2066}\u{2069}", &node, &PHONE)?)?;
        assert_eq!(empty.label, "device");
        let long = decoded(&code_of(&"x".repeat(128), &node, &PHONE)?)?;
        assert_eq!(long.label.len(), MAX_LABEL_CHARS);
        Ok(())
    }

    #[test]
    fn a_damaged_or_foreign_code_is_refused() -> TestResult {
        let node = node_of(&PHONE);
        let good = code_of("Phone", &node, &PHONE)?;
        assert_eq!(
            decode_enrollment(&"A".repeat(MAX_TEXT_LEN + 1)),
            Err(CodeError::TooLong)
        );
        for foreign in ["", "https://example.org", "HARW:PROFILE:1:BB8", " HARW:ENROLL:1:BB8"] {
            assert_eq!(decode_enrollment(foreign), Err(CodeError::Foreign), "{foreign}");
        }
        for invalid in [
            PREFIX.to_owned(),
            // A second line ending and a space at the end are not removed.
            format!("{good}\n\n"),
            format!("{good} "),
            good.replacen(PREFIX, &format!("{PREFIX}a"), 1),
            good[..good.len() - 3].to_owned(),
            code_of("Phone", &node, &PHONE[1..])?,
            code_of("Phone", &node_of(&[8; ML_DSA_65_PUBLIC_KEY_LEN]), &PHONE)?,
            code_of("", &node, &PHONE)?,
            code_of("  ", &node, &PHONE)?,
            code_of("a\nb", &node, &PHONE)?,
        ] {
            assert_eq!(decode_enrollment(&invalid), Err(CodeError::Invalid));
        }
        Ok(())
    }

    #[test]
    fn a_profile_becomes_a_code_only_if_the_app_can_read_it() -> TestResult {
        let key = data_encoding::HEXLOWER.encode(&PHONE);
        let mut profile = serde_json::json!({
            "version": 1, "label": "Harw gateway", "endpoint": "192.0.2.1:4433",
            "server_node_id": "gateway", "server_public_key_hex": key,
            "admin_url": "http://example.invalid",
        });
        let text = profile_code(&profile.to_string()).ok_or(TestError::Missing("code"))?;
        let payload = text
            .strip_prefix(PROFILE_V1)
            .ok_or(TestError::Missing("prefix"))?;
        let raw = base45_decode(payload).ok_or(TestError::Missing("raw"))?;
        assert_eq!(raw.get(..3), Some(&[12, 7, 14][..]));
        assert!(raw.ends_with(&PHONE));
        assert_eq!(raw.len(), 3 + 12 + 7 + 14 + PHONE.len());

        let onion = format!("{}.onion", "a".repeat(56));
        profile["onion"] = serde_json::json!(onion);
        let text = profile_code(&profile.to_string()).ok_or(TestError::Missing("code"))?;
        assert!(text.starts_with(PROFILE_V2));
        profile["onion"] = serde_json::json!("short.onion");
        assert_eq!(profile_code(&profile.to_string()), None);
        assert_eq!(profile_code("{}"), None);
        Ok(())
    }
}
