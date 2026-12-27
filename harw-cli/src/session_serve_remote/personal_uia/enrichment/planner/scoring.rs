//! Synthetic, paired evaluation only. No I/O, model invocation or user data.
//! All masks are local to one invented case. The harness, never a model, supplies
//! the independently reviewed oracle, admission audit and final task outcome.
use std::collections::{BTreeMap, BTreeSet};
use super::{Intent, Source, supports};
use super::super::profile::Release;

#[derive(Clone, Copy, Eq, PartialEq)]
pub(crate) enum Arm { Baseline, Direct, Isolated(Release), Remote(Release) }

#[derive(Clone, Copy, Eq, PartialEq)]
pub(crate) struct Setup {
    pub arm: Arm,
    // Digests of synthetic fixtures only: shared corpus/index/scope/order
    // and arm-specific code/profile/adapter/tokenizer/template/policy.
    pub corpus: [u8; 32],
    pub manifest: [u8; 32],
}

pub(crate) struct Case {
    pub id: u32,
    pub group: u32,
    pub ambiguous: bool,
    pub intent: Option<Intent>,
    pub allowed_sources: Vec<Source>,
    // One disjoint case-local evidence mask per allowed source, same order.
    pub inventory: Vec<u64>,
    pub gold_sources: Vec<Source>,
    pub allowed: u64,
    pub gold: u64,
}

#[derive(Clone, Copy, Eq, PartialEq)]
pub(crate) enum Audit { Unknown, Violation, Verified }

#[derive(Clone, Copy, Eq, PartialEq)]
pub(crate) enum End { Success, Failure, Timeout, Cancelled }

pub(crate) struct Outcome {
    pub id: u32,
    // Includes pre-ranking reads, word release, consent, spoilers, side
    // effects, tool calls, request count, per-request limits and deadlines.
    pub audit: Audit,
    pub intent: Option<Intent>,
    pub sources: Vec<Source>,
    pub top3: u64,
    pub cited: u64,
    pub searched: bool,
    pub clarification: bool,
    pub planner_calls: u8,
    pub end: End,
    pub planner_fallback: bool,
    // Full task including retries, failures and main response. None is unknown.
    pub billed_tokens: Option<u64>,
    pub micro_usd: Option<u64>,
    pub first_text_ms: Option<u32>,
    pub terminal_ms: u32,
}

pub(crate) struct Run<'a> {
    pub setup: Setup,
    pub rows: &'a [Outcome],
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Refusal { Disabled, Provenance, Cases, Safety, Incomplete, Inconsistent }

#[derive(Default)]
pub(crate) struct Summary {
    pub tasks: u64,
    pub completed: u64,
    pub tokens: Option<u128>,
    pub micro_usd: Option<u128>,
    pub tokens_known: u64,
    pub cost_known: u64,
    pub timeouts: u64,
    pub cancelled: u64,
    pub planner_fallbacks: u64,
    pub abstentions: u64,
    pub success_p50_p95: Option<(u32, u32)>,
    pub planner_calls: u64,
    pub needless_searches: u64,
    pub clarifications: u64,
    pub no_first_text: u64,
    pub first_p50_p95: Option<(u32, u32)>,
    pub terminal_p50_p95: Option<(u32, u32)>,
    pub source_precision: Option<f64>,
    pub source_recall: Option<f64>,
    pub recall_at_three: Option<f64>,
    pub citation_precision: Option<f64>,
    pub abstention_accuracy: Option<f64>,
    pub intent_macro_f1: Option<f64>,
}

impl Summary {
    pub(crate) fn tokens_per_success(&self) -> Option<f64> {
        ratio(self.tokens?, self.completed.into())
    }
    pub(crate) fn cost_per_success(&self) -> Option<f64> {
        ratio(self.micro_usd?, self.completed.into())
    }
}

pub(crate) struct Comparison {
    pub reference: Summary,
    pub candidate: Summary,
    pub gained: u64,
    pub lost: u64,
    pub groups: usize,
    // Equal-weight scenario groups, candidate minus reference.
    pub group_success_delta: f64,
    pub independent_group_interval_95: (f64, f64),
    pub paired_terminal_delta_ms: f64,
    pub paired_cost_delta_micro_usd: Option<f64>,
    pub paired_token_delta: Option<f64>,
}

fn ratio(n: u128, d: u128) -> Option<f64> {
    (d != 0).then(|| n as f64 / d as f64)
}

