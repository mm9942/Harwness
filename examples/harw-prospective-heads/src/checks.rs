use crate::{
    Asr, Eligible, Registry, Tool, evaluator::evaluate, fixture::*, recipe::choose_threshold,
};
use std::collections::BTreeSet;

#[test]
fn empty_gate_has_undefined_precision() {
    assert_eq!(Asr::default(), Asr::Api);
    let disabled = Registry::default();
    assert!(
        disabled
            .profiles()
            .iter()
            .all(|p| p.threshold_per_mille.is_none())
    );
    let report = evaluate(&disabled);
    for counts in [report.intent, report.tool, report.correction] {
        assert!(counts.total > 0);
        assert_eq!(counts.precision(), None);
        assert_eq!(counts.coverage(), Some(0.0));
    }
}

#[test]
fn calibration_needs_support_and_rejects_conflicting_scores() {
    assert_eq!(choose_threshold(&[(900, true); 3]), None);
    let mut dev = vec![(900, true); 4];
    dev.push((725, false));
    assert_eq!(choose_threshold(&dev), Some(750));
    dev.push((900, false));
    assert_eq!(choose_threshold(&dev), None);
}

#[test]
fn denied_tool_does_not_fall_back_to_a_competitor() {
    let r = Registry::synthetic();
    let all = Eligible {
        open: true,
        find: true,
    };
    let read = "lies bitte den bauplan";
    assert_eq!(r.tool(read, all), Some(Tool::Open));
    assert_eq!(
        r.tool(
            read,
            Eligible {
                open: false,
                find: true
            }
        ),
        None
    );
    assert_eq!(r.tool(read, Eligible::default()), None);
    for input in [
        "",
        "lies und suche",
        "zitiere lies bitte den bauplan",
        "lies bitte den bauplan suche",
        "suche bitte nicht nach den ufermessungen",
        "erkläre bitte den begriff traglast",
        "lies\nbitte den bauplan",
    ] {
        assert_eq!(r.tool(input, all), None);
    }
    for span in ["HarwBrowse", "Harwness", "bitte harw browse öffnen", ""] {
        assert_eq!(r.correction(span), None);
    }
}

#[test]
fn fixture_is_disjoint_and_report_counts_only_probe() {
    let mut seen = BTreeSet::new();
    for row in NOTES {
        assert!(seen.insert(row.text.to_lowercase()));
    }
    for &(_, span, _) in AUDIO {
        assert!(seen.insert(span.replace(' ', "").to_lowercase()));
    }
    let registry = Registry::synthetic();
    let report = evaluate(&registry);
    assert_eq!((report.intent.total, report.intent.negatives), (12, 3));
    assert_eq!((report.tool.total, report.tool.negatives), (12, 6));
    assert_eq!(
        (report.correction.total, report.correction.negatives),
        (8, 4)
    );
    println!("{:?} {report:?}", registry.profiles());
}
