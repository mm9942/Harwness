//! A cloud UIA model review belongs to one negotiated link. It never grants generic step-up.

use std::sync::{Arc, Mutex, Weak};
use std::time::{Duration, Instant};

use harw_protocol::session_wire::{
    CommandEffect, CommandRunParams, CommandRunResult, StepUpCancelParams, StepUpChallenge,
    StepUpConfirmParams,
};

use super::{Link, MobileCore, MobileError, ServerProfile, auto_title::profile_matches};
use crate::manage::{STEPUP_MAX_VALID_MS, check_client_msg_id, check_line, run_result};
use crate::{ManageRunResult, ManageStepUp};

#[derive(uniffi::Object)]
pub struct MobileUiaModelAccess {
    link: Weak<Link>,
    profile_epoch: u64,
    pending: Mutex<Option<Review>>,
}

struct Review {
    provider: String,
    model: String,
    challenge: ManageStepUp,
    expiry: ReviewExpiry,
}

#[derive(Clone, Copy)]
struct ReviewExpiry {
    expires_at: jiff::Timestamp,
    deadline: Instant,
}

impl ReviewExpiry {
    fn check(self, now: jiff::Timestamp, monotonic: Instant) -> Result<(), MobileError> {
        if now >= self.expires_at || monotonic >= self.deadline {
            return Err(expired());
        }
        Ok(())
    }
}

fn expired() -> MobileError {
    MobileError::Denied {
        detail: "Die UIA-Bestätigung ist abgelaufen oder die Uhrzeit weicht ab.".into(),
    }
}

fn invalid() -> MobileError {
    MobileError::Denied {
        detail: "Die Serverantwort passt nicht zur Auswahl. Bitte den Katalog erneut laden.".into(),
    }
}

fn valid_target(provider: &str, model: &str) -> bool {
    let name = |b: u8| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-');
    (1..=256).contains(&provider.len())
        && provider.bytes().all(name)
        && !matches!(provider, "." | "..")
        && (1..=256).contains(&model.len())
        && model.bytes().all(|b| name(b) || matches!(b, b':' | b'/'))
        && !model.split('/').any(|part| matches!(part, "" | "." | ".."))
}

const SCOPE: &str = "Freigegebene UIAs folgen der Wahl ab der nächsten Nachricht. Für andere Sitzungen gilt sie ab dem nächsten Start.";

fn matches_review(challenge: &StepUpChallenge, provider: &str, model: &str) -> bool {
    // The exact suffix and two ASCII targets allow only the single prescribed line break.
    if challenge.action != "models.set"
        || challenge.target != "uia"
        || challenge.text.len() > 4096
        || !valid_target(provider, model)
    {
        return false;
    }
    let Some(old) = challenge
        .text
        .strip_prefix("models.set uia: ")
        .and_then(|line| line.strip_suffix(&format!(" -> {provider}/{model}\n{SCOPE}")))
    else {
        return false;
    };
    old == "-" || old.split_once('/').is_some_and(|(p, m)| valid_target(p, m))
}

/// Check the wire deadline before the generic converter can substitute a clock-skew fallback.
/// Conversion verifies the exact lowercase ID, nonce and domain-separated text hash.
fn read_review(
    wire: CommandRunResult,
    provider: String,
    model: String,
    now: jiff::Timestamp,
    received: Instant,
) -> Result<(ManageRunResult, Option<Review>), MobileError> {
    let Some(raw) = &wire.stepup else {
        return if !wire.ok && wire.effect == CommandEffect::Refused {
            Ok((run_result(wire, now)?, None))
        } else {
            Err(invalid())
        };
    };
    if !wire.ok
        || wire.effect != CommandEffect::StepupRequired
        || !matches_review(raw, &provider, &model)
    {
        return Err(invalid());
    }
    let expires_at = raw.expires_at;
    // Also reject 60 s plus a fraction of a millisecond before flooring for the phone timer.
    let latest = now
        .checked_add(jiff::SignedDuration::from_secs(60))
        .map_err(|_| expired())?;
    let remaining = expires_at
        .as_millisecond()
        .saturating_sub(now.as_millisecond());
    let ms = u64::try_from(remaining).map_err(|_| expired())?;
    if expires_at > latest || !(1..=STEPUP_MAX_VALID_MS).contains(&ms) {
        return Err(expired());
    }
    let deadline = received
        .checked_add(Duration::from_millis(ms))
        .ok_or_else(expired)?;
    let result = run_result(wire, now)?;
    let challenge = result.stepup.clone().ok_or_else(invalid)?;
    let expiry = ReviewExpiry {
        expires_at,
        deadline,
    };
    Ok((
        result,
        Some(Review {
            provider,
            model,
            challenge,
            expiry,
        }),
    ))
}

impl MobileUiaModelAccess {
    fn take(&self, challenge: &ManageStepUp) -> Result<Review, MobileError> {
        self.pending
            .lock()
            .map_err(|_| invalid())?
            .take_if(|pending| pending.challenge == *challenge)
            .ok_or_else(invalid)
    }
}

