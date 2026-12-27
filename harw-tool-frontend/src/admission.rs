//! Trusted composition boundary. Handles are identifiers only.
use super::*;
use harw_tools::{ToolOutput, ToolsResult};
use harw_types::{ContentDigest as Digest, ToolCallId};
use std::{future::Future, pin::Pin};

pub type OwnerFuture<'a, T> =
    Pin<Box<dyn Future<Output = Result<T, Diagnostic>> + Send + 'a>>;

/// One authorized immutable object, fetched under current authority.
/// Scope includes principal, workspace, profile, purpose and recipient.
/// Domain is a stable project identity across revisions.
#[derive(Clone, Debug, Serialize)]
pub struct Witness {
    pub id: String,
    pub scope: Digest,
    pub domain: Digest,
    pub environment: Digest,
    pub content: Digest,
    // Required on node and change-set references.
    pub parent_ir: Option<Digest>,
    // Required on captures. Excludes bundle/source so revisions can differ.
    pub capture_recipe: Option<Digest>,
}

#[derive(Clone, Debug, Serialize)]
pub struct Resolved {
    pub workbench_revision: Digest,
    pub frontend_revision: Digest,
    pub policy_revision: Digest,
    pub turn_binding: Digest,
    // Immutable compiler/backend, schema, resources, frame recipe, sandbox,
    // exact effect ceilings, data classification and expiry.
    pub execution_policy: Digest,
    pub scope: Digest,
    pub domain: Digest,
    pub environment: Digest,
    pub target: Target,
    pub witnesses: Vec<Witness>,
}

/// Unforgeable through the public constructor surface of this module.
/// A checked request is still subject to the live host's approval and rights.
pub struct Frozen {
    draft: Draft,
    binding: Resolved,
    descriptor: Descriptor,
}

impl Frozen {
    pub fn effect_digest(&self) -> Result<Digest, Diagnostic> {
        let bytes = serde_json::to_vec(&("harw.frontend.effect/v1",
            self.descriptor.name, &self.draft, &self.binding))
            .map_err(|_| Diagnostic::Unavailable)?;
        Ok(Digest::of(&bytes))
    }

    /// Cache identity only. Revalidate scope and evidence on every hit.
    pub fn content_key(&self) -> Result<Digest, Diagnostic> {
        let b = &self.binding;
        let inputs: Vec<_> = b.witnesses.iter().map(|w|
            (w.content, w.parent_ir, w.capture_recipe)).collect();
        let data = serde_json::to_vec(&("harw.frontend.cache/v1", b.scope,
            b.domain, b.environment, b.target, b.policy_revision, b.execution_policy,
            &self.draft, inputs)).map_err(|_| Diagnostic::Unavailable)?;
        Ok(Digest::of(&data))
    }

    pub fn draft(&self) -> &Draft { &self.draft }
    pub fn binding(&self) -> &Resolved { &self.binding }
    pub fn descriptor(&self) -> Descriptor { self.descriptor }
}

pub enum JobRequest {
    Compiler(Frozen),
    Renderer(Frozen),
    Comparison(Frozen),
}

pub trait FrontendOwner: Send + Sync {
    // All lookups are scoped before existence checks. Resolve every handle.
    fn resolve<'a>(&'a self, ctx: &'a ToolExecutionContext, id: &'a ToolCallId,
        draft: &'a Draft) -> OwnerFuture<'a, Resolved>;

    // Each method revalidates the whole binding at its actual use boundary.
    fn read<'a>(&'a self, ctx: &'a ToolExecutionContext, id: &'a ToolCallId,
        request: Frozen) -> OwnerFuture<'a, Response>;
    fn freeze_project<'a>(&'a self, ctx: &'a ToolExecutionContext, id: &'a ToolCallId,
        request: Frozen) -> OwnerFuture<'a, Response>;
    // Owner reviews the effect, durably records intent, then submits once.
    // Unknown outcomes enter reconciliation within that same authority.
    fn review_and_submit_once<'a>(&'a self, ctx: &'a ToolExecutionContext,
        id: &'a ToolCallId, request: JobRequest) -> OwnerFuture<'a, Response>;
}

fn stored<T>(edge: &Input<T>) -> Result<&T, Diagnostic> {
    match edge {
        Input::Stored(value) => Ok(value),
        Input::Previous => Err(Diagnostic::Unavailable),
    }
}

fn operands(node: &Node) -> Result<Vec<&str>, Diagnostic> {
    Ok(match node {
        Node::Project { source, environment, .. } =>
            vec![stored(source)?.as_str(), environment.as_str()],
        Node::Parse { project } => vec![stored(project)?.as_str()],
        Node::Build { ir } => vec![stored(ir)?.as_str()],
        Node::Render { bundle, .. } => vec![stored(bundle)?.as_str()],
        Node::Preview { capture } | Node::Inspect { capture, .. } =>
            vec![stored(capture)?.as_str()],
        Node::Diagnostics { receipt } => vec![stored(receipt)?.as_str()],
        Node::Style { ir, node, .. } => vec![stored(ir)?.as_str(), node.as_str()],
        Node::Patch { ir, changes } => vec![stored(ir)?.as_str(), changes.as_str()],
        Node::Compare { capture, baseline, .. } =>
            vec![stored(capture)?.as_str(), baseline.as_str()],
    })
}

