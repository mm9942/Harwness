//! Synthetic contract fixtures. Pins stand for owner-resolved references.
use harw_frontend_ir::{Span, Syntax, Tag, bundle::{self, Target}};
use bundle::required::{Contract, Error, Identity, Obligation, Review, compile};

const SOURCE: &str = r#"export default (<p><Text id="title">Ö</Text><Text id="other">Ö</Text></p>);"#;
const HTML: &[u8] = "<p>ÖÖ</p>".as_bytes();
const ID: Identity = Identity {
    profile: [1; 32], scope: [2; 32], policy: [3; 32], source_digest: [4; 32],
    source_revision: 5, generated_revision: 9, syntax: Syntax::Jsx, target: Target::Html,
};
const CHECKS: [Obligation<'static>; 2] = [
    Obligation { slot_key: "title", value_span: Span { start: 36, end: 38 },
        parent: Tag::Paragraph, case_ref: [5; 32] },
    Obligation { slot_key: "other", value_span: Span { start: 62, end: 64 },
        parent: Tag::Paragraph, case_ref: [6; 32] },
];

fn contract() -> Contract<'static> {
    Contract { identity: ID, obligations: &CHECKS }
}
fn review() -> Review<'static> {
    Review { contract: contract(), original: SOURCE, expected_payload: HTML }
}

#[test]
fn missing_or_incomplete_declarations_stop_output() {
    assert_eq!(compile(SOURCE, None, &review()).err(), Some(Error::MissingContract));
    for checks in [&CHECKS[..0], &CHECKS[..1]] {
        let declared = Contract { obligations: checks, ..contract() };
        assert_eq!(compile(SOURCE, Some(&declared), &review()).err(), Some(Error::Obligations));
    }
}

#[test]
fn every_identity_field_is_pinned() {
    for identity in [
        Identity { source_revision: 6, ..ID },
        Identity { generated_revision: 10, ..ID },
        Identity { target: Target::ReactData, ..ID },
        Identity { syntax: Syntax::Tsx, ..ID },
        Identity { source_digest: [7; 32], ..ID },
        Identity { scope: [7; 32], ..ID },
        Identity { policy: [7; 32], ..ID },
        Identity { profile: [7; 32], ..ID },
    ] {
        let declared = Contract { identity, ..contract() };
        assert_eq!(compile(SOURCE, Some(&declared), &review()).err(), Some(Error::Identity));
    }
}

#[test]
fn valid_looking_reference_cannot_replace_a_reviewed_case() {
    let mut checks = CHECKS;
    checks[0].case_ref = [9; 32];
    let declared = Contract { identity: ID, obligations: &checks };
    assert_eq!(compile(SOURCE, Some(&declared), &review()).err(), Some(Error::Obligations));
}

#[test]
fn agreement_cannot_make_a_bad_binding_valid() {
    for bad in [
        Obligation { case_ref: [0; 32], ..CHECKS[1] },
        Obligation { case_ref: CHECKS[0].case_ref, ..CHECKS[1] },
        Obligation { slot_key: "title", ..CHECKS[1] },
        Obligation { parent: Tag::Strong, ..CHECKS[1] },
        Obligation { value_span: CHECKS[0].value_span, ..CHECKS[1] },
        Obligation { value_span: Span { start: 62, end: 63 }, ..CHECKS[1] },
    ] {
        let checks = [CHECKS[0], bad];
        let reviewed = Review {
            contract: Contract { identity: ID, obligations: &checks },
            original: SOURCE, expected_payload: HTML,
        };
        assert_eq!(compile(SOURCE, Some(&reviewed.contract), &reviewed).err(),
                   Some(Error::Binding(1)));
    }
}

#[test]
fn source_and_generated_bytes_are_checked_independently() {
    let changed = SOURCE.replace("other", "renamed");
    assert_eq!(compile(&changed, Some(&contract()), &review()).err(), Some(Error::Source));
    let wrong = Review { expected_payload: b"<p>different</p>", ..review() };
    assert_eq!(compile(SOURCE, Some(&contract()), &wrong).err(), Some(Error::Output));
}

#[test]
fn required_and_legacy_envelopes_are_distinct() {
    let required = compile(SOURCE, Some(&contract()), &review()).unwrap();
    let plan = harw_frontend_ir::compile(SOURCE, ID.syntax).unwrap();
    let legacy = bundle::pack(&plan, ID.target, ID.source_digest, ID.policy);
    assert_eq!(bundle::payload(&legacy, ID.target, &ID.source_digest, &ID.policy), Some(HTML));
    assert!(bundle::payload(required.as_bytes(), ID.target, &ID.source_digest, &ID.policy).is_none());
    assert!(required.as_bytes().ends_with(&legacy));
    assert_eq!(required.as_bytes(), compile(SOURCE, Some(&contract()), &review()).unwrap().as_bytes());
}

#[test]
fn react_data_needs_its_own_golden_payload() {
    let id = Identity { target: Target::ReactData, profile: [8; 32], ..ID };
    let declared = Contract { identity: id, obligations: &CHECKS };
    let mut expected = Review {
        contract: Contract { identity: id, obligations: &CHECKS },
        original: SOURCE, expected_payload: HTML,
    };
    assert_eq!(compile(SOURCE, Some(&declared), &expected).err(), Some(Error::Output));
    expected.expected_payload = r#"[1,["o","p"],["t","Ö"],["t","Ö"],["c","p"]]"#.as_bytes();
    assert!(compile(SOURCE, Some(&declared), &expected).is_ok());
}

#[test]
fn no_zero_identity_even_with_matching_review() {
    for identity in [
        Identity { scope: [0; 32], ..ID },
        Identity { profile: [0; 32], ..ID },
        Identity { policy: [0; 32], ..ID },
        Identity { source_digest: [0; 32], ..ID },
        Identity { source_revision: 0, ..ID },
        Identity { generated_revision: 0, ..ID },
    ] {
        let reviewed = Review { contract: Contract { identity, obligations: &CHECKS }, ..review() };
        assert_eq!(compile(SOURCE, Some(&reviewed.contract), &reviewed).err(), Some(Error::Identity));
    }
}

#[test]
fn tsx_requires_exact_span_order_and_distinct_syntax_pin() {
    let source = SOURCE.replace(");", ") satisfies JSX.Element;");
    let id = Identity { syntax: Syntax::Tsx, ..ID };
    let expected = Review {
        contract: Contract { identity: id, obligations: &CHECKS },
        original: &source, expected_payload: HTML,
    };
    assert!(compile(&source, Some(&expected.contract), &expected).is_ok());
    let reversed = [CHECKS[1], CHECKS[0]];
    let wrong = Contract { identity: id, obligations: &reversed };
    assert_eq!(compile(&source, Some(&wrong), &expected).err(), Some(Error::Obligations));
    let jsx = Review { contract: contract(), original: &source, expected_payload: HTML };
    assert!(matches!(compile(&source, Some(&jsx.contract), &jsx), Err(Error::Template(_))));
}
