//! Exercise stage quota through ordinary paired proposals, fills and completion.
use super::*;
use super::profit_decay_tests::{accounts, books};
use rust_decimal::Decimal;

const FOUR_HOURS: u64 = 14_400_000;
const START: u64 = 1_000_000_000;

fn fresh(direction: Direction) -> Snapshot {
    let mut c = crate::profiles::paper_config(MarketPair::Openai).unwrap();
    c.entry_confirmation_ms = Some(5_000);
    c.moving_spread = false; // Legacy ledger fixture before rule migration.
    c.set_initial_capital(10).unwrap();
    let mut s = Snapshot::new(c).unwrap();
    s.direction = direction;
    s.status = Status::Running;
    s
}

// Provide valid MA history, then six distinct observations spanning five seconds.
fn entry(s: &mut Snapshot, start: u64, spread: &str) -> Option<Operation> {
    s.entry_mean.points = (start - s.config.mean_window_ms..start).step_by(1000)
        .map(|t| charts::QuotePoint::from_books(&books(s, "20", t), t, s.config.book_max_age_ms))
        .collect();
    s.funding_synced_ms = start;
    for t in (start..=start + 5000).step_by(1000) {
        let b = books(s, spread, t);
        let a = accounts(s, t);
        if let Some(op) = strategy::evaluate(s, &b, &a, t).unwrap() {
            assert_eq!(t, start + 5000);
            assert_eq!(op.action, Action::Open);
            return Some(op);
        }
    }
    None
}

pub(super) fn finish(s: &mut Snapshot, op: Operation, spread: &str, units: i64) {
    let now = op.created_ms;
    finish_at(s, op, spread, units, now);
}

fn finish_at(s: &mut Snapshot, mut op: Operation, spread: &str, units: i64, now: u64) {
    let b = books(s, spread, now);
    assert!(units <= op.requested_units);
    for venue in [op.first_venue, op.hedge_venue()] {
        let price = b[venue.index()].mid().unwrap();
        let side = s.direction.side(venue, op.action);
        let phase = if venue == op.first_venue { "first" } else { "hedge" };
        if units > 0 {
            s.record_fill(&Fill {
                id: format!("{}-{phase}", op.id), order_id: format!("{}-v2-{phase}", op.id),
                venue, side, price, units, fee: Decimal::ZERO, time_ms: now,
            }, None).unwrap();
        }
        if venue == op.first_venue {
            op.first_terminal = true;
            op.first_filled = units;
            op.first_value = price * Decimal::from(units);
        } else {
            op.hedge_terminal = true;
            op.hedge_filled = units;
            op.hedge_value = price * Decimal::from(units);
        }
    }
    s.pending = Some(op);
    s.finish_operation(now).unwrap();
}

fn open(s: &mut Snapshot, start: u64, spread: &str, timed: bool) -> String {
    let before = s.time_adds_used;
    let op = entry(s, start, spread).unwrap();
    assert_eq!(op.level >= s.config.max_groups, timed);
    assert_eq!(s.time_adds_used, before, "reservation must not spend quota");
    let id = op.id.clone();
    let units = op.requested_units;
    finish(s, op, spread, units);
    assert_eq!(s.time_adds_used, if timed { before + 1 } else { 0 });
    id
}

fn close(s: &mut Snapshot, selected: &[&str], filled: Option<i64>) {
    close_after(s, selected, filled, 0);
}

fn close_after(s: &mut Snapshot, selected: &[&str], filled: Option<i64>, delay_ms: u64) {
    let now = s.last_action_ms + 10_000;
    let prior = (s.last_open_completed, s.entry_high_water, s.next_grid_level());
    // Only these lots have a prior qualifying observation.
    s.previous_group_exit = selected.iter().map(|id| (id.to_string(), now - 1000)).collect();
    s.funding_synced_ms = now;
    let b = books(s, "0", now);
    let a = accounts(s, now);
    let op = strategy::evaluate(s, &b, &a, now).unwrap().unwrap();
    assert_eq!(op.action, Action::Close);
    assert_eq!(op.close_allocations.iter().map(|p| p.lot_id.as_str()).collect::<Vec<_>>(), selected);
    let units = filled.unwrap_or(op.requested_units);
    finish_at(s, op, "0", units, now + delay_ms);
    if !s.lots.is_empty() {
        assert_eq!((s.last_open_completed, s.entry_high_water, s.next_grid_level()), prior);
    }
}

