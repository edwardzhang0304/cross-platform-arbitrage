use super::*;
use crate::openai_inventory::profit_decay_tests::{accounts, books};

const NOW: u64 = 1_800_000_000;

fn fixture(dir: Direction, mode: Mode) -> Snapshot {
    let mut config = crate::profiles::paper_config(MarketPair::Openai).unwrap();
    config.set_initial_capital(10).unwrap();
    config.mode = mode;
    config.lighter_account_index = Some(123);
    config.entropy_address = format!("0x{}", "3".repeat(40));
    let mut s = Snapshot::new(config).unwrap();
    s.direction = dir;
    s.status = Status::Running;
    s.instance_id = "history-fixture".into();
    s
}

fn source(s: &Snapshot) -> Preload {
    let mut h = Preload::default();
    // The first close is the starting endpoint of the first hourly change.
    // Only the next 96 completed buckets contribute to the entry range.
    for i in 0..=96 {
        let t = NOW - (96 - i) * BAR - 1000;
        let p = if i == 96 { 40 } else { 30 + i / 12 };
        let b = books(s, &p.to_string(), t);
        h.bars.push((t, DIRECTIONS.map(|d| d.top_entry(&b))));
        if i > 0 { h.seconds.push((t, b)); }
    }
    h
}

fn restore(s: &mut Snapshot, h: Preload, now: u64) {
    h.prepare(s.config.clone(), now).unwrap().apply(s, now);
}

pub(crate) fn trace(mode: Mode, dir: Direction) -> Vec<serde_json::Value> {
    let mut s = fixture(dir, mode);
    let h = source(&s);
    restore(&mut s, h, NOW);
    assert_eq!(s.moving.trend(NOW, dir), Some(Trend::Rising));
    assert!(progress(&s, NOW).ready);
    let band = s.moving.range(NOW, dir).unwrap();
    assert_eq!(band, Band { low: Decimal::from(30), high: Decimal::from(40) });
    let floor = required(&s, dir, NOW, 0).unwrap();
    assert_eq!(floor, Decimal::from(38));
    assert!(s.pending.is_none() && s.decision_observation.is_none());
    assert_eq!(s.entry_confirmations, [None; 2]);
    assert_eq!(s.time_entry_confirmations, [None; 2]);
    let mut result = Vec::new();
    for i in 0..=5 {
        let t = NOW + i * 1000;
        s.funding_synced_ms = t;
        // The top quote at 38 still fails the protected limit check.
        let b = books(&s, if i < 2 { "38" } else { "39" }, t);
        let a = accounts(&s, t);
        let op = strategy::evaluate(&mut s, &b, &a, t).unwrap();
        assert_eq!(op.as_ref().map(|o| (o.action, o.level, o.min_entry_spread)),
            (i == 5).then_some((Action::Open, 0, Some(floor))));
        if i < 2 { assert_eq!(s.entry_confirmations, [None; 2]); }
        else if i < 5 { assert_eq!(s.entry_confirmations[dir.long()], Some((NOW + 2000, 0))); }
        let decision = op.as_ref().map(|o| (o.action, o.level, o.requested_units, o.min_entry_spread));
        result.push(serde_json::json!({"preload":dir,"tick":i,"decision":decision,"band":band,"floor":floor}));
    }
    result
}

#[test]
fn preloaded_quotes_do_not_count_as_live_order_confirmations() {
    for dir in DIRECTIONS {
        assert_eq!(trace(Mode::Paper, dir), trace(Mode::Live, dir));
    }
}

#[test]
fn trend_requires_all_closes_but_first_entry_only_needs_executable_history() {
    let mut s = fixture(Direction::LighterShort, Mode::Paper);
    let mut h = source(&s);
    let missing = h.bars.remove(7);
    restore(&mut s, h, NOW);
    assert_eq!(s.moving.trend(NOW, s.direction), None);
    assert!(progress(&s, NOW).ready);
    assert_eq!(required(&s, s.direction, NOW, 0), Some(Decimal::from(38)));
    restore(&mut s, Preload { bars: vec![missing], ..Default::default() }, NOW);
    assert_eq!(s.moving.trend(NOW, s.direction), Some(Trend::Rising));
}

#[test]
fn a_missing_depth_bucket_cannot_be_filled_by_top_prices_or_time_alone() {
    let mut s = fixture(Direction::LighterShort, Mode::Paper);
    let mut h = source(&s);
    h.seconds.remove(50);
    restore(&mut s, h, NOW);
    assert_eq!(s.moving.trend(NOW, s.direction), Some(Trend::Rising));
    assert_eq!(progress(&s, NOW).covered_ms, 45 * BAR);
    assert_eq!(s.moving.range(NOW, s.direction), None);
    for i in 0..51 {
        let t = NOW + i * BAR;
        let b = books(&s, "35", t);
        observe(&mut s, &b, t);
        assert_eq!(progress(&s, t).covered_ms, (45 + i) * BAR);
        assert_eq!(progress(&s, t + BAR).ready, i == 50);
    }
}

