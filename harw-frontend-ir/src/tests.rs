use super::*;
const A: &str = r#"export default (<div><p><Text id="a">Grüße</Text><strong><Text id="b">Grüße</Text></strong></p></div>);"#;
fn reject(src: &str, syntax: Syntax, kind: Kind) {
    assert_eq!(compile(src, syntax).err().map(|d| d.kind), Some(kind));
}
#[test]
fn utf8_spans_and_duplicate_words() {
    let p = compile(A, Syntax::Jsx).unwrap();
    let s = p.slots()[1].source;
    assert_eq!(&A[s.start..s.end], "Grüße");
    assert_ne!(s, p.slots()[0].source);
    assert_eq!(p.original().html(), "<div><p>Grüße<strong>Grüße</strong></p></div>");
}
#[test]
fn typed_suffix_is_opt_in() {
    let ts = A.replace(");", ") satisfies JSX.Element;");
    reject(&ts, Syntax::Jsx, Kind::Syntax);
    assert!(compile(&ts, Syntax::Tsx).is_ok());
    reject(&(ts + "x()"), Syntax::Tsx, Kind::Syntax);
}
#[test]
fn no_evaluation_or_entities() {
    for s in ["{x()}", "{/*x*/}", "&lt;", "<script>x</script>", ">"] {
        reject(&A.replace("Grüße", s), Syntax::Jsx, Kind::Syntax);
    }
    reject(&A.replace("<p>", "<p onClick={f}>"), Syntax::Jsx, Kind::Syntax);
}
#[test]
fn identity_and_nesting() {
    reject(&A.replace("\"b\"", "\"a\""), Syntax::Jsx, Kind::Duplicate);
    reject(&A.replace("strong", "div"), Syntax::Jsx, Kind::Nesting);
    reject(&A.replace("</p>", "</span>"), Syntax::Jsx, Kind::Syntax);
}
#[test]
fn coverage_is_atomic_and_original_survives() {
    let p = compile(A, Syntax::Jsx).unwrap();
    let original = p.original().html();
    assert!(p.project(&p, &[("a", "x")]).is_err());
    assert!(p.project(&p, &[("b", "y"), ("a", "x")]).is_err());
    assert!(p.project(&p, &[("a", "x"), ("b", "\u{202e}")]).is_err());
    assert_eq!(p.original().html(), original);
}
#[test]
fn output_is_literal_in_both_targets() {
    let p = compile(A, Syntax::Jsx).unwrap();
    let v = p.project(&p, &[("a", "<script>&"), ("b", "\"\\")]).unwrap();
    assert_eq!(v.html(), "<div><p>&lt;script&gt;&amp;<strong>\"\\</strong></p></div>");
    assert!(v.react_data().contains(r#"["t","\u003cscript\u003e\u0026"]"#));
    assert!(v.react_data().contains(r#"["t","\"\\"]"#));
}
#[test]
fn bounded_parse_and_values() {
    let deep = format!("export default ({}{}{});", "<div>".repeat(32),
        "<Text id=\"a\">x</Text>", "</div>".repeat(32));
    reject(&deep, Syntax::Jsx, Kind::Limit);
    reject(&"x".repeat(32769), Syntax::Jsx, Kind::Limit);
    reject(&A.replace("Grüße", &"ä".repeat(2049)), Syntax::Jsx, Kind::Value);
}
#[test]
fn same_text_new_instance_is_stale() {
    let old = compile(A, Syntax::Jsx).unwrap();
    let now = compile(A, Syntax::Jsx).unwrap();
    let err = now.project(&old, &[("a", "x"), ("b", "y")]).err().unwrap();
    assert_eq!(err.kind, Kind::Stale);
}
#[test]
fn only_dirty_consumers_and_deterministic_order() {
    use bundle::{dirty, Unit};
    let graph = [Unit { id: 2, inputs: &[1] }, Unit { id: 1, inputs: &[] },
        Unit { id: 3, inputs: &[] }];
    assert_eq!(dirty(&graph, &[1]), Ok(vec![1, 2]));
    assert_eq!(dirty(&graph, &[3]), Ok(vec![3]));
    assert!(dirty(&[Unit { id: 1, inputs: &[1] }], &[1]).is_err());
    assert!(dirty(&graph, &[4]).is_err());
}
#[test]
fn bundle_changes_with_target_or_policy() {
    use bundle::{pack, Target};
    let p = compile(A, Syntax::Tsx).unwrap();
    let html = pack(&p, Target::Html, [1; 32], [2; 32]);
    assert_eq!(html, pack(&p, Target::Html, [1; 32], [2; 32]));
    assert_ne!(html, pack(&p, Target::ReactData, [1; 32], [2; 32]));
    assert_ne!(html, pack(&p, Target::Html, [1; 32], [3; 32]));
}
#[test]
fn diagnostic_covers_multibyte_key() {
    let bad = A.replace("\"a\"", "\"漢\"");
    let at = compile(&bad, Syntax::Jsx).err().unwrap().at;
    assert_eq!(&bad[at.start..at.end], "漢");
}
#[test]
fn external_react_json_requires_exact_envelope() {
    use bundle::{pack, payload, Target};
    let p = compile(A, Syntax::Jsx).unwrap();
    let mut b = pack(&p, Target::ReactData, [3; 32], [4; 32]);
    let read = |x: &[u8]| payload(x, Target::ReactData, &[3; 32], &[4; 32]).is_some();
    let data = p.original().react_data();
    assert_eq!(payload(&b, Target::ReactData, &[3; 32], &[4; 32]), Some(data.as_bytes()));
    assert!(payload(&b, Target::Html, &[3; 32], &[4; 32]).is_none());
    assert!(!read(&b[..b.len() - 1]));
    b.push(0);
    assert!(!read(&b));
}
