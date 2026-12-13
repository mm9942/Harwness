//! Owner-reviewed correction from one authenticated, completed user turn.

use std::{
    fs::File,
    io::{self, Read},
    num::NonZeroU64,
    path::Path,
};

use harw_protocol::uia::AssistantOwnerWorkReference;
use harw_session_host::{
    HostError, PersonalUiaReceiptRequest, read_persistent_uia_completed_receipt,
    uia_catalog::PersonalUiaRecord,
};
use harw_session_store::TranscriptStore;
use harw_types::{ContentDigest, DeviceId, ItemId};
use jiff::Timestamp;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::{
    ConfirmationEffect, FACT_DESCRIPTION, MAX_STDIN_BYTES, MemoryRecord, confirmation_token,
    current_processor, fact_text_projection_digest, read_fact_body, storage, valid_fact_name,
};
#[cfg(test)]
use super::{GrantInput, SignedDuration};
use crate::{
    cli::GlobalArgs,
    output::Printer,
    personal_uia_grant::Target,
    personal_uia_provision::{INVALID_CONFIRMATION, STORAGE_ERROR},
};
use zeroize::Zeroizing;

const CODE_BYTES: usize = 12;
const MAX_COMMAND_BYTES: usize = MAX_STDIN_BYTES + 160;

/// Correlates intentional source text with one generation of owner opt-in.
/// It is public to the conversation and supplies no request authorization.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "String")]
pub(super) struct CorrectionCode(String);

impl CorrectionCode {
    pub(super) fn generate() -> Result<Self, HostError> {
        let mut bytes = [0; CODE_BYTES];
        getrandom::fill(&mut bytes).map_err(|_| HostError::Storage(STORAGE_ERROR.into()))?;
        let mut code = String::with_capacity(CODE_BYTES * 2);
        const HEX: &[u8; 16] = b"0123456789abcdef";
        for byte in bytes {
            code.push(char::from(HEX[usize::from(byte >> 4)]));
            code.push(char::from(HEX[usize::from(byte & 0x0f)]));
        }
        Ok(Self(code))
    }

    pub(super) fn as_str(&self) -> &str {
        &self.0
    }
}

impl TryFrom<String> for CorrectionCode {
    type Error = &'static str;

