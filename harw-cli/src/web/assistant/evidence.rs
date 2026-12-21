//! Explicitly requested owner setup observations and separately authenticated
//! DoD assignments. Neither surface offers a write or an answer operation.
use harwness_sdk::{AssignedIncident, DodError, DodQuestion};

use super::*;

const DISPLAY_SECONDS: u64 = 30;

#[derive(Default)]
pub(super) struct Questions(Vec<Review>);

struct Review {
    handle: String,
    occurrence: [u8; 32],
    expires: Instant,
}

impl Questions {
    fn consume(&mut self, handle: &str) -> Option<Review> {
        std::mem::take(&mut self.0)
            .into_iter()
            .find(|review| review.handle == handle && review.expires > Instant::now())
    }
}

/// Preserve no raw ticket or source in local state. Even a regenerated
/// question for the same finding invalidates the previous navigation handle.
fn occurrence(row: &AssignedIncident, question: &DodQuestion) -> Result<[u8; 32]> {
    let bytes = serde_json::to_vec(&(
        "harw:web:assigned-question:v1",
        row,
        question.asked_unix(),
        question.expires_unix(),
        question.sensor(),
        question.severity(),
    ))
    .map_err(|_| Failure::Invalid)?;
    Ok(*blake3::hash(&bytes).as_bytes())
}

fn display_until(start: Instant, as_of: i64, expires: i64) -> Option<Instant> {
    // The source uses integer seconds. Charge the full partial second as well
    // as all round trips to the independent display budget.
    let seconds = u64::try_from(expires.checked_sub(as_of)?)
        .ok()?
        .checked_sub(1)?;
    start
        .checked_add(Duration::from_secs(seconds.min(DISPLAY_SECONDS)))
        .filter(|limit| *limit > Instant::now())
}

fn unavailable() -> Value {
    json!({"status":"unavailable"})
}

fn changed() -> Value {
    json!({"status":"changed"})
}

impl Session {
    pub(super) async fn setup_evidence(&mut self) -> Result<Value> {
        let Some(grant) = &self.permissions else {
            return Ok(unavailable());
        };
        if ![Capability::ReadConversation, Capability::SendMessage]
            .iter()
            .all(|cap| grant.capabilities.contains(cap))
        {
            return Ok(unavailable());
        }
        let start = Instant::now();
        let reply = match self.client.setup(&self.selection).await {
            Ok(reply) => reply,
            Err(error) => {
                match Failure::from(error) {
                    // The independent notebook policy can refuse setup even
                    // while the same device remains entitled to chat.
                    Failure::Denied | Failure::Unsupported => {
                        self.refresh_permissions().await?;
                        return Ok(unavailable());
                    }
                    other => return Err(other),
                }
            }
        };
        let until = grant_deadline(start, reply.checked_at, reply.expires_at)?;
        if reply.instance != grant.instance
            || reply.definition != grant.definition
            || reply.config_revision != grant.config_revision
            || reply.grant_revision != grant.grant_revision
            || reply.expires_at != grant.expires_at
        {
            return Err(Failure::Changed);
        }
        self.grant_until = Some(until.min(self.grant_until.ok_or(Failure::Changed)?));
        Ok(json!({
            "status":"ready",
            "handoff":reply.handoff.map(|handoff| json!({
                "handed_off_at":handoff.handed_off_at.to_string(),
                "health":handoff.health.map(|h| json!({
                    "observed_at":h.observed_at.to_string(),
                    "local_configuration_valid":h.local_configuration_valid,
                    "auth_file_private":h.auth_file_private,
                    "local_storage_ready":h.local_storage_ready,
                    "configured_model_available":h.configured_model_available,
                    "configured_uia_installed":h.configured_uia_installed,
                }))
            }))
        }))
    }

