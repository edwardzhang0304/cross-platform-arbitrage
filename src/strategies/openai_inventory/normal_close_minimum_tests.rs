//! Synthetic per-group exits: the two venues have different executable prices.
use super::*;
use crate::openai_inventory::profit_decay_tests::accounts;

const NOW: u64 = 1_000_000_000;

// Sizes are expressed in thousandths of one contract on either market.
fn inventory(market: MarketPair, direction: Direction, scale: u32, lots: &[(i64, i64)]) -> Snapshot {
    let mut config = crate::profiles::paper_config(market).unwrap();
    config.set_initial_capital(scale).unwrap();
    let mut s = Snapshot::new(config).unwrap();
    s.status = Status::PausedEntries;
    s.paused = true;
    s.stop_requested = false;
    s.funding_synced_ms = NOW - 2_000;
    s.direction = direction;
    for (level, &(size, spread)) in lots.iter().enumerate() {
        // The current OPENAI rules require an actual rebound even on old
        // lots. Give the eligible lots a previous low below all test quotes
        // so these tests exercise sizing, venue minimums and cost gates.
        if s.config.moving_spread && spread >= 46 {
            s.trailing_lows.insert(format!("group-{level}"), Decimal::from(19));
        }
        s.lots.push(Lot {
            id: format!("group-{level}"),
            level,
            units: size * market.common_step(),
            opened_ms: NOW - 2 * PROFIT_DECAY_MS,
            entry_spread: Decimal::from(spread),
            entry_net_spread: Some(Decimal::from(spread)),
        });
    }
    for venue in [Venue::Lighter, Venue::Entropy] {
        let side = direction.open_side(venue);
        s.positions[venue.index()] = Position {
            units: side.sign() * s.paired_units(),
            average: Decimal::from(if side == Side::Sell { 1450 } else { 1400 }),
            ..Default::default()
        };
    }
    s
}

fn quotes(s: &Snapshot, sell_tenths: i64, depth: i64) -> [Book; 2] {
    std::array::from_fn(|i| {
        let price = if i == s.direction.long() {
            Decimal::new(sell_tenths, 1)
        } else {
            Decimal::from(1453)
        };
        let level = Level { price, units: depth * s.config.common_step() };
        Book {
            bids: vec![level.clone()],
            asks: vec![level],
            connected: true,
            received_ms: NOW,
        }
    })
}

fn confirmed(s: &mut Snapshot, books: &[Book; 2]) -> Option<Operation> {
    let mut initial = books.clone();
    for book in &mut initial { book.received_ms = NOW - 1_000; }
    let a = accounts(s, NOW - 1_000);
    assert!(evaluate(s, &initial, &a, NOW - 1_000).unwrap().is_none());
    let a = accounts(s, NOW);
    evaluate(s, books, &a, NOW).unwrap()
}

#[test]
fn one_leg_above_ten_does_not_reserve_a_subminimum_group_or_borrow_unprofitable_units() {
    for market in [MarketPair::Openai, MarketPair::Anth] {
        for side in [Direction::LighterShort, Direction::LighterLong] {
            for scale in [1, 10] {
                let mut s = inventory(market, side, scale, &[(7, 50), (100, 12)]);
                let b = quotes(&s, 14150, 500);
                assert!(confirmed(&mut s, &b).is_none());
                assert_eq!(s.sequence, 0);
                assert_eq!(s.paired_units(), 107 * market.common_step());
                assert!(s.pending.is_none());
            }
        }
    }
}

#[test]
fn whole_group_or_smaller_slice_avoids_an_untradeable_seven_thousandths_tail() {
    // 150 / 1453 rounds down to 0.103. The old 0.007 remainder would be worth
    // 10.17 on Lighter, but only 9.91 on Entropy.
    for market in [MarketPair::Openai, MarketPair::Anth] {
        for (depth, expected) in [(110, 110), (103, 102)] {
            let mut s = inventory(market, Direction::LighterShort, 10, &[(110, 50), (100, 12)]);
            let b = quotes(&s, 14150, depth);
            let op = confirmed(&mut s, &b).unwrap();
            assert_eq!(op.requested_units, expected * market.common_step());
            assert_eq!(op.close_lot_id.as_deref(), Some("group-0"));
            s.pending = Some(op);
            assert!(normal_exit_eligible(&s, &b, NOW).unwrap());
        }
    }
}

