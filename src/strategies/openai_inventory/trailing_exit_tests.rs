use super::*;
use crate::openai_inventory::profit_decay_tests::{accounts, books, seed};

const NOW: u64 = 20 * 86_400_000;

fn fixture(reverse: bool, age: u64) -> Snapshot {
    let mut s = seed(MarketPair::Openai, 1, reverse, age);
    s.config.moving_spread = true;
    s.config.close_slice_notional = Decimal::from(150);
    s
}

fn quotes(s: &Snapshot, spread: &str, now: u64) -> [Book; 2] {
    let mut b = books(s, spread, now);
    for book in &mut b {
        book.bids[0].price += Decimal::from(1200);
        book.asks[0].price += Decimal::from(1200);
    }
    b
}

fn tick(s: &mut Snapshot, spread: &str, offset: u64) -> Option<Operation> {
    let now = NOW + offset * 1000;
    let b = quotes(s, spread, now);
    let a = accounts(s, now);
    evaluate(s, &b, &a, now).unwrap()
}

#[test]
fn breakeven_following_a_falling_market_requires_two_positive_observations_and_protected_recheck() {
    for reverse in [false, true] {
        let mut s = fixture(reverse, 60_000);
        s.config.execution_slippage_bps = Decimal::ONE;
        accounting::record_funding(&mut s, Funding {
            id: "expense".into(), venue: Venue::Entropy, amount: -Decimal::new(6, 1), time_ms: NOW - 1000,
        }).unwrap();
        // 0.6 U / 0.1 units = 6 U per unit. A 0.2 U edge cannot cover the two price guards.
        assert!(tick(&mut s, "43.8", 0).is_none());
        assert!(s.previous_group_exit.is_empty());
        assert!(tick(&mut s, "43.6", 1).is_none());
        assert!(s.previous_group_exit.contains_key("lot-a"));
        let r = accounting::AccountingCache::default().report(&s, &quotes(&s, "43.6", NOW+1000), NOW+1000);
        assert!(r.lots[0].breakeven_exit);
        assert_eq!(r.lots[0].take_profit_contraction, Some(Decimal::from(6)));
        assert_eq!(r.lots[0].exit_spread_ceiling, Some(Decimal::from(44)));
        assert_eq!(r.lots[0].trailing_rebound_spread, None);
        let op = tick(&mut s, "43.5", 2).unwrap();
        assert_eq!(op.action, Action::Close);
        assert_eq!(op.close_lot_id.as_deref(), Some("lot-a"));
        s.pending = Some(op);
        let b = quotes(&s, "43.4", NOW + 3000);
        assert!(!refresh_unsent_close_batch(&mut s, &b, NOW + 3000).unwrap());
        assert!(normal_exit_eligible(&s, &b, NOW + 3000).unwrap());
        accounting::record_funding(&mut s, Funding {
            id: "late".into(), venue: Venue::Entropy, amount: -Decimal::new(1, 1), time_ms: NOW + 2500,
        }).unwrap();
        assert!(!normal_exit_eligible(&s, &b, NOW + 3000).unwrap());
        assert!(refresh_unsent_close_batch(&mut s, &b, NOW + 3000).unwrap());
        assert!(s.pending.as_ref().unwrap().close_allocations.is_empty());
    }
}

