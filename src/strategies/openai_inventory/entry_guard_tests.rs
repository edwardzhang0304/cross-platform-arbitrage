//! Synthetic full-size entry quotes. All prices, books and workers are local.
use super::*;
use super::profit_decay_tests::accounts;
use rust_decimal::Decimal;
use std::sync::{Arc, RwLock, atomic::AtomicU64};

const NOW: u64 = 2_000_000_000;
fn d(n: i64) -> Decimal { Decimal::from(n) }

fn books(direction: Direction, now: u64, spread: Decimal, tiers: [usize; 2]) -> [Book; 2] {
    [Venue::Lighter, Venue::Entropy].map(|v| {
        let side = direction.open_side(v);
        let price = if side == Side::Sell { d(1500) + spread } else { d(1500) };
        let whole = Level { price, units: 20_000 };
        let mut book = Book { bids: vec![whole.clone()], asks: vec![whole], connected: true, received_ms: now };
        let ticks = [0, 1, 2, 4, 5, 7, 8][tiers[v.index()]];
        if ticks > 0 {
            let levels = if side == Side::Buy { &mut book.asks } else { &mut book.bids };
            levels[0].units = 50;
            levels.push(Level { price: price + Decimal::new(side.sign() * ticks, 1), units: 20_000 });
        }
        book
    })
}

fn inventory(direction: Direction, held: bool) -> Snapshot {
    let mut config = crate::profiles::paper_config(MarketPair::Openai).unwrap();
    config.entry_confirmation_ms = Some(5_000);
    config.moving_spread = false; // Legacy ledger fixture before rule migration.
    config.set_initial_capital(10).unwrap();
    let mut s = Snapshot::new(config).unwrap();
    s.direction = direction;
    s.status = Status::Running;
    s.funding_synced_ms = NOW;
    s.entry_mean.points = (NOW - s.config.mean_window_ms..NOW).step_by(1000)
        .map(|t| charts::QuotePoint::from_books(&books(direction, t, d(30), [0,0]), t, 1500)).collect();
    if held {
        let t = NOW - CURRENT_TIME_ADD_INTERVAL_MS;
        let entry = Decimal::new(432,1);
        s.anchor = Some(d(30));
        s.armed[0..2].fill(false);
        s.entry_high_water = Some(entry);
        s.last_open_completed = Some((t,entry));
        s.lots.push(Lot { id: "reserved".into(), level: 20, units: 980, opened_ms: t,
            entry_spread: entry, entry_net_spread: Some(entry) });
        s.time_add_lot_ids.as_mut().unwrap().insert("reserved".into());
        s.time_adds_used = 1;
        for v in [Venue::Lighter, Venue::Entropy] {
            let side = direction.open_side(v);
            s.positions[v.index()] = Position { units: 980 * side.sign(),
                average: if side == Side::Sell { d(1500) + entry } else { d(1500) }, ..Default::default() };
        }
    }
    s
}

fn observe(s: &mut Snapshot, second: u64, spread: Decimal, tiers: [usize; 2]) -> Option<Operation> {
    let t = NOW + second * 1000;
    let b = books(s.direction, t, spread, tiers);
    strategy::evaluate(s, &b, &accounts(s,t), t).unwrap()
}

#[test]
fn both_books_must_fit_one_whole_group_at_the_tightest_common_tier() {
    for direction in [Direction::LighterLong, Direction::LighterShort] {
        let s = inventory(direction, false);
        for a in 1..=6 { for b in 1..=6 {
            let pair = books(direction, NOW, d(44), [a,b]);
            let quote = execution::entry_quote(&s, &pair, direction, 980, NOW, true);
            let tier = a.max(b);
            if tier > 5 { assert!(quote.is_err()); continue; }
            let quote = quote.unwrap();
            assert_eq!(quote.tier, Some(tier as u32));
            assert_eq!(quote.spread, d(44) - Decimal::new(3044 * tier as i64, 4));
            assert_eq!(execution::entry_quote(&s,&pair,direction,980,NOW,false).is_ok(),tier<=4);
        }}
    }
}

