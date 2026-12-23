//! Local personal chat drafts. These never open a URI, authorize a file
//! operation, dispatch a message, or supply an artifact grant to the model.

use harw_protocol::uia::{MAX_ASSISTANT_SUBMIT_TEXT_BYTES, UiaProtocolError};
use sha2::{Digest, Sha256};

/// What the human chose to include. Only Text quotes any contents.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum AssistantArtifactKind {
    /// An explicitly selected, bounded UTF-8 excerpt, retained verbatim.
    Text,
    /// The length and fingerprint of a JPEG or PNG document.
    Image,
    /// The length and fingerprint of an arbitrary local document.
    File,
}

impl AssistantArtifactKind {
    /// Limit to apply *before* reading from a selected local source.
    #[must_use]
    pub const fn max_bytes(self) -> usize {
        match self {
            Self::Text => 2048,
            Self::Image | Self::File => 8 * 1024 * 1024,
        }
    }
}

/// A plain-text proposal for a text-only conversation. Show the entire
/// draft and request a separate, ordinary Send. Never use as a work grant.
/// Deliberately has no Debug, Serialize or transport implementation.
pub struct AssistantArtifactDraft(String);

impl AssistantArtifactDraft {
    /// Format only the caller's selected bytes. Paths, MIME labels, URLs
    /// and file names are unnecessary. Image signatures label the reference
    /// without trusting a file extension or invoking an image decoder.
    ///
    /// # Errors
    /// Rejects empty inputs, oversized selections, unsupported image
    /// signatures, malformed UTF-8 and unsafe display characters.
    pub fn from_bytes(bytes: &[u8], kind: AssistantArtifactKind) -> Result<Self, UiaProtocolError> {
        use AssistantArtifactKind::*;
        if bytes.is_empty() || bytes.len() > kind.max_bytes() {
            return Err(UiaProtocolError::Submit);
        }
        let label = match kind {
            Text => "text",
            File => "file",
            Image if bytes.starts_with(b"\x89PNG\r\n\x1a\n") => "PNG",
            Image if bytes.starts_with(&[0xff, 0xd8, 0xff]) => "JPEG",
            Image => return Err(UiaProtocolError::Submit),
        };
        let size = bytes.len();
        let digest = hex::encode(Sha256::digest(bytes));
        let mut proposal = format!("[Local {label} · {size} bytes · SHA-256 {digest}]\n");
        if kind == Text {
            let text = std::str::from_utf8(bytes).map_err(|_| UiaProtocolError::Submit)?;
            if text.trim().is_empty() || !displayable(text) {
                return Err(UiaProtocolError::Submit);
            }
            proposal.push_str("Quoted text for discussion only\n");
            proposal.push_str(text);
        } else {
            proposal.push_str("Reference only. File contents stay on this device.");
        }
        Ok(Self(proposal))
    }

    /// Borrow the literal proposal without accepting or sending it.
    #[must_use]
    pub fn render(&self) -> &str {
        &self.0
    }

    /// Return the complete editable draft for manual preview. The normal
    /// submit proof, membership, route and current config still gate Send.
    ///
    /// # Errors
    /// Refuses to extend a command or exceed the personal chat byte limit.
    pub fn append_to(&self, draft: &str) -> Result<String, UiaProtocolError> {
        let join = if draft.is_empty() { "" } else { "\n\n" };
        if draft.len() > MAX_ASSISTANT_SUBMIT_TEXT_BYTES
            || draft.len() + join.len() + self.0.len() > MAX_ASSISTANT_SUBMIT_TEXT_BYTES
            || !displayable(draft)
            || draft.trim_start().starts_with(['/', '!', ':'])
        {
            return Err(UiaProtocolError::Submit);
        }
        Ok(format!("{draft}{join}{}", self.0))
    }
}

fn displayable(text: &str) -> bool {
    !text.chars().any(|c| {
        (c.is_control() && !matches!(c, '\r' | '\n' | '\t'))
            || matches!(
                c,
                '\u{061c}' | '\u{200b}'..='\u{200f}' | '\u{2028}'..='\u{202e}'
                    | '\u{2066}'..='\u{2069}' | '\u{feff}'
            )
    })
}

#[cfg(test)]
mod tests {
    use super::{AssistantArtifactDraft as Draft, AssistantArtifactKind::*, UiaProtocolError};

    #[test]
    fn file_reference_is_stable_and_never_contains_payload() -> Result<(), UiaProtocolError> {
        let file = Draft::from_bytes(b"abc", File)?;
        assert_eq!(
            file.append_to("")?,
            concat!(
                "[Local file · 3 bytes · SHA-256 ",
                "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad]\n",
                "Reference only. File contents stay on this device."
            )
        );
        for (bytes, label) in [
            (b"\x89PNG\r\n\x1a\nprivate".as_slice(), "PNG"),
            (b"\xff\xd8\xffprivate".as_slice(), "JPEG"),
        ] {
            let reference = Draft::from_bytes(bytes, Image)?;
            assert!(reference.render().starts_with(&format!("[Local {label} ")));
            assert!(!reference.render().contains("private"));
        }
        assert!(Draft::from_bytes(b"not an image", Image).is_err());
        assert!(Draft::from_bytes(&[], File).is_err());
        assert!(Draft::from_bytes(&vec![0; File.max_bytes() + 1], File).is_err());
        Ok(())
    }

    #[test]
    fn excerpt_preserves_bytes_and_cannot_extend_a_command() -> Result<(), UiaProtocolError> {
        let raw = "/recall-spaces topic\r\n  Überlegungen\t\n";
        let excerpt = Draft::from_bytes(raw.as_bytes(), Text)?;
        assert!(excerpt.render().ends_with(raw));
        assert!(
            excerpt
                .append_to("Discuss")?
                .starts_with("Discuss\n\n[Local text")
        );
        let available = 4096 - excerpt.render().len() - 2;
        assert_eq!(excerpt.append_to(&"a".repeat(available))?.len(), 4096);
        assert!(excerpt.append_to(&"🙂".repeat(available / 4 + 1)).is_err());
        for command in [" /recall", "\n!tool", ":send", "/persona --purpose=plan"] {
            assert!(excerpt.append_to(command).is_err());
        }
        for bad in ["\t  ", "x\0x", "x\u{feff}x", "x\u{202e}x", "x\u{200b}x"] {
            assert!(Draft::from_bytes(bad.as_bytes(), Text).is_err());
        }
        assert!(Draft::from_bytes(&[0xc0, 0x80], Text).is_err());
        assert!(Draft::from_bytes(&[b'x'; 2049], Text).is_err());
        Ok(())
    }
}