fn frame_ok(target: Target, frame: Frame) -> bool {
    matches!((target, frame),
        (Target::Tui, Frame::Terminal) |
        (Target::Site | Target::App, Frame::Phone | Frame::Desktop))
}

fn check(node: &Node, binding: &Resolved) -> Result<(), Diagnostic> {
    use Diagnostic::*;
    let ids = operands(node)?;
    let records = binding.witnesses.as_slice();
    if ids.len() != records.len() || records.iter().zip(ids).any(|(w, id)| {
        w.id != id || w.scope != binding.scope || w.domain != binding.domain ||
        w.environment != binding.environment
    }) {
        return Err(Unavailable);
    }
    match (node, records) {
        (Node::Project { target, .. }, [_, env])
            if *target != binding.target || env.content != binding.environment =>
                return Err(StaleRevision),
        (Node::Style { .. } | Node::Patch { .. }, [ir, delta])
            if delta.parent_ir.as_ref() != Some(&ir.content) => return Err(StaleRevision),
        (Node::Render { frame, .. }, _) if !frame_ok(binding.target, *frame) =>
            return Err(IncompatibleFrame),
        (Node::Inspect { facet, .. } | Node::Compare { facet, .. }, _)
            if binding.target == Target::Tui && *facet != Facet::Tree =>
                return Err(UnsupportedFeature),
        (Node::Compare { .. }, [a, b])
            if a.capture_recipe.is_none() || a.capture_recipe != b.capture_recipe =>
                return Err(IncompatibleEvidence),
        _ => {}
    }
    Ok(())
}

fn permits_reply(d: Descriptor, facet: Option<Facet>, response: &Response) -> bool {
    match response {
        Response::Pending { .. } =>
            matches!(d.effect, Effect::Compile | Effect::Render | Effect::Derive | Effect::Diff),
        Response::Failed { .. } => true,
        Response::Complete { product: Product::Report { summary, .. }, .. } => {
            match (d.name, summary) {
                ("frontend.inspect", Summary::Inspection { records, facet: f, .. }) =>
                    Some(*f) == facet && *records <= 4096,
                ("frontend.compare", Summary::Difference { changed, total, facet: f }) =>
                    Some(*f) == facet && changed <= total && *total <= 1_296_000,
                ("frontend.diagnostics", Summary::Diagnostics { errors, warnings, .. }) =>
                    u32::from(*errors) + u32::from(*warnings) <= 64,
                _ => false,
            }
        }
        Response::Complete { product, .. } => matches!((d.output, product),
            ("ProjectRef", Product::ProjectRef(_)) | ("Ir", Product::Ir(_)) |
            ("Bundle", Product::Bundle(_)) | ("Capture", Product::Capture(_)) |
            ("View", Product::View(_))),
    }
}

async fn process(owner: &dyn FrontendOwner, ctx: &ToolExecutionContext,
    id: &ToolCallId, draft: Draft) -> Result<Response, Diagnostic>
{
    let [node] = draft.nodes() else { return Err(Diagnostic::Unavailable) };
    let descriptor = node.descriptor();
    let facet = match node {
        Node::Inspect { facet, .. } | Node::Compare { facet, .. } => Some(*facet),
        _ => None,
    };
    let binding = owner.resolve(ctx, id, &draft).await?;
    check(node, &binding)?;
    let frozen = Frozen { draft, binding, descriptor };
    let result = match descriptor.effect {
        Effect::Read => owner.read(ctx, id, frozen).await?,
        Effect::Freeze => owner.freeze_project(ctx, id, frozen).await?,
        effect => {
            let job = match effect {
                Effect::Compile | Effect::Derive => JobRequest::Compiler(frozen),
                Effect::Render => JobRequest::Renderer(frozen),
                Effect::Diff => JobRequest::Comparison(frozen),
                _ => return Err(Diagnostic::Unavailable),
            };
            owner.review_and_submit_once(ctx, id, job).await?
        }
    };
    if !permits_reply(descriptor, facet, &result) { return Err(Diagnostic::Reconcile); }
    Ok(result)
}

pub(super) async fn route(owner: &dyn FrontendOwner, ctx: &ToolExecutionContext,
    id: &ToolCallId, draft: Draft) -> ToolsResult<ToolOutput>
{
    Ok(match process(owner, ctx, id, draft).await {
        Ok(response) => ToolOutput::json(serde_json::to_value(response)?),
        Err(code) => ToolOutput::error(format!("frontend.v1/{code:?}")),
    })
}