#[test]
fn tiny_confirmed_lots_may_merge_but_cannot_share_the_same_depth_twice() {
    let mut s = inventory(MarketPair::Openai, Direction::LighterShort, 10, &[(7, 50), (6, 46), (100, 12)]);
    let b = quotes(&s, 14150, 13);
    let op = confirmed(&mut s, &b).unwrap();
    assert_eq!(op.requested_units, 130);
    assert_eq!(op.close_allocations.len(), 2);
    s.pending = Some(op);
    assert!(normal_exit_eligible(&s, &b, NOW).unwrap());
    // Each group fits separately. Combined depth is now insufficient and
    // neither group meets the minimum on its own.
    assert!(!normal_exit_eligible(&s, &quotes(&s, 14150, 10), NOW).unwrap());
    // A spread rebound disqualifies only the second group. The first is too
    // small alone, and the third cannot be added to an existing reservation.
    let rebound = quotes(&s, 14100, 500);
    assert!(refresh_unsent_close_batch(&mut s, &rebound, NOW).unwrap());
    assert!(!normal_exit_eligible(&s, &rebound, NOW).unwrap());
    assert!(s.pending.as_ref().unwrap().close_allocations.is_empty());
}

#[test]
fn tiny_first_lot_cannot_starve_a_later_tradeable_lot_on_thin_books() {
    let mut s = inventory(MarketPair::Openai, Direction::LighterShort, 10, &[(7, 50), (100, 50), (100, 12)]);
    let b = quotes(&s, 14150, 100);
    let op = confirmed(&mut s, &b).unwrap();
    assert_eq!(op.requested_units, 1000);
    assert_eq!(op.close_lot_id.as_deref(), Some("group-1"));
}

#[tokio::test]
async fn protected_sell_tick_is_rechecked_before_sending_the_first_order() {
    use std::sync::{Arc, RwLock, atomic::AtomicU64};
    let mut s = inventory(MarketPair::Openai, Direction::LighterShort, 10, &[(7, 50), (100, 12)]);
    let b = quotes(&s, 14300, 500);
    s.pending = confirmed(&mut s, &b);
    assert!(s.pending.is_some());
    // The best bid still clears 10, but 0.007 * 1428.5 (the protected,
    // rounded Entropy sell limit) is only 9.9995.
    let changed = quotes(&s, 14286, 500);
    assert!(!normal_exit_eligible(&s, &changed, NOW).unwrap());
    let shared = Arc::new(RwLock::new(changed.clone()));
    let clock = Arc::new(AtomicU64::new(NOW));
    let workers = [Venue::Lighter, Venue::Entropy].map(|venue| {
        let paper = venue::PaperBackend::new(
            venue, s.config.clone(), s.positions[venue.index()].clone(), shared.clone(),
        );
        venue::AccountWorker::spawn_replay(venue, paper, clock.clone()).unwrap()
    });
    let (mut db, _) = store::Store::offline_replay(&s.config).unwrap();
    execution::advance(&mut s, &mut db, &workers, &changed, NOW).await.unwrap();
    assert!(s.pending.is_none());
    assert!(s.fills.is_empty());
    for (i, worker) in workers.iter().enumerate() {
        let account = worker.account().await.unwrap();
        assert_eq!(account.position_units, s.direction.sign() * [1070, -1070][i]);
        assert_eq!(account.open_orders, 0);
    }
}

#[test]
fn a_real_full_position_keeps_its_reduce_only_minimum_exception() {
    let mut s = inventory(MarketPair::Openai, Direction::LighterShort, 10, &[(7, 50)]);
    let b = quotes(&s, 14150, 500);
    let op = confirmed(&mut s, &b).unwrap();
    assert_eq!(op.requested_units, s.paired_units());
    s.pending = Some(op);
    assert!(normal_exit_eligible(&s, &b, NOW).unwrap());
}

// For prices between 1408 and 1453, these tick distances first fit at
// 1, 2, 3, 4, 5 and 6 bps respectively, including the Entropy wire tick.
fn split_depth(s: &Snapshot, books: &mut [Book; 2], venue: Venue, top: i64, tier: u32) {
    let side = s.direction.side(venue, Action::Close);
    let b = &mut books[venue.index()];
    let levels = if side == Side::Buy { &mut b.asks } else { &mut b.bids };
    let ticks = [1, 2, 3, 5, 6, 8][tier as usize - 1];
    let units = top * s.config.common_step();
    let rest = levels[0].units - units;
    assert!(rest > 0);
    levels[0].units = units;
    levels.push(Level {
        price: levels[0].price + Decimal::new(side.sign() * ticks, 1),
        units: rest,
    });
}