fn assert_time_basis(s: &Snapshot, spread: &str, from: u64) {
    assert_eq!(s.time_add_clock_ms(), Some(from));
    // Even a much higher moving average must not replace the timed floor.
    assert_eq!(s.required_entry_spread(Decimal::from(80), s.config.max_groups),
        spread.parse::<Decimal>().unwrap());
}

#[test]
fn only_a_lower_remaining_maximum_restarts_the_clock_without_rearming_the_grid() {
    for direction in [Direction::LighterLong, Direction::LighterShort] {
        let mut s = fresh(direction);
        let base = open(&mut s, START, "30", false);
        let old = open(&mut s, START + FOUR_HOURS + 5000, "30.2", true);
        let grid = open(&mut s, START + FOUR_HOURS + 30_000, "36", false);
        let t = s.last_action_ms + FOUR_HOURS;
        let one = open(&mut s, t, "36.2", true);
        let t = s.last_action_ms + FOUR_HOURS;
        let top = open(&mut s, t, "36.4", true);
        let original = s.last_open_completed.unwrap().0;
        assert_time_basis(&s, "36.4", original);
        close(&mut s, &[&top], Some(2000));
        assert_time_basis(&s, "36.4", original);
        close(&mut s, &[&old], None);
        assert_time_basis(&s, "36.4", original);

        // Each drop starts its own wait at paired completion, not reservation.
        for (id, floor) in [(&top, "36.2"), (&one, "36"), (&grid, "30")] {
            let completed = s.last_action_ms + 10_000 + 750;
            close_after(&mut s, &[id], None, 750);
            assert_time_basis(&s, floor, completed);
            s = serde_json::from_slice(&serde_json::to_vec(&s).unwrap()).unwrap();
            assert_time_basis(&s, floor, completed);
            assert_eq!(s.last_open_completed.unwrap().0, original);
            assert_eq!(s.anchor, Some(Decimal::from(30)));
            assert_eq!(s.entry_high_water, Some(Decimal::new(364, 1)));
            assert_eq!(s.next_grid_level(), Some(2));
            assert_eq!(s.required_entry_spread(Decimal::from(20), 2), Decimal::from(45));
        }
        close(&mut s, &[&base], None);
        assert_eq!(s.time_add_clock_ms(), None);
        assert!(s.lots.is_empty());
        assert_eq!((s.last_open_completed, s.anchor, s.entry_high_water), (None, None, None));
        let restored: Snapshot = serde_json::from_slice(&serde_json::to_vec(&s).unwrap()).unwrap();
        assert_eq!(restored.time_add_clock_ms(), None);
    }
}

#[test]
fn a_tied_maximum_keeps_the_clock_until_the_last_matching_lot_is_closed() {
    let mut s = fresh(Direction::LighterShort);
    open(&mut s, START, "30", false);
    let first = open(&mut s, START + FOUR_HOURS + 5000, "30.2", true);
    let start = s.last_action_ms + FOUR_HOURS;
    // The second proposal has room for its guard but fills at the prior floor.
    let op = entry(&mut s, start, "30.4").unwrap();
    let second = op.id.clone();
    let units = op.requested_units;
    finish(&mut s, op, "30.2", units);
    let original = s.last_open_completed.unwrap().0;
    assert_time_basis(&s, "30.2", original);
    for (remove, keep) in [(&first, &second), (&second, &first)] {
        let mut paired = s.clone();
        close(&mut paired, &[remove], None);
        assert_eq!(paired.time_adds_used, 1);
        assert_time_basis(&paired, "30.2", original);
        close(&mut paired, &[keep], None);
        assert_eq!(paired.time_adds_used, 0);
        assert_time_basis(&paired, "30", paired.last_action_ms);
    }
    close(&mut s, &[&first, &second], None);
    assert_time_basis(&s, "30", s.last_action_ms);
}