#[test]
fn breakeven_boundary_includes_open_close_fees_and_net_funding_and_never_executes_at_zero() {
    for reverse in [false, true] {
        let mut s = fixture(reverse, 60_000);
        for f in s.fills.values_mut() {
            f.fee = Decimal::new(5, 3);
            s.positions[f.venue.index()].fees += f.fee;
        }
        s.lots[0].entry_net_spread = Some(Decimal::new(499, 1));
        if reverse { s.config.fee_lighter = Decimal::new(1, 3); }
        else { s.config.fee_entropy = Decimal::new(1, 3); }
        // 0.01 opening + 0.13 on the closing sell + 0.36 paid = 0.50, exactly 5 per unit.
        accounting::record_funding(&mut s, Funding {
            id: "expense".into(), venue: Venue::Entropy, amount: -Decimal::new(36, 2), time_ms: NOW - 1000,
        }).unwrap();
        let mut reports = accounting::AccountingCache::default();
        let b = quotes(&s, "45", NOW);
        let r = reports.report(&s, &b, NOW);
        assert!(r.lots[0].breakeven_exit);
        assert_eq!(r.lots[0].take_profit_contraction, Some(FLOOR));
        assert_eq!(r.lots[0].estimated_exit_net, Some(Decimal::ZERO));
        assert!(tick(&mut s, "45", 0).is_none());
        assert!(s.previous_group_exit.is_empty());
        assert!(tick(&mut s, "44.9", 1).is_none());
        assert!(s.previous_group_exit.contains_key("lot-a"));
        accounting::record_funding(&mut s, Funding {
            id: "received".into(), venue: Venue::Lighter, amount: Decimal::new(1, 4), time_ms: NOW + 1500,
        }).unwrap();
        assert!(tick(&mut s, "44.8", 2).is_none());
        assert!(s.previous_group_exit.is_empty());
        let r = reports.report(&s, &quotes(&s, "44.8", NOW+2000), NOW+2000);
        assert!(!r.lots[0].breakeven_exit);
        assert_eq!(r.lots[0].take_profit_contraction, Some(FLOOR));
        assert!(r.lots[0].trailing_rebound_spread.is_some());
    }
}

#[test]
fn breakeven_after_partial_close_uses_remaining_funding_and_never_spreads_costs_to_new_lots() {
    let mut s = fixture(false, 60_000);
    accounting::record_funding(&mut s, Funding {
        id: "expense".into(), venue: Venue::Entropy, amount: -Decimal::new(6, 1), time_ms: NOW - 5000,
    }).unwrap();
    for (id, action, t) in [("partial", Action::Close, NOW-4000), ("new", Action::Open, NOW-2000)] {
        for venue in [Venue::Lighter, Venue::Entropy] {
            let side = s.direction.side(venue, action);
            s.record_fill(&Fill {
                id: format!("{id}-{venue:?}"), order_id: format!("{id}-v2-fill"), venue, side, units: 500,
                price: Decimal::from(if venue == Venue::Lighter { 150 } else { 100 }),
                fee: Decimal::ZERO, time_ms: t + venue.index() as u64,
            }, None).unwrap();
        }
    }
    s.closed_lot_allocations.insert("partial".into(), vec![CloseAllocation { lot_id: "lot-a".into(), units: 500 }]);
    s.lots[0].units = 500;
    s.lots.push(Lot { id: "new".into(), opened_ms: NOW - 1900, level: 1, ..s.lots[0].clone() });
    let mut s: Snapshot = serde_json::from_slice(&serde_json::to_vec(&s).unwrap()).unwrap();
    let b = quotes(&s, "43", NOW);
    let mut reports = accounting::AccountingCache::default();
    let r = reports.report(&s, &b, NOW);
    assert_eq!(r.lots[0].remaining_funding, Some(-Decimal::new(3, 1)));
    assert_eq!(r.lots[0].take_profit_contraction, Some(Decimal::from(6)));
    assert!(r.lots[0].breakeven_exit);
    assert!(!r.lots[1].breakeven_exit);
    assert_eq!(r.lots[1].take_profit_contraction, Some(FLOOR));
    assert!(tick(&mut s, "43", 0).is_none());
    let op = tick(&mut s, "42", 1).unwrap();
    assert_eq!(op.close_lot_id.as_deref(), Some("lot-a"));
    assert_eq!(op.requested_units, 500);
    s.funding_records.clear();
    let b = quotes(&s, "41", NOW+2000);
    let r = reports.report(&s, &b, NOW+2000);
    assert!(!r.funding_complete);
    assert_eq!(r.lots[0].take_profit_contraction, None);
    assert!(group_exit_eligible(&s, &s.lots[0], &b, 500, NOW+2000).is_err());
}

