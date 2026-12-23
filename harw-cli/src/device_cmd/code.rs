//! The codes between a phone and this server: `HARW:ENROLL:1:` of a new
//! device and `HARW:PROFILE:` of the server. The same formats as in
//! `mobile/rust/src/qr`. Pure functions without I/O.

use std::{fmt, ops::RangeInclusive};

use harw_node_transport::ML_DSA_65_PUBLIC_KEY_LEN;
use harw_protocol::{
    device_access::{Enrollment, MAX_LABEL_CHARS},
    uia::is_safe_display_name,
};
use harw_types::NodeId;
use serde::Deserialize;

use crate::device_access::enrolled_key;

pub(crate) const PREFIX: &str = "HARW:ENROLL:1:";
pub(crate) const MAX_TEXT_LEN: usize = 4096;
const PROFILE_V1: &str = "HARW:PROFILE:1:";
const PROFILE_V2: &str = "HARW:PROFILE:2:";
const MAX_PAYLOAD_LEN: usize = 3600;
const FIELD_LEN: RangeInclusive<usize> = 1..=128;
const ENDPOINT_LEN: RangeInclusive<usize> = 1..=63;
const ONION_LEN: RangeInclusive<usize> = 62..=68;
const ALPHABET: &[u8; 45] = b"0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZ $%*+-./:";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum CodeError {
    TooLong,
    /// Something else, for example the code of the other side.
    Foreign,
    Invalid,
}

/// The server behind its profile code. The public key is the pin of this
/// server: without it no address is used.
#[derive(Clone, PartialEq, Eq)]
pub(crate) struct ServerCode {
    /// Safe to show.
    pub(crate) label: String,
    pub(crate) node: NodeId,
    pub(crate) endpoint: String,
    pub(crate) onion: Option<String>,
    pub(crate) public_key: Vec<u8>,
}

impl fmt::Debug for ServerCode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // The addresses of a server are private.
        f.debug_struct("ServerCode").finish_non_exhaustive()
    }
}

/// Only one line ending is removed: a space is a digit of the code.
fn one_line(text: &str) -> Result<&str, CodeError> {
    if text.len() > MAX_TEXT_LEN {
        return Err(CodeError::TooLong);
    }
    let text = text.strip_suffix('\n').unwrap_or(text);
    Ok(text.strip_suffix('\r').unwrap_or(text))
}

/// The code that a new device shows, or `None` if a server would refuse it.
pub(crate) fn encode_enrollment(enrollment: &Enrollment) -> Option<String> {
    enrolled_key(enrollment).ok()?;
    let key = data_encoding::HEXLOWER
        .decode(enrollment.public_key_hex.as_bytes())
        .ok()?;
    let label = enrollment.label.as_str();
    let node = enrollment.node.as_str();
    if !FIELD_LEN.contains(&label.len()) || !FIELD_LEN.contains(&node.len()) {
        return None;
    }
    let mut raw = vec![
        u8::try_from(label.len()).ok()?,
        u8::try_from(node.len()).ok()?,
    ];
    raw.extend_from_slice(label.as_bytes());
    raw.extend_from_slice(node.as_bytes());
    raw.extend_from_slice(&key);
    let text = format!("{PREFIX}{}", base45_encode(&raw));
    (text.len() <= MAX_TEXT_LEN).then_some(text)
}

/// The new device behind the text of its code.
pub(super) fn decode_enrollment(text: &str) -> Result<Enrollment, CodeError> {
    let payload = one_line(text)?
        .strip_prefix(PREFIX)
        .ok_or(CodeError::Foreign)?;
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
    safe_name_or(name, "device")
}

/// A name for this computer that is safe to show and fits into its code.
pub(crate) fn own_name(name: &str) -> String {
    let mut name = safe_name_or(name, "computer");
    while name.len() > *FIELD_LEN.end() {
        name.pop();
    }
    name.trim_end().to_owned()
}

