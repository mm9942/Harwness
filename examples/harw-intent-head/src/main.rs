//! Explicit local replay utility; does not execute an action from a classification.
use harw_intent_head::Head;
use serde::Deserialize;
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Fixture {
    artifact_sha256: [u8; 32],
    revision: String,
    rows: Vec<Row>,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Row {
    vector: Vec<f32>,
    label: String,
    confidence: f64,
    admitted: bool,
}
fn main() {
    let args: Vec<_> = std::env::args().collect();
    assert_eq!(
        args.len(),
        3,
        "usage: harw-intent-head <approved-head.json> <synthetic-fixture.json>"
    );
    let raw = std::fs::read(&args[1]).expect("artifact");
    let fixture: Fixture =
        serde_json::from_slice(&std::fs::read(&args[2]).expect("fixture")).expect("fixture wire");
    let head = Head::load_experiment(&raw, fixture.artifact_sha256, true).expect("valid artifact");
    assert!(!fixture.rows.is_empty());
    for row in &fixture.rows {
        let p = head
            .predict(&row.vector, &fixture.revision)
            .expect("valid inference");
        assert_eq!(format!("{:?}", p.intent).to_lowercase(), row.label);
        assert!((p.confidence - row.confidence).abs() < 2e-5);
        assert_eq!(p.admitted, row.admitted);
    }
    println!(
        "{} real E5 embedding rows match Python head scoring and abstention",
        fixture.rows.len()
    );
}