#[test]
fn lowered_basis_waits_four_hours_then_requires_five_fresh_seconds_but_grid_can_enter() {
    for direction in [Direction::LighterLong, Direction::LighterShort] {
        let mut s = fresh(direction);
        open(&mut s, START, "30", false);
        let grid = open(&mut s, START + 60_000, "36", false);
        let start = s.last_action_ms + FOUR_HOURS;
        let high = open(&mut s, start, "43", true);
        close(&mut s, &[&grid], None);
        close_after(&mut s, &[&high], None, 750);
        let closed = s.last_action_ms;
        let ready = closed + FOUR_HOURS;
        assert_time_basis(&s, "30", closed);
        assert_eq!(s.next_grid_level(), Some(2));
        assert_eq!(entry(&mut s.clone(), closed + 20_000, "46").unwrap().level, 2);
        assert!(entry(&mut s.clone(), ready - 5_000, "35").is_none());
        assert!(entry(&mut s.clone(), ready, "30").is_none(), "protected limits must cover 30");
        let replacement = entry(&mut s, ready, "35").unwrap();
        assert_eq!(replacement.level, s.config.max_groups);
        assert_eq!(replacement.min_entry_spread, Some(Decimal::from(30)));
        let units = replacement.requested_units;
        finish(&mut s, replacement, "35", units);
        assert_time_basis(&s, "35", ready + 5_000);
        assert_eq!(s.entry_high_water, Some(Decimal::from(43)));
        assert_eq!(s.next_grid_level(), Some(2));
        assert!(!s.time_add_ready(ready + FOUR_HOURS + 4_999));
        assert!(s.time_add_ready(ready + FOUR_HOURS + 5_000));
    }
}

