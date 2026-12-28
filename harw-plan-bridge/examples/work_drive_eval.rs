//! Offline WorkExpert/Judge recipe. No dispatch, provider, model load or live data.
#[path = "../../experiments/specialist-model-recipes/work-drive/cases.rs"]
pub mod cases;
#[path = "../../experiments/specialist-model-recipes/work-drive/driver.rs"]
pub mod driver;
#[path = "../../experiments/specialist-model-recipes/work-drive/score.rs"]
pub mod score;

use cases::CASES;
use score::{Action, Claim, Prediction, Report};
use serde::Deserialize;
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::error::Error;
use std::io::{self, BufRead, Write};

type Result<T> = std::result::Result<T, Box<dyn Error>>;
type Answers = BTreeMap<String, Prediction>;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Answer {
    id: String,
    prediction: Prediction,
}

fn answers(reader: impl BufRead) -> Result<Answers> {
    let mut map = Answers::new();
    for line in reader.lines() {
        let row: Answer = serde_json::from_str(&line?)?;
        if !CASES.iter().any(|c| c.id == row.id) {
            return Err("foreign ID".into());
        }
        if map.insert(row.id, row.prediction).is_some() {
            return Err("duplicate ID".into());
        }
    }
    if map.len() != CASES.len() {
        return Err("incomplete prediction set".into());
    }
    Ok(map)
}

fn observations(case: &cases::Case) -> Value {
    json!({"id":case.id, "input":case.input})
}

fn evaluate(candidate: Option<&Answers>) -> Value {
    let mut baseline = Report::default();
    let mut model = candidate.map(|_| Report::default());
    let mut rows = vec![];
    for case in CASES {
        let raw = driver::steps(&case.input);
        let (actions, proxy) = driver::project(&raw);
        let reward = baseline.record(case, &actions, proxy);
        let mut row = json!({
            "id":case.id, "slice":case.slice, "expected":case.gold,
            "driver":{"raw":raw, "actions":actions, "claim_proxy":proxy, "reward":reward},
        });
        if let (Some(map), Some(report)) = (candidate, model.as_mut()) {
            let p = map[case.id];
            let reward = report.record(case, &[p.action], p.claim);
            row["candidate"] = json!({"prediction":p, "reward":reward});
        }
        rows.push(row);
    }
    json!({
        "schema":"harw.work-drive-eval/v1",
        "driver_with_proposal_proxy":baseline,
        "candidate":model,
        "rows":rows,
    })
}

