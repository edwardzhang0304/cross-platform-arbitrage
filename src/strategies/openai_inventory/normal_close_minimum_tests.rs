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