#[test]
fn exact_arm_new_low_rebound_and_two_observations_in_both_directions() {
    for reverse in [false, true] {
        let mut s = fixture(reverse, 0);
        assert!(tick(&mut s, "45.001", 0).is_none());
        assert!(s.trailing_lows.is_empty());
        let mut reports = accounting::AccountingCache::default();
        let r = reports.report(&s, &quotes(&s, "45.001", NOW), NOW);
        assert_eq!(r.lots[0].take_profit_contraction, Some(FLOOR));
        assert_eq!(r.lots[0].trailing_rebound_spread, None);
        assert!(tick(&mut s, "45", 1).is_none());
        assert_eq!(s.trailing_lows["lot-a"], Decimal::from(45));
        assert!(tick(&mut s, "39", 2).is_none());
        assert!(tick(&mut s, "40.099", 3).is_none());
        assert!(tick(&mut s, "40.099", 4).is_none());
        let r = reports.report(&s, &quotes(&s, "40.099", NOW + 4000), NOW + 4000);
        assert_eq!(r.lots[0].take_profit_contraction, Some(FLOOR));
        assert_eq!(r.lots[0].exit_spread_ceiling, Some(Decimal::from(45)));
        assert_eq!(r.lots[0].trailing_rebound_spread, Some(Decimal::new(401,1)));
        assert!(tick(&mut s, "40.1", 5).is_none());
        assert!(s.previous_group_exit.contains_key("lot-a"));
        assert!(tick(&mut s, "37", 6).is_none());
        assert!(s.previous_group_exit.is_empty());
        assert!(tick(&mut s, "38.3", 7).is_none());
        let op = tick(&mut s, "38.3", 8).unwrap();
        assert_eq!(op.action, Action::Close);
        assert_eq!(op.close_lot_id.as_deref(), Some("lot-a"));
    }
}

#[test]
fn age_never_skips_the_rebound_or_the_protected_floor() {
    for age in [0, 8*3_600_000-1000, 8*3_600_000, 7*86_400_000] {
        let mut s = fixture(true, age);
        assert!(tick(&mut s, "45", 0).is_none());
        let mut s: Snapshot = serde_json::from_slice(&serde_json::to_vec(&s).unwrap()).unwrap();
        assert!(tick(&mut s, "45", 1).is_none());
        assert!(tick(&mut s, "46", 2).is_none());
        assert!(tick(&mut s, "46", 3).is_none());
        assert!(s.previous_group_exit.is_empty());
        assert!(tick(&mut s, "44", 4).is_none());
        assert!(tick(&mut s, "45", 5).is_none());
        assert_eq!(tick(&mut s, "45", 6).unwrap().action, Action::Close);
    }
}

#[test]
fn rebound_uses_each_lots_greatest_contraction_with_exact_lower_and_upper_caps() {
    let mut s = fixture(false, 0);
    for (low, trigger) in [(45,46), (40,41), (30,32), (20,23), (10,13)] {
        s.trailing_lows.insert("lot-a".into(), Decimal::from(low));
        assert_eq!(rebound_spread(&s,&s.lots[0]), Some(Decimal::from(trigger)));
    }
    s.trailing_lows.insert("lot-a".into(), Decimal::new(325,1));
    assert_eq!(rebound_spread(&s,&s.lots[0]), Some(Decimal::new(3425,2)));
    assert!(tick(&mut s,"10",0).is_none());
    assert!(tick(&mut s,"12.999",1).is_none());
    assert!(tick(&mut s,"12.999",2).is_none());
    assert!(tick(&mut s,"13",3).is_none());
    assert_eq!(tick(&mut s,"13",4).unwrap().action, Action::Close);
}

