//! Deterministic analytical inputs for separately admitted numerical sources.
//! No backend, data collection, policy decision, telemetry export or model
//! invocation. Internal telemetry and external observations use the same
//! arithmetic only after their actual owner verifies scope and provenance.
use crate::{MetricKey, MetricKind, MetricValue};
use std::collections::BTreeSet;

const MAX_SAMPLES: u32 = 65_536;

/// Opaque host-verified identity of scope, actual cohort/series (including
/// label values) and measurement/sampling method including time base.
/// Equality is a necessary comparison fence, not authority or proof of
/// independence. The caller must enforce source access and provenance.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct SeriesPin { pub scope: [u8;32], pub cohort: [u8;32], pub method: [u8;32] }

/// Half-open measurement window in the pinned method's declared time base.
/// Expected cardinality must come from the source, not a model prediction.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Window { pub series: SeriesPin, pub start: u64, pub end: u64, pub expected: u32 }
impl Window {
    fn valid(self, len: usize) -> bool {
        self.start < self.end && self.expected > 0 && self.expected <= MAX_SAMPLES
            && len <= self.expected as usize
            && [self.series.scope,self.series.cohort,self.series.method].iter().all(|p| *p != [0;32])
    }
    fn contains(self, tick: u64) -> bool { self.start <= tick && tick < self.end }
    fn before(self, next: Self) -> bool { self.series == next.series && self.end <= next.start }
}

/// Explicit missing measurements are not zero; omitted records count against
/// expected coverage as well. Numeric samples have strictly increasing ticks.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Sample { pub tick:u64, pub value:Option<MetricValue> }
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Coverage { pub expected:u32, pub known:u32 }
impl Coverage {
    pub fn missing(self)->u32 { self.expected.saturating_sub(self.known) }
    fn complete(self)->bool { self.expected == self.known }
}
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Error { Window, Order, Kind, NonFinite, Duplicate }

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Measure {
    NoData,
    Scalar { min:f64, max:f64, mean:f64 },
    /// Cumulative counter increment, not a sum of counter levels. An observed
    /// regression/reset or a missing sample makes the increment unknown.
    Counter { delta:Option<u64>, elapsed_ticks:Option<u64>, regression:bool },
}
#[derive(Clone, Debug, PartialEq)]
pub struct Aggregate { key:MetricKey, window:Window, coverage:Coverage, measure:Measure }
impl Aggregate {
    pub fn key(&self)->MetricKey { self.key }
    pub fn window(&self)->Window { self.window }
    pub fn coverage(&self)->Coverage { self.coverage }
    pub fn measure(&self)->Measure { self.measure }
}
pub fn summarize(key:MetricKey, window:Window, samples:&[Sample])->Result<Aggregate,Error> {
    if !window.valid(samples.len()) { return Err(Error::Window); }
    let mut previous_tick = None;
    let mut first_counter: Option<(u64,u64)> = None;
    let mut last_counter: Option<(u64,u64)> = None;
    let mut regression = false;
    let mut known = 0_u32;
    let mut scalar: Option<(f64,f64,f64)> = None;
    for sample in samples {
        if !window.contains(sample.tick) || previous_tick.is_some_and(|p| p >= sample.tick) {
            return Err(Error::Order);
        }
        previous_tick = Some(sample.tick);
        let Some(value) = sample.value else { continue };
        known += 1;
        match (key.kind,value) {
            (MetricKind::Counter,MetricValue::Count(v)) => {
                if last_counter.is_some_and(|(_,last)| v < last) { regression = true; }
                first_counter.get_or_insert((sample.tick,v));
                last_counter=Some((sample.tick,v));
            }
            (MetricKind::Gauge,MetricValue::Gauge(v)) |
            (MetricKind::Histogram,MetricValue::Observation(v)) => {
                if !v.is_finite() { return Err(Error::NonFinite); }
                let n=f64::from(known);
                scalar=Some(match scalar {
                    None => (v,v,v),
                    Some((min,max,mean)) => {
                        let next=mean*((n-1.0)/n)+v/n;
                        if !next.is_finite() { return Err(Error::NonFinite); }
                        (min.min(v),max.max(v),next)
                    }
                });
            }
            _ => return Err(Error::Kind),
        }
    }
    let coverage=Coverage { expected:window.expected,known };
    let measure=if known==0 { Measure::NoData } else if key.kind==MetricKind::Counter {
        let complete=coverage.complete() && known>=2 && !regression;
        let (delta,elapsed_ticks)= match (first_counter,last_counter) {
            (Some((t0,v0)),Some((t1,v1))) if complete => (v1.checked_sub(v0),t1.checked_sub(t0)),
            _ => (None,None),
        };
        Measure::Counter { delta,elapsed_ticks,regression }
    } else if let Some((min,max,mean))=scalar { Measure::Scalar { min,max,mean } }
    else { Measure::NoData };
    Ok(Aggregate { key,window,coverage,measure })
}