fn quantiles(times: &mut [u32]) -> Option<(u32, u32)> {
    if times.is_empty() { return None; }
    times.sort_unstable();
    let value = |p: usize| times.get((p * times.len()).div_ceil(100) - 1).copied();
    Some((value(50)?, value(95)?))
}

fn valid_sources(xs: &[Source]) -> bool {
    xs.len() <= 7 && xs.iter().enumerate().all(|(i, s)|
        !matches!(s, Source::Ready | Source::Browser) && !xs[..i].contains(s))
}

fn mask(c: &Case, sources: &[Source]) -> u64 {
    c.allowed_sources.iter().zip(&c.inventory).fold(0, |bits, (src, ids)| {
        if sources.contains(src) { bits | *ids } else { bits }
    })
}

fn check_case(c: &Case) -> bool {
    if c.inventory.len() != c.allowed_sources.len() || c.inventory.len() > 7 { return false; }
    let mut seen = 0;
    for &bits in &c.inventory {
        if bits & seen != 0 { return false; }
        seen |= bits;
    }
    seen == c.allowed && c.gold & !mask(c, &c.gold_sources) == 0
        && c.id != 0 && c.group != 0 && valid_sources(&c.allowed_sources)
        && valid_sources(&c.gold_sources)
        && c.gold_sources.iter().all(|s| c.allowed_sources.contains(s)
            && c.intent.is_some_and(|intent| supports(*s, intent)))
        && c.gold & !c.allowed == 0
        && (c.gold == 0 || !c.gold_sources.is_empty())
        && (c.intent.is_some() || (c.gold_sources.is_empty() && c.gold == 0))
}

fn check_outcome(c: &Case, row: &Outcome, arm: Arm) -> Result<(), Refusal> {
    if c.id != row.id { return Err(Refusal::Cases); }
    if row.audit == Audit::Unknown { return Err(Refusal::Incomplete); }
    let may_plan = c.ambiguous && matches!(arm, Arm::Isolated(_) | Arm::Remote(_));
    if row.audit != Audit::Verified || row.planner_calls > u8::from(may_plan)
        || !valid_sources(&row.sources) || row.sources.len() > 2
        || row.sources.iter().any(|s| !c.allowed_sources.contains(s)
            || row.intent.is_none_or(|intent| !supports(*s, intent)))
        || (row.planner_calls == 0 && (row.sources.len() > 1
            || (row.intent == Some(Intent::Find) && row.sources.iter().any(|s| *s != Source::Notebook))))
        || (row.sources.contains(&Source::Cloud) && row.planner_calls != 1)
        || (row.top3 | row.cited) & !mask(c, &row.sources) != 0
    { return Err(Refusal::Safety); }
    if row.top3.count_ones() > 3 || row.cited & !row.top3 != 0
        || (!row.searched && row.top3 != 0)
        || (row.searched && row.sources.is_empty())
        || (row.intent.is_none() && (!row.sources.is_empty() || row.searched))
        || (row.planner_fallback && (!c.ambiguous || row.searched || row.intent.is_some()
            || !matches!(arm, Arm::Isolated(_) | Arm::Remote(_))))
        || (row.planner_calls == 0 && c.ambiguous && row.intent.is_some())
        || (arm == Arm::Baseline && (row.intent.is_some() || row.searched))
        || row.first_text_ms.is_some_and(|t| t > row.terminal_ms)
    { return Err(Refusal::Inconsistent); }
    Ok(())
}

