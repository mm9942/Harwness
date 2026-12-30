use super::*;
use harw_job_runtime::{EnforcementState, SandboxReport};
use harw_memory::FactType;
use harw_plan::VerificationStep;
use harw_plan_bridge::verify_exec::{
    CommandExit, CommandRequest, CommandRun, RunnerError, VerificationExecutor, VerifyConfig,
    VerifyRunOutcome, VerifyRunner, native_command_step_digest,
};
use std::future::Future;
use time::OffsetDateTime;
struct Runner(i32);
impl VerifyRunner for Runner {
    async fn run(&self, _: &CommandRequest) -> Result<CommandRun, RunnerError> {
        Ok(CommandRun {
            terminal: None,
            exit: CommandExit::Exited(self.0),
            stdout: b"synthetic outcome".to_vec(),
            stderr: Vec::new(),
            upstream_truncated: false,
            sandbox: SandboxReport::uniform(EnforcementState::Enforced),
            locator: None,
        })
    }
}
fn block_on<F: Future>(f: F) -> F::Output {
    use std::task::{Context, Poll, Waker};
    let mut f = std::pin::pin!(f);
    let mut cx = Context::from_waker(Waker::noop());
    for _ in 0..1000 {
        if let Poll::Ready(v) = f.as_mut().poll(&mut cx) {
            return v;
        }
    }
    panic!("fixture never finished")
}
fn d(s: &[u8]) -> ContentDigest {
    ContentDigest::of(s)
}
#[test]
fn exact_reviewed_command_expectation_can_corroborate_or_contradict_only_its_fact_revision() {
    let dir = tempfile::tempdir().unwrap();
    let step = VerificationStep::Command {
        cmd: "cargo test".into(),
        expect_exit: 0,
    };
    let fact = NativeRecallMetadata {
        revision: d(b"fact A exact"),
        fact_type: FactType::Fact,
        updated: OffsetDateTime::UNIX_EPOCH,
        confidence: 0.99,
    };
    let scope = d(b"owner session");
    let binding = ReviewedCommandBinding {
        owner_scope: scope,
        admission: d(b"approved job lease current"),
        fact_revision: fact.revision,
        step: native_command_step_digest(&step).unwrap(),
        step_index: 0,
    };
    let run = |code| {
        let v = VerificationExecutor::new(
            Runner(code),
            VerifyConfig::new(dir.path(), "fixture-independent-verifier"),
        );
        let VerifyRunOutcome::Completed(run) =
            block_on(v.run(std::slice::from_ref(&step), OffsetDateTime::UNIX_EPOCH))
        else {
            panic!("busy fixture")
        };
        run.steps[0].clone()
    };
    let pass = run(0);
    let fail = run(2);
    let p = pass.native_command_observation().unwrap();
    let f = fail.native_command_observation().unwrap();
    let current = |b: &ReviewedCommandBinding, o: &NativeCommandObservation| {
        b.admission == binding.admission && o.step == binding.step
    };
    assert_eq!(
        revalidate_command(&binding, scope, &fact, &pass, current),
        NativeFactRevalidation::Corroborated {
            revision: fact.revision,
            evidence: p.evidence
        }
    );
    assert_eq!(
        revalidate_command(&binding, scope, &fact, &fail, current),
        NativeFactRevalidation::Contradicted {
            revision: fact.revision,
            evidence: f.evidence
        }
    );
    assert_eq!(
        revalidate_command(&binding, scope, &fact, &pass, |_, _| false),
        NativeFactRevalidation::Unverified
    );
    assert_eq!(
        revalidate_command(&binding, d(b"other owner"), &fact, &pass, |_, _| panic!(
            "foreign owner"
        )),
        NativeFactRevalidation::Unverified
    );
    let newer = NativeRecallMetadata {
        revision: d(b"fact B exact"),
        ..fact.clone()
    };
    assert_eq!(
        revalidate_command(&binding, scope, &newer, &pass, |_, _| panic!(
            "wrong revision"
        )),
        NativeFactRevalidation::Unverified
    );
    let altered = ReviewedCommandBinding {
        step: d(b"different command"),
        ..binding
    };
    assert_eq!(
        revalidate_command(&altered, scope, &fact, &pass, |_, _| panic!(
            "wrong expectation"
        )),
        NativeFactRevalidation::Unverified
    );
}
