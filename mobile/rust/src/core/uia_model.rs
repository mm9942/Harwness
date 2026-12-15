//! A cloud UIA model review belongs to one negotiated link. It never grants generic step-up.

use std::sync::{Arc, Mutex, Weak};

use harw_protocol::session_wire::{
    CommandEffect, CommandRunParams, CommandRunResult, StepUpCancelParams, StepUpConfirmParams,
};

use super::{Link, MobileCore, MobileError, ServerProfile, auto_title::profile_matches};
use crate::manage::{check_client_msg_id, check_line, run_result};
use crate::{ManageEffect, ManageRunResult, ManageStepUp};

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
}

fn invalid() -> MobileError {
    MobileError::Denied { detail: "Die Serverantwort passt nicht zur Auswahl. Bitte den Katalog erneut laden.".into() }
}

fn valid_target(provider: &str, model: &str) -> bool {
    let name = |b: u8| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-');
    (1..=256).contains(&provider.len()) && provider.bytes().all(name)
        && !matches!(provider, "." | "..")
        && (1..=256).contains(&model.len())
        && model.bytes().all(|b| name(b) || matches!(b, b':' | b'/'))
        && !model.split('/').any(|part| matches!(part, "" | "." | ".."))
}

const SCOPE: &str = "Freigegebene UIAs folgen der Wahl ab der nächsten Nachricht. Für andere Sitzungen gilt sie ab dem nächsten Start.";

fn matches_review(challenge: &ManageStepUp, provider: &str, model: &str) -> bool {
    let Some(old) = challenge.text.strip_prefix("models.set uia: ").and_then(|line| {
        line.strip_suffix(&format!(" -> {provider}/{model}\n{SCOPE}"))
    }) else { return false };
    challenge.action == "models.set" && challenge.target == "uia"
        && (old == "-" || old.split_once('/').is_some_and(|(p, m)| valid_target(p, m)))
}

impl MobileUiaModelAccess {
    fn take(&self, challenge: &ManageStepUp) -> Result<Review, MobileError> {
        self.pending.lock().map_err(|_| invalid())?
            .take_if(|pending| pending.challenge == *challenge).ok_or_else(invalid)
    }
}

impl MobileCore {
    fn uia_model_link(&self, access: &MobileUiaModelAccess) -> Result<Arc<Link>, MobileError> {
        let link = access.link.upgrade().ok_or(MobileError::Disconnected)?;
        let state = self.shared.state();
        if !state.same_link(&link) || access.profile_epoch != state.profile_epoch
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
        if !profile_matches(&state, &link, Some(&profile)) || !link.backend.ack().supports_uia_models_stepup() {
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
        let params = CommandRunParams { session_id: None, line, client_msg_id };
        let link = self.uia_model_link(&access)?;
        let wire = self.run(async move { link.request(link.backend.port().command_run(params)).await })?;
        let result = run_result(wire, jiff::Timestamp::now())?;
        self.uia_model_link(&access)?;
        match (&result.stepup, result.effect, result.ok) {
            (None, ManageEffect::Refused, false) => {}
            (Some(challenge), ManageEffect::StepupRequired, true) if matches_review(challenge, &provider, &model) => {
                let mut pending = access.pending.lock().map_err(|_| invalid())?;
                if pending.is_some() {
                    return Err(invalid());
                }
                *pending = Some(Review { provider, model, challenge: challenge.clone() });
            }
            _ => return Err(invalid()),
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
        let params = StepUpConfirmParams { stepup_id: challenge.stepup_id, hash: challenge.hash };
        let result = self.run(async move { link.request(link.backend.port().stepup_confirm(params)).await })?;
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
        let params = StepUpCancelParams { stepup_id: challenge.stepup_id };
        self.run(async move { link.request(link.backend.port().stepup_cancel(params)).await })
    }
}

fn valid_receipt(result: &CommandRunResult, review: &Review) -> bool {
    if result.stepup.is_some() {
        return false;
    }
    if !result.ok {
        return result.effect == CommandEffect::Refused;
    }
    result.effect == CommandEffect::NextSession && result.data.as_ref().is_some_and(|data| {
        data["persisted"] == true && data["action"] == "set" && data["role"] == "uia"
            && data["provider"].as_str() == Some(review.provider.as_str())
            && data["model"].as_str() == Some(review.model.as_str())
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::manage::{stepup_from_wire, stepup_hash};
    use harw_protocol::session_wire::StepUpChallenge;

    fn review() -> Result<Review, MobileError> {
        let now = jiff::Timestamp::now();
        let text = "models.set uia: old/m -> p/org/new:1\nFreigegebene UIAs folgen der Wahl ab der nächsten Nachricht. Für andere Sitzungen gilt sie ab dem nächsten Start.";
        let nonce = "00".repeat(32);
        let wire = StepUpChallenge {
            stepup_id: "ab".repeat(16),
            action: "models.set".into(),
            target: "uia".into(),
            text: text.into(),
            hash: stepup_hash(&nonce, text).ok_or_else(invalid)?,
            nonce,
            expires_at: now,
        };
        Ok(Review {
            provider: "p".into(),
            model: "org/new:1".into(),
            challenge: stepup_from_wire(wire, now)?,
        })
    }

    #[test]
    fn only_the_reviewed_uia_target_can_be_consumed_once() -> Result<(), MobileError> {
        let review = review()?;
        let challenge = review.challenge.clone();
        assert!(valid_target("p", "org/new:1"));
        for bad in ["", "m high", "/m", "m/", "org/../m", "org//m", "org/./m"] {
            assert!(!valid_target("p", bad));
        }
        assert!(matches_review(&challenge, "p", "org/new:1"));
        assert!(!matches_review(&challenge, "other", "org/new:1"));
        assert!(!matches_review(&challenge, "p", "other"));
        let mut other = challenge.clone();
        other.target = "worker".into();
        assert!(!matches_review(&other, "p", "org/new:1"));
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
    fn a_model_receipt_must_confirm_persistence_for_the_same_selection() -> Result<(), MobileError> {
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