/// Descriptive direction only, not a significance test, causal inference or
/// anomaly verdict. Missing coverage, reset and mismatched cohorts stay open.
#[derive(Clone,Copy,Debug,Eq,PartialEq)]
pub enum Trend { Increased, Decreased, Unchanged, Insufficient, NotComparable }
fn direction(order:std::cmp::Ordering)->Trend {
    match order { std::cmp::Ordering::Less=>Trend::Decreased,
        std::cmp::Ordering::Equal=>Trend::Unchanged,std::cmp::Ordering::Greater=>Trend::Increased }
}
pub fn compare(before:&Aggregate,after:&Aggregate)->Trend {
    if before.key!=after.key || !before.window.before(after.window) { return Trend::NotComparable; }
    if !before.coverage.complete() || !after.coverage.complete()
        || before.coverage.known<2 || after.coverage.known<2 { return Trend::Insufficient; }
    match (before.measure,after.measure) {
        (Measure::Scalar { mean:a,.. },Measure::Scalar { mean:b,.. }) =>
            b.partial_cmp(&a).map_or(Trend::Insufficient,direction),
        (Measure::Counter { delta:Some(a),elapsed_ticks:Some(x),regression:false },
         Measure::Counter { delta:Some(b),elapsed_ticks:Some(y),regression:false }) =>
            direction((u128::from(b)*u128::from(x)).cmp(&(u128::from(a)*u128::from(y)))),
        _ => Trend::Insufficient,
    }
}

/// A verified outcome is supplied by its independent source owner. Process
/// exit, a model's success claim and actual verified completion are distinct.
#[derive(Clone,Copy,Debug,Eq,PartialEq)]
pub enum Outcome { Succeeded, Failed, Cancelled, Unknown }
#[derive(Clone,Copy,Debug,Eq,PartialEq)]
pub enum CostUnit { Nanoseconds, Tokens, Bytes, Microjoules, Microcurrency }
#[derive(Clone,Copy,Debug,Eq,PartialEq)]
pub struct Attempt { pub tick:u64,pub record:[u8;32],pub outcome:Outcome,pub cost:Option<u64> }
#[derive(Clone,Copy,Debug,Eq,PartialEq)]
pub struct Ratio { pub numerator:u128,pub denominator:u32 }
#[derive(Clone,Eq,PartialEq)]
pub struct WorkAggregate {
    window:Window,unit:CostUnit,present:u32,succeeded:u32,failed:u32,cancelled:u32,
    unknown:u32,cost_known:u32,cost_sum:u128,records:BTreeSet<[u8;32]>,
}
impl WorkAggregate {
    pub fn succeeded(&self)->u32 { self.succeeded }
    pub fn failed(&self)->u32 { self.failed }
    pub fn cancelled(&self)->u32 { self.cancelled }
    pub fn unknown(&self)->u32 { self.unknown }
    pub fn missing(&self)->u32 { self.window.expected-self.present }
    pub fn cost_coverage(&self)->Coverage { Coverage { expected:self.window.expected,known:self.cost_known } }
    pub fn measured_cost(&self)->u128 { self.cost_sum }
    pub fn success_rate(&self)->Option<Ratio> {
        (self.missing()==0 && self.unknown==0).then_some(Ratio {
            numerator:u128::from(self.succeeded),denominator:self.present })
    }
    /// Cost of all attempts (including failures/cancellations) per verified
    /// success. Unknown outcome, missing cost and zero successes are not zero.
    pub fn cost_per_success(&self)->Option<Ratio> {
        (self.success_rate().is_some() && self.cost_coverage().complete() && self.succeeded>0)
            .then_some(Ratio { numerator:self.cost_sum,denominator:self.succeeded })
    }
}
pub fn summarize_work(window:Window,unit:CostUnit,attempts:&[Attempt])->Result<WorkAggregate,Error> {
    if !window.valid(attempts.len()) { return Err(Error::Window); }
    let mut result=WorkAggregate { window,unit,present:0,succeeded:0,failed:0,cancelled:0,
        unknown:0,cost_known:0,cost_sum:0,records:BTreeSet::new() };
    let mut previous=None;
    for a in attempts {
        if !window.contains(a.tick) || previous.is_some_and(|tick| tick>a.tick) { return Err(Error::Order); }
        previous=Some(a.tick);
        if a.record==[0;32] || !result.records.insert(a.record) { return Err(Error::Duplicate); }
        result.present+=1;
        match a.outcome {
            Outcome::Succeeded=>result.succeeded+=1,Outcome::Failed=>result.failed+=1,
            Outcome::Cancelled=>result.cancelled+=1,Outcome::Unknown=>result.unknown+=1,
        }
        if let Some(cost)=a.cost { result.cost_known+=1;result.cost_sum+=u128::from(cost); }
    }
    Ok(result)
}
#[derive(Clone,Copy,Debug,Eq,PartialEq)]
pub struct WorkTrend { pub success_rate:Trend,pub cost_per_success:Trend }
fn compare_ratio(a:Option<Ratio>,b:Option<Ratio>)->Trend {
    match (a,b) {
        (Some(a),Some(b)) => direction((b.numerator*u128::from(a.denominator))
            .cmp(&(a.numerator*u128::from(b.denominator)))),
        _=>Trend::Insufficient,
    }
}
pub fn compare_work(before:&WorkAggregate,after:&WorkAggregate)->WorkTrend {
    if !before.window.before(after.window) || !before.records.is_disjoint(&after.records) {
        return WorkTrend { success_rate:Trend::NotComparable,cost_per_success:Trend::NotComparable };
    }
    WorkTrend {
        success_rate:compare_ratio(before.success_rate(),after.success_rate()),
        cost_per_success:if before.unit==after.unit {
            compare_ratio(before.cost_per_success(),after.cost_per_success())
        } else { Trend::NotComparable },
    }
}

#[cfg(test)]
mod tests;