    pub(super) async fn incidents(&mut self, review: Option<String>) -> Result<Value> {
        let expected = match review {
            Some(handle) => match self.questions.consume(&handle) {
                Some(review) => Some(review),
                None => return Ok(changed()),
            },
            None => None,
        };
        let Some(grant) = &self.permissions else {
            return Ok(unavailable());
        };
        if !grant.capabilities.contains(&Capability::Discover) {
            return Err(Failure::Denied);
        }
        let reader = self.client.open_dod_reader()?;
        let start = Instant::now();
        let snapshot = match reader.read().await {
            Ok(snapshot) => snapshot,
            Err(DodError::PeerRevoked) => return Err(Failure::Denied),
            Err(DodError::Busy) => return Err(Failure::Busy),
            Err(DodError::Stale | DodError::Invalid) => return Ok(changed()),
            Err(_) => {
                self.refresh_permissions().await?;
                return Ok(unavailable());
            }
        };
        if !snapshot.assignments_supported {
            return Ok(unavailable());
        }
        // Keep the DoD visit alive through validation. A grant change on the
        // assistant channel invalidates the entire selection.
        self.refresh_permissions().await?;
        let view = self.selection.presentation().ok_or(Failure::Changed)?;
        let mut rows = Vec::new();
        let mut reviews = Vec::new();
        let mut until = start + Duration::from_secs(DISPLAY_SECONDS);
        for row in snapshot.current_assignments() {
            if row.assistant_instance != view.instance.key.instance_id.as_str()
                || row.assistant_name != view.display_name
                || row.coordinator_epoch != view.instance.coordinator.epoch.get()
            {
                continue;
            }
            let Some(limit) = display_until(start, snapshot.as_of_unix, row.expires_unix) else {
                continue;
            };
            let question = snapshot.assigned_question(row);
            if let Some(expected) = &expected {
                let Some(question) = question else {
                    continue;
                };
                if expected.expires <= Instant::now()
                    || expected.occurrence != occurrence(row, question)?
                {
                    continue;
                }
                return Ok(json!({
                    "status":"original", "valid_ms":limit.saturating_duration_since(start).as_millis(),
                    "finding":row.finding_id, "digest":row.record_digest, "rule":row.rule,
                    "sentinel":row.sentinel, "sequence":row.sequence.to_string(),
                    "revision":question.revision().to_string(), "sensor":question.sensor(),
                    "severity":question.severity(), "asked":question.asked_unix(),
                    "expires":question.expires_unix(),
                    "assignment_expires":row.expires_unix
                }));
            }
            let review = if let Some(question) = question {
                let handle = token()?;
                reviews.push(Review {
                    handle: handle.clone(),
                    occurrence: occurrence(row, question)?,
                    expires: limit,
                });
                Some(handle)
            } else {
                None
            };
            until = until.min(limit);
            rows.push(json!({
                "finding":row.finding_id, "digest":row.record_digest, "rule":row.rule,
                "sentinel":row.sentinel, "sequence":row.sequence.to_string(),
                "revision":row.assignment_revision.to_string(), "advice":row.advice,
                "expires":row.expires_unix, "review":review,
            }));
        }
        if expected.is_some() || until <= Instant::now() {
            return Ok(changed());
        }
        self.questions = Questions(reviews);
        Ok(json!({
            "status":"ready","rows":rows,
            "valid_ms":until.saturating_duration_since(start).as_millis(),
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn question_handles_are_one_use_even_on_mismatch_and_expire_independently()
    -> std::result::Result<(), &'static str> {
        let current = Instant::now();
        let make = |expires| {
            Questions(vec![Review {
                handle: "review".into(),
                occurrence: [7; 32],
                expires,
            }])
        };
        let until = display_until(current, 10, 180).ok_or("valid lifetime")?;
        assert_eq!(
            until.duration_since(current),
            Duration::from_secs(DISPLAY_SECONDS)
        );
        assert!(display_until(current, 10, 11).is_none());
        assert!(display_until(current, 10, 10).is_none());
        assert!(display_until(current, 10, 8).is_none());
        assert!(display_until(current, i64::MIN, i64::MAX).is_none());
        let mut bound = make(until);
        assert!(bound.consume("foreign").is_none());
        assert!(bound.consume("review").is_none());
        let mut bound = make(until);
        assert!(bound.consume("review").is_some());
        assert!(bound.consume("review").is_none());
        assert!(make(current).consume("review").is_none());
        Ok(())
    }
}