#[test]
fn new_entry_time_add_and_grid_require_five_seconds_and_the_protected_floor() {
    for direction in [Direction::LighterLong, Direction::LighterShort] {
        for (held, spread, tier, level) in [
            (false, d(44), 5, Some(0)),
            (true, Decimal::new(449, 1), 5, Some(21)),
            (true, Decimal::new(446, 1), 5, None),
            (true, Decimal::new(436, 1), 1, Some(21)),
            (true, d(47), 5, Some(2)),
        ] {
            let mut s = inventory(direction, held);
            for i in 0..=5 {
                let op = observe(&mut s, i, spread, [1,tier]);
                assert_eq!(op.as_ref().map(|o|o.level), if i == 5 { level } else { None });
                if let Some(op) = op {
                    assert_eq!(op.entry_slippage_bps, Some(tier as u32));
                    assert_eq!(op.profit_slippage_bps, None);
                    assert_eq!(op.requested_units, 980);
                }
                assert!(s.automatic_entry_pause.is_none());
            }
        }
    }
}

#[test]
fn fifth_tier_uses_its_own_margin_cost_and_cannot_bypass_an_entry_pause() {
    let mut s = inventory(Direction::LighterShort, true);
    let mut b = books(s.direction,NOW,d(47),[2,5]);
    // The last units need five bps but the blended price stays below four.
    b[1].asks[0].units = 500;
    let mut a = accounts(&s,NOW);
    // Enough for four bps but not the actual buy ceiling at five bps.
    let notional = s.config.quantity(980) * d(1500) * Decimal::new(10004,4);
    a[1].free_margin = s.config.min_free_margin + notional / d(3) + notional * s.config.fee_entropy;
    strategy::risk_check_at(&s,&b,&a,NOW,980,Action::Open,Some(4)).unwrap();
    assert!(strategy::risk_check(&s,&b,&a,NOW,980,Action::Open).is_err());
    entry_availability::update(&mut s,&b,&a,NOW);
    assert!(entry_availability::active(&s));
    for i in 1..=15 {
        assert!(observe(&mut s,i,d(47),[2,5]).is_none());
    }
    assert_eq!(observe(&mut s,16,d(47),[2,5]).unwrap().entry_slippage_bps, Some(5));
}

#[test]
fn missing_or_stale_depth_breaks_confirmation_and_never_sends_a_smaller_entry() {
    for stale in [true,false] {
        let mut s = inventory(Direction::LighterShort, true);
        for i in 0..=8 {
            if i == 3 {
                let t = NOW + i * 1000;
                let mut b = books(s.direction, t, d(47), [6,1]);
                if stale { b[0].received_ms -= 1501; }
                let a = accounts(&s,t);
                assert!(!matches!(strategy::evaluate(&mut s, &b, &a, t), Ok(Some(_))));
            } else {
                assert!(observe(&mut s, i, d(47), [5,2]).is_none());
            }
        }
        assert_eq!(observe(&mut s, 9, d(47), [5,2]).unwrap().entry_slippage_bps, Some(5));
    }
}

#[tokio::test]
async fn time_add_preflight_honors_the_reduced_floor_and_the_new_clock() {
    for direction in [Direction::LighterLong, Direction::LighterShort] {
        let mut s = inventory(direction, true);
        s.last_open_completed.as_mut().unwrap().0 -= 60_000;
        s.time_add_rebased_ms = Some(NOW - CURRENT_TIME_ADD_INTERVAL_MS);
        let lot = &mut s.lots[0];
        lot.level = 0;
        lot.entry_spread = d(30);
        lot.entry_net_spread = Some(d(30));
        lot.opened_ms = NOW - 2 * CURRENT_TIME_ADD_INTERVAL_MS;
        s.reset_time_quota();
        for i in 0..=5 { s.pending = observe(&mut s,i,d(35),[2,3]); }
        let p = s.pending.as_ref().unwrap();
        assert_eq!((p.level,p.min_entry_spread), (s.config.max_groups,Some(d(30))));
        let t = NOW + 5100;
        let b = books(direction,t,d(35),[2,3]);
        let shared = Arc::new(RwLock::new(b.clone()));
        let clock = Arc::new(AtomicU64::new(t));
        let workers = [Venue::Lighter, Venue::Entropy].map(|v| {
            let backend = venue::PaperBackend::new(v, s.config.clone(), s.positions[v.index()].clone(), shared.clone())
                .with_orderbook_matching();
            venue::AccountWorker::spawn_replay(v, backend, clock.clone()).unwrap()
        });
        let (mut db,_) = store::Store::offline_replay(&s.config).unwrap();
        let a = accounts(&s,t);
        let mut early = s.clone();
        early.time_add_rebased_ms = Some(t - CURRENT_TIME_ADD_INTERVAL_MS + 1);
        execution::advance_with_hedge_evidence(&mut early,&mut db,&workers,&b,t,Some(&a)).await.unwrap();
        assert!(early.pending.is_none() && early.fills.is_empty());
        for _ in 0..3 {
            execution::advance_with_hedge_evidence(&mut s,&mut db,&workers,&b,t,Some(&a)).await.unwrap();
        }
        assert!(s.pending.is_none());
        assert_eq!(s.fills.len(),2);
        assert_eq!(s.time_adds_used,1);
        assert_eq!(s.time_add_clock_ms(),Some(t));
        assert!(s.remaining_time_floor().unwrap() > d(30));
        assert_eq!(s.entry_high_water,Some(Decimal::new(432,1)));
    }
}

