use harw_intent_head::*;
use serde_json::json;
use sha2::{Digest, Sha256};
const REV: &str = "614241f622f53c4eeff9890bdc4f31cfecc418b3";
fn fixture() -> serde_json::Value {
    json!({"schema":"harwness.specialist.intent.e5-head/v1","profile":{"repo":"intfloat/multilingual-e5-small","revision":REV,"license":"mit","width":384,"prefix":"query: ","pool":"attention-mask mean then L2 normalization","max_tokens":512},"labels":["answer","edit","read","search"],"weight":vec![vec![0.0;384];4],"bias":[0.0,0.0,5.0,0.0],"confidence_threshold":0.9,"enabled":false,"advisory_only":true})
}
fn load(v: serde_json::Value, enabled: bool) -> Result<Head, Error> {
    let b = serde_json::to_vec(&v).unwrap();
    Head::load_experiment(&b, Sha256::digest(&b).into(), enabled)
}
#[test]
fn disabled_and_wrong_hash() {
    assert!(matches!(load(fixture(), false), Err(Error::Disabled)));
    assert!(matches!(
        Head::load_experiment(&serde_json::to_vec(&fixture()).unwrap(), [7; 32], true),
        Err(Error::Artifact)
    ));
}
#[test]
fn exact_profile_and_dim() {
    let mut f = fixture();
    f["profile"]["revision"] = json!("other");
    assert!(matches!(load(f, true), Err(Error::Profile)));
    let mut f = fixture();
    f["weight"][0] = json!([0]);
    assert!(matches!(load(f, true), Err(Error::Artifact)));
}
#[test]
fn score_abstention_and_bad_vector() {
    let mut vec = vec![0.0; 384];
    vec[0] = 1.0;
    let h = load(fixture(), true).unwrap();
    let p = h.predict(&vec, REV).unwrap();
    assert_eq!(p.intent, Intent::Read);
    assert!(p.admitted);
    assert!(h.predict(&vec, "other").is_err());
    assert!(h.predict(&[0.0; 384], REV).is_err());
    let mut f = fixture();
    f["bias"] = json!([0, 0, 0, 0]);
    assert!(!load(f, true).unwrap().predict(&vec, REV).unwrap().admitted);
}