#[test]
fn stale_future_and_thin_quotes_do_not_bridge_opposite_sides_of_the_book() {
    let mut s = fixture(Direction::LighterShort, Mode::Paper);
    let mut h = source(&s);
    // Each direction is missing a different completed interval.
    h.seconds[92].1[0].asks[0].units = 1;
    h.seconds[93].1[0].bids[0].units = 1;
    let t = h.seconds[93].0 - 10_000;
    let mut stale = books(&s, "90", t);
    stale[1].received_ms -= 60_000;
    h.seconds.insert(93, (t, stale));
    h.seconds.push((NOW + 1000, books(&s, "95", NOW + 1000)));
    h.bars.push((NOW + 1000, [Decimal::from(95); 2]));
    restore(&mut s, h, NOW);
    assert_eq!(progress(&s, NOW).covered_ms, 3 * BAR);
    assert!(!progress(&s, NOW).ready);
    for dir in DIRECTIONS { assert_eq!(s.moving.range(NOW, dir), None); }
    assert_eq!(s.moving.sampled_ms, Some(NOW - 1000));
    assert_eq!(s.moving.bars.len(), 97);
    let h = source(&s);
    restore(&mut s, h, NOW);
    assert!(progress(&s, NOW).ready);
    assert_eq!(s.moving.range(NOW, s.direction).unwrap().high, Decimal::from(40));
}

#[test]
fn a_partial_bucket_is_merged_without_affecting_finished_history_until_it_closes() {
    let mut s = fixture(Direction::LighterShort, Mode::Paper);
    let mut h = source(&s);
    let at = NOW + 30_000;
    let old = NOW - 96 * BAR - 1000;
    h.seconds.insert(0, (old, books(&s, "99", old)));
    let b = books(&s, "60", at - 1000);
    h.bars.push((at - 1000, DIRECTIONS.map(|d| d.top_entry(&b))));
    h.seconds.push((at - 1000, b));
    let prepared = h.prepare(s.config.clone(), at).unwrap();
    let b = books(&s, "20", at + 1000);
    observe(&mut s, &b, at + 1000);
    prepared.apply(&mut s, at + 1000);
    assert_eq!(s.moving.sampled_ms, Some(at + 1000));
    assert_eq!(s.moving.bars.len(), 98);
    assert_eq!(s.moving.ranges.len(), 97);
    assert_eq!(required(&s, s.direction, at + 1000, 0), Some(Decimal::from(38)));
    assert_eq!(s.moving.trend(at + 1000, s.direction), Some(Trend::Rising));
    assert_eq!(s.moving.range(NOW + BAR, s.direction), Some(Band {
        low: Decimal::from(20), high: Decimal::from(60),
    }));
    assert_eq!(s.moving.trend(NOW + BAR, s.direction), Some(Trend::Sideways));
}

#[test]
fn repeated_merge_only_changes_observations_and_preserves_the_ledger() {
    let mut s = fixture(Direction::LighterShort, Mode::Paper);
    s.last_action_ms = NOW - 30_000;
    s.time_add_rebased_ms = Some(s.last_action_ms);
    s.trailing_lows.insert("held".into(), Decimal::from(21));
    let b = books(&s, "36", NOW);
    observe(&mut s, &b, NOW);
    let mut expected = s.clone();
    for _ in 0..2 {
        let h = source(&s);
        restore(&mut s, h, NOW);
        expected.moving = s.moving.clone();
        assert_eq!(serde_json::to_value(&s).unwrap(), serde_json::to_value(&expected).unwrap());
        assert_eq!(s.moving.sampled_ms, Some(NOW));
        assert_eq!(s.moving.bars.len(), 98);
        assert_eq!(s.moving.ranges.len(), 97);
        assert_eq!(s.moving.trend(NOW, s.direction), Some(Trend::Rising));
        assert_eq!(required(&s, s.direction, NOW, 0), Some(Decimal::from(38)));
    }
}

#[test]
fn newer_archived_close_completes_partial_ledger_bucket_but_live_wins_on_tie() {
    for (ms, expected) in [(NOW - 20_000, Trend::Rising), (NOW - 1000, Trend::Sideways)] {
        let mut s = fixture(Direction::LighterShort, Mode::Paper);
        let b = books(&s, "33", ms);
        observe(&mut s, &b, ms);
        let h = source(&s);
        restore(&mut s, h, NOW);
        assert_eq!(s.moving.trend(NOW, s.direction), Some(expected));
    }
}

#[test]
fn late_data_does_not_interrupt_a_decision_or_order_recovery() {
    for guard in 0..5 {
        let mut s = fixture(Direction::LighterShort, Mode::Paper);
        let mut now = NOW;
        match guard {
            0 => s.entry_confirmations[0] = Some((NOW - 1000, 0)),
            1 => s.time_entry_confirmations[1] = Some((NOW - 1000, 21)),
            2 => s.deferred_rules_recovery = true,
            3 => now += BAR + 1,
            _ => now -= 1,
        }
        let before = serde_json::to_value(&s).unwrap();
        source(&s).prepare(s.config.clone(), NOW).unwrap().apply(&mut s, now);
        assert_eq!(serde_json::to_value(&s).unwrap(), before);
    }
}

#[test]
fn old_flat_timer_and_short_windows_are_not_reused_on_upgrade() {
    let mut s = fixture(Direction::LighterShort, Mode::Paper);
    s.moving = serde_json::from_value(serde_json::json!({
        "flat_until_ms": NOW + 900_000,
        "first_ms": NOW - 8 * 3_600_000,
        "windows": [{"highs": [[NOW - 1000, "99"]]}, {}]
    })).unwrap();
    assert!(!progress(&s, NOW).ready);
    let h = source(&s);
    restore(&mut s, h, NOW);
    assert_eq!(required(&s, s.direction, NOW, 0), Some(Decimal::from(38)));
}