#[tokio::test]
async fn original_intent_is_rechecked_before_first_dispatch_and_frozen_afterwards() {
    for direction in [Direction::LighterLong, Direction::LighterShort] {
        let mut s = inventory(direction, false);
        for i in 0..=5 { s.pending = observe(&mut s,i,d(44),[1,1]); }
        assert_eq!(s.pending.as_ref().unwrap().entry_slippage_bps, Some(1));
        let t = NOW + 5100;
        let b = books(direction,t,d(44),[5,2]);
        let shared = Arc::new(RwLock::new(b.clone()));
        let clock = Arc::new(AtomicU64::new(t));
        let workers = [Venue::Lighter, Venue::Entropy].map(|v| {
            let backend = venue::PaperBackend::new(v, s.config.clone(), Position::default(), shared.clone())
                .with_orderbook_matching();
            venue::AccountWorker::spawn_replay(v, backend, clock.clone()).unwrap()
        });
        let (mut db,_) = store::Store::offline_replay(&s.config).unwrap();
        let a = accounts(&s,t);
        for scenario in ["legacy","lost_price","missing_depth","funds","stale_funding","future_funding"] {
            let mut old = s.clone();
            let mut a = a.clone();
            let mut changed = b.clone();
            match scenario {
                "legacy" => old.pending.as_mut().unwrap().entry_slippage_bps = None,
                "lost_price" => old.pending.as_mut().unwrap().min_entry_spread = Some(d(43)),
                "missing_depth" => changed = books(direction,t,d(44),[2,6]),
                "funds" => a[1].free_margin = Decimal::ZERO,
                "stale_funding" => old.funding_synced_ms = t - 90_001,
                "future_funding" => old.funding_synced_ms = t + 1,
                _ => unreachable!(),
            }
            execution::advance_with_hedge_evidence(&mut old,&mut db,&workers,&changed,t,Some(&a)).await.unwrap();
            assert!(old.pending.is_none(), "{scenario}");
            assert!(old.fills.is_empty());
        }
        s.funding_synced_ms = t - 90_000;
        execution::advance_with_hedge_evidence(&mut s,&mut db,&workers,&b,t,Some(&a)).await.unwrap();
        s = serde_json::from_slice(&serde_json::to_vec(&s).unwrap()).unwrap();
        let p = s.pending.as_ref().unwrap();
        assert_eq!(p.entry_slippage_bps, Some(5));
        assert_eq!(p.first_filled, 980);
        let better = books(direction,t,d(44),[1,1]);
        // A stale read after the first fill must never block the hedge.
        s.funding_synced_ms = t - 90_001;
        *shared.write().unwrap() = better.clone();
        execution::advance(&mut s,&mut db,&workers,&better,t).await.unwrap();
        let op = s.pending.as_ref().unwrap();
        for req in [op.first.as_ref().unwrap(), op.hedge.as_ref().unwrap()] {
            assert_eq!(req.units,980);
            assert_eq!(req.limit,b[req.venue.index()].mid().unwrap() * (Decimal::ONE + Decimal::new(req.side.sign()*5,4)));
        }
        execution::advance(&mut s,&mut db,&workers,&better,t).await.unwrap();
        assert!(s.pending.is_none());
        assert_eq!(s.fills.len(),2);
        assert_eq!(s.paired_units(),980);
    }
}
