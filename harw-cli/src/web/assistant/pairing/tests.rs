use super::*;

fn fixture() -> State {
    State {
        version: 1,
        binding: Binding {
            alias: "test".into(),
            context: None,
            origin: "https://ui.example".into(),
            enrollment: "fixture".into(),
            generation: "one".into(),
        },
        activated: None,
        challenge: Some(Challenge {
            issued: 100,
            hash: digest("login"),
            review: None,
        }),
        reviews: Vec::new(),
        pending: Vec::new(),
    }
}

#[test]
fn login_and_effect_codes_are_disjoint_single_use_and_expire() {
    let mut row = fixture();
    assert!(row.consume("login", Some("change"), 101).is_err());
    assert!(row.consume("login", None, 100 + TTL).is_err());
    assert!(row.consume("login", None, 99).is_err());
    assert!(row.consume("wrong", None, 101).is_err());
    assert!(row.consume("login", None, 101).is_ok());
    assert!(row.consume("login", None, 101).is_err());
    row.reviews.push(Review {
        id: "change".into(),
        summary: "review".into(),
    });
    row.challenge = Some(Challenge {
        issued: 102,
        hash: digest("confirm"),
        review: Some("change".into()),
    });
    assert!(row.consume("confirm", None, 103).is_err());
    assert!(row.consume("confirm", Some("other"), 103).is_err());
    assert!(row.consume("confirm", Some("change"), 103).is_ok());
    assert!(row.consume("confirm", Some("change"), 103).is_err());
    assert!(row.reviews.is_empty());
    assert!(!row.active(&row.binding, 101 + SESSION_SECONDS));
}

#[test]
fn replacement_invalidates_previous_cookie_binding_even_on_same_device() {
    let mut row = fixture();
    assert!(row.consume("login", None, 101).is_ok());
    let binding = row.binding.clone();
    assert!(row.active(&binding, 102));
    row.binding.generation = "two".into();
    assert!(!row.active(&binding, 102));
    row.binding = binding.clone();
    row.binding.enrollment = "another profile".into();
    assert!(!row.active(&binding, 102));
}
