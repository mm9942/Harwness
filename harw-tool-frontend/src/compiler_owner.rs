//! Narrow composition of frontend.v1 with the required, closed-template
//! compiler. No authority, scheduler, filesystem lookup or renderer launch.
use super::{
    handoff::check_blob, Blob, Descriptor, Diagnostic, Draft, Effect, Frame,
    FrontendOwner, FrontendProvider, Frozen, JobRequest, Node, OwnerFuture,
    Resolved, Response, Target,
};
use harw_frontend_ir::{
    Syntax, bundle::{self, Target as Format, required::{self, Contract, Identity, Review}},
};
use harw_tools::ToolExecutionContext;
use harw_types::{ContentDigest, ToolCallId};
use std::sync::Arc;

pub mod renderer;

const MAX_ENVELOPE: usize = 262_144 + 256;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Need { Read, Build, Render, Compare, Patch }

fn needs(effect: Effect) -> &'static [Need] {
    use Need::*;
    match effect {
        Effect::Read => &[Read],
        Effect::Diff => &[Read, Compare],
        Effect::Freeze | Effect::Compile => &[Read, Build],
        Effect::Render => &[Read, Render],
        Effect::Derive => &[Read, Build, Patch],
    }
}

fn format(target: Target, frame: Option<Frame>) -> Result<Format, Diagnostic> {
    match (target, frame) {
        (Target::Tui, _) => Err(Diagnostic::UnsupportedFeature),
        (_, Some(Frame::Terminal)) => Err(Diagnostic::IncompatibleFrame),
        (Target::Site, _) => Ok(Format::Html),
        (Target::App, _) => Ok(Format::ReactData),
    }
}

/// Trusted owner lookup for this exact step. The step digest covers the
/// scoped witnesses, compiler/environment revisions and execution policy.
/// The blob covers the entire required envelope, including target and body.
pub struct Pin {
    pub step: ContentDigest,
    pub identity: Identity,
    pub complete: Blob,
}

impl Pin {
    fn check(&self, frozen: &Frozen, frame: Option<Frame>) -> Result<(), Diagnostic> {
        let b = frozen.binding();
        let id = self.identity;
        if id.target != format(b.target, frame)?
            || self.step != frozen.effect_digest()?
            || id.scope != *b.scope.as_bytes() || id.policy != *b.policy_revision.as_bytes()
            || id.source_revision == 0 || id.generated_revision == 0
            || [id.profile, id.scope, id.policy, id.source_digest].contains(&[0; 32])
            || self.complete.bytes == 0 || self.complete.bytes > MAX_ENVELOPE as u64
        {
            return Err(Diagnostic::StaleRevision);
        }
        Ok(())
    }
}

/// Only constructed after resolving the checked Build node. The current
/// claim owner calls compile in the existing compiler job, after admission.
pub struct BuildInput { pin: Pin }

impl BuildInput {
    pub fn compile(
        &self, source: &str, declaration: Option<&Contract<'_>>, review: &Review<'_>,
    ) -> Result<required::Artifact, Diagnostic> {
        self.prepare(source, declaration, review).map(|(artifact, _)| artifact)
    }

    /// Only the existing approved Build job may retain this private plan.
    pub fn prepare(
        &self, source: &str, declaration: Option<&Contract<'_>>, review: &Review<'_>,
    ) -> Result<(required::Artifact, Prepared), Diagnostic> {
        if source.len() > 32_768 || self.pin.identity != review.contract.identity
            || self.pin.identity.source_digest != *ContentDigest::of(source.as_bytes()).as_bytes()
        {
            return Err(Diagnostic::StaleRevision);
        }
        let (artifact, plan) = required::compile_with_plan(source, declaration, review)
            .map_err(|_| Diagnostic::IncompatibleEvidence)?;
        check_blob(&self.pin.complete, artifact.as_bytes(), MAX_ENVELOPE)?;
        Ok((artifact, Prepared {
            plan, identity: self.pin.identity, digest: self.pin.complete.digest,
        }))
    }
}

pub struct Prepared {
    plan: harw_frontend_ir::Plan,
    identity: Identity,
    digest: ContentDigest,
}

/// No file name or mutable handle is passed to the renderer.
pub struct RenderInput {
    format: Format,
    frame: Frame,
    envelope: Vec<u8>,
    identity: Identity,
    offset: usize,
    digest: ContentDigest,
}

