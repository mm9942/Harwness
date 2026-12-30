//! Fixed upcoming probe, evaluated after the development thresholds freeze.
use crate::fixture::{AUDIO, NOTES, Split};
use crate::{Eligible, Registry};

#[derive(Debug, Default, Eq, PartialEq)]
pub struct Counts {
    pub total: usize,
    pub proposed: usize,
    pub correct_proposals: usize,
    pub negatives: usize,
    pub false_proposals: usize,
}

impl Counts {
    fn observe<T: Eq>(&mut self, expected: Option<T>, actual: Option<T>) {
        self.total += 1;
        self.proposed += usize::from(actual.is_some());
        self.correct_proposals += usize::from(actual.is_some() && expected == actual);
        self.negatives += usize::from(expected.is_none());
        self.false_proposals += usize::from(expected.is_none() && actual.is_some());
    }

    pub fn precision(&self) -> Option<f64> {
        (self.proposed > 0).then(|| self.correct_proposals as f64 / self.proposed as f64)
    }

    pub fn coverage(&self) -> Option<f64> {
        (self.total > 0).then(|| self.proposed as f64 / self.total as f64)
    }
}

#[derive(Debug, Default, Eq, PartialEq)]
pub struct Report {
    pub intent: Counts,
    pub tool: Counts,
    pub correction: Counts,
}

/// Count each probe once per applicable task. The tool result includes intent gating.
/// No examples, spans, or raw predictions leave the evaluator.
pub fn evaluate(registry: &Registry) -> Report {
    let mut report = Report::default();
    let eligible = Eligible {
        open: true,
        find: true,
    };
    for row in NOTES.iter().filter(|row| row.split == Split::Probe) {
        report.intent.observe(row.intent, registry.intent(row.text));
        report
            .tool
            .observe(row.tool, registry.tool(row.text, eligible));
    }
    for &(split, span, expected) in AUDIO {
        if split == Split::Probe {
            report
                .correction
                .observe(expected, registry.correction(span));
        }
    }
    report
}
