use super::{lighter_vwap::verify, *};
use rust_decimal::Decimal;

fn fixture(side: Side) -> (Snapshot, OrderRequest, Fill, Fill) {
    let s = Snapshot::new(InventoryConfig::default()).unwrap();
    let r = OrderRequest {
        id: "synthetic-v2-first".into(), venue: Venue::Lighter, side, units: 90,
        // The effective exchange price is 1,492.20 for either side.
        limit: Decimal::new(1_492_200_000 + side.sign() * 9_401, 6),
        arrival_mid: None, reduce_only: true, created_ms: 10_000,
        expires_ms: 15_000, signed_expires_ms: Some(609_000),
    };
    let fill = |id: &str, units, deviation: i64| Fill {
        id: id.into(), order_id: r.id.clone(), venue: r.venue, side, units,
        price: Decimal::new(149_220 + side.sign() * deviation, 2),
        fee: Decimal::ZERO, time_ms: 10_001,
    };
    let first = fill("better", 50, -15);
    let second = fill("worse", 20, 37);
    (s, r, first, second)
}

#[test]
fn market_ioc_uses_filled_weight_even_when_display_rounding_hides_a_breach() {
    for side in [Side::Buy, Side::Sell] {
        let (s, r, a, mut b) = fixture(side);
        verify(&s, &r, &[]).unwrap();
        verify(&s, &r, &[b.clone(), a.clone()]).unwrap();
        // One tick worse leaves a weighted price that still displays as 1492.20.
        b.price += Decimal::new(side.sign(), 2);
        assert!(verify(&s, &r, &[a, b]).is_err());
    }
}

#[test]
fn replay_counts_each_trade_once_and_does_not_pool_another_order() {
    let (mut s, r, a, b) = fixture(Side::Buy);
    s.record_fill(&a, None).unwrap();
    let mut s: Snapshot = serde_json::from_slice(&serde_json::to_vec(&s).unwrap()).unwrap();
    verify(&s, &r, std::slice::from_ref(&b)).unwrap();
    verify(&s, &r, &[a.clone(), b.clone(), b.clone()]).unwrap();
    let mut worse = b.clone();
    worse.price += Decimal::new(1, 2);
    assert!(verify(&s, &r, &[a.clone(), worse]).is_err());
    let mut repair = r.clone();
    repair.id = "synthetic-v2-align-close-1".into();
    let repair_fill = Fill {order_id: repair.id.clone(), ..b.clone()};
    assert!(verify(&s, &repair, &[repair_fill]).is_err());
    s.record_fill(&b, None).unwrap();
    verify(&s, &r, &[]).unwrap();
    s.fills.get_mut("Lighter:worse").unwrap().price += Decimal::ONE;
    assert!(verify(&s, &r, &[]).is_err());
}

#[test]
fn no_price_improvement_can_hide_invalid_trade_or_overfill() {
    let (s, r, a, b) = fixture(Side::Buy);
    for bad in [
        Fill {id: a.id.clone(), ..b.clone()},
        Fill {id: String::new(), ..b.clone()},
        Fill {order_id: "elsewhere".into(), ..b.clone()},
        Fill {side: Side::Sell, ..b.clone()},
        Fill {venue: Venue::Entropy, ..b.clone()},
        Fill {units: 0, ..b.clone()},
        Fill {units: 41, price: Decimal::ONE, ..b.clone()},
        Fill {price: Decimal::ZERO, ..b.clone()},
        Fill {price: Decimal::MAX, ..b},
    ] {
        assert!(verify(&s, &r, &[a.clone(), bad]).is_err());
    }
}