#[test]
fn normal_profit_uses_the_smallest_sufficient_tier_on_either_venue() {
    for direction in [Direction::LighterShort, Direction::LighterLong] {
        for venue in [Venue::Lighter, Venue::Entropy] {
            for tier in 1..=6 {
                let mut s = inventory(MarketPair::Openai, direction, 10, &[(100, 50)]);
                let mut b = quotes(&s, 14150, 100);
                split_depth(&s, &mut b, venue, 1, tier);
                let op = confirmed(&mut s, &b);
                if tier > 5 {
                    assert!(op.is_none(), "one thousandth cannot trade by itself");
                    assert_eq!(s.sequence, 0);
                    continue;
                }
                let op = op.unwrap();
                assert_eq!(op.profit_slippage_bps, Some(tier));
                assert_eq!(op.requested_units, s.paired_units());
                assert_eq!(op.recovery_slippage_bps, 0);
                assert_eq!(s.config.execution_slippage_bps, Decimal::ONE);
                assert_eq!(s.config.entry_slippage(), Decimal::from(4));
                s.pending = Some(op);
                assert!(normal_exit_eligible(&s, &b, NOW).unwrap());
            }
        }
    }
}

#[test]
fn profit_prefers_the_planned_slice_then_a_legal_partial_without_dust() {
    // The 0.110 position would leave 0.007 at the normal slice size.
    // At 2 bps the whole lot fits. Beyond the cap, only 0.102 is safe.
    for (tier, size, selected) in [(2, 110, 2), (6, 102, 1)] {
        let mut s = inventory(MarketPair::Openai, Direction::LighterShort, 10, &[(110, 50), (100, 12)]);
        let mut b = quotes(&s, 14150, 110);
        split_depth(&s, &mut b, Venue::Entropy, 103, tier);
        let op = confirmed(&mut s, &b).unwrap();
        assert_eq!(op.requested_units, size * s.config.common_step());
        assert_eq!(op.profit_slippage_bps, Some(selected));
        assert_eq!(op.close_lot_id.as_deref(), Some("group-0"));
    }
}

#[test]
fn a_wider_tier_must_still_cover_contraction_and_both_legs_costs() {
    let base = inventory(MarketPair::Openai, Direction::LighterShort, 10, &[(100, 50)]);
    // 44.5 quoted, 44.78615 protected at 1 bp, over the 45 ceiling at 2 bps.
    let mut b = quotes(&base, 14085, 100);
    assert!(confirmed(&mut base.clone(), &b).is_some());
    split_depth(&base, &mut b, Venue::Entropy, 1, 2);
    assert!(confirmed(&mut base.clone(), &b).is_none());

    // 38 quoted, 39.434 protected at 5 bps. A 39.50 net opening leaves
    // only 0.066 per contract before paying the two closing fees.
    let mut b = quotes(&base, 14150, 100);
    split_depth(&base, &mut b, Venue::Lighter, 1, 5);
    let mut cheap = base;
    cheap.lots[0].entry_net_spread = Some(Decimal::new(395, 1));
    cheap.config.fee_lighter = Decimal::ZERO;
    cheap.config.fee_entropy = Decimal::ZERO;
    assert_eq!(confirmed(&mut cheap.clone(), &b).unwrap().profit_slippage_bps, Some(5));
    for venue in [Venue::Lighter, Venue::Entropy] {
        let mut costly = cheap.clone();
        if venue == Venue::Lighter { costly.config.fee_lighter = Decimal::new(9, 5); }
        else { costly.config.fee_entropy = Decimal::new(9, 5); }
        assert!(confirmed(&mut costly, &b).is_none());
    }
    cheap.lots[0].entry_net_spread = Some(Decimal::from(39));
    assert!(confirmed(&mut cheap, &b).is_none());
}

#[test]
fn wider_profit_checks_attributed_funding_before_and_after_reservation() {
    let mut s = inventory(MarketPair::Openai, Direction::LighterShort, 10, &[(100, 50)]);
    s.positions = Default::default();
    for venue in [Venue::Lighter, Venue::Entropy] {
        let side = s.direction.open_side(venue);
        let fill = Fill {
            id: format!("open-{venue:?}"), order_id: s.lots[0].id.clone(), venue, side,
            units: s.lots[0].units, fee: Decimal::ZERO, time_ms: s.lots[0].opened_ms,
            price: Decimal::from(if side == Side::Sell { 1450 } else { 1400 }),
        };
        s.record_fill(&fill, None).unwrap();
    }
    let mut b = quotes(&s, 14150, 100);
    split_depth(&s, &mut b, Venue::Entropy, 1, 5);
    let mut reserved = s.clone();
    reserved.pending = confirmed(&mut reserved, &b);
    assert_eq!(reserved.pending.as_ref().unwrap().profit_slippage_bps, Some(5));
    // 1.10 costs more than the protected profit at 5 bps, but not at 1 bp.
    for state in [&mut s, &mut reserved] {
        accounting::record_funding(state, Funding {
            id: "paid".into(), venue: Venue::Entropy, time_ms: NOW - 100_000,
            amount: Decimal::new(-11, 1),
        }).unwrap();
    }
    assert!(!normal_exit_eligible(&reserved, &b, NOW).unwrap());
    assert!(confirmed(&mut s.clone(), &b).is_none());
    assert!(confirmed(&mut s.clone(), &quotes(&s, 14150, 100)).is_some());
}

