use super::{
    route::RouteStamps,
    tariff::{ReviewedTariff, Terms},
};
use harw_types::TokenUsage;

fn stamps() -> RouteStamps {
    RouteStamps {
        account: [1; 32],
        route: [2; 32],
        model: [3; 32],
        resolution: [4; 32],
    }
}
fn terms() -> Terms {
    Terms {
        stamps: stamps(),
        source: [5; 32],
        revision: 1,
        valid_from: 1,
        valid_until: 100,
        input_per_mtok_micros: 2_000_000,
        output_per_mtok_micros: 5_000_000,
        cache_read_per_mtok_micros: Some(500_000),
        cache_write_per_mtok_micros: Some(3_000_000),
        reasoning_in_output: true,
    }
}

#[test]
fn exact_review_and_fixed_point_usage_with_cache_and_reasoning() {
    let t = terms();
    let digest = t.commitment().unwrap();
    let tariff = ReviewedTariff::open(t, digest).unwrap();
    let a = TokenUsage {
        input_tokens: 10,
        output_tokens: 4,
        cached_tokens: Some(3),
        cache_write_tokens: Some(2),
        reasoning_tokens: Some(2),
        ..TokenUsage::default()
    };
    let b = TokenUsage {
        input_tokens: 5,
        cache_separate: true,
        ..a.clone()
    };
    // 5*2 + 3*.5 + 2*3 + 4*5 = 37.5 micro-USD; explicit per-call ceil.
    assert_eq!(tariff.charge(stamps(), 2, &a), Some(38));
    assert_eq!(tariff.charge(stamps(), 2, &b), Some(38));
    assert!(tariff.check(stamps(), 2, 50, 10, 50).is_ok());
    assert!(tariff.check(stamps(), 2, 50, 10, 49).is_err());
    assert!(tariff.check(stamps(), 2, 100, 10, 50).is_err());
    assert_eq!(tariff.charge(stamps(), 100, &a), None);
    let changed = Terms {
        output_per_mtok_micros: 1,
        ..terms()
    };
    assert!(ReviewedTariff::open(changed, digest).is_err());
    assert_eq!(
        tariff.charge(
            RouteStamps {
                account: [9; 32],
                ..stamps()
            },
            2,
            &a
        ),
        None
    );
}

#[test]
fn rejects_unpriced_inconsistent_and_overflowing_usage_not_zero() {
    let t = Terms {
        cache_read_per_mtok_micros: None,
        reasoning_in_output: false,
        ..terms()
    };
    let tariff = ReviewedTariff::open(t, t.commitment().unwrap()).unwrap();
    let u = TokenUsage {
        input_tokens: 3,
        output_tokens: 2,
        ..TokenUsage::default()
    };
    assert_eq!(tariff.charge(stamps(), 2, &u), Some(16));
    assert_eq!(
        tariff.charge(
            stamps(),
            2,
            &TokenUsage {
                cached_tokens: Some(1),
                ..u.clone()
            }
        ),
        None
    );
    assert_eq!(
        tariff.charge(
            stamps(),
            2,
            &TokenUsage {
                cache_write_tokens: Some(4),
                ..u.clone()
            }
        ),
        None
    );
    assert_eq!(
        tariff.charge(
            stamps(),
            2,
            &TokenUsage {
                reasoning_tokens: Some(1),
                ..u.clone()
            }
        ),
        None
    );
    assert_eq!(
        tariff.charge(
            stamps(),
            2,
            &TokenUsage {
                input_tokens: u64::MAX,
                cache_separate: true,
                cache_write_tokens: Some(1),
                ..u.clone()
            }
        ),
        None
    );
    let zero = Terms {
        input_per_mtok_micros: 0,
        output_per_mtok_micros: 0,
        cache_read_per_mtok_micros: Some(0),
        cache_write_per_mtok_micros: Some(0),
        ..terms()
    };
    assert_eq!(
        ReviewedTariff::open(zero, zero.commitment().unwrap())
            .unwrap()
            .charge(stamps(), 2, &u),
        Some(0)
    );
    assert!(
        Terms {
            source: [0; 32],
            ..terms()
        }
        .commitment()
        .is_err()
    );
}

#[test]
fn owner_review_allocation_binds_the_exact_tariff_and_incarnation() {
    use super::tariff::Allocation;
    use crate::execution::owner::Domain;
    let t = terms();
    let tariff = ReviewedTariff::open(t, t.commitment().unwrap()).unwrap();
    let domain = Domain {
        owner: 7,
        incarnation: [9; 32],
        generation: 1,
    };
    let allocation = Allocation {
        account: t.stamps.account,
        route: t.stamps.route,
        model: t.stamps.model,
        tariff: tariff.commitment(),
    };
    let approved = allocation.commitment(domain, [8; 32]).unwrap();
    for different in [
        Allocation {
            tariff: [99; 32],
            ..allocation
        },
        Allocation {
            model: [99; 32],
            ..allocation
        },
    ] {
        assert_ne!(approved, different.commitment(domain, [8; 32]).unwrap());
    }
    assert_ne!(
        approved,
        allocation
            .commitment(
                Domain {
                    generation: 2,
                    ..domain
                },
                [8; 32]
            )
            .unwrap()
    );
    assert!(
        Allocation {
            tariff: [0; 32],
            ..allocation
        }
        .commitment(domain, [8; 32])
        .is_err()
    );
}