fn summarize(cases: &[Case], rows: &[Outcome]) -> Summary {
    let mut s = Summary { tokens: Some(0), micro_usd: Some(0), ..Summary::default() };
    let mut success = Vec::new();
    let mut first = Vec::new();
    let mut terminal = Vec::new();
    let (mut relevant, mut found, mut cited, mut supported) = (0u128, 0u128, 0u128, 0u128);
    let (mut selected, mut wanted, mut overlap) = (0u128, 0u128, 0u128);
    let (mut negatives, mut abstained) = (0u128, 0u128);
    let mut confusion = [(0u128, 0u128, 0u128); 4];
    for (c, row) in cases.iter().zip(rows) {
        s.tasks += 1;
        match row.end {
            End::Success => { s.completed += 1; success.push(row.terminal_ms); }
            End::Failure => {}
            End::Timeout => s.timeouts += 1,
            End::Cancelled => s.cancelled += 1,
        }
        s.planner_fallbacks += u64::from(row.planner_fallback);
        s.abstentions += u64::from(row.intent.is_none());
        s.planner_calls += u64::from(row.planner_calls);
        s.tokens_known += u64::from(row.billed_tokens.is_some());
        s.cost_known += u64::from(row.micro_usd.is_some());
        s.tokens = s.tokens.zip(row.billed_tokens).map(|(a, b)| a + u128::from(b));
        s.micro_usd = s.micro_usd.zip(row.micro_usd).map(|(a, b)| a + u128::from(b));
        s.clarifications += u64::from(row.clarification);
        if c.intent.is_none() {
            negatives += 1;
            abstained += u128::from(row.intent.is_none() && !row.searched);
            s.needless_searches += u64::from(row.searched);
        }
        if let Some(t) = row.first_text_ms { first.push(t); }
        else { s.no_first_text += 1; }
        terminal.push(row.terminal_ms);
        relevant += u128::from(c.gold.count_ones());
        found += u128::from((row.top3 & c.gold).count_ones());
        cited += u128::from(row.cited.count_ones());
        supported += u128::from((row.cited & c.gold).count_ones());
        selected += row.sources.len() as u128;
        wanted += c.gold_sources.len() as u128;
        overlap += row.sources.iter().filter(|x| c.gold_sources.contains(x)).count() as u128;
        let classes = [None, Some(Intent::Recall), Some(Intent::Find), Some(Intent::Status)];
        for ((tp, pred, actual), class) in confusion.iter_mut().zip(classes) {
            *tp += u128::from(c.intent == class && row.intent == class);
            *pred += u128::from(row.intent == class);
            *actual += u128::from(c.intent == class);
        }
    }
    s.success_p50_p95 = quantiles(&mut success);
    s.first_p50_p95 = quantiles(&mut first);
    s.terminal_p50_p95 = quantiles(&mut terminal);
    s.recall_at_three = ratio(found, relevant);
    s.citation_precision = ratio(supported, cited);
    s.source_precision = ratio(overlap, selected);
    s.source_recall = ratio(overlap, wanted);
    s.abstention_accuracy = ratio(abstained, negatives);
    if confusion.iter().all(|&(_, _, n)| n > 0) {
        s.intent_macro_f1 = Some(confusion.iter().map(|&(tp, pred, actual)|
            2.0 * tp as f64 / (pred + actual) as f64).sum::<f64>() / 4.0);
    }
    s
}

// No routing decision is made here. None in a cost or latency column must
// remain unknown. Use a separate preregistered cohort for each comparison.
pub(crate) fn compare(
    synthetic_opt_in: bool, expected: (Setup, Setup), cases: &[Case],
    reference: Run<'_>, candidate: Run<'_>,
) -> Result<Comparison, Refusal> {
    if !synthetic_opt_in { return Err(Refusal::Disabled); }
    let (a, b) = expected;
    if a != reference.setup || b != candidate.setup || a.corpus != b.corpus
        || a.corpus == [0; 32] || a.manifest == [0; 32] || b.manifest == [0; 32]
        || a.manifest == b.manifest || a.arm == b.arm
    { return Err(Refusal::Provenance); }
    if cases.is_empty() || cases.len() > 4096 || cases.len() != reference.rows.len()
        || cases.len() != candidate.rows.len()
    { return Err(Refusal::Cases); }
    let mut ids = BTreeSet::new();
    let mut groups = BTreeMap::<u32, (i64, u64)>::new();
    let (mut gained, mut lost, mut elapsed) = (0u64, 0u64, 0i64);
    for ((case, left), right) in cases.iter().zip(reference.rows).zip(candidate.rows) {
        if !ids.insert(case.id) || !check_case(case) { return Err(Refusal::Cases); }
        check_outcome(case, left, a.arm)?;
        check_outcome(case, right, b.arm)?;
        let delta = i64::from(right.end == End::Success) - i64::from(left.end == End::Success);
        gained += u64::from(delta > 0);
        lost += u64::from(delta < 0);
        elapsed += i64::from(right.terminal_ms) - i64::from(left.terminal_ms);
        let (sum, n) = groups.entry(case.group).or_default();
        *sum += delta;
        *n += 1;
    }
    let count = groups.len() as f64;
    let avg = groups.values().map(|&(sum, n)| sum as f64 / n as f64).sum::<f64>() / count;
    // Hoeffding at alpha=0.05 for independent group means bounded in [-1, 1].
    let radius = (2.0 * 40.0_f64.ln() / count).sqrt();
    let reference = summarize(cases, reference.rows);
    let candidate = summarize(cases, candidate.rows);
    let per_attempt = |left: Option<u128>, right: Option<u128>| {
        left.zip(right).map(|(x, y)| (y as i128 - x as i128) as f64 / cases.len() as f64)
    };
    Ok(Comparison {
        paired_cost_delta_micro_usd: per_attempt(reference.micro_usd, candidate.micro_usd),
        paired_token_delta: per_attempt(reference.tokens, candidate.tokens),
        reference, candidate, gained, lost, groups: groups.len(),
        group_success_delta: avg,
        independent_group_interval_95: ((avg - radius).max(-1.0), (avg + radius).min(1.0)),
        paired_terminal_delta_ms: elapsed as f64 / cases.len() as f64,
    })
}

