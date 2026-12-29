use super::*;
use crate::openai_inventory::{
    profit_decay_tests::{accounts, books, seed},
    time_quota_tests::finish,
};

const NOW: u64 = 20 * 86_400_000;

fn fixture(reverse: bool) -> Snapshot {
    let mut s = seed(MarketPair::Openai, 1, reverse, 60_000);
    s.config.moving_spread = true;
    s.config.close_slice_notional = 150.into();
    s.group_stops.insert(s.lots[0].id.clone(), false);
    s
}

fn tick(s: &mut Snapshot, spread: &str, ms: u64) -> Option<Operation> {
    let now = NOW + ms;
    evaluate(s, &books(s, spread, now), &accounts(s, now), now).unwrap()
}

#[test]
fn exact_ten_includes_both_fees_and_settled_funding_and_survives_restart() {
    for reverse in [false, true] {
        // 0.1 * (50 - 149) = -9.90, less 0.01 entry, 0.01 exit and 0.08 funding.
        let mut s = fixture(reverse);
        s.fills.values_mut().next().unwrap().fee = Decimal::new(1, 2);
        s.lots[0].entry_net_spread = Some(Decimal::new(499, 1));
        if reverse {
            s.config.fee_lighter = Decimal::new(1, 3);
        } else {
            s.config.fee_entropy = Decimal::new(1, 3);
        }
        accounting::record_funding(
            &mut s,
            Funding {
                id: "cost".into(),
                venue: Venue::Entropy,
                time_ms: NOW - 100,
                amount: Decimal::new(-8, 2),
            },
        )
        .unwrap();
        assert!(tick(&mut s, "148.99", 0).is_none());
        let op = tick(&mut s, "149", 1000).unwrap();
        assert!(owns(&s, &op));
        assert_eq!(op.requested_units, 1000);
        s.pending = Some(op);
        let mut s: Snapshot = serde_json::from_slice(&serde_json::to_vec(&s).unwrap()).unwrap();
        let b = books(&s, "100", NOW + 1100);
        assert!(!refresh_unsent_close_batch(&mut s, &b, NOW + 1100).unwrap());
        assert!(normal_exit_eligible(&s, &b, NOW + 1100).unwrap());
        let mut stale = b.clone();
        stale[0].connected = false;
        assert!(!normal_exit_eligible(&s, &stale, NOW + 1100).unwrap_or(false));
        s.pending.as_mut().unwrap().close_allocations[0].lot_id = "other".into();
        assert!(!normal_exit_eligible(&s, &b, NOW + 1100).unwrap_or(false));
    }
}

#[test]
fn migrated_lots_do_not_inherit_the_new_stop_and_missing_funding_never_implies_a_loss() {
    let mut s = fixture(false);
    let mut json = serde_json::to_value(&s).unwrap();
    json.as_object_mut().unwrap().remove("group_stops");
    let mut old: Snapshot = serde_json::from_value(json).unwrap();
    assert!(tick(&mut old, "190", 0).is_none());
    assert!(!active(&old));
    s.funding_synced_ms = NOW - 90_001;
    assert!(tick(&mut s, "190", 0).is_none());
    s.funding_synced_ms = NOW;
    s.funding_ids.insert("unknown".into());
    assert!(tick(&mut s, "190", 1000).is_none());
    assert!(!active(&s));
    s.funding_ids.clear();
    assert_eq!(tick(&mut s, "190", 2000).unwrap().action, Action::Close);
}

#[test]
fn zero_settlements_preserve_normal_exit_without_inventing_missing_stop_cash() {
    let mut s = fixture(false);
    s.fills.clear();
    let proof = accounting::ProfitFunding::new(&s);
    assert_eq!(proof.remaining(&s.lots[0]).unwrap(), Decimal::ZERO);
    assert!(proof.stop_cash.is_empty());
    assert!(tick(&mut s, "190", 0).is_none());
    assert!(!active(&s));
}

#[test]
fn prior_partial_reductions_count_toward_net_loss_and_only_the_remainder_is_reserved() {
    let mut s = fixture(false);
    // A normal exit realizes +0.60 on half. The remaining half breaches
    // -10 at 250 but the entire group still has a positive realized offset.
    s.config.moving_spread = false;
    let mut close = None;
    for t in [0, 1000] {
        close = tick(&mut s, "20", t);
    }
    let close = close.unwrap();
    assert_eq!(close.action, Action::Close);
    finish(&mut s, close, "38", 500);
    s.config.moving_spread = true;
    assert!(tick(&mut s, "250", 2000).is_none());
    let op = tick(&mut s, "263", 3000).unwrap();
    assert_eq!(op.requested_units, 500);
    finish(&mut s, op, "263", 500);
    assert!(s.group_stops.is_empty());
}

#[test]
fn thin_book_retries_only_protected_units_and_never_borrows_from_other_lots() {
    let mut s = fixture(false);
    let mut b = books(&s, "160", NOW);
    for book in &mut b {
        book.bids[0].price += Decimal::from(1200);
        book.asks[0].price += Decimal::from(1200);
    }
    b[0].asks[0].units = 500;
    let a = accounts(&s, NOW);
    let op = evaluate(&mut s, &b, &a, NOW).unwrap().unwrap();
    assert_eq!(op.requested_units, 500);
    finish(&mut s, op, "160", 500);
    assert!(active(&s));
    let op = tick(&mut s, "100", 1000).unwrap();
    assert_eq!((op.requested_units, op.action), (500, Action::Close));
    finish(&mut s, op, "100", 500);
    assert!(s.group_stops.is_empty());
    assert!(!active(&s));
}
