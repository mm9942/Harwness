#[cfg(test)]
mod tests {
    use super::*;
    use harw_core::ConversationHistory;

    fn request(text: &str) -> ModelRequest {
        let mut history = ConversationHistory::new();
        history.push_user_text(text);
        ModelRequest::new(
            LoadedInstructions::default(),
            Vec::new(),
            history,
            Vec::new(),
        )
    }

    #[test]
    fn text_request_admits_only_one_ordered_effect_per_number() -> Result<(), WorkerProviderError> {
        let prompt = WorkerPrompt::from_request(&request("fixture text"))?;
        let mut meter = WorkerModelMeter::new(4_096)?;
        let first = meter.admit(1, prompt.clone())?;
        assert!(first.max_output_tokens.is_some_and(|tokens| tokens < 4_096));
        assert_eq!(
            meter.admit(1, prompt.clone()).unwrap_err(),
            WorkerProviderError::Sequence
        );
        assert_eq!(
            meter.admit(3, prompt).unwrap_err(),
            WorkerProviderError::Sequence
        );
        Ok(())
    }

    #[test]
    fn wire_rejects_route_selectors_and_non_text_history() {
        let selector = r#"{"system":"","fragments":[],"messages":[{"role":"user","text":"fixture"}],"provider":"other"}"#;
        assert!(serde_json::from_str::<WorkerPrompt>(selector).is_err());
        let mut request = request("fixture");
        request.history.push_tool_call(
            harw_types::ToolCallId::from_str("test"),
            "fs.read",
            serde_json::Value::Null,
        );
        assert!(matches!(
            WorkerPrompt::from_request(&request),
            Err(WorkerProviderError::Unsupported)
        ));
    }

    #[test]
    fn budget_exhaustion_cannot_authorize_provider_dispatch() -> Result<(), WorkerProviderError> {
        let prompt = WorkerPrompt::from_request(&request("fixture text"))?;
        let mut meter = WorkerModelMeter::new(1)?;
        assert_eq!(
            meter.admit(1, prompt).unwrap_err(),
            WorkerProviderError::Budget
        );
        Ok(())
    }
}