fn safe_name_or(name: &str, otherwise: &str) -> String {
    let visible: String = name.chars().filter(|c| !unsafe_in_name(*c)).collect();
    let short: String = visible.trim().chars().take(MAX_LABEL_CHARS).collect();
    let short = short.trim();
    if is_safe_display_name(short) {
        short.to_owned()
    } else {
        otherwise.to_owned()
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

/// The profile of a server. An address of the admin page is ignored.
#[derive(Deserialize)]
struct Profile {
    version: u32,
    label: String,
    endpoint: String,
    server_node_id: String,
    server_public_key_hex: String,
    onion: Option<String>,
}

/// The server behind the text of its profile code.
pub(crate) fn decode_profile(text: &str) -> Result<ServerCode, CodeError> {
    let text = one_line(text)?;
    let (payload, fields) = if let Some(payload) = text.strip_prefix(PROFILE_V1) {
        (payload, 3)
    } else if let Some(payload) = text.strip_prefix(PROFILE_V2) {
        (payload, 4)
    } else {
        return Err(CodeError::Foreign);
    };
    let raw = base45_decode(payload).ok_or(CodeError::Invalid)?;
    let (lengths, mut rest) = raw.split_at_checked(fields).ok_or(CodeError::Invalid)?;
    let mut fields = Vec::with_capacity(fields);
    for length in lengths {
        let (field, tail) = rest
            .split_at_checked(usize::from(*length))
            .ok_or(CodeError::Invalid)?;
        fields.push(std::str::from_utf8(field).map_err(|_| CodeError::Invalid)?);
        rest = tail;
    }
    // What is left must be exactly the key.
    match *fields.as_slice() {
        [label, node, endpoint] => server_code(label, node, endpoint, None, rest),
        [label, node, endpoint, onion] => server_code(label, node, endpoint, Some(onion), rest),
        _ => Err(CodeError::Invalid),
    }
}

/// The server behind an exported file: the JSON profile or the code itself.
pub(crate) fn decode_profile_file(bytes: &[u8]) -> Result<ServerCode, CodeError> {
    let text = std::str::from_utf8(bytes).map_err(|_| CodeError::Invalid)?;
    if !text.trim_start().starts_with('{') {
        return decode_profile(text);
    }
    let profile: Profile = serde_json::from_str(text).map_err(|_| CodeError::Invalid)?;
    if profile.version != 1 {
        return Err(CodeError::Invalid);
    }
    let key = data_encoding::HEXLOWER_PERMISSIVE
        .decode(profile.server_public_key_hex.as_bytes())
        .map_err(|_| CodeError::Invalid)?;
    server_code(
        &profile.label,
        &profile.server_node_id,
        &profile.endpoint,
        profile.onion.as_deref(),
        &key,
    )
}

fn server_code(
    label: &str,
    node: &str,
    endpoint: &str,
    onion: Option<&str>,
    key: &[u8],
) -> Result<ServerCode, CodeError> {
    let plain = |text: &str| text.bytes().all(|byte| byte.is_ascii_graphic());
    if !FIELD_LEN.contains(&label.len())
        || !FIELD_LEN.contains(&node.len())
        || !ENDPOINT_LEN.contains(&endpoint.len())
        || onion.is_some_and(|onion| !ONION_LEN.contains(&onion.len()) || !plain(onion))
        || key.len() != ML_DSA_65_PUBLIC_KEY_LEN
        || label.trim().is_empty()
        || label.chars().any(char::is_control)
        || !plain(node)
        || !plain(endpoint)
    {
        return Err(CodeError::Invalid);
    }
    Ok(ServerCode {
        label: safe_name_or(label, "server"),
        node: NodeId::try_from_str(node).map_err(|_| CodeError::Invalid)?,
        endpoint: endpoint.to_owned(),
        onion: onion.map(str::to_owned),
        public_key: key.to_vec(),
    })
}

/// The QR text of a server profile, or `None` if it does not fit into one. An
/// address of the admin page is not part of the code.
pub(super) fn profile_code(profile_json: &str) -> Option<String> {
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
        assert_eq!(encode_enrollment(&decoded(&text)?), Some(text.clone()));
        for text in [text.clone(), format!("{text}\n"), format!("{text}\r\n")] {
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
        assert_eq!(
            decode_file(export.to_string().as_bytes()),
            decode_enrollment(&text)
        );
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
        for foreign in [
            "",
            "https://example.org",
            "HARW:PROFILE:1:BB8",
            " HARW:ENROLL:1:BB8",
        ] {
            assert_eq!(
                decode_enrollment(foreign),
                Err(CodeError::Foreign),
                "{foreign}"
            );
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

    #[test]
    fn a_code_is_built_only_for_a_node_that_belongs_to_its_key() -> TestResult {
        let own = Enrollment {
            label: own_name("Desk\u{202e}"),
            node: NodeId::try_from_str(node_of(&PHONE)).map_err(ctx("node"))?,
            public_key_hex: data_encoding::HEXLOWER.encode(&PHONE),
        };
        let text = encode_enrollment(&own).ok_or(TestError::Missing("code"))?;
        assert_eq!(decoded(&text)?.label, "Desk");
        assert_eq!(own_name("\u{2066}"), "computer");
        assert!(own_name(&"\u{1f5a5}".repeat(64)).len() <= *FIELD_LEN.end());
        let foreign = Enrollment {
            node: NodeId::try_from_str("gateway").map_err(ctx("node"))?,
            ..own
        };
        assert_eq!(encode_enrollment(&foreign), None);
        Ok(())
    }

    fn profile_text(prefix: &str, fields: &[&str], key: &[u8]) -> TestResult<String> {
        let mut raw = Vec::new();
        for field in fields {
            raw.push(u8::try_from(field.len()).map_err(ctx("field"))?);
        }
        for field in fields {
            raw.extend_from_slice(field.as_bytes());
        }
        raw.extend_from_slice(key);
        Ok(format!("{prefix}{}", base45_encode(&raw)))
    }

    #[test]
    fn a_server_code_gives_the_server_that_showed_it() -> TestResult {
        let mut profile = serde_json::json!({
            "version": 1, "label": "Harw gateway", "endpoint": "192.0.2.1:4433",
            "server_node_id": "gateway",
            "server_public_key_hex": data_encoding::HEXLOWER.encode(&PHONE),
            "admin_url": "http://example.invalid",
        });
        for onion in [None, Some(format!("{}.onion", "a".repeat(56)))] {
            if let Some(onion) = &onion {
                profile["onion"] = serde_json::json!(onion);
            }
            let json = profile.to_string();
            let text = profile_code(&json).ok_or(TestError::Missing("code"))?;
            let expected = ServerCode {
                label: "Harw gateway".to_owned(),
                node: NodeId::try_from_str("gateway").map_err(ctx("node"))?,
                endpoint: "192.0.2.1:4433".to_owned(),
                onion,
                public_key: PHONE.to_vec(),
            };
            assert!(!format!("{expected:?}").contains("192.0.2.1"));
            for form in [text.clone(), format!("{text}\n"), format!("{text}\r\n")] {
                assert_eq!(decode_profile(&form), Ok(expected.clone()));
                assert_eq!(decode_profile_file(form.as_bytes()), Ok(expected.clone()));
            }
            assert_eq!(decode_profile_file(json.as_bytes()), Ok(expected));
        }
        profile["version"] = serde_json::json!(2);
        assert_eq!(
            decode_profile_file(profile.to_string().as_bytes()),
            Err(CodeError::Invalid)
        );
        Ok(())
    }

    #[test]
    fn a_damaged_or_foreign_server_code_is_refused() -> TestResult {
        let server = ["Server", "gateway", "192.0.2.1:4433"];
        let longer = [&PHONE[..], &[7]].concat();
        assert!(decode_profile(&profile_text(PROFILE_V1, &server, &PHONE)?).is_ok());
        assert_eq!(
            decode_profile(&"A".repeat(MAX_TEXT_LEN + 1)),
            Err(CodeError::TooLong)
        );
        for foreign in [
            String::new(),
            "HARW:PROFILE:3:BB8".to_owned(),
            code_of("Phone", &node_of(&PHONE), &PHONE)?,
        ] {
            assert_eq!(decode_profile(&foreign), Err(CodeError::Foreign));
        }
        let onion = |length: usize| "a".repeat(length);
        for invalid in [
            PROFILE_V1.to_owned(),
            profile_text(PROFILE_V1, &server, &PHONE[1..])?,
            profile_text(PROFILE_V1, &server, &longer)?,
            // A space is a digit: at the end it is not ignored.
            format!("{}  ", profile_text(PROFILE_V1, &server, &PHONE)?),
            profile_text(
                PROFILE_V1,
                &["Server", "gateway", "192.0.2.1 :4433"],
                &PHONE,
            )?,
            profile_text(
                PROFILE_V1,
                &["Server", "gate way", "192.0.2.1:4433"],
                &PHONE,
            )?,
            profile_text(PROFILE_V1, &["", "gateway", "192.0.2.1:4433"], &PHONE)?,
            profile_text(PROFILE_V1, &["a\nb", "gateway", "192.0.2.1:4433"], &PHONE)?,
            profile_text(PROFILE_V1, &["Server", "gateway", ""], &PHONE)?,
            profile_text(PROFILE_V2, &server, &PHONE)?,
            profile_text(
                PROFILE_V2,
                &["Server", "gateway", "192.0.2.1:4433", &onion(61)],
                &PHONE,
            )?,
            profile_text(
                PROFILE_V2,
                &["Server", "gateway", "192.0.2.1:4433", &onion(69)],
                &PHONE,
            )?,
        ] {
            assert_eq!(decode_profile(&invalid), Err(CodeError::Invalid));
        }
        Ok(())
    }
}