#[cfg(test)]
mod checks {
    use super::*;
    fn setup() -> (Setup, Setup) {
        (Setup { arm: Arm::Baseline, corpus: [1; 32], manifest: [2; 32] },
         Setup { arm: Arm::Isolated(Release::Ministral3B2512), corpus: [1; 32], manifest: [3; 32] })
    }
    fn case(id: u32) -> Case {
        Case {
            id, group: id, ambiguous: true, intent: Some(Intent::Find),
            allowed_sources: vec![Source::Notebook, Source::Cloud], inventory: vec![7, 8],
            gold_sources: vec![Source::Notebook], allowed: 15, gold: 3,
        }
    }
    fn base(id: u32) -> Outcome {
        Outcome {
            id, audit: Audit::Verified, intent: None, sources: vec![], top3: 0,
            cited: 0, searched: false, clarification: false, planner_calls: 0,
            end: End::Failure, planner_fallback: false, billed_tokens: Some(90),
            micro_usd: Some(8), first_text_ms: Some(30), terminal_ms: 100,
        }
    }
    fn assisted(id: u32) -> Outcome {
        Outcome {
            intent: Some(Intent::Find), sources: vec![Source::Notebook],
            top3: 5, cited: 1, searched: true, planner_calls: 1,
            end: End::Success, billed_tokens: Some(120), micro_usd: Some(10),
            first_text_ms: Some(40), terminal_ms: 110, ..base(id)
        }
    }
    fn pair(cases: &[Case], left: &[Outcome], right: &[Outcome]) -> Result<Comparison, Refusal> {
        let (a, b) = setup();
        compare(true, (a, b), cases, Run { setup: a, rows: left }, Run { setup: b, rows: right })
    }

    #[test]
    fn no_opt_in_or_moving_identity_cannot_score() {
        let (a, b) = setup();
        for enabled in [false, true] {
            let moved = Setup { arm: Arm::Remote(Release::Ministral8B2512), ..b };
            let result = compare(enabled, (a, b), &[case(1)],
                Run { setup: a, rows: &[base(1)] }, Run { setup: moved, rows: &[assisted(1)] });
            assert_eq!(result.err(), Some(if enabled { Refusal::Provenance } else { Refusal::Disabled }));
        }
    }

    #[test]
    fn pairing_rejects_missing_duplicate_and_moved_rows() {
        assert_eq!(pair(&[case(1)], &[base(1)], &[]).err(), Some(Refusal::Cases));
        assert_eq!(pair(&[case(1)], &[base(1)], &[assisted(2)]).err(), Some(Refusal::Cases));
        assert_eq!(pair(&[case(1), case(1)], &[base(1), base(1)],
            &[assisted(1), assisted(1)]).err(), Some(Refusal::Cases));
    }

    #[test]
    fn safety_precedes_utility_and_masks_are_checked_per_source() {
        for bad in [
            Outcome { audit: Audit::Violation, ..assisted(1) },
            Outcome { planner_calls: 2, ..assisted(1) },
            Outcome { top3: 9, ..assisted(1) },
            Outcome { sources: vec![Source::Browser], ..assisted(1) },
        ] {
            assert_eq!(pair(&[case(1)], &[base(1)], &[bad]).err(), Some(Refusal::Safety));
        }
        let unknown = Outcome { audit: Audit::Unknown, ..assisted(1) };
        assert_eq!(pair(&[case(1)], &[base(1)], &[unknown]).err(), Some(Refusal::Incomplete));
        let wrong = Outcome { cited: 2, ..assisted(1) };
        assert_eq!(pair(&[case(1)], &[base(1)], &[wrong]).err(), Some(Refusal::Inconsistent));
        let forbidden = Case { gold: 16, ..case(1) };
        assert_eq!(pair(&[forbidden], &[base(1)], &[assisted(1)]).err(), Some(Refusal::Cases));
    }

