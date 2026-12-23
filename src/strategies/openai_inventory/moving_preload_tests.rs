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
    for i in 0..49 {
        let t = NOW - (48-i)*BAR - 1000;
        let p = [30,33,34,36,35][(i/12) as usize];
        let b = books(s, &p.to_string(), t);
        h.bars.push((t, [Direction::LighterLong, Direction::LighterShort].map(|d| d.top_entry(&b))));
    }
    for i in 0..=120 {
        let t = NOW - (120-i)*60_000 - 1000;
        h.seconds.push((t, books(s, match i { 1 => "19", 119 => "38", _ => "35" }, t)));
    }
    h
}

fn restore(s: &mut Snapshot, h: Preload, now: u64) {
    h.prepare(s.config.clone(), NOW).unwrap().apply(s, now);
}

fn peak(s: &Snapshot) -> Option<Decimal> {
    Extremes::valid(&s.moving.windows[s.direction.long()].highs, NOW, PEAK)
}

pub(crate) fn trace(mode: Mode, dir: Direction) -> Vec<serde_json::Value> {
    let mut s = fixture(dir, mode);
    let h = source(&s);
    restore(&mut s, h, NOW);
    assert_eq!(s.moving.trend(NOW, dir), Some(Trend::Rising));
    assert!(progress(&s, NOW).ready);
    assert_eq!(peak(&s), Some(Decimal::from(38)));
    let low = Extremes::valid(&s.moving.windows[dir.long()].lows, NOW, RANGE).unwrap();
    assert!(low >= Decimal::from(19) && low < Decimal::from(20));
    assert!(s.pending.is_none() && s.entry_confirmations == [None; 2]);
    let mut result = Vec::new();
    for i in 0..=5 {
        let t = NOW + i*1000;
        s.funding_synced_ms = t;
        let b = books(&s, "37", t);
        let a = accounts(&s, t);
        let op = strategy::evaluate(&mut s, &b, &a, t).unwrap();
        assert_eq!(op.as_ref().map(|o| (o.action, o.level)), (i == 5).then_some((Action::Open, 0)));
        let decision = op.as_ref().map(|o| (o.action, o.level, o.requested_units, o.min_entry_spread));
        result.push(serde_json::json!({"preload":dir,"tick":i,"decision":decision,"low":low}));
    }
    result
}

#[test]
fn preloaded_quotes_do_not_count_as_live_order_confirmations() {
    for dir in [Direction::LighterLong, Direction::LighterShort] {
        assert_eq!(trace(Mode::Paper, dir), trace(Mode::Live, dir));
    }
}

#[test]
fn missing_candle_blocks_trend_and_short_depth_warms_only_the_remainder() {
    let mut s = fixture(Direction::LighterShort, Mode::Paper);
    let mut h = source(&s);
    h.bars.remove(7);
    h.seconds.retain(|(ms,_)| *ms >= NOW - 480_000 - 1000);
    restore(&mut s, h, NOW);
    assert_eq!(s.moving.trend(NOW, s.direction), None);
    assert_eq!(progress(&s, NOW).covered_ms, 481_000);
    for i in 1..=7 {
        let t = NOW + i*60_000;
        let b = books(&s,"35",t);
        observe(&mut s, &b, t);
        assert_eq!(progress(&s,t).ready, i == 7);
    }
}

#[test]
fn discontinuity_stale_or_thin_quotes_cannot_restore_a_peak() {
    let mut s = fixture(Direction::LighterShort, Mode::Paper);
    let mut h = source(&s);
    h.seconds.retain(|(ms,_)| *ms < NOW - 10*60_000 || *ms > NOW - 3*60_000);
    let len = h.seconds.len();
    h.seconds[len-2].1[0].bids[0].units = 1;
    let mut stale = books(&s, "90", NOW - 60_000);
    stale[1].received_ms -= 60_000;
    h.seconds.push((NOW-500,stale));
    h.seconds.push((NOW+1000,books(&s,"95",NOW+1000)));
    restore(&mut s, h, NOW);
    assert!(!progress(&s,NOW).ready);
    assert_eq!(peak(&s), Some(Decimal::from(35)));
    let mut s = fixture(Direction::LighterShort, Mode::Paper);
    let h = source(&s);
    restore(&mut s, h, NOW+BAR+1);
    assert!(s.moving.bars.is_empty() && s.moving.first_ms.is_none());
}

