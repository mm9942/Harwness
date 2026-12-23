//! Local-only preview for the text-based Personal UIA composer.

#[derive(Clone, Copy, uniffi::Enum)]
pub enum MobilePersonalDocumentKind {
    File,
    Image,
    Text,
}

/// No device path, URI, network request, grant or send authority crosses
/// this boundary. Unsupported builds do not offer a substitute import.
#[uniffi::export]
pub fn personal_document_draft(
    kind: MobilePersonalDocumentKind,
    bytes: Vec<u8>,
    existing: String,
) -> Option<String> {
    let bytes = zeroize::Zeroizing::new(bytes);
    let existing = zeroize::Zeroizing::new(existing);
    #[cfg(feature = "onion")]
    {
        use harwness_sdk::{AssistantArtifactDraft, AssistantArtifactKind};
        let selected = match kind {
            MobilePersonalDocumentKind::File => AssistantArtifactKind::File,
            MobilePersonalDocumentKind::Image => AssistantArtifactKind::Image,
            MobilePersonalDocumentKind::Text => AssistantArtifactKind::Text,
        };
        AssistantArtifactDraft::from_bytes(&bytes, selected)
            .and_then(|draft| draft.append_to(&existing))
            .ok()
    }
    #[cfg(not(feature = "onion"))]
    {
        let _ = (kind, bytes, existing);
        None
    }
}

#[cfg(all(test, feature = "onion"))]
mod tests {
    use super::{MobilePersonalDocumentKind::*, personal_document_draft};

    #[test]
    fn only_a_selected_excerpt_includes_text_and_no_mode_invokes_chat() {
        let reference = personal_document_draft(File, b"private sentinel".to_vec(), String::new());
        assert!(reference.is_some_and(|text| !text.contains("private sentinel")));
        let excerpt = personal_document_draft(Text, b"literal\n".to_vec(), "Question".into());
        assert!(excerpt.is_some_and(
            |text| text.starts_with("Question\n\n[Local text ") && text.ends_with("literal\n")
        ));
        assert!(personal_document_draft(Text, b"note".to_vec(), "/recall".into()).is_none());
        assert!(personal_document_draft(Image, b"private".to_vec(), String::new()).is_none());
    }
}