impl RenderInput {
    pub fn format(&self) -> Format { self.format }
    pub fn frame(&self) -> Frame { self.frame }
    fn payload(&self) -> &[u8] { &self.envelope[self.offset..] }
    pub fn bundle_digest(&self) -> ContentDigest { self.digest }
}

fn open(pin: &Pin, witness: ContentDigest, frame: Frame, bytes: &[u8])
    -> Result<RenderInput, Diagnostic>
{
    let reject = Diagnostic::IncompatibleEvidence;
    if witness != pin.complete.digest { return Err(reject); }
    check_blob(&pin.complete, bytes, MAX_ENVELOPE)?;
    let id = pin.identity;
    let syntax = match id.syntax { Syntax::Jsx => 1, Syntax::Tsx => 2 };
    let inner = bytes.strip_prefix(b"harw.frontend.required\0\x01")
        .and_then(|s| s.strip_prefix(&id.profile[..]))
        .and_then(|s| s.strip_prefix(&id.scope[..]))
        .and_then(|s| s.strip_prefix(&id.source_revision.to_be_bytes()[..]))
        .and_then(|s| s.strip_prefix(&id.generated_revision.to_be_bytes()[..]))
        .and_then(|s| s.strip_prefix(&[syntax][..])).ok_or(reject)?;
    let payload = bundle::payload(inner, id.target, &id.source_digest, &id.policy)
        .ok_or(reject)?;
    Ok(RenderInput {
        format: id.target, frame, envelope: bytes.to_vec(), identity: id,
        offset: bytes.len() - payload.len(), digest: witness,
    })
}

/// Existing owner supplies all decisions and durable submission. Missing
/// adapters must return Unavailable. Availability never grants rights.
pub trait Host: FrontendOwner {
    fn available(&self, descriptor: Descriptor, needs: &[Need]) -> bool;
    /// Check all rights before lookup and again with the exact resolved scope.
    fn require(&self, ctx: &ToolExecutionContext, call: &ToolCallId, draft: &Draft,
        scope: Option<&Resolved>, needs: &[Need]) -> Result<(), Diagnostic>;
    fn pin<'a>(&'a self, ctx: &'a ToolExecutionContext, call: &'a ToolCallId,
        step: &'a Frozen) -> OwnerFuture<'a, Pin>;
    /// Scoped immutable store read, bounded before allocation.
    fn bytes<'a>(&'a self, ctx: &'a ToolExecutionContext, call: &'a ToolCallId,
        step: &'a Frozen, limit: usize) -> OwnerFuture<'a, Vec<u8>>;
    /// Check the isolated renderer recipe against execution_policy before
    /// loading any bytes. ReactData requires a trusted consumer.
    fn renderer(&self, step: &Frozen, format: Format, frame: Frame) -> Result<(), Diagnostic>;
    /// Resolve again inside the host's scoped authority guard. The step
    /// commitment must be recomputed from current state, never echoed.
    fn renderer_snapshot(&self, _step: &Frozen) -> Result<(renderer::OwnerStamp, Pin), Diagnostic> {
        Err(Diagnostic::Unavailable)
    }
    /// Same durable once-only review path as FrontendOwner. Revalidate
    /// rights, pin, effect, job claim and delivery at each actual use.
    fn submit_bound<'a>(&'a self, ctx: &'a ToolExecutionContext, call: &'a ToolCallId,
        job: BoundJob) -> OwnerFuture<'a, Response>;
}

pub enum BoundJob {
    Build(Frozen, BuildInput),
    Render(Frozen, RenderInput),
}

struct Adapter(Arc<dyn Host>);

pub fn provider(host: Arc<dyn Host>) -> FrontendProvider {
    FrontendProvider::new(Arc::new(Adapter(host.clone())), |d| {
        host.available(*d, needs(d.effect))
    })
}

impl Adapter {
    fn guard(&self, ctx: &ToolExecutionContext, call: &ToolCallId,
        draft: &Draft, scope: Option<&Resolved>) -> Result<(), Diagnostic>
    {
        let [node] = draft.nodes() else { return Err(Diagnostic::Unavailable) };
        let d = node.descriptor();
        if ctx.workspace_only_reads() || ctx.cancel().is_some_and(|t| t.is_cancelled())
            || !self.0.available(d, needs(d.effect))
        {
            return Err(Diagnostic::Unavailable);
        }
        self.0.require(ctx, call, draft, scope, needs(d.effect))?;
        if let Some(binding) = scope {
            let frame = match node { Node::Render { frame, .. } => Some(*frame), _ => None };
            format(binding.target, frame)?;
        }
        Ok(())
    }
}

