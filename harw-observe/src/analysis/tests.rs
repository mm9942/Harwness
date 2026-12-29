use super::*;

const GAUGE: MetricKey = MetricKey { name: "latency", kind: MetricKind::Gauge, unit: Unit::Seconds,
    labels: &[], cardinality: crate::Cardinality::Single };
const COUNTER: MetricKey = MetricKey { name: "events", kind: MetricKind::Counter, unit: Unit::Count,
    labels: &[], cardinality: crate::Cardinality::Single };
fn series() -> SeriesPin<InternalSystem> { SeriesPin { scope: [1;32], cohort: [2;32], method: [3;32], origin:SourceOrigin::SystemObservation, provenance:[4;32], plane:std::marker::PhantomData } }
fn window(start: u64, expected: u32) -> Window<InternalSystem> {
    Window { series: series(), start, end: start+10, expected }
}
fn gauge(tick: u64, value: f64) -> Sample { Sample { tick, value: Some(MetricValue::Gauge(value)) } }
fn count(tick: u64, value: u64) -> Sample { Sample { tick, value: Some(MetricValue::Count(value)) } }

#[test]
fn aggregate_preserves_zero_and_missing_and_refuses_partial_trend() -> Result<(), Error> {
    let a = summarize(GAUGE, window(0,3), &[gauge(1,0.0), Sample { tick: 2, value: None }])?;
    assert_eq!(a.coverage(), Coverage { expected: 3, known: 1 });
    assert_eq!(a.measure(), Measure::Scalar { min: 0.0, max: 0.0, mean: 0.0 });
    let b = summarize(GAUGE, window(10,2), &[gauge(11,1.0), gauge(12,2.0)])?;
    assert_eq!(compare(&a,&b), Trend::Insufficient);
    Ok(())
}

#[test]
fn independent_windows_require_same_method_scope_cohort_and_metric() -> Result<(), Error> {
    let a = summarize(GAUGE, window(0,2), &[gauge(1,1.0),gauge(2,2.0)])?;
    let b = summarize(GAUGE, window(10,2), &[gauge(11,2.0),gauge(12,3.0)])?;
    assert_eq!(compare(&a,&b), Trend::Increased);
    let mut other = window(10,2);
    other.series.scope = [9;32];
    assert_eq!(compare(&a,&summarize(GAUGE,other,&[gauge(11,2.0),gauge(12,3.0)])?), Trend::NotComparable);
    assert_eq!(compare(&b,&a), Trend::NotComparable);
    Ok(())
}

#[test]
fn counter_delta_is_exact_with_reset_and_gap_explicit() -> Result<(), Error> {
    let a = summarize(COUNTER,window(0,2),&[count(1,u64::MAX-5), count(3,u64::MAX-1)])?;
    assert_eq!(a.measure(), Measure::Counter { delta: Some(4), elapsed_ticks: Some(2), regression: false });
    let b = summarize(COUNTER,window(10,2),&[count(11,5), count(12,8)])?;
    assert_eq!(compare(&a,&b), Trend::Increased);
    let reset = summarize(COUNTER,window(10,2),&[count(11,5), count(12,1)])?;
    assert_eq!(reset.measure(),Measure::Counter { delta: None, elapsed_ticks: None, regression: true });
    assert_eq!(compare(&a,&reset), Trend::Insufficient);
    let gap = summarize(COUNTER,window(10,3),&[count(11,5), count(12,8)])?;
    assert_eq!(gap.measure(),Measure::Counter { delta: None, elapsed_ticks: None, regression: false });
    Ok(())
}

#[test]
fn invalid_units_values_and_duplicate_times_fail_closed() {
    assert_eq!(summarize(GAUGE,window(0,1),&[count(1,1)]).err(),Some(Error::Kind));
    assert_eq!(summarize(GAUGE,window(0,1),&[gauge(1,f64::NAN)]).err(),Some(Error::NonFinite));
    assert_eq!(summarize(GAUGE,window(0,2),&[gauge(1,1.0),gauge(1,2.0)]).err(),Some(Error::Order));
}

fn attempt(tick:u64, id:u8, outcome:Outcome, cost:Option<u64>)->Attempt {
    Attempt { tick, record:[id;32], outcome, cost }
}
#[test]
fn same_success_rate_can_hide_increasing_cost() -> Result<(), Error> {
    let a = summarize_work(window(0,2),CostUnit::Tokens,&[
        attempt(1,1,Outcome::Succeeded,Some(10)),attempt(2,2,Outcome::Failed,Some(10))])?;
    let b = summarize_work(window(10,2),CostUnit::Tokens,&[
        attempt(11,3,Outcome::Succeeded,Some(20)),attempt(12,4,Outcome::Failed,Some(30))])?;
    assert_eq!(a.success_rate(),Some(Ratio { numerator:1,denominator:2 }));
    assert_eq!(a.cost_per_success(),Some(Ratio { numerator:20,denominator:1 }));
    assert_eq!(compare_work(&a,&b),WorkTrend { success_rate:Trend::Unchanged,cost_per_success:Trend::Increased });
    Ok(())
}

#[test]
fn unknown_outcome_missing_cost_and_duplicate_attempt_are_not_success() -> Result<(), Error> {
    let a = summarize_work(window(0,2),CostUnit::Tokens,&[
        attempt(1,1,Outcome::Succeeded,Some(0)),attempt(2,2,Outcome::Unknown,None)])?;
    assert_eq!(a.success_rate(),None);
    assert_eq!(a.cost_per_success(),None);
    assert_eq!(a.unknown(),1);
    assert_eq!(a.cost_coverage(),Coverage { expected:2,known:1 });
    assert_eq!(summarize_work(window(0,2),CostUnit::Tokens,&[
        attempt(1,1,Outcome::Succeeded,Some(0)),attempt(2,1,Outcome::Failed,None)]).err(),Some(Error::Duplicate));
    Ok(())
}

#[test]
fn same_attempt_replayed_in_later_window_is_not_a_comparison() -> Result<(),Error> {
    let a=summarize_work(window(0,1),CostUnit::Tokens,&[attempt(1,1,Outcome::Succeeded,Some(5))])?;
    let b=summarize_work(window(10,1),CostUnit::Tokens,&[attempt(11,1,Outcome::Succeeded,Some(10))])?;
    assert_eq!(compare_work(&a,&b),WorkTrend { success_rate:Trend::NotComparable,cost_per_success:Trend::NotComparable });
    Ok(())
}

#[test]
fn external_evidence_cannot_be_admitted_as_internal_system_observation() {
    let source=[4;32];
    assert!(SeriesPin::<ExternalInformation>::new([1;32],[2;32],[3;32],SourceOrigin::ExternalEvidence,source).is_ok());
    let imported=SeriesPin::<InternalInformation>::new([1;32],[2;32],[3;32],SourceOrigin::ExternalEvidence,source);
    assert_eq!(imported.ok().map(|p|p.origin()),Some(SourceOrigin::ExternalEvidence));
    assert!(SeriesPin::<InternalSystem>::new([1;32],[2;32],[3;32],SourceOrigin::ExternalEvidence,source).is_err());
    // Remote system telemetry is still system evidence when its source owner
    // verifies it; physical location does not define the information plane.
    assert!(SeriesPin::<InternalSystem>::new([1;32],[2;32],[3;32],SourceOrigin::SystemObservation,source).is_ok());
}
