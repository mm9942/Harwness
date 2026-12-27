//! Pure artifact checks and a session-bound Workbench freshness check.
use super::{Blob, Diagnostic, Frame, Frozen};
use harw_browser::{
    artifact::ArtifactKind,
    ids::{ArtifactId, BrowserContextId, BrowserObservationRevision, BrowserSessionId},
    observation::{BrowserObservation, DocumentIdentity},
};
use harw_knowledge::{KnowledgeStore, workbench::{WorkbenchScope, read_context_snapshot}};
use harw_tools::ToolExecutionContext;
use harw_types::ContentDigest;

/// Synchronous. Call on the owner's existing storage boundary after scope checks.
/// The owner must also recheck the separate frontend revision and approval.
pub fn check_session_revision(store: &KnowledgeStore, ctx: &ToolExecutionContext,
    request: &Frozen) -> Result<(), Diagnostic>
{
    let scope = WorkbenchScope::Session(ctx.session_id().as_str().to_owned());
    let snapshot = read_context_snapshot(store, &scope).map_err(|_| Diagnostic::Unavailable)?;
    if snapshot.revision() != request.binding().workbench_revision {
        return Err(Diagnostic::StaleRevision);
    }
    Ok(())
}

pub struct ExpectedScreenshot {
    pub session: BrowserSessionId,
    pub context: BrowserContextId,
    pub document: DocumentIdentity,
    pub revision: BrowserObservationRevision,
    pub artifact: ArtifactId,
    pub frame: Frame,
    pub digest: ContentDigest,
}

/// Accept only a bounded, already decoded, masked and re-encoded PNG from the
/// trusted job channel. This function never fetches a URI or decodes an image.
pub fn screenshot(expected: &ExpectedScreenshot, observation: &BrowserObservation,
    png: &[u8], decoded_size: (u32, u32)) -> Result<Blob, Diagnostic>
{
    use Diagnostic::*;
    if observation.session_id != expected.session ||
        observation.context_id != expected.context ||
        observation.document_identity != expected.document ||
        observation.revision != expected.revision
    {
        return Err(StaleRevision);
    }
    let size = match expected.frame {
        Frame::Phone => (390, 844),
        Frame::Desktop => (1440, 900),
        Frame::Terminal => return Err(IncompatibleFrame),
    };
    if decoded_size != size { return Err(IncompatibleFrame); }
    if png.len() > 4_194_304 { return Err(BudgetExceeded); }
    let [item] = observation.artifacts.as_slice() else {
        return Err(IncompatibleEvidence);
    };
    if item.id != expected.artifact || item.kind != ArtifactKind::Screenshot ||
        item.mime_type != "image/png" || item.uri.is_some() ||
        item.size_bytes != png.len() as u64 || !png.starts_with(b"\x89PNG\r\n\x1a\n")
    {
        return Err(IncompatibleEvidence);
    }
    let digest = ContentDigest::of(png);
    if digest != expected.digest { return Err(IncompatibleEvidence); }
    Ok(Blob { digest, bytes: item.size_bytes })
}