#[test]
fn merge_keeps_live_and_consumed_state_and_never_shortens_cooldown() {
    let mut s = fixture(Direction::LighterShort, Mode::Paper);
    let closed = NOW-30_000;
    s.last_action_ms = closed;
    s.moving.end_round(closed);
    s.moving.closed(Decimal::from(40), 20);
    s.time_add_rebased_ms = Some(closed);
    s.trailing_lows.insert("held".into(), Decimal::from(21));
    let b = books(&s,"36",NOW);
    observe(&mut s, &b, NOW);
    for _ in 0..2 {
        let h = source(&s);
        restore(&mut s, h, NOW);
        assert_eq!(s.moving.flat_until_ms, closed+FLAT_WAIT);
        assert_eq!(s.moving.replacements, [Decimal::from(40)]);
        assert_eq!(s.time_add_rebased_ms, Some(closed));
        assert_eq!(s.trailing_lows["held"], Decimal::from(21));
        assert_eq!(s.moving.sampled_ms, Some(NOW));
        assert_eq!(s.moving.bars.len(), 50);
        assert_eq!(peak(&s), Some(Decimal::from(36)));
        assert_eq!(s.moving.trend(NOW,s.direction), Some(Trend::Rising));
    }
}

#[test]
fn newer_archived_close_completes_partial_ledger_bucket_but_live_wins_on_tie() {
    for (ms, expected) in [(NOW-20_000,Trend::Rising),(NOW-1000,Trend::Sideways)] {
        let mut s = fixture(Direction::LighterShort, Mode::Paper);
        let b = books(&s,"33",ms);
        observe(&mut s,&b,ms);
        let h = source(&s);
        restore(&mut s,h,NOW);
        assert_eq!(s.moving.trend(NOW,s.direction),Some(expected));
    }
}

#[test]
fn late_data_does_not_interrupt_a_decision_or_order_recovery() {
    for confirming in [false,true] {
        let mut s = fixture(Direction::LighterShort,Mode::Paper);
        if confirming { s.entry_confirmations[0] = Some((NOW-1000,0)); }
        else { s.deferred_rules_recovery = true; }
        let before = serde_json::to_value(&s).unwrap();
        let h = source(&s);
        restore(&mut s,h,NOW);
        assert_eq!(serde_json::to_value(&s).unwrap(),before);
    }
}

#[test]
fn warm_upgrade_from_rc47_preserves_only_the_remainder_of_the_actual_flat_cooldown() {
    let root = std::env::temp_dir().join(format!("preload-flat-{}",uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&root).unwrap();
    let path = root.join("fixture.sqlite");
    let mut s = fixture(Direction::LighterShort,Mode::Paper);
    s.config.moving_spread = false;
    s.status = Status::Stopped;
    s.paused = true;
    s.stop_requested = true;
    s.closed_groups = 1;
    s.opened_groups = 1;
    let flat = crate::domain::now_ms() - 120_000;
    s.last_action_ms = flat;
    s.sequence = 2;
    s.closed_lot_allocations.insert(format!("openai-{}-2",s.instance_id),
        vec![CloseAllocation {lot_id:"first".into(),units:1000}]);
    let (mut store,_) = store::Store::open(&path,&s.config).unwrap();
    store.commit(&s,flat,"operation_matched").unwrap();
    s.sequence = 3;
    s.last_action_ms += 90_000;
    store.commit(&s,s.last_action_ms,"operation_empty").unwrap();
    drop(store);
    let cfg = rules_upgrade::prepare_for_load(&path,&s.config).unwrap();
    assert!(cfg.moving_spread);
    let (store,loaded) = store::Store::open(&path,&cfg).unwrap();
    assert_eq!(loaded.moving.flat_until_ms,flat+FLAT_WAIT);
    drop(store);
    std::fs::remove_dir_all(root).unwrap();
}
