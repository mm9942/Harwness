//! Which lesson of this assistant may be copied to a shared space, and in
//! which words. Only rules live here, nothing is stored and no right is
//! given. An excluded or unreadable conversation counts as excluded.

use harw_memory::facts::Sensitivity;
use harw_runtime::personal_persona::claim::{Claim, ClaimSource, ClaimState};
use harw_types::SessionId;

use super::*;

/// The only field whose notes describe work and neither a person nor a chat.
const SHAREABLE: &str = "lessons_learned";
/// Hex digits of the digest in the name of a shared copy.
const NAME_DIGITS: usize = 40;

/// Everything about the note itself. The caller also asks for its source.
pub(super) fn shareable(state: &State, claim: &Claim, now: Timestamp) -> bool {
    claim.field == SHAREABLE
        && claim.state == ClaimState::Active
        && !claim.expired(now)
        && !claim.guess()
        && claim.sensitivity == Sensitivity::Normal
        && claim.project.is_none()
        && state
            .claim_spec(&claim.field)
            .is_some_and(|spec| claim.admitted(&spec).is_ok())
}

/// The exact text that would leave. Another wording has to pass the same
/// checks as the stored one. None means that it does not.
pub(super) fn wording(state: &State, claim: &Claim, text: Option<&str>) -> Option<String> {
    let mut edited = claim.clone();
    if let Some(text) = text {
        text.clone_into(&mut edited.text);
    }
    let spec = state.claim_spec(&edited.field)?;
    edited.admitted(&spec).ok()?;
    Some(edited.text)
}

/// A note that rests on a conversation or on work from it follows the choice
/// for that conversation. Temporary conversations never store a note.
pub(super) fn remembered_source(directory: &File, session: &SessionId, claim: &Claim) -> bool {
    claim
        .sources
        .iter()
        .all(|source| matches!(source, ClaimSource::OwnerEntry {}))
        || may_remember(directory, session)
}

/// One note of one assistant always has the same name, so that a second share
/// corrects the first copy. The name shows nothing of either.
pub(super) fn fact_name(
    record: &PersonalUiaRecord,
    note: ContentDigest,
) -> Result<String, HostError> {
    let digest = digest(&(
        "harw.personal-uia.shared-lesson-name/v1",
        &record.instance,
        note,
    ))?
    .to_string();
    let digits = digest.get(..NAME_DIGITS).ok_or(HostError::Revoked)?;
    Ok(format!("lesson-{digits}"))
}

/// Whether the note behind a copy may still be shared. A copy is only marked,
/// because taking it back is the decision of the owner.
pub(super) fn copy_stands(
    state: &State,
    directory: &File,
    session: &SessionId,
    source: Option<ContentDigest>,
    now: Timestamp,
) -> bool {
    source
        .and_then(|note| state.claims().get(&note))
        .is_some_and(|claim| {
            shareable(state, claim, now) && remembered_source(directory, session, claim)
        })
}