impl CaptureRecord {
    /// Metadata checks only. The owner verifies actual bytes, digest, redaction,
    /// dimensions, document identity and job provenance before sealing.
    pub fn check_manifest(&self) -> Result<(), Diagnostic> {
        if !frame_ok(self.target, self.frame) { return Err(Diagnostic::IncompatibleFrame); }
        let bounded = |b: &Blob, max: u64| (1..=max).contains(&b.bytes);
        let ok = match (&self.evidence, self.target) {
            (Evidence::Terminal { cells, semantic_tree }, Target::Tui) =>
                bounded(cells, 65_536) && bounded(semantic_tree, 262_144),
            (Evidence::Visual { screenshot_png, redacted_dom, semantic_tree },
                Target::App | Target::Site) =>
                bounded(screenshot_png, 4_194_304) && bounded(redacted_dom, 524_288) &&
                bounded(semantic_tree, 262_144),
            _ => return Err(Diagnostic::IncompatibleEvidence),
        };
        if !ok { return Err(Diagnostic::BudgetExceeded); }
        Ok(())
    }
}

/// A parent must precede its children. Only index zero may be a root.
pub fn check_tree(parents: &[Option<u16>]) -> Result<(), Diagnostic> {
    if parents.is_empty() || parents.len() > 4096 { return Err(Diagnostic::BudgetExceeded); }
    let mut depths = Vec::<u8>::with_capacity(parents.len());
    for (index, parent) in parents.iter().enumerate() {
        let depth = match parent {
            None if index == 0 => 1,
            Some(i) => depths.get(usize::from(*i)).copied()
                .ok_or(Diagnostic::IncompatibleEvidence)? + 1,
            _ => return Err(Diagnostic::IncompatibleEvidence),
        };
        if depth > 64 { return Err(Diagnostic::BudgetExceeded); }
        depths.push(depth);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample(ids: &[&str]) -> Resolved {
        let d = Digest::of(b"fixture");
        Resolved {
            workbench_revision: d, frontend_revision: d, policy_revision: d,
            turn_binding: d, execution_policy: d, scope: d, domain: d,
            environment: d, target: Target::Site,
            witnesses: ids.iter().map(|id| Witness {
                id: (*id).into(), scope: d, domain: d, environment: d, content: d,
                parent_ir: Some(d), capture_recipe: Some(d),
            }).collect(),
        }
    }

    #[test]
    fn compare_checks_both_scopes_and_recipes() -> Result<(), Fault> {
        let a = "cap_00000000000000000000000000000001";
        let b = "cap_00000000000000000000000000000002";
        let mut r = sample(&[a, b]);
        let draft = Builder::from_handle(Capture::new(a.into())?)
            .compare(Capture::new(b.into())?, Facet::Tree).finish()?;
        let node = &draft.nodes()[0];
        assert_eq!(check(node, &r), Ok(()));
        r.witnesses[1].scope = Digest::of(b"other");
        assert_eq!(check(node, &r), Err(Diagnostic::Unavailable));
        r.witnesses[1].scope = r.scope;
        r.witnesses[1].capture_recipe = None;
        assert_eq!(check(node, &r), Err(Diagnostic::IncompatibleEvidence));
        Ok(())
    }

    #[test]
    fn patch_requires_the_exact_parent() -> Result<(), Fault> {
        let ir = "ir_00000000000000000000000000000001";
        let delta = "edit_00000000000000000000000000000002";
        let mut r = sample(&[ir, delta]);
        let draft = Builder::from_handle(Ir::new(ir.into())?)
            .patch(ChangeSet::new(delta.into())?).finish()?;
        r.witnesses[1].parent_ir = Some(Digest::of(b"stale"));
        assert_eq!(check(&draft.nodes()[0], &r), Err(Diagnostic::StaleRevision));
        Ok(())
    }

    #[test]
    fn report_cannot_substitute_a_different_facet() -> Result<(), Fault> {
        let response = Response::Complete {
            receipt: Receipt::new("rcpt_00000000000000000000000000000001".into())?,
            product: Product::Report {
                handle: Report::new("rpt_00000000000000000000000000000001".into())?,
                summary: Summary::Inspection { facet: Facet::Dom, records: 2, truncated: false },
            },
        };
        assert!(!permits_reply(Inspect::DESCRIPTOR, Some(Facet::Tree), &response));
        assert!(permits_reply(Inspect::DESCRIPTOR, Some(Facet::Dom), &response));
        Ok(())
    }

    #[test]
    fn disjoint_frames() {
        assert!(frame_ok(Target::Tui, Frame::Terminal));
        assert!(frame_ok(Target::Site, Frame::Desktop));
        assert!(!frame_ok(Target::Tui, Frame::Phone));
        assert!(!frame_ok(Target::App, Frame::Terminal));
    }

    #[test]
    fn no_cycles_or_extra_roots() {
        assert!(check_tree(&[None, Some(0), Some(0)]).is_ok());
        assert_eq!(check_tree(&[None, Some(1)]), Err(Diagnostic::IncompatibleEvidence));
        assert_eq!(check_tree(&[None, None]), Err(Diagnostic::IncompatibleEvidence));
        let chain = std::iter::once(None).chain((0..64).map(Some)).collect::<Vec<_>>();
        assert_eq!(check_tree(&chain), Err(Diagnostic::BudgetExceeded));
    }
}