#[test]
fn legacy_journal_recovers_actual_drop_despite_later_lower_sale_and_restarts() {
    for (direction, missing_final) in [(Direction::LighterLong, false),
        (Direction::LighterShort, false), (Direction::LighterShort, true)] {
        let mut s = fresh(direction);
        let low = open(&mut s, START, "30", false);
        open(&mut s, START + 60_000, "36", false);
        let start = s.last_action_ms + FOUR_HOURS;
        let high = open(&mut s, start, "43", true);
        let (mut db, _) = store::Store::offline_replay(&s.config).unwrap();
        close(&mut s, &[&high], Some(500));
        db.commit(&s, s.last_action_ms, "operation_matched").unwrap();
        close_after(&mut s, &[&high], None, 550);
        let drop = s.last_action_ms;
        s.time_add_rebased_ms = None; // copied rc46 snapshot
        if !missing_final { db.commit(&s, drop, "operation_matched").unwrap(); }
        close(&mut s, &[&low], None);
        db.commit(&s, s.last_action_ms, "operation_matched").unwrap();
        let from = if missing_final { s.last_action_ms } else { drop };
        s.paused = true;
        s.stop_requested = true;
        s.status = Status::Stopped;
        db.commit(&s, s.last_action_ms + 1_000, "stopped").unwrap();
        let dir = std::env::temp_dir().join(format!("time-basis-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir(&dir).unwrap();
        let path = dir.join("paper.sqlite");
        db.export_replay(&path).unwrap();
        for _ in 0..2 {
            let (mut store, mut restored) = store::Store::open(&path, &s.config).unwrap();
            assert_time_basis(&restored, "36", from);
            assert_eq!(restored.last_open_completed, s.last_open_completed);
            assert_eq!(restored.last_action_ms, s.last_action_ms);
            assert!(!restored.time_add_ready(from + FOUR_HOURS - 1));
            assert!(restored.time_add_ready(from + FOUR_HOURS));
            restored.status = Status::Stopped;
            store.commit(&restored, s.last_action_ms + 3_000, "stopped").unwrap();
        }
        std::fs::remove_dir_all(dir).unwrap();
    }
}

#[test]
fn merged_partial_exit_refunds_only_completed_time_lots_once() {
    for direction in [Direction::LighterLong, Direction::LighterShort] {
        let mut s = fresh(direction);
        let base = open(&mut s, START, "30", false);
        let one = open(&mut s, START + FOUR_HOURS + 5000, "30.2", true);
        let two = open(&mut s, START + 2 * (FOUR_HOURS + 5000), "30.4", true);
        let qty = s.lots[1].units + 2000;
        close(&mut s, &[&one, &two], Some(qty));
        assert_eq!(s.time_adds_used, 1);
        assert_eq!(s.closed_groups, 1);
        assert!(s.finish_operation(s.last_action_ms).is_err());
        s = serde_json::from_slice(&serde_json::to_vec(&s).unwrap()).unwrap();
        assert_eq!(s.time_adds_used, 1);
        close(&mut s, &[&two], Some(2000));
        assert_eq!(s.time_adds_used, 1);
        close(&mut s, &[&two], None);
        assert_eq!(s.time_adds_used, 0);
        assert_eq!(s.lots[0].id, base);
        close(&mut s, &[&base], None);
        assert!(s.lots.is_empty());
        assert_eq!((s.time_adds_used, s.last_open_completed, s.entry_high_water), (0, None, None));
    }
}

#[test]
fn a_returned_fifth_slot_still_requires_four_hours_and_the_high_water_spread() {
    let mut s = fresh(Direction::LighterShort);
    open(&mut s, START, "30", false);
    let mut ids = Vec::new();
    for spread in ["30.2", "30.4", "30.6", "30.8", "31"] {
        let t = s.last_action_ms + FOUR_HOURS;
        ids.push(open(&mut s, t, spread, true));
    }
    let ready = s.last_open_completed.unwrap().0 + FOUR_HOURS;
    assert_eq!(s.time_adds_used, 5);
    assert!(entry(&mut s.clone(), ready, "31.2").is_none());
    close(&mut s, &[&ids[1]], None);
    assert_eq!(s.time_adds_used, 4);
    assert!(entry(&mut s.clone(), ready - 6000, "31.2").is_none());
    assert!(entry(&mut s.clone(), ready, "30.9").is_none());
    let replacement = open(&mut s, ready, "31.2", true);
    assert_eq!(s.time_adds_used, 5);
    assert!(entry(&mut s.clone(), s.last_action_ms + FOUR_HOURS, "31.4").is_none());
    close(&mut s, &[&ids[4], &replacement], None);
    assert_eq!(s.time_adds_used, 3);
}

#[test]
fn old_time_lots_and_grid_exits_do_not_credit_the_new_stage() {
    let mut s = fresh(Direction::LighterShort);
    open(&mut s, START, "30", false);
    let old = open(&mut s, START + FOUR_HOURS + 5000, "30.2", true);
    let grid = open(&mut s, START + FOUR_HOURS + 30_000, "36", false);
    let now = s.last_action_ms + FOUR_HOURS;
    let current = open(&mut s, now, "36.2", true);
    assert_eq!(s.lots[1].level, s.lots[3].level, "two stages reuse the same time level");
    s = serde_json::from_slice(&serde_json::to_vec(&s).unwrap()).unwrap();
    close(&mut s, &[&old, &grid], None);
    assert_eq!(s.time_adds_used, 1);
    close(&mut s, &[&current], None);
    assert_eq!(s.time_adds_used, 0);
}

#[test]
fn an_unfilled_exit_or_fully_repaired_open_neither_spends_nor_releases_a_slot() {
    let mut s = fresh(Direction::LighterShort);
    open(&mut s, START, "30", false);
    let timed = open(&mut s, START + FOUR_HOURS + 5000, "30.2", true);
    let opened = s.last_open_completed.unwrap().0;
    close(&mut s, &[&timed], Some(0));
    assert_eq!(s.time_adds_used, 1);
    assert_time_basis(&s, "30.2", opened);
    for (spread, is_time) in [("30.4", true), ("36", false)] {
        let mut state = s.clone();
        let mut op = entry(&mut state, s.last_action_ms + FOUR_HOURS, spread).unwrap();
        assert_eq!(op.level >= state.config.max_groups, is_time);
        let now = op.created_ms;
        let venue = op.first_venue;
        let price = books(&state, spread, now)[venue.index()].mid().unwrap();
        let first = state.direction.open_side(venue);
        for (phase, side) in [("first", first), ("repair", first.opposite())] {
            state.record_fill(&Fill {
                id: format!("{}-{phase}", op.id), order_id: format!("{}-v2-{phase}", op.id),
                venue, side, price, units: op.requested_units, fee: Decimal::ZERO, time_ms: now,
            }, None).unwrap();
        }
        op.first_terminal = true;
        op.hedge_terminal = true;
        op.repair_terminal = true;
        op.first_filled = op.requested_units;
        op.first_value = price * Decimal::from(op.requested_units);
        op.repair_filled = op.requested_units;
        op.failed = true;
        state.pending = Some(op);
        state.finish_operation(now).unwrap();
        assert_eq!(state.time_adds_used, 1);
        assert_eq!(state.last_open_completed, s.last_open_completed);
        assert_time_basis(&state, "30.2", opened);
        assert_eq!(state.entry_high_water, s.entry_high_water);
        assert_eq!(state.lots.len(), s.lots.len());
    }
}