#[test]
fn merged_tiny_lots_require_shared_depth_at_one_permitted_tier() {
    for tier in [3, 6] {
        let mut s = inventory(MarketPair::Openai, Direction::LighterShort, 10, &[(7, 50), (6, 46), (100, 12)]);
        let mut b = quotes(&s, 14150, 13);
        split_depth(&s, &mut b, Venue::Entropy, 7, tier);
        let op = confirmed(&mut s, &b);
        if tier == 6 {
            assert!(op.is_none());
        } else {
            let op = op.unwrap();
            assert_eq!(op.profit_slippage_bps, Some(3));
            assert_eq!(op.close_allocations.len(), 2);
            assert_eq!(op.requested_units, 13 * s.config.common_step());
        }
    }
}

#[test]
fn wider_guard_must_preserve_every_merged_target_and_the_existing_partial_fallback() {
    // Top spread 44.5: the second tiny lot only passes at 1 bp. The
    // combined quantity requires 2 bps and neither is legal on its own.
    let mut s = inventory(MarketPair::Openai, Direction::LighterShort, 10, &[(7, 55), (6, 50), (100, 12)]);
    let mut b = quotes(&s, 14085, 13);
    split_depth(&s, &mut b, Venue::Entropy, 7, 2);
    assert!(confirmed(&mut s, &b).is_none());

    // The entire lot is too expensive at 2 bps. Keep the legal 1 bp slice.
    let mut s = inventory(MarketPair::Openai, Direction::LighterShort, 10, &[(100, 50)]);
    let mut b = quotes(&s, 14085, 100);
    split_depth(&s, &mut b, Venue::Entropy, 40, 2);
    let op = confirmed(&mut s, &b).unwrap();
    assert_eq!(op.profit_slippage_bps, Some(1));
    assert_eq!(op.requested_units, 40 * s.config.common_step());
}

#[test]
fn risk_latch_and_stale_funding_cannot_inherit_wider_profit_admission() {
    let mut s = inventory(MarketPair::Openai, Direction::LighterShort, 10, &[(100, 50)]);
    let mut b = quotes(&s, 14150, 100);
    split_depth(&s, &mut b, Venue::Entropy, 1, 5);
    s.pending = confirmed(&mut s, &b);
    let op = s.pending.as_ref().unwrap();
    assert_eq!(close_slippage(&s, op), Decimal::from(5));
    s.funding_synced_ms = NOW - 90_001;
    assert!(normal_exit_eligible(&s, &b, NOW).is_err());
    s.close_requested = true;
    assert_eq!(close_slippage(&s, op), Decimal::ONE);
    s.close_requested = false;
    s.loss_stop = Some(LossStop { at_ms: NOW, net_pnl: -s.config.max_loss_usdc });
    assert_eq!(close_slippage(&s, op), Decimal::ONE);
}

#[test]
fn unsent_profit_reprices_tier_and_rechecks_ownership_without_upgrading_legacy_orders() {
    let mut s = inventory(MarketPair::Openai, Direction::LighterLong, 10, &[(40, 50), (40, 50)]);
    let deep = quotes(&s, 14150, 80);
    s.pending = confirmed(&mut s, &deep);
    let plan = s.pending.as_ref().unwrap().close_allocations.clone();
    assert_eq!(plan.len(), 2);
    let mut legacy = serde_json::to_value(&s).unwrap();
    legacy["pending"].as_object_mut().unwrap().remove("profit_slippage_bps");
    let mut legacy: Snapshot = serde_json::from_value(legacy).unwrap();
    let mut wider = deep.clone();
    split_depth(&s, &mut wider, Venue::Lighter, 1, 4);
    assert!(refresh_unsent_close_batch(&mut s, &wider, NOW).unwrap());
    let op = s.pending.as_ref().unwrap();
    assert_eq!(op.profit_slippage_bps, Some(4));
    assert_eq!(op.close_allocations, plan);
    assert!(refresh_unsent_close_batch(&mut s, &deep, NOW).unwrap());
    assert_eq!(s.pending.as_ref().unwrap().profit_slippage_bps, Some(1));
    assert!(refresh_unsent_close_batch(&mut s, &quotes(&legacy, 14150, 40), NOW).unwrap());
    let smaller = s.pending.as_ref().unwrap();
    assert_eq!(smaller.requested_units, 40 * s.config.common_step());
    assert_eq!(smaller.close_allocations, plan[..1]);
    assert!(normal_exit_eligible(&legacy, &deep, NOW).unwrap());
    refresh_unsent_close_batch(&mut legacy, &wider, NOW).unwrap();
    assert_eq!(legacy.pending.as_ref().unwrap().profit_slippage_bps, None);
    assert!(!normal_exit_eligible(&legacy, &wider, NOW).unwrap());
}

