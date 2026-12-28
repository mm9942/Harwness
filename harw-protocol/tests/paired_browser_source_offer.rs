use harw_protocol::app_adapter::page::offer::{BrowserSourceOffer, MAX_OFFER_BYTES};

#[test]
fn offer_freezes_literal_order_locale_and_revision() {
    let offer = BrowserSourceOffer::capture(19, 7, "de-DE", [(9, "Café"), (2, "命令")]).unwrap();
    let encoded = offer.encode().unwrap();
    let commitment = offer.commitment();
    let received = BrowserSourceOffer::decode(&encoded, commitment).unwrap();
    assert_eq!(received.target_locale(), "de-DE");
    assert_eq!(received.document(), 19);
    assert_eq!(received.revision(), 7);
    assert!(received.matches_source(19, 7, [(9, "Café"), (2, "命令")]));
    assert!(!received.matches_source(19, 8, [(9, "Café"), (2, "命令")]));
    assert!(!received.matches_source(19, 7, [(2, "命令"), (9, "Café")]));
    assert!(!received.matches_source(19, 7, [(9, "Cafe"), (2, "命令")]));
    assert_ne!(
        BrowserSourceOffer::capture(19, 7, "en", [(9, "Café"), (2, "命令")])
            .unwrap()
            .commitment(),
        commitment
    );
}

#[test]
fn offer_never_accepts_route_authority_or_unbounded_payload() {
    let offer = BrowserSourceOffer::capture(19, 7, "de", [(9, "Café")]).unwrap();
    let encoded = offer.encode().unwrap();
    assert!(BrowserSourceOffer::decode(&encoded, [0; 32]).is_none());
    let mut json: serde_json::Value = serde_json::from_slice(&encoded).unwrap();
    for field in [
        "url",
        "route",
        "job",
        "approval",
        "recipient",
        "source_locale",
        "tools",
    ] {
        json[field] = serde_json::json!("untrusted");
        assert!(
            BrowserSourceOffer::decode(&serde_json::to_vec(&json).unwrap(), offer.commitment())
                .is_none()
        );
        json.as_object_mut().unwrap().remove(field);
    }
    json["slots"][0]["text"] = serde_json::json!("altered");
    assert!(
        BrowserSourceOffer::decode(&serde_json::to_vec(&json).unwrap(), offer.commitment())
            .is_none()
    );
    assert!(
        BrowserSourceOffer::decode(&vec![b' '; MAX_OFFER_BYTES + 1], offer.commitment()).is_none()
    );
    assert!(BrowserSourceOffer::capture(19, 7, "und", [(9, "Café")]).is_none());
    assert!(BrowserSourceOffer::capture(19, 7, "de", [(9, "Café"), (9, "other")]).is_none());
    assert!(BrowserSourceOffer::capture(19, 7, "de", [(9, "\0")]).is_none());
    let huge = "\\".repeat(4096);
    assert!(
        BrowserSourceOffer::capture(19, 7, "de", [(9, huge.as_str()), (2, huge.as_str())])
            .is_none()
    );
}
