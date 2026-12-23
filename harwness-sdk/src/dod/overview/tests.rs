//! Test the typed SDK boundary with actual validated projection messages.
//! The dedicated socket handshake itself is exercised by the listener fixture.

use super::*;
use crate::dod::{DodAssignmentOverview, tests::assignments::evidence};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

#[derive(Default)]
struct State {
    withdrawn: AtomicBool,
    reads: AtomicUsize,
    binds: AtomicUsize,
}

struct Reader {
    scope: wire::OverviewScope,
    summary: wire::OverviewSummary,
    state: Arc<State>,
}

impl Channel for Reader {
    fn current(&self) -> bool {
        !self.state.withdrawn.load(Ordering::Acquire)
    }
    fn assignments(&self) -> bool {
        true
    }
    fn epoch(&self) -> u64 {
        4
    }
    fn query(
        &self,
        request: wire::OverviewRequest,
    ) -> harw_protocol::PortFuture<'_, wire::OverviewReply> {
        Box::pin(async move {
            let summary = match &request {
                wire::OverviewRequest::Bind {} => {
                    self.state.binds.fetch_add(1, Ordering::SeqCst);
                    None
                }
                wire::OverviewRequest::Read {
                    assignments_only: true,
                    ..
                } => {
                    self.state.reads.fetch_add(1, Ordering::SeqCst);
                    Some(self.summary.clone())
                }
                _ => return Err(PortError::Revoked),
            };
            let reply = wire::OverviewReply {
                scope: self.scope.clone(),
                summary,
            };
            reply.validate_for(&request)?;
            Ok(reply)
        })
    }
}

fn scope(node: &str, tenant: &str) -> TestResult<wire::OverviewScope> {
    wire::OverviewScope::from_membership(
        (node, ContentDigest::of(node.as_bytes()).as_bytes()),
        (tenant, "local-user"),
        ("phone", "caller", &[2; 32]),
        5,
    )
    .ok_or_else(|| "scope".into())
}

fn source(node: &str, scope: wire::OverviewScope) -> TestResult<(DodOverviewSource, Arc<State>)> {
    let state = Arc::new(State::default());
    let channel = Reader {
        scope: scope.clone(),
        summary: wire::OverviewSummary::from_snapshot(evidence(node)?, true)?,
        state: Arc::clone(&state),
    };
    Ok((
        DodOverviewSource(Arc::new(Source {
            socket: Box::new(channel),
            visit: DodSourceIdentity(harw_types::SessionId::new()),
            stop: ConnectCancellation::new(),
            scope,
            caller: "same-caller".into(),
            node: node.into(),
            pin: format!("pin-{node}"),
            locator: format!("onion-{node}"),
        })),
        state,
    ))
}

#[tokio::test]
async fn disjoint_visits_require_one_current_pinned_issuer_and_drop_withdrawn_metadata()
-> TestResult {
    let anchor = scope("ab", "team")?;
    let owner = anchor.reference();
    let target = scope("cd", "team")?;
    let different = scope("ef", "other")?;
    let allowed = anchor.with_peers(&owner, &[target.reference(), different.reference()])?;
    let (a, authority) = source("ab", allowed.clone())?;
    let (b, peer) = source("cd", target)?;
    let (c, foreign) = source("ef", different)?;
    let (d, unknown) = source("19", scope("19", "team")?)?;
    assert!(matches!(
        c.read_assignments(&a).await,
        Err(DodError::Denied)
    ));
    assert!(matches!(
        d.read_assignments(&a).await,
        Err(DodError::Denied)
    ));
    assert_eq!(foreign.reads.load(Ordering::SeqCst), 0);
    assert_eq!(unknown.reads.load(Ordering::SeqCst), 0);
    let left = a.read_assignments(&a).await?;
    let right = b.read_assignments(&a).await?;
    assert_eq!(authority.binds.load(Ordering::SeqCst), 2);
    let (other, _) = source("ab", allowed)?;
    let elsewhere = b.read_assignments(&other).await?;
    assert!(DodAssignmentOverview::from_sources([&left, &elsewhere]).is_err());
    let mut changed = right.clone();
    changed.assignments[0].rule = "foreign.rule".into();
    assert!(DodAssignmentOverview::from_sources([&left, &changed]).is_err());
    let overview = DodAssignmentOverview::from_sources([&left, &right])?;
    assert_eq!(overview.sources_for_rule("unexpected.exec"), 2);
    assert!(
        overview
            .incidents()
            .all(|(item, question)| item.ticket.is_none() && question.is_none())
    );
    peer.withdrawn.store(true, Ordering::Release);
    assert_eq!(overview.sources_for_rule("unexpected.exec"), 1);
    assert!(b.read_assignments(&a).await.is_err());
    assert_eq!(peer.reads.load(Ordering::SeqCst), 2);
    authority.withdrawn.store(true, Ordering::Release);
    assert_eq!(overview.incidents().count(), 0);
    Ok(())
}