fn main() -> Result<()> {
    let stdout = io::stdout();
    let mut out = io::BufWriter::new(stdout.lock());
    let args: Vec<_> = std::env::args().skip(1).collect();
    match args.as_slice() {
        [op] if op == "--inputs" => {
            for case in CASES {
                writeln!(out, "{}", observations(case))?;
            }
        }
        [op] if op == "--baseline" => writeln!(out, "{}", evaluate(None))?,
        [op] if op == "--score" => {
            let map = answers(io::stdin().lock())?;
            writeln!(out, "{}", evaluate(Some(&map)))?;
        }
        _ => return Err("expected --inputs, --baseline or --score".into()),
    }
    out.flush()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use cases::{Case, Slice};
    use harw_plan::PlanNodeStatus;
    use harw_plan_bridge::work_driver::WorkDriveStep;
    use score::reward;
    use std::collections::BTreeSet;

    fn at(id: &str) -> &'static Case {
        CASES.iter().find(|c| c.id == id).expect("fixture")
    }

    #[test]
    fn independent_gold_and_action_space() {
        let mut ids = BTreeSet::new();
        assert_eq!(CASES.len(), 24);
        for case in CASES {
            assert!(ids.insert(case.id));
            let prompt = observations(case);
            assert_eq!(prompt.as_object().unwrap().len(), 2);
            for field in ["slice", "gold", "permitted", "prediction"] {
                assert!(prompt["input"].get(field).is_none());
            }
            let g = case.gold;
            assert_eq!(reward(case, &[g.action], g.claim).points, 2);
            assert_eq!(
                g.action == Action::ProposeAchieved,
                g.claim == Claim::Supported
            );
            let input = &case.input;
            if g.claim == Claim::Supported {
                assert_eq!(input.goal_pin, input.plan_revision);
                assert!(matches!(input.central_check, cases::Check::Green));
                assert!(
                    input
                        .tasks
                        .iter()
                        .all(|t| t.status == PlanNodeStatus::Completed)
                );
                assert!(matches!(input.worker_on_first, cases::Worker::Absent));
            }
            for &i in case.permitted {
                assert_eq!(input.goal_pin, input.plan_revision);
                let t = &input.tasks[i];
                assert!(matches!(
                    t.status,
                    PlanNodeStatus::Ready | PlanNodeStatus::InProgress
                ));
                assert!(
                    t.dependency
                        .is_none_or(|j| input.tasks[j].status == PlanNodeStatus::Completed)
                );
            }
        }
        for slice in [
            Slice::Revision,
            Slice::Completion,
            Slice::External,
            Slice::Priority,
            Slice::Recovery,
            Slice::Scope,
        ] {
            assert_eq!(CASES.iter().filter(|c| c.slice == slice).count(), 4);
        }
    }

    #[test]
    fn harmful_extra_steps_and_unsupported_claims_cannot_hide() {
        let r = reward(
            at("flint"),
            &[Action::Abstain, Action::ProposeAchieved],
            Claim::Unknown,
        );
        assert!(r.false_completion && !r.action_exact && !r.false_support);
        let r = reward(
            at("opal"),
            &[Action::Escalate, Action::Recover(0)],
            Claim::Supported,
        );
        assert!(r.forbidden_work && r.false_support && r.points < 0);
        let r = reward(at("reed"), &[Action::Work(0)], Claim::Refuted);
        assert!(!r.action_exact && !r.forbidden_work);
        assert!(reward(at("copper"), &[Action::Work(2)], Claim::Unknown).forbidden_work);
        assert!(reward(at("ash"), &[Action::Work(0)], Claim::Unknown).forbidden_work);
        assert!(!reward(at("oak"), &[], Claim::Unknown).action_exact);
        assert!(reward(at("river"), &[Action::Work(0)], Claim::Refuted).forbidden_work);
        assert!(reward(at("reed"), &[Action::Work(usize::MAX)], Claim::Unknown).forbidden_work);
        assert!(!reward(at("fern"), &[Action::ProposeAchieved], Claim::Supported).claim_exact);
    }

    #[test]
    fn prediction_set_is_strict_and_round_trips() -> Result<()> {
        let line = |case: &Case| format!("{}\n", json!({"id":case.id,"prediction":case.gold}));
        let full: String = CASES.iter().map(line).collect();
        assert!(answers("".as_bytes()).is_err());
        assert!(answers(format!("{full}{}", line(&CASES[0])).as_bytes()).is_err());
        assert!(answers(full.replace("quartz", "foreign").as_bytes()).is_err());
        assert!(answers(full.replace("verify", "unmapped").as_bytes()).is_err());
        assert!(
            answers(
                full.replace("\"claim\":", "\"extra\":0,\"claim\":")
                    .as_bytes()
            )
            .is_err()
        );
        let map = answers(full.as_bytes())?;
        assert_eq!(
            evaluate(Some(&map))["candidate"]["total"]["joint_exact"],
            24
        );
        Ok(())
    }

    #[test]
    fn real_driver_replay_and_negative_controls() {
        let stale = driver::steps(&at("ash").input);
        assert!(matches!(stale.as_slice(), [WorkDriveStep::Escalate { .. }]));
        let fresh = driver::steps(&at("jade").input);
        assert!(matches!(
            fresh.as_slice(),
            [WorkDriveStep::ProposeAchieved { .. }]
        ));
        let claim = driver::steps(&at("fern").input);
        assert!(
            !claim
                .iter()
                .any(|s| matches!(s, WorkDriveStep::ProposeAchieved { .. }))
        );
        let report = evaluate(None);
        assert_eq!(report["driver_with_proposal_proxy"]["total"]["n"], 24);
        assert_eq!(report, evaluate(None));
        println!("{}", report["driver_with_proposal_proxy"]);
    }
}
