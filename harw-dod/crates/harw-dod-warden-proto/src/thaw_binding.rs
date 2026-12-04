//! Read-only parsing of the independent Escalator's signed operator labels.

/// Extracts the Freeze nonce only from a canonical early-thaw binding.
#[must_use]
pub fn original_nonce(operator_id: &str) -> Option<&str> {
    scope(operator_id).map(|(_, nonce)| nonce)
}

/// Reads the requester and original Freeze nonce from a signed early-thaw label.
#[must_use]
pub fn scope(operator_id: &str) -> Option<(u32, &str)> {
    let (uid, scope) = operator_id.strip_prefix("thaw:")?.split_once(':')?;
    let (nonce, digest) = scope.split_once(':')?;
    if !is_hex(nonce, 32) || !is_hex(digest, 64) {
        return None;
    }
    Some((nonzero_uid(uid)?, nonce))
}

/// Reads the original human requester from the Escalator's signed Freeze label.
#[must_use]
pub fn freeze_requester(operator_id: &str) -> Option<u32> {
    let (uid, digest) = operator_id
        .strip_prefix("polkit-requester:uid:")?
        .split_once(":proposal:")?;
    if !is_hex(digest, 64) {
        return None;
    }
    nonzero_uid(uid)
}

fn nonzero_uid(uid: &str) -> Option<u32> {
    if uid.starts_with('0') || !uid.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    uid.parse::<u32>().ok().filter(|uid| *uid != 0)
}

fn is_hex(value: &str, len: usize) -> bool {
    value.len() == len
        && value
            .bytes()
            .all(|byte| byte.is_ascii_digit() || matches!(byte, b'a'..=b'f'))
}