impl FrontendOwner for Adapter {
    fn resolve<'a>(&'a self, ctx: &'a ToolExecutionContext, call: &'a ToolCallId,
        draft: &'a Draft) -> OwnerFuture<'a, Resolved>
    {
        Box::pin(async move {
            self.guard(ctx, call, draft, None)?;
            let result = self.0.resolve(ctx, call, draft).await?;
            self.guard(ctx, call, draft, Some(&result))?;
            Ok(result)
        })
    }

    fn read<'a>(&'a self, ctx: &'a ToolExecutionContext, call: &'a ToolCallId,
        step: Frozen) -> OwnerFuture<'a, Response>
    {
        Box::pin(async move {
            self.guard(ctx, call, step.draft(), Some(step.binding()))?;
            self.0.read(ctx, call, step).await
        })
    }

    fn freeze_project<'a>(&'a self, ctx: &'a ToolExecutionContext, call: &'a ToolCallId,
        step: Frozen) -> OwnerFuture<'a, Response>
    {
        Box::pin(async move {
            self.guard(ctx, call, step.draft(), Some(step.binding()))?;
            self.0.freeze_project(ctx, call, step).await
        })
    }

    fn review_and_submit_once<'a>(&'a self, ctx: &'a ToolExecutionContext,
        call: &'a ToolCallId, job: JobRequest) -> OwnerFuture<'a, Response>
    {
        Box::pin(async move {
            let step = match &job {
                JobRequest::Compiler(s) | JobRequest::Renderer(s) | JobRequest::Comparison(s) => s,
            };
            self.guard(ctx, call, step.draft(), Some(step.binding()))?;
            let bound = match job {
                JobRequest::Compiler(s) if matches!(s.draft().nodes(), [Node::Build { .. }]) => {
                    let pin = self.0.pin(ctx, call, &s).await?;
                    pin.check(&s, None)?;
                    BoundJob::Build(s, BuildInput { pin })
                }
                JobRequest::Renderer(s) => {
                    let [Node::Render { frame, .. }] = s.draft().nodes() else {
                        return Err(Diagnostic::Unavailable);
                    };
                    let frame = *frame;
                    let pin = self.0.pin(ctx, call, &s).await?;
                    pin.check(&s, Some(frame))?;
                    self.0.renderer(&s, pin.identity.target, frame)?;
                    let [witness] = s.binding().witnesses.as_slice() else {
                        return Err(Diagnostic::Unavailable);
                    };
                    let (stamp, current) = self.0.renderer_snapshot(&s)?;
                    current.check(&s, Some(frame))?;
                    if stamp.policy(pin.identity.target, frame)? != s.binding().execution_policy
                        || current.identity != pin.identity || current.complete.digest != pin.complete.digest
                        || current.complete.bytes != pin.complete.bytes || witness.content != pin.complete.digest
                    {
                        return Err(Diagnostic::StaleRevision);
                    }
                    self.guard(ctx, call, s.draft(), Some(s.binding()))?;
                    let bytes = self.0.bytes(ctx, call, &s, pin.complete.bytes as usize).await?;
                    let input = open(&pin, witness.content, frame, &bytes)?;
                    renderer::verify_owner(self.0.as_ref(), &s, &input)?;
                    BoundJob::Render(s, input)
                }
                JobRequest::Comparison(s) => {
                    // A comparison is an isolated job over two existing captures.
                    // It cannot acquire the renderer or compiler route.
                    let [Node::Compare { .. }] = s.draft().nodes() else {
                        return Err(Diagnostic::Unavailable);
                    };
                    self.guard(ctx, call, s.draft(), Some(s.binding()))?;
                    return self.0.review_and_submit_once(ctx, call, JobRequest::Comparison(s)).await;
                }
                JobRequest::Compiler(s) if matches!(s.draft().nodes(),
                    [Node::Parse { .. } | Node::Style { .. } | Node::Patch { .. }]) =>
                    return self.0.review_and_submit_once(ctx, call, JobRequest::Compiler(s)).await,
                _ => return Err(Diagnostic::Unavailable),
            };
            let step = match &bound { BoundJob::Build(s, _) | BoundJob::Render(s, _) => s };
            self.guard(ctx, call, step.draft(), Some(step.binding()))?;
            self.0.submit_bound(ctx, call, bound).await
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use harw_frontend_ir::{Span, Tag, bundle::required::Obligation};

    #[test]
    fn target_format_and_device_are_distinct() {
        for frame in [Frame::Phone, Frame::Desktop] {
            assert_eq!(format(Target::Site, Some(frame)), Ok(Format::Html));
            assert_eq!(format(Target::App, Some(frame)), Ok(Format::ReactData));
        }
        assert_eq!(format(Target::Site, Some(Frame::Terminal)), Err(Diagnostic::IncompatibleFrame));
        assert_eq!(format(Target::Tui, Some(Frame::Terminal)), Err(Diagnostic::UnsupportedFeature));
        assert!(format(Target::Tui, None).is_err());
    }

    #[test]
    fn rights_do_not_collapse_to_read_or_build() {
        assert_eq!(needs(Effect::Read), &[Need::Read]);
        assert_eq!(needs(Effect::Diff), &[Need::Read, Need::Compare]);
        assert_eq!(needs(Effect::Compile), &[Need::Read, Need::Build]);
        assert_eq!(needs(Effect::Render), &[Need::Read, Need::Render]);
        assert_eq!(needs(Effect::Derive), &[Need::Read, Need::Build, Need::Patch]);
    }

    #[test]
    fn compare_is_not_granted_by_read_build_patch_or_render() {
        for effect in [Effect::Read, Effect::Freeze, Effect::Compile, Effect::Derive, Effect::Render] {
            assert!(!needs(effect).contains(&Need::Compare));
        }
        assert!(!needs(Effect::Diff).contains(&Need::Render));
        assert!(!needs(Effect::Diff).contains(&Need::Build));
    }

    #[test]
    fn whole_envelope_and_identity_are_both_required() -> Result<(), Diagnostic> {
        let source = r#"export default (<p><Text id="title">A</Text></p>);"#;
        let id = Identity {
            source_digest: *ContentDigest::of(source.as_bytes()).as_bytes(),
            profile: [1; 32], scope: [2; 32], policy: [3; 32],
            source_revision: 5, generated_revision: 9, syntax: Syntax::Jsx, target: Format::Html,
        };
        let checks = [Obligation {
            slot_key: "title", value_span: Span { start: 36, end: 37 },
            parent: Tag::Paragraph, case_ref: [5; 32],
        }];
        let contract = Contract { identity: id, obligations: &checks };
        let reviewed = Review { original: source, expected_payload: b"<p>A</p>",
            contract: Contract { identity: id, obligations: &checks } };
        let reference = required::compile(source, Some(&contract), &reviewed)
            .map_err(|_| Diagnostic::IncompatibleEvidence)?;
        let bytes = reference.as_bytes();
        let witness = ContentDigest::of(bytes);
        let mut build = BuildInput { pin: Pin {
            step: ContentDigest::of(b"step"), identity: id,
            complete: Blob { digest: witness, bytes: bytes.len() as u64 },
        }};
        assert!(build.compile(source, None, &reviewed).is_err());
        assert!(build.compile("other", Some(&contract), &reviewed).is_err());
        let built = build.compile(source, Some(&contract), &reviewed)?;
        let opened = open(&build.pin, witness, Frame::Desktop, built.as_bytes())?;
        assert_eq!(opened.payload(), reviewed.expected_payload);
        let mut changed = bytes.to_vec();
        let at = changed.len() - 5;
        changed[at] = b'B'; // Equal length, valid UTF-8, same structural header.
        assert!(open(&build.pin, witness, Frame::Phone, &changed).is_err());
        assert!(open(&build.pin, ContentDigest::of(b"wrong"), Frame::Phone, bytes).is_err());
        build.pin.identity.generated_revision += 1;
        assert!(open(&build.pin, witness, Frame::Phone, bytes).is_err());
        build.pin.identity = Identity { target: Format::ReactData, ..id };
        assert!(open(&build.pin, witness, Frame::Phone, bytes).is_err());
        Ok(())
    }
}
