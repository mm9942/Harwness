//! Decode one value for the single host-bound slot. No model-selected target.
use harw_app_adapter::Error;

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TranslationValue {
    text: String,
}
impl TranslationValue {
    pub fn decode(bytes: &[u8]) -> Result<Self, Error> {
        if bytes.len() > 32768 {
            return Err(Error::Invalid);
        }
        let mut parser = serde_json::Deserializer::from_slice(bytes);
        if bytes.iter().find(|c| !c.is_ascii_whitespace()) != Some(&b'{') {
            return Err(Error::Invalid);
        }
        let value: Self =
            serde::Deserialize::deserialize(&mut parser).map_err(|_| Error::Invalid)?;
        parser.end().map_err(|_| Error::Invalid)?;
        if value.text.trim().is_empty()
            || value.text.len() > 8192
            || value
                .text
                .chars()
                .any(|c| c.is_control() && !matches!(c, '\n' | '\t'))
        {
            return Err(Error::Invalid);
        }
        Ok(value)
    }
    /// Plain text only. Never interpret as markup, script, commands or selectors.
    pub fn as_text(&self) -> &str {
        &self.text
    }
}
#[test]
fn bounded_single_value() {
    assert_eq!(
        TranslationValue::decode(br#"{"text":"ok"}"#)
            .unwrap()
            .as_text(),
        "ok"
    );
    for value in [
        r#"{"text":"x","tool":"y"}"#,
        r#"{"text":"x","text":"y"}"#,
        r#"["x"]"#,
        r#"{"text":"x"}{}"#,
    ] {
        assert!(TranslationValue::decode(value.as_bytes()).is_err());
    }
    assert!(
        TranslationValue::decode(format!(r#"{{"text":"{}"}}"#, "x".repeat(8193)).as_bytes())
            .is_err()
    );
}