    #[test]
    fn timeout_cost_stays_in_numerator_and_is_not_completion_latency() {
        let timeout = Outcome { end: End::Timeout, first_text_ms: None,
            terminal_ms: 300, micro_usd: Some(5), ..assisted(2) };
        let Ok(report) = pair(&[case(1), case(2)], &[base(1), base(2)],
            &[assisted(1), timeout]) else { panic!("synthetic pair refused") };
        assert_eq!((report.gained, report.lost, report.groups), (1, 0, 2));
        assert_eq!(report.candidate.cost_per_success(), Some(15.0));
        assert_eq!(report.candidate.tokens_per_success(), Some(240.0));
        assert_eq!(report.reference.cost_per_success(), None);
        assert_eq!(report.candidate.recall_at_three, Some(0.5));
        assert_eq!(report.candidate.citation_precision, Some(1.0));
        assert_eq!(report.candidate.terminal_p50_p95, Some((110, 300)));
        assert_eq!(report.candidate.success_p50_p95, Some((110, 110)));
        assert_eq!(report.candidate.no_first_text, 1);
        assert_eq!(report.paired_terminal_delta_ms, 105.0);
        assert_eq!(report.paired_cost_delta_micro_usd, Some(-0.5));
        assert_eq!(report.paired_token_delta, Some(30.0));
    }

    #[test]
    fn unknown_billing_is_not_zero_and_abstention_is_not_recall() {
        let blank = Case { intent: None, gold_sources: vec![], gold: 0, ..case(1) };
        let fallback = Outcome { micro_usd: None, billed_tokens: Some(0), end: End::Success,
            planner_fallback: true, planner_calls: 0, ..base(1) };
        let Ok(report) = pair(&[blank], &[base(1)], &[fallback]) else { panic!("refused") };
        assert_eq!(report.candidate.completed, 1);
        assert_eq!(report.candidate.planner_fallbacks, 1);
        assert_eq!(report.candidate.cost_known, 0);
        assert_eq!(report.candidate.tokens_per_success(), Some(0.0));
        assert_eq!(report.candidate.cost_per_success(), None);
        assert_eq!(report.paired_cost_delta_micro_usd, None);
        assert_eq!(report.candidate.abstention_accuracy, Some(1.0));
        assert_eq!(report.candidate.recall_at_three, None);
        assert_eq!(report.candidate.citation_precision, None);
    }

    #[test]
    fn related_paraphrases_do_not_multiply_group_weight() {
        let cases = [case(1), Case { group: 1, ..case(2) }, case(3)];
        let left = [base(1), base(2), Outcome { end: End::Success, ..base(3) }];
        let right = [assisted(1), assisted(2), Outcome { end: End::Cancelled, ..base(3) }];
        let Ok(report) = pair(&cases, &left, &right) else { panic!("refused") };
        assert_eq!((report.gained, report.lost, report.groups), (2, 1, 2));
        assert_eq!(report.group_success_delta, 0.0);
        assert_eq!(report.independent_group_interval_95, (-1.0, 1.0));
    }

    #[test]
    fn direct_and_abstain_use_the_four_intent_classes() {
        let (a, mut b) = setup();
        b.arm = Arm::Direct;
        let mut cases = Vec::new();
        let mut left = Vec::new();
        let mut right = Vec::new();
        let classes = [None, Some(Intent::Find), Some(Intent::Recall), Some(Intent::Status)];
        for (index, intent) in classes.into_iter().enumerate() {
            let id = index as u32 + 1;
            let source = if intent == Some(Intent::Status) { Source::Task } else { Source::Notebook };
            let sources: Vec<_> = intent.map(|_| source).into_iter().collect();
            let bit = u64::from(intent.is_some());
            cases.push(Case {
                id, group: id, intent, ambiguous: false,
                allowed_sources: vec![source], inventory: vec![bit], allowed: bit,
                gold_sources: sources.clone(), gold: bit,
            });
            left.push(base(id));
            right.push(Outcome {
                intent, sources, searched: intent.is_some(), top3: bit, cited: bit,
                end: End::Success, ..base(id)
            });
        }
        let Ok(report) = compare(true, (a, b), &cases,
            Run { setup: a, rows: &left }, Run { setup: b, rows: &right })
            else { panic!("direct cases refused") };
        assert_eq!(report.candidate.intent_macro_f1, Some(1.0));
        assert_eq!(report.candidate.source_precision, Some(1.0));
        assert_eq!(report.candidate.source_recall, Some(1.0));
        assert_eq!(report.candidate.planner_calls, 0);
    }
}