impl MobileCore {
    fn uia_model_link(&self, access: &MobileUiaModelAccess) -> Result<Arc<Link>, MobileError> {
        let link = access.link.upgrade().ok_or(MobileError::Disconnected)?;
        let state = self.shared.state();
        if !state.same_link(&link)
            || access.profile_epoch != state.profile_epoch
            || !link.backend.ack().supports_uia_models_stepup()
        {
            return Err(MobileError::Disconnected);
        }
        Ok(link)
    }
}

#[uniffi::export]
impl MobileCore {
    /// Capture the authenticated connection used to read the catalog. No transport I/O.
    pub fn uia_model_access(&self, profile: ServerProfile) -> Option<Arc<MobileUiaModelAccess>> {
        let state = self.shared.state();
        let link = state.active().ok()?;
        if !profile_matches(&state, &link, Some(&profile))
            || !link.backend.ack().supports_uia_models_stepup()
        {
            return None;
        }
        Some(Arc::new(MobileUiaModelAccess {
            link: Arc::downgrade(&link),
            profile_epoch: state.profile_epoch,
            pending: Mutex::new(None),
        }))
    }

    /// This request can only stage a review, never save a selection by itself.
    pub fn review_uia_model(
        &self,
        access: Arc<MobileUiaModelAccess>,
        provider: String,
        model: String,
        client_msg_id: String,
    ) -> Result<ManageRunResult, MobileError> {
        if !valid_target(&provider, &model) {
            return Err(invalid());
        }
        let line = format!("/models set uia {provider}/{model}");
        check_line(&line)?;
        check_client_msg_id(&client_msg_id)?;
        let params = CommandRunParams {
            session_id: None,
            line,
            client_msg_id,
        };
        let link = self.uia_model_link(&access)?;
        let wire =
            self.run(async move { link.request(link.backend.port().command_run(params)).await })?;
        let received = Instant::now();
        let (result, review) =
            read_review(wire, provider, model, jiff::Timestamp::now(), received)?;
        self.uia_model_link(&access)?;
        if let Some(review) = review {
            let mut pending = access.pending.lock().map_err(|_| invalid())?;
            if pending.is_some() {
                return Err(invalid());
            }
            review
                .expiry
                .check(jiff::Timestamp::now(), Instant::now())?;
            *pending = Some(review);
        }
        Ok(result)
    }

    /// Consume exactly the verified review shown before device authentication, on its original link.
    pub fn confirm_uia_model(
        &self,
        access: Arc<MobileUiaModelAccess>,
        challenge: ManageStepUp,
    ) -> Result<ManageRunResult, MobileError> {
        let review = access.take(&challenge)?;
        let link = self.uia_model_link(&access)?;
        let params = StepUpConfirmParams {
            stepup_id: challenge.stepup_id,
            hash: challenge.hash,
        };
        let expiry = review.expiry;
        let result = self.run(async move {
            // Authentication and scheduling consume the original server deadline.
            expiry.check(jiff::Timestamp::now(), Instant::now())?;
            link.request(link.backend.port().stepup_confirm(params))
                .await
        })?;
        self.uia_model_link(&access)?;
        if !valid_receipt(&result, &review) {
            return Err(invalid());
        }
        run_result(result, jiff::Timestamp::now())
    }

    pub fn cancel_uia_model(
        &self,
        access: Arc<MobileUiaModelAccess>,
        challenge: ManageStepUp,
    ) -> Result<(), MobileError> {
        access.take(&challenge)?;
        let link = self.uia_model_link(&access)?;
        let params = StepUpCancelParams {
            stepup_id: challenge.stepup_id,
        };
        self.run(async move {
            link.request(link.backend.port().stepup_cancel(params))
                .await
        })
    }
}