#[test]
fn database_restart_keeps_the_low_but_needs_new_confirmations() {
    struct Temp(std::path::PathBuf);
    impl Drop for Temp {
        fn drop(&mut self) { let _ = std::fs::remove_dir_all(&self.0); }
    }
    let dir = std::env::temp_dir().join(format!("trailing-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir(&dir).unwrap();
    let dir = Temp(dir);
    let path = dir.0.join("state.sqlite");
    let mut s = fixture(false, 0);
    assert!(tick(&mut s, "38", 0).is_none());
    assert!(tick(&mut s, "39.2", 1).is_none());
    assert!(!s.previous_group_exit.is_empty());
    let (mut db, _) = store::Store::open(&path, &s.config).unwrap();
    db.commit(&s, NOW+1000, "sample").unwrap();
    drop(db);
    let (_db, mut restored) = store::Store::open(&path, &s.config).unwrap();
    assert_eq!(restored.trailing_lows, s.trailing_lows);
    assert!(restored.previous_group_exit.is_empty());
    service::complete_reconciled_recovery(&mut restored, &accounts(&s, NOW+2000)).unwrap();
    assert!(tick(&mut restored, "39.2", 2).is_none());
    assert!(tick(&mut restored, "39.2", 3).is_some());
}

#[test]
fn widened_guard_does_not_create_a_rebound_or_arm_at_unprotected_prices() {
    let mut s = fixture(false, 0);
    s.config.execution_slippage_bps = Decimal::ONE;
    // 1 bp on both legs costs about 0.26 per unit here.
    assert!(tick(&mut s, "44.8", 0).is_none());
    assert!(s.trailing_lows.is_empty());
    assert!(tick(&mut s, "44.7", 1).is_none());
    assert_eq!(s.trailing_lows["lot-a"], Decimal::new(447, 1));
    // At 5 bps even a static quote would manufacture a >1U increase.
    assert!(tick(&mut s, "42.7", 2).is_none());
    assert!(tick(&mut s, "42.7", 3).is_none());
    // A 5U gross contraction no longer covers the floor at protected prices.
    assert!(tick(&mut s, "45", 4).is_none());
    assert!(s.previous_group_exit.is_empty());
    assert!(tick(&mut s, "43.7", 5).is_none());
    let op = tick(&mut s, "43.7", 6).unwrap();
    assert_eq!(op.profit_slippage_bps, Some(1));
    s.pending = Some(op);
    let b = quotes(&s, "38", NOW + 7000);
    assert!(refresh_unsent_close_batch(&mut s, &b, NOW + 7000).unwrap());
    assert_eq!(s.trailing_lows["lot-a"], Decimal::from(38));
    assert!(!normal_exit_eligible(&s, &b, NOW + 7000).unwrap());
}

#[test]
fn fees_and_both_funding_signs_require_strict_profit_even_before_dispatch() {
    for reverse in [false, true] {
        let mut s = fixture(reverse, 60_000);
        for f in s.fills.values_mut() {
            f.fee = Decimal::new(5, 3);
            s.positions[f.venue.index()].fees += f.fee;
        }
        s.lots[0].entry_net_spread = Some(Decimal::new(499, 1));
        s.config.fee_lighter = Decimal::new(1, 3);
        s.config.fee_entropy = Decimal::new(1, 3);
        assert!(tick(&mut s, "44", 0).is_none());
        // 0.1 × (50 - 45) - 0.01 opening fees - 0.2645 closing fees = 0.2255.
        accounting::record_funding(&mut s, Funding {
            id: "paid".into(), venue: Venue::Entropy, amount: -Decimal::new(2255, 4), time_ms: NOW - 1000,
        }).unwrap();
        assert!(tick(&mut s, "45", 1).is_none());
        assert!(tick(&mut s, "45", 2).is_none());
        assert!(s.previous_group_exit.is_empty());
        accounting::record_funding(&mut s, Funding {
            id: "received".into(), venue: Venue::Lighter, amount: Decimal::new(1, 4), time_ms: NOW + 2000,
        }).unwrap();
        assert!(tick(&mut s, "45", 3).is_none());
        s.pending = Some(tick(&mut s, "45", 4).unwrap());
        let b = quotes(&s, "45", NOW + 5000);
        assert!(normal_exit_eligible(&s, &b, NOW + 5000).unwrap());
        accounting::record_funding(&mut s, Funding {
            id: "new-payment".into(), venue: Venue::Entropy, amount: -Decimal::new(1, 4), time_ms: NOW + 4500,
        }).unwrap();
        assert!(!normal_exit_eligible(&s, &b, NOW + 5000).unwrap());
        assert!(refresh_unsent_close_batch(&mut s, &b, NOW + 5000).unwrap());
        assert!(s.pending.as_ref().unwrap().close_allocations.is_empty());
    }
}

#[test]
fn thin_first_level_cannot_arm_or_fake_an_executable_low() {
    let mut s = fixture(false, 0);
    s.config.execution_slippage_bps = Decimal::ONE;
    let mut b = quotes(&s, "44.5", NOW);
    // The top ask alone is far too small. Covering the actual slice needs
    // 3 bps per leg and no longer leaves the required 5U.
    b[0].asks[0].units = 1;
    b[0].asks.push(Level { price: Decimal::new(13449, 1), units: 1000 });
    let a = accounts(&s, NOW);
    assert!(evaluate(&mut s, &b, &a, NOW).unwrap().is_none());
    assert!(s.trailing_lows.is_empty());
    let mut b = quotes(&s, "42", NOW + 1000);
    b[0].asks[0].units = 1;
    b[0].asks.push(Level { price: Decimal::new(13424, 1), units: 1000 });
    let a = accounts(&s, NOW + 1000);
    assert!(evaluate(&mut s, &b, &a, NOW + 1000).unwrap().is_none());
    assert_eq!(s.trailing_lows["lot-a"], Decimal::new(423996, 4));
    assert!(tick(&mut s, "43.1", 2).is_none());
    assert!(tick(&mut s, "43.1", 3).is_none());
    assert!(tick(&mut s, "43.4", 4).is_none());
    assert!(tick(&mut s, "43.4", 5).is_some());
}

#[test]
fn quote_staleness_funding_and_floor_never_disable_loss_protection() {
    let mut s = fixture(false, 0);
    let mut b = quotes(&s, "32", NOW);
    b[0].received_ms -= s.config.book_max_age_ms + 1;
    let a = accounts(&s, NOW);
    assert!(evaluate(&mut s, &b, &a, NOW).is_err());
    assert!(s.trailing_lows.is_empty());
    assert!(tick(&mut s, "42", 1).is_none());
    assert!(tick(&mut s, "45.01", 2).is_none());
    assert!(tick(&mut s, "45.01", 3).is_none());
    s.funding_synced_ms = 0;
    assert!(tick(&mut s, "43", 4).is_none());
    assert!(tick(&mut s, "43", 5).is_none());
    s.funding_synced_ms = NOW;
    accounting::record_funding(&mut s, Funding {
        id: "expense".into(), venue: Venue::Entropy, amount: -Decimal::ONE, time_ms: NOW+2000,
    }).unwrap();
    assert!(tick(&mut s, "43", 6).is_none());
    assert!(tick(&mut s, "43", 7).is_none());
    s.config.max_loss_usdc = Decimal::ONE;
    assert_eq!(tick(&mut s, "80", 8).unwrap().action, Action::Close);
    assert!(s.loss_stop.is_some());
}

#[test]
fn partial_close_retains_only_the_remaining_lots_low() {
    let mut s = fixture(false, 0);
    s.lots[0].units /= 2;
    let mut second = s.lots[0].clone();
    second.id = "lot-b".into();
    second.entry_spread = Decimal::from(45);
    second.entry_net_spread = Some(second.entry_spread);
    second.level = 1;
    s.lots.push(second);
    assert!(tick(&mut s, "42", 0).is_none());
    assert_eq!(s.trailing_lows.len(), 1);
    assert!(tick(&mut s, "38", 1).is_none());
    assert_eq!(s.trailing_lows.len(), 2);
    assert_eq!(rebound_spread(&s,&s.lots[0]), Some(Decimal::new(392,1)));
    assert_eq!(rebound_spread(&s,&s.lots[1]), Some(Decimal::from(39)));
    assert!(tick(&mut s, "39.2", 2).is_none());
    let mut op = tick(&mut s, "39.2", 3).unwrap();
    assert_eq!(op.close_allocations.len(), 2);
    op.first_terminal = true;
    op.hedge_terminal = true;
    op.first_filled = 700;
    op.hedge_filled = 700;
    for p in &mut s.positions { p.units = p.units.signum() * 300; }
    s.pending = Some(op);
    s.finish_operation(NOW+3000).unwrap();
    assert_eq!(s.trailing_lows.len(), 1);
    assert_eq!(s.trailing_lows["lot-b"], Decimal::from(38));
    let mut s: Snapshot = serde_json::from_slice(&serde_json::to_vec(&s).unwrap()).unwrap();
    clear_decision_confirmation(&mut s);
    assert!(tick(&mut s, "37", 4).is_none());
    assert!(tick(&mut s, "38", 5).is_none());
    assert_eq!(tick(&mut s, "38", 6).unwrap().requested_units, 300);
}