    fn try_from(value: String) -> Result<Self, Self::Error> {
        if value.len() != CODE_BYTES * 2
            || !value
                .bytes()
                .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
        {
            return Err("Ungültiger Personal-UIA-Korrekturcode.");
        }
        Ok(Self(value))
    }
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Observation {
    pub(super) sequence: u64,
    pub(super) user_message: ItemId,
    pub(super) witness: ContentDigest,
}

struct CorrectionInput {
    fact: String,
    code: CorrectionCode,
    body: Zeroizing<String>,
    original_digest: ContentDigest,
}

impl CorrectionInput {
    fn read(input: impl Read) -> Result<Self, String> {
        let mut bytes = Zeroizing::new(Vec::new());
        input
            .take((MAX_COMMAND_BYTES + 1) as u64)
            .read_to_end(&mut bytes)
            .map_err(|_| "Gesprächsbeitrag konnte nicht gelesen werden.")?;
        if bytes.len() > MAX_COMMAND_BYTES {
            return Err("Gesprächsbeitrag ist zu groß.".into());
        }
        let text = std::str::from_utf8(&bytes).map_err(|_| "Gesprächsbeitrag muss UTF-8 sein.")?;
        let (fact, rest) = text
            .strip_prefix("/correct ")
            .and_then(|text| text.split_once(' '))
            .filter(|(fact, _)| valid_fact_name(fact))
            .ok_or("Erwartet /correct FAKT CODE TEXT.")?;
        let (code, body) = rest
            .split_once(' ')
            .ok_or("Erwartet /correct FAKT CODE TEXT.")?;
        if body.chars().any(|ch| matches!(ch,
            '\u{061c}' | '\u{200e}'..='\u{200f}' | '\u{2028}'..='\u{202e}' | '\u{2066}'..='\u{206f}'
        )) {
            return Err("Korrektur enthält ungültige Zeichen.".into());
        }
        Ok(Self {
            fact: fact.to_owned(),
            code: CorrectionCode::try_from(code.to_owned())?,
            body: read_fact_body(body.as_bytes())?,
            original_digest: ContentDigest::of(&bytes),
        })
    }
}

pub(super) fn run(
    global: &GlobalArgs,
    device: &str,
    instance: Option<&str>,
    source: &Path,
    allow_canonical_readership: bool,
    confirmation: Option<&str>,
) -> Result<(), String> {
    let value = run_json(
        global,
        device,
        instance,
        source,
        allow_canonical_readership,
        confirmation,
        io::stdin().lock(),
    )?;
    let text = serde_json::to_string_pretty(&value).map_err(|_| STORAGE_ERROR)?;
    Printer::new(global.output()).value(&text, value)
}

pub(crate) fn run_json(
    global: &GlobalArgs,
    device: &str,
    instance: Option<&str>,
    source: &Path,
    allow_canonical_readership: bool,
    confirmation: Option<&str>,
    input: impl Read,
) -> Result<Value, String> {
    if !allow_canonical_readership {
        return Err(
            "Bestätige die Leserschaft des kanonischen Gesprächs mit --allow-canonical-readership."
                .into(),
        );
    }
    let input = CorrectionInput::read(input)?;
    let source = crate::personal_uia_cycle::read_source(source)?;
    if source.text_digest != input.original_digest {
        return Err("Die Originalbytes stimmen nicht mit dem Gesprächsbeleg überein.".into());
    }
    let home = crate::home::resolve_home(global.home.clone())?;
    let device = DeviceId::try_from_str(device).map_err(|_| "Ungültige Geräte-ID.")?;
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|_| "Lokale Laufzeit konnte nicht gestartet werden.")?;
    let target = runtime.block_on(Target::open(&home, &device, instance))?;
    target
        .with_current_work_directory_at_live_epoch(|directory, catalog, record, epoch| {
            crate::personal_uia_cycle::require_local_writer(&target)?;
            if !matches_source(&source, record, epoch) {
                return Err(HostError::Revoked);
            }
            let transcripts = TranscriptStore::new(&target.instance_dir().join("transcripts"));
            let receipt = read_persistent_uia_completed_receipt(
                catalog,
                record,
                &transcripts,
                target.member(),
                PersonalUiaReceiptRequest {
                    client_request_id: &source.client_request_id,
                    user_message: &source.user_message,
                    assistant_message: &source.assistant_message,
                    text_digest: source.text_digest,
                },
            )?;
            let observation = Observation {
                sequence: receipt.user_sequence(),
                user_message: source.user_message.clone(),
                witness: receipt.witness_digest(),
            };
            review(
                &home,
                &target,
                directory,
                record,
                &input,
                observation,
                confirmation,
            )
        })
        .map_err(|error| error.to_string())
}

fn matches_source(
    source: &AssistantOwnerWorkReference,
    record: &PersonalUiaRecord,
    epoch: NonZeroU64,
) -> bool {
    source.instance.key == record.instance
        && source.instance.coordinator.node == record.coordinator_node
        && source.instance.coordinator.key_fingerprint == record.coordinator_key
        && source.instance.coordinator.epoch <= epoch
        && source.config_revision == record.config_revision
}