#[test]
fn anth_and_protective_closes_keep_their_original_price_guard() {
    for market in [MarketPair::Openai, MarketPair::Anth] {
        let mut s = inventory(market, Direction::LighterShort, 10, &[(100, 50)]);
        let mut b = quotes(&s, 14150, 100);
        split_depth(&s, &mut b, Venue::Entropy, 40, 2);
        if market == MarketPair::Anth {
            let op = confirmed(&mut s.clone(), &b).unwrap();
            assert_eq!(op.profit_slippage_bps, None);
            assert_eq!(op.requested_units, 40 * s.config.common_step());
        }
        s.close_requested = true;
        let a = accounts(&s, NOW);
        let op = evaluate(&mut s, &b, &a, NOW).unwrap().unwrap();
        assert_eq!(op.profit_slippage_bps, None);
        assert_eq!(op.requested_units, 40 * s.config.common_step());
    }
}

#[tokio::test]
async fn both_reducing_requests_use_the_repriced_tier_across_a_restart() {
    use std::sync::{Arc, RwLock, atomic::AtomicU64};
    for direction in [Direction::LighterShort, Direction::LighterLong] {
        let mut s = inventory(MarketPair::Openai, direction, 10, &[(100, 50)]);
        let mut b = quotes(&s, 14150, 100);
        s.pending = confirmed(&mut s, &b);
        assert_eq!(s.pending.as_ref().unwrap().profit_slippage_bps, Some(1));
        split_depth(&s, &mut b, Venue::Lighter, 1, 4);
        split_depth(&s, &mut b, Venue::Entropy, 1, 5);
        let shared = Arc::new(RwLock::new(b.clone()));
        let clock = Arc::new(AtomicU64::new(NOW));
        let workers = [Venue::Lighter, Venue::Entropy].map(|venue| {
            let paper = venue::PaperBackend::new(
                venue, s.config.clone(), s.positions[venue.index()].clone(), shared.clone(),
            ).with_orderbook_matching();
            venue::AccountWorker::spawn_replay(venue, paper, clock.clone()).unwrap()
        });
        let (mut db, _) = store::Store::offline_replay(&s.config).unwrap();
        execution::advance(&mut s, &mut db, &workers, &b, NOW).await.unwrap();
        assert!(s.pending.as_ref().unwrap().parallel_close.is_some());
        for venue in [Venue::Lighter, Venue::Entropy] {
            s = serde_json::from_slice(&serde_json::to_vec(&s).unwrap()).unwrap();
            let deep = quotes(&s, 14150, 100);
            assert!(!refresh_unsent_close_batch(&mut s, &deep, NOW).unwrap());
            let op = s.pending.as_ref().unwrap();
            assert_eq!(op.profit_slippage_bps, Some(5));
            let req = if venue == Venue::Lighter { &op.first } else { &op.hedge };
            let req = req.as_ref().unwrap();
            assert!(req.reduce_only);
            assert_eq!(req.venue, venue);
            assert_eq!(req.units, s.lots[0].units);
            let side = direction.side(venue, Action::Close);
            assert_eq!(req.side, side);
            let best = b[venue.index()].mid().unwrap();
            assert_eq!(req.limit, best * (Decimal::ONE + Decimal::new(side.sign() * 5, 4)));
            assert_eq!(s.positions[venue.index()].units, 0);
            assert_eq!(op.recovery_slippage_bps, 0);
            assert!(op.repair.is_none());
        }
        execution::advance(&mut s, &mut db, &workers, &b, NOW).await.unwrap();
        assert!(s.pending.is_none());
        assert_eq!(s.fills.len(), 2);
        assert_eq!(s.closed_groups, 1);
    }
}
