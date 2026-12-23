//! Context-only browser session. Its selector never comes from HTTP input.
use std::time::{Duration, Instant};

use super::{Failure, Result, Session, Value, json, pairing::ContextBinding};

impl Session {
    pub(super) async fn read_context(&self, bound: &ContextBinding) -> Result<Value> {
        let start = Instant::now();
        let reply = self.client.session_context(&bound.session).await?;
        if !bound.matches(&reply)
            || self
                .tenant
                .as_ref()
                .is_some_and(|tenant| tenant != &reply.viewer.tenant)
        {
            return Err(Failure::Denied);
        }
        let remaining = Duration::from_millis(u64::from(reply.remaining_ms))
            .saturating_sub(start.elapsed())
            .min(self.expires.saturating_duration_since(Instant::now()))
            .min(Duration::from_secs(30));
        if remaining.as_millis() == 0 {
            return Err(Failure::Expired);
        }
        let diagnostics = reply
            .observation
            .round
            .as_ref()
            .and_then(|row| row.diagnostics.as_ref());
        let measured = diagnostics
            .and_then(|d| d.observed_usage.as_ref())
            .map(|tokens| tokens.prompt_tokens());
        let residual = diagnostics
            .and_then(|d| d.residual_tokens())
            .map(|value| value.to_string());
        // Preserve all 64-bit counters over JSON. This private projection
        // contains no source text or identifiers other than the approved
        // session and the inspector's bounded, session-local aliases.
        let mut data = serde_json::to_value(&reply.observation).map_err(|_| Failure::Invalid)?;
        data["measured"] = json!(measured);
        data["residual"] = json!(residual);
        exact_counters(&mut data);
        Ok(json!({"session":bound.session, "valid_ms":remaining.as_millis(), "observation":data}))
    }
}

fn exact_counters(value: &mut Value) {
    match value {
        Value::Number(number) => *value = Value::String(number.to_string()),
        Value::Object(object) => object.values_mut().for_each(exact_counters),
        Value::Array(values) => values.iter_mut().for_each(exact_counters),
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn counter_projection_preserves_whole_values_without_changing_absence() {
        let mut data = json!({"a":[u64::MAX,0,true,null],"residual":"-12"});
        exact_counters(&mut data);
        assert_eq!(
            data,
            json!({"a":["18446744073709551615","0",true,null],"residual":"-12"})
        );
    }
}