fn valid_receipt(result: &CommandRunResult, review: &Review) -> bool {
    if result.stepup.is_some() {
        return false;
    }
    if !result.ok {
        return result.effect == CommandEffect::Refused;
    }
    result.effect == CommandEffect::NextSession
        && result.data.as_ref().is_some_and(|data| {
            data["persisted"] == true
                && data["action"] == "set"
                && data["role"] == "uia"
                && data["provider"].as_str() == Some(review.provider.as_str())
                && data["model"].as_str() == Some(review.model.as_str())
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::manage::stepup_hash;

    fn timestamp(seconds: i64) -> Result<jiff::Timestamp, MobileError> {
        jiff::Timestamp::from_second(seconds).map_err(|_| invalid())
    }

    fn wire() -> Result<StepUpChallenge, MobileError> {
        let text = "models.set uia: old/m -> p/org/new:1\nFreigegebene UIAs folgen der Wahl ab der nächsten Nachricht. Für andere Sitzungen gilt sie ab dem nächsten Start.";
        let nonce = "00".repeat(32);
        Ok(StepUpChallenge {
            stepup_id: "ab".repeat(16),
            action: "models.set".into(),
            target: "uia".into(),
            text: text.into(),
            hash: stepup_hash(&nonce, text).ok_or_else(invalid)?,
            nonce,
            expires_at: timestamp(1_030)?,
        })
    }

    fn read(challenge: StepUpChallenge, received: Instant) -> Result<Review, MobileError> {
        let reply = CommandRunResult {
            ok: true,
            text: String::new(),
            data: None,
            effect: CommandEffect::StepupRequired,
            reason_code: None,
            stepup: Some(challenge),
        };
        let (_, review) = read_review(
            reply,
            "p".into(),
            "org/new:1".into(),
            timestamp(1_000)?,
            received,
        )?;
        review.ok_or_else(invalid)
    }

    fn review() -> Result<Review, MobileError> {
        read(wire()?, Instant::now())
    }

    #[test]
    fn expired_or_overlong_reviews_never_receive_the_generic_fallback() -> Result<(), MobileError> {
        let received = Instant::now();
        for seconds in [999, 1_000, 1_061] {
            let mut challenge = wire()?;
            challenge.expires_at = timestamp(seconds)?;
            assert!(read(challenge, received).is_err());
        }
        for (seconds, lifetime) in [(1_001, 1_000), (1_055, 55_000), (1_060, 60_000)] {
            let mut challenge = wire()?;
            challenge.expires_at = timestamp(seconds)?;
            let review = read(challenge, received)?;
            assert_eq!(review.challenge.valid_for_ms, lifetime);
        }
        let expiry = read(wire()?, received)?.expiry;
        expiry.check(timestamp(1_029)?, received + Duration::from_secs(29))?;
        assert!(expiry.check(timestamp(1_030)?, received).is_err());
        assert!(
            expiry
                .check(timestamp(990)?, received + Duration::from_secs(30))
                .is_err()
        );
        Ok(())
    }

    #[test]
    fn reject_malformed_identifiers_hash_and_noncanonical_hashed_text() -> Result<(), MobileError> {
        let now = Instant::now();
        let mut bad = wire()?;
        bad.stepup_id.make_ascii_uppercase();
        assert!(read(bad, now).is_err());
        let mut bad = wire()?;
        bad.nonce.truncate(63);
        assert!(read(bad, now).is_err());
        let mut bad = wire()?;
        bad.hash = "00".repeat(32);
        assert!(read(bad, now).is_err());
        let mut bad = wire()?;
        bad.action = "models.reset".into();
        assert!(read(bad, now).is_err());
        let oversized = "x".repeat(4097);
        for old in [
            "other\t/m",
            "a\u{202e}/m",
            "a\r/m",
            "a\n/m",
            oversized.as_str(),
        ] {
            let mut bad = wire()?;
            bad.text = bad.text.replace("old/m", old);
            bad.hash = stepup_hash(&bad.nonce, &bad.text).ok_or_else(invalid)?;
            assert!(read(bad, now).is_err());
        }
        Ok(())
    }

    #[test]
    fn only_the_reviewed_uia_target_can_be_consumed_once() -> Result<(), MobileError> {
        let review = review()?;
        let challenge = review.challenge.clone();
        assert!(valid_target("p", "org/new:1"));
        for bad in ["", "m high", "/m", "m/", "org/../m", "org//m", "org/./m"] {
            assert!(!valid_target("p", bad));
        }
        let mut raw = wire()?;
        assert!(matches_review(&raw, "p", "org/new:1"));
        assert!(!matches_review(&raw, "other", "org/new:1"));
        assert!(!matches_review(&raw, "p", "other"));
        raw.target = "worker".into();
        assert!(!matches_review(&raw, "p", "org/new:1"));
        let mut other = challenge.clone();
        other.target = "worker".into();
        let access = MobileUiaModelAccess {
            link: Weak::new(),
            profile_epoch: 0,
            pending: Mutex::new(Some(review)),
        };
        assert!(access.take(&other).is_err());
        assert!(access.take(&challenge).is_ok());
        assert!(access.take(&challenge).is_err());
        Ok(())
    }

    #[test]
    fn a_model_receipt_must_confirm_persistence_for_the_same_selection() -> Result<(), MobileError>
    {
        let review = review()?;
        let mut receipt = CommandRunResult {
            ok: true,
            text: String::new(),
            data: Some(serde_json::json!({
                "persisted": true, "role": "uia", "action": "set", "provider": "p", "model": "org/new:1"
            })),
            effect: CommandEffect::NextSession,
            reason_code: None,
            stepup: None,
        };
        assert!(valid_receipt(&receipt, &review));
        receipt.effect = CommandEffect::Applied;
        assert!(!valid_receipt(&receipt, &review));
        receipt.effect = CommandEffect::NextSession;
        let original = receipt.data.clone().ok_or_else(invalid)?;
        for (field, wrong) in [
            ("persisted", serde_json::json!(false)),
            ("model", serde_json::json!("other")),
            ("role", serde_json::json!("worker")),
        ] {
            let mut data = original.clone();
            data[field] = wrong;
            receipt.data = Some(data);
            assert!(!valid_receipt(&receipt, &review));
        }
        Ok(())
    }
}