fn review(
    home: &Path,
    target: &Target,
    directory: &File,
    record: &PersonalUiaRecord,
    input: &CorrectionInput,
    observation: Observation,
    confirmation: Option<&str>,
) -> Result<Value, HostError> {
    let member = target.member();
    let current =
        storage::load_at(directory, &member.device, &input.fact)?.ok_or(HostError::NotFound)?;
    let send = target.current_send_grant()?;
    let route = current_processor(home, target, record)?;
    if !current.permits(
        record,
        member,
        send.revision,
        send.expires_at,
        &route,
        Timestamp::now(),
    ) {
        return Err(HostError::Revoked);
    }
    let digest = fact_text_projection_digest(FACT_DESCRIPTION, &input.body)
        .map_err(|_| HostError::Protocol("Der Personal-UIA-Fakt ist zu groß.".into()))?;
    let next = current.corrected(&input.code, &observation, digest)?;
    if let Some(next) = &next {
        let token = confirmation_token(
            target,
            record,
            Some(&current),
            next,
            ConfirmationEffect::Correction,
            false,
        )?;
        let (state, preview, confirm) = match confirmation {
            None => ("preview", Some(input.body.as_str()), Some(token)),
            Some(confirmed) if confirmed == token => {
                target.with_current_recall_grant(&send, || {
                    storage::publish_correction(
                        directory,
                        &target.instance_dir(),
                        &current,
                        next,
                        &input.body,
                    )
                })?;
                let state = if next.revision == current.revision {
                    "observed"
                } else {
                    "applied"
                };
                (state, None, None)
            }
            Some(_) => return Err(HostError::Denied(INVALID_CONFIRMATION.into())),
        };
        return Ok(report(
            state,
            record,
            &current,
            next,
            &observation,
            preview,
            confirm,
        ));
    }
    Ok(report(
        "already_observed",
        record,
        &current,
        &current,
        &observation,
        None,
        None,
    ))
}

fn report(
    state: &str,
    record: &PersonalUiaRecord,
    previous: &MemoryRecord,
    selected: &MemoryRecord,
    observation: &Observation,
    preview: Option<&str>,
    confirmation: Option<String>,
) -> Value {
    json!({
        "state": state, "action": "correct", "fact": selected.fact_name,
        "instance": record.instance.instance_id, "canonical_session": record.canonical_session,
        "model_route": record.model_route, "expires_at": selected.expires_at,
        "allow_canonical_readership": true,
        "previous_fact_digest": previous.fact_digest, "fact_digest": selected.fact_digest,
        "revision": selected.revision, "source": observation,
        "replacement_preview": preview, "confirmation": confirmation,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_bounded_exact_directive_is_correction_evidence() -> Result<(), String> {
        let exact = b"/correct timezone 0123456789abcdef01234567 UTC";
        let input = CorrectionInput::read(exact.as_slice())?;
        assert_eq!(input.fact, "timezone");
        assert_eq!(input.body.as_str(), "UTC\n");
        assert!(input.original_digest == ContentDigest::of(exact));
        for bad in [
            "I meant UTC",
            "quote /correct timezone 0123456789abcdef01234567 UTC",
            " /correct timezone 0123456789abcdef01234567 UTC",
            "/correct timezone 001 UTC",
            "/correct persona/definition 0123456789abcdef01234567 UTC",
        ] {
            assert!(CorrectionInput::read(bad.as_bytes()).is_err());
        }
        Ok(())
    }
}

#[cfg(test)]
pub(crate) fn seed_fixture(
    global: &GlobalArgs,
    device: &str,
    fact: &str,
    body: &str,
) -> Result<String, String> {
    let home = crate::home::resolve_home(global.home.clone())?;
    let device = DeviceId::try_from_str(device).map_err(|error| error.to_string())?;
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|error| error.to_string())?;
    let target = runtime.block_on(Target::open(&home, &device, None))?;
    target
        .with_current_work_directory(|directory, catalog| {
            let body = read_fact_body(body.as_bytes()).map_err(HostError::Protocol)?;
            let expiry = Timestamp::now()
                .checked_add(SignedDuration::from_secs(600))
                .map_err(|error| HostError::Protocol(error.to_string()))?;
            let mut grant = GrantInput::new(body, expiry, None)?;
            grant.allow_corrections = true;
            let preview =
                super::review(&target, directory, catalog, &home, fact, Some(&grant), None)?;
            let confirmed = super::review(
                &target,
                directory,
                catalog,
                &home,
                fact,
                Some(&grant),
                preview.confirmation.as_deref(),
            )?;
            confirmed
                .correction_code
                .map(|code| code.0)
                .ok_or(HostError::NotFound)
        })
        .map_err(|error| error.to_string())
}
